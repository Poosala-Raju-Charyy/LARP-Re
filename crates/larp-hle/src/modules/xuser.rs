//! XUser: offline local users, signed in, never guests, with every
//! privilege: one per player (1 to 9), each with saves of its own; the player
//! signed in at the start is the one last picked (player 1 until another is),
//! and the title's "change profile" (an add asking for the system's account
//! picker) waits for the overlay's player picker ([`picking`], [`choose`]).
//! Served as the user
//! provider's objects from `QueryApiImpl`; adding a user completes through
//! `xasync` like any other async call. No input device is associated with a
//! user (there are none, `gameinput`). A player can be given a name of its
//! own ([`rename`], kept beside the saves in `players.ini`) and be removed
//! ([`remove`]: its saves move out of the game's sight, never deleted).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::xasync::{self, AsyncBlock, E_ABORT, ProviderData};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};

/// The user provider.
pub const PROVIDER: Guid = Guid {
    data1: 0x01ac_d177,
    data2: 0x91f9,
    data3: 0x4763,
    data4: [0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0],
};

/// Its main interface.
pub const IID: Guid = Guid {
    data1: 0xeb9b_f948,
    data2: 0x18dc,
    data3: 0x4d82,
    data4: [0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0],
};

/// The interface titles ask for to read a gamertag.
pub const GAMERTAG_IID: Guid = Guid {
    data1: 0xcef4_fac0,
    data2: 0x7676,
    data3: 0x4a94,
    data4: [0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74],
};

/// The user's devices and audio endpoints.
pub const DEVICE_PROVIDER: Guid = Guid::new(
    0x7d82_4997,
    0x10dc,
    0x45ab,
    [0x86, 0xb7, 0x27, 0x37, 0x76, 0x7c, 0x0b, 0xf1],
);

/// The device interface as Minecraft (2022) asks for it.
pub const DEVICE_IID: Guid = Guid::new(
    0x0cc6_a956,
    0xe7e1,
    0x4fdf,
    [0x93, 0x41, 0x9d, 0x5d, 0xa6, 0x49, 0xeb, 0xc8],
);

/// The documented "no such user" error.
pub const USER_NOT_FOUND: HRESULT = 0x8924_5104_u32 as i32;

/// Player 1's user id: its saves keep the folder they always had
/// (`xgamesave`, `saves\0009000000000001`).
pub const XUID: u64 = 0x0009_0000_0000_0001;
const GAMERTAG: &str = "Player";
/// The players there are: 1 to 9.
pub const PLAYERS: u64 = 9;

/// The player signed in now: the one last picked ([`Book::playing`]) until
/// the picker chooses another. Player n's id is [`XUID`] plus n less one, so
/// each player's saves are a folder of their own beside the others'
/// (`xgamesave`), and its gamertag "Player", or "Player 2" and so on.
static CURRENT: AtomicU64 = AtomicU64::new(0);

/// The player signed in now ([`CURRENT`]), the one last picked when first
/// asked.
pub fn current() -> u64 {
    match CURRENT.load(Ordering::Acquire) {
        0 => {
            let player = book_in(&crate::runtime::title().saves()).playing.unwrap_or(1);
            if CURRENT.compare_exchange(0, player, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                tracing::info!(
                    player,
                    xuid = format_args!("{:016X}", xuid_of(player)),
                    "user: the player last picked, whose saves are used"
                );
            }
            CURRENT.load(Ordering::Acquire)
        }
        player => player,
    }
}

fn xuid_of(player: u64) -> u64 {
    XUID + (player - 1)
}

/// The id of the player signed in now: [`XUID`] for player 1, and one more
/// for each player after.
pub fn xuid() -> u64 {
    xuid_of(current())
}

/// The id of the user behind `handle`, one of ours, or `None` for anything
/// else: no user, or a handle that is not one of [`USERS`].
pub fn xuid_of_handle(handle: *const c_void) -> Option<u64> {
    player_of(handle.cast()).map(xuid_of)
}

/// Whose saves a title opens with `handle`: that player's for one of our
/// handles, the player signed in now for no user at all (null), and nobody's
/// (`None`) for any other handle. A handle that is not ours never falls back
/// to the player signed in now: that would hand one player's folder to a
/// call made for somebody else.
pub fn xuid_for_saves(handle: *const c_void) -> Option<u64> {
    if handle.is_null() { Some(xuid()) } else { xuid_of_handle(handle) }
}

/// Player n's gamertag without a name of its own: "Player", "Player 2"
/// and so on.
pub fn default_gamertag(player: u64) -> String {
    if player == 1 { GAMERTAG.to_owned() } else { format!("{GAMERTAG} {player}") }
}

/// Player n's gamertag: its own name ([`rename`]) or [`default_gamertag`].
pub fn gamertag_of(player: u64) -> String {
    let mut names = lock(&NAMES_NOW);
    let names = names.get_or_insert_with(|| names_in(&crate::runtime::title().saves()));
    names.get(&player).cloned().unwrap_or_else(|| default_gamertag(player))
}

/// One user per player; a handle is its address, duplicating and closing
/// are free. Distinct handles let the title tell a newly picked player from
/// the one it had.
pub struct User {
    player: u64,
}
static USERS: [User; PLAYERS as usize] = {
    let mut users = [const { User { player: 0 } }; PLAYERS as usize];
    let mut i = 0;
    while i < PLAYERS as usize {
        users[i].player = i as u64 + 1;
        i += 1;
    }
    users
};
type Handle = *const User;

fn handle_of(player: u64) -> Handle {
    &USERS[(player.clamp(1, PLAYERS) - 1) as usize]
}

/// The player behind `handle`, if it is one of [`USERS`].
fn player_of(handle: Handle) -> Option<u64> {
    USERS.iter().find(|u| std::ptr::eq(*u, handle)).map(|u| u.player)
}

fn found(player: Option<u64>, out: *mut Handle) -> HRESULT {
    match player {
        Some(player) if (1..=PLAYERS).contains(&player) => put(out, handle_of(player)),
        _ => USER_NOT_FOUND,
    }
}

pub static OBJECT: Object = Object::new("user", &VTABLE);
pub static GAMERTAG_OBJECT: Object = Object::new("user gamertag", &GAMERTAG_VTABLE);
pub static DEVICE_OBJECT: Object = Object::new("user devices", &DEVICE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (PROVIDER, IID, &OBJECT),
    // The title (2026) asks with the provider's id; its thunks call
    // the same slots with the same arguments (0x108/0x110 change events).
    (PROVIDER, PROVIDER, &OBJECT),
    (PROVIDER, GAMERTAG_IID, &GAMERTAG_OBJECT),
    (DEVICE_PROVIDER, DEVICE_IID, &DEVICE_OBJECT),
];

type This = *const Object;
extern "system" fn duplicate(_: This, user: Handle, out: *mut Handle) -> HRESULT {
    found(player_of(user), out)
}
extern "system" fn close(_: This, _: Handle) {}
extern "system" fn compare(_: This, a: Handle, b: Handle) -> i32 {
    i32::from(a != b)
}

/// What the picker shows of a player: its number, gamertag, and the last
/// time its saves changed (`None`: no saves yet, a new player).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub player: u64,
    pub gamertag: String,
    pub saved: Option<std::time::SystemTime>,
    /// The player signed in now.
    pub current: bool,
}

/// Every player, in order, as the picker shows them, from the saves under
/// `saves` (`runtime::Title::saves`).
pub fn seats_in(saves: &Path, current: u64) -> Vec<Seat> {
    let names = names_in(saves);
    (1..=PLAYERS)
        .map(|player| Seat {
            player,
            gamertag: names.get(&player).cloned().unwrap_or_else(|| default_gamertag(player)),
            saved: newest(&saves.join(format!("{:016X}", xuid_of(player)))),
            current: player == current,
        })
        .collect()
}

/// The newest change of a file under `dir`, `None` without one.
fn newest(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut newest = None;
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if let Ok(at) = meta.modified() {
                newest = newest.max(Some(at));
            }
        }
    }
    newest
}

/// The first player with no saves yet ([`Seat::saved`]): what "new player"
/// gives, or `None` when every one has saves.
pub fn new_player(seats: &[Seat]) -> Option<u64> {
    seats.iter().find(|s| s.saved.is_none()).map(|s| s.player)
}

/// The players the picker shows now ([`seats_in`] of this title's saves).
pub fn seats() -> Vec<Seat> {
    seats_in(&crate::runtime::title().saves(), current())
}

/// The players' book, in the saves folder: the player last picked
/// (`playing=N`, none for player 1) and a line `N=name` per player named; a
/// player not in it has its [`default_gamertag`].
const NAMES: &str = "players.ini";
/// Where a removed player's saves go, beside the saves folder.
pub const REMOVED: &str = "removed-saves";
/// A name's longest: a gamertag's fifteen characters.
pub const NAME_MAX: usize = 15;
/// The names as last read or written, for [`gamertag_of`].
static NAMES_NOW: Mutex<Option<BTreeMap<u64, String>>> = Mutex::new(None);

/// `name` as a player's name: trimmed, its spaces single, 1 to [`NAME_MAX`]
/// characters of letters, digits, spaces and - _ . ' (what the gamertag and
/// the overlay's font take), with a letter or digit; or why not.
pub fn valid_name(name: &str) -> Result<String, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err(larp_core::i18n::text("players.error.name_missing").to_owned());
    }
    if name.chars().count() > NAME_MAX {
        return Err(larp_core::i18n::text("players.error.name_too_long").to_owned());
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || " -_.'".contains(c)) {
        return Err(larp_core::i18n::text("players.error.name_characters").to_owned());
    }
    Ok(name)
}

/// What the players' book ([`NAMES`]) holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Book {
    /// The player last picked, `None` for player 1.
    pub playing: Option<u64>,
    /// The players' own names.
    pub names: BTreeMap<u64, String>,
}

fn player_number(text: &str) -> Option<u64> {
    text.trim().parse().ok().filter(|p| (1..=PLAYERS).contains(p))
}

/// The book in `saves` ([`NAMES`]); a line that is not a player's valid
/// name or number is passed over.
pub fn book_in(saves: &Path) -> Book {
    let mut book = Book::default();
    let Ok(text) = std::fs::read_to_string(saves.join(NAMES)) else { return book };
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() == "playing" {
            book.playing = player_number(value).filter(|&p| p != 1);
        } else if let (Some(player), Ok(name)) = (player_number(key), valid_name(value)) {
            book.names.insert(player, name);
        }
    }
    book
}

/// The names in `saves` ([`book_in`]), by player.
pub fn names_in(saves: &Path) -> BTreeMap<u64, String> {
    book_in(saves).names
}

/// `book` written to `saves` ([`NAMES`]) whole, through a file beside it;
/// an empty book, no file.
fn write_book(saves: &Path, book: &Book) -> std::io::Result<()> {
    let path = saves.join(NAMES);
    if *book == Book::default() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(saves)?;
    let mut text: String = book.playing.map(|p| format!("playing={p}\r\n")).unwrap_or_default();
    text.extend(book.names.iter().map(|(player, name)| format!("{player}={name}\r\n")));
    let staged = saves.join(format!("{NAMES}.new"));
    std::fs::write(&staged, text)?;
    std::fs::rename(&staged, &path)
}

/// Player `player` remembered in `saves` as the one last picked: who plays
/// at the next start.
pub fn remember_in(saves: &Path, player: u64) -> std::io::Result<()> {
    let mut book = book_in(saves);
    book.playing = Some(player).filter(|&p| p != 1 && (1..=PLAYERS).contains(&p));
    write_book(saves, &book)
}

/// Player `player` in `saves` named `name`: an empty name (or its default
/// one) gives its [`default_gamertag`] back. The name it has now, or why
/// it was refused.
pub fn rename_in(saves: &Path, player: u64, name: &str) -> Result<String, String> {
    if !(1..=PLAYERS).contains(&player) {
        return Err(larp_core::i18n::text("players.error.no_such_player").to_owned());
    }
    let mut book = book_in(saves);
    let name = name.trim();
    if name.is_empty() || name == default_gamertag(player) {
        book.names.remove(&player);
    } else {
        book.names.insert(player, valid_name(name)?);
    }
    write_book(saves, &book).map_err(|e| e.to_string())?;
    Ok(book.names.get(&player).cloned().unwrap_or_else(|| default_gamertag(player)))
}

/// Player `player`'s saves in `saves` moved into `removed` (a folder of
/// their id and `stamp`, so a player removed twice keeps both), and its
/// name forgotten: the next new player starts clean. Never `current`, the
/// player signed in, whose saves the title has open. Where the saves went
/// (`None`: it had none), or why not.
pub fn remove_in(
    saves: &Path,
    removed: &Path,
    player: u64,
    current: u64,
    stamp: u64,
) -> Result<Option<PathBuf>, String> {
    if !(1..=PLAYERS).contains(&player) {
        return Err(larp_core::i18n::text("players.error.no_such_player").to_owned());
    }
    if player == current {
        return Err(larp_core::i18n::text("players.error.remove_current").to_owned());
    }
    let from = saves.join(format!("{:016X}", xuid_of(player)));
    let to = if from.exists() {
        std::fs::create_dir_all(removed).map_err(|e| e.to_string())?;
        let to = removed.join(format!("{:016X}-{stamp}", xuid_of(player)));
        std::fs::rename(&from, &to).map_err(|e| e.to_string())?;
        Some(to)
    } else {
        None
    };
    let mut book = book_in(saves);
    if book.names.remove(&player).is_some() {
        write_book(saves, &book).map_err(|e| e.to_string())?;
    }
    Ok(to)
}

/// Player `player` named `name` in this title's saves ([`rename_in`]).
pub fn rename(player: u64, name: &str) -> Result<String, String> {
    let saves = crate::runtime::title().saves();
    let renamed = rename_in(&saves, player, name);
    *lock(&NAMES_NOW) = Some(names_in(&saves));
    match &renamed {
        Ok(name) => tracing::info!(player, name = name.as_str(), "user: a player named"),
        Err(why) => tracing::warn!(player, why = why.as_str(), "user: a player not named"),
    }
    renamed
}

/// Player `player` removed from this title's saves ([`remove_in`]): its
/// saves moved to [`REMOVED`] beside them.
pub fn remove(player: u64) -> Result<Option<PathBuf>, String> {
    let saves = crate::runtime::title().saves();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let removed = remove_in(&saves, &saves.with_file_name(REMOVED), player, current(), stamp);
    *lock(&NAMES_NOW) = Some(names_in(&saves));
    match &removed {
        Ok(to) => tracing::info!(
            player,
            to = %to.as_deref().map(Path::display).map(|d| d.to_string()).unwrap_or_default(),
            "user: a player removed, its saves moved"
        ),
        Err(why) => tracing::warn!(player, why = why.as_str(), "user: a player not removed"),
    }
    removed
}

/// An add in flight: its block, its call (the context it was begun with:
/// null for a silent add, a token of its own for one that waits for the
/// picker) and the player it finishes with, `None` while it waits for the
/// picker's choice ([`choose`]).
struct Add {
    block: usize,
    call: usize,
    player: Option<u64>,
}

/// The adds in flight, until the title reads the player or the call ends.
/// The choice and a cancel each change them in one step under this lock,
/// so an add cancelled while the choice is being made leaves nothing here.
static ADDS: Mutex<Vec<Add>> = Mutex::new(Vec::new());
/// The token the next add that waits for the picker is begun with: the
/// choice finishes only that call, never a later one on the same block.
static NEXT_PICK: AtomicUsize = AtomicUsize::new(1);
/// Set by the overlay that shows the picker ([`picker_shown`]): without
/// one, an add that asks for the system's picker adds the player signed in
/// now, as before.
static PICKER: AtomicBool = AtomicBool::new(false);

/// The overlay says it shows the picker while [`picking`] is true.
pub fn picker_shown(shown: bool) {
    PICKER.store(shown, Ordering::Release);
}

/// Whether the title waits for a player to be picked.
pub fn picking() -> bool {
    lock(&ADDS).iter().any(|add| add.player.is_none())
}

/// The picker's choice: a player (signed in from now: its saves are the
/// ones the title opens next) or `None` (cancelled: the title keeps the
/// one it had). Finishes every add waiting for it. A player is signed in
/// only if the choice is the result of at least one add: when the title
/// cancelled its last one, before the choice or while it was being made, it
/// was told the add was aborted, and it keeps its player and its saves.
pub fn choose(player: Option<u64>) {
    choose_with(player, |player| {
        if let Err(e) = remember_in(&crate::runtime::title().saves(), player) {
            tracing::warn!(player, %e, "user: the player picked is not remembered for the next start");
        }
    });
}

/// [`choose`], the player signed in remembered by `remember`.
fn choose_with(player: Option<u64>, remember: impl FnOnce(u64)) {
    let player = player.filter(|p| (1..=PLAYERS).contains(p));
    finish_choice(take_picks(player), player, remember);
}

/// The second half of [`choose`], for the adds [`take_picks`] took. The
/// player is signed in by the first add the choice finishes, once that add
/// can no longer be cancelled and before the title is told it finished: a
/// title that cancelled every add in between was told they were aborted,
/// and nobody is signed in.
fn finish_choice(taken: Vec<(usize, usize)>, player: Option<u64>, remember: impl FnOnce(u64)) {
    let Some(player) = player else {
        tracing::info!("user: the picker was cancelled, the title keeps its player");
        finish_picks(taken, None);
        return;
    };
    let signed_in = finish_picks_then(taken, Some(player), || {
        let before = CURRENT.swap(player, Ordering::AcqRel);
        remember(player);
        tracing::info!(
            player,
            before,
            xuid = format_args!("{:016X}", xuid_of(player)),
            "user: the player picked in the title, whose saves are used from now"
        );
    });
    if !signed_in {
        tracing::info!(player, "user: a player was picked with no add left waiting for it, the title keeps its player");
    }
}

/// The adds waiting for the picker, taken in one step: each given `player`
/// (kept until the title reads it) or, with none, forgotten. Their blocks
/// and calls, for [`finish_picks`].
fn take_picks(player: Option<u64>) -> Vec<(usize, usize)> {
    let mut adds = lock(&ADDS);
    let taken = adds.iter().filter(|add| add.player.is_none()).map(|add| (add.block, add.call)).collect();
    match player {
        Some(player) => adds.iter_mut().filter(|add| add.player.is_none()).for_each(|add| add.player = Some(player)),
        None => adds.retain(|add| add.player.is_some()),
    }
    taken
}

/// Finishes the calls [`take_picks`] took, each only if its block still
/// holds that very call: one cancelled in between stays cancelled (the
/// cancel took its add away, see [`add_provider`]) and a later add on the
/// same block is left waiting for its own choice.
fn finish_picks(taken: Vec<(usize, usize)>, player: Option<u64>) {
    finish_picks_then(taken, player, || ());
}

/// [`finish_picks`]; `first` runs when the first of the calls is finished by
/// this (`xasync::complete_with_context_then`: it can no longer be
/// cancelled, and the title has not been told yet). Whether any was.
fn finish_picks_then(taken: Vec<(usize, usize)>, player: Option<u64>, first: impl FnOnce()) -> bool {
    let (result, size) = match player {
        Some(_) => (S_OK, size_of::<Handle>()),
        None => (E_ABORT, 0),
    };
    let mut first = Some(first);
    let mut any = false;
    for (block, call) in taken {
        any |= xasync::complete_with_context_then(block as *mut AsyncBlock, call, result, size, || {
            if let Some(first) = first.take() {
                first();
            }
        });
    }
    any
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `XUserAddOptions`: add the default user without asking, or ask only if
/// there is none. Without either the title asks for the system's account
/// picker (its "change profile").
const ADD_DEFAULT_SILENTLY: u32 = 0x1;
const ADD_DEFAULT_ALLOWING_UI: u32 = 0x4;

/// Whether an add with `options` asks for the picker, an overlay showing
/// one ([`picker_shown`]).
fn asks_picker(options: u32, shown: bool) -> bool {
    shown && options & (ADD_DEFAULT_SILENTLY | ADD_DEFAULT_ALLOWING_UI) == 0
}

/// The async provider for adding a user. A silent add finishes at once with
/// the player signed in now; one asking for the picker waits for [`choose`].
/// The result is the player's handle.
extern "system" fn add_provider(op: u32, data: *const ProviderData) -> HRESULT {
    const BEGIN: u32 = 0;
    const GET_RESULT: u32 = 2;
    const CANCEL: u32 = 3;
    const CLEANUP: u32 = 4;
    // SAFETY: the async runtime passes valid provider data.
    let data = unsafe { &*data };
    let (block, call) = (data.block as usize, data.context as usize);
    let this = |add: &Add| add.block == block && add.call == call;
    match op {
        BEGIN => {
            let player = (call == 0).then(current);
            lock(&ADDS).push(Add { block, call, player });
            if player.is_some() {
                xasync::XAsyncComplete(data.block, S_OK, size_of::<Handle>());
            }
        }
        GET_RESULT => {
            let mut adds = lock(&ADDS);
            let player = adds.iter().position(this).and_then(|at| adds.swap_remove(at).player);
            return put(data.buffer.cast::<Handle>(), handle_of(player.unwrap_or_else(current)));
        }
        // A cancel, or the call ending without its player read, forgets the
        // add, whether it still waited for the choice or had one already.
        CANCEL | CLEANUP => lock(&ADDS).retain(|add| !this(add)),
        _ => {}
    }
    S_OK
}

/// Tells our add calls apart from other async calls on the same block.
static ADD: u8 = 0;

/// Adds the player signed in now, silently; or, when the title asks for the
/// system's account picker and an overlay shows ours, the player picked.
extern "system" fn add_async(_: This, options: u32, block: *mut AsyncBlock) -> HRESULT {
    let pick = asks_picker(options, PICKER.load(Ordering::Acquire));
    tracing::info!(options, picker = pick, "XUserAddAsync");
    begin_add(block, pick)
}

/// Begins an add on `block`: a silent one, or (`pick`) one that waits for
/// the picker's choice, its call given a token of its own as context.
fn begin_add(block: *mut AsyncBlock, pick: bool) -> HRESULT {
    let context = if pick {
        std::ptr::without_provenance_mut(NEXT_PICK.fetch_add(1, Ordering::Relaxed))
    } else {
        std::ptr::null_mut()
    };
    xasync::XAsyncBegin(block, context, (&raw const ADD).cast(), std::ptr::null(), Some(add_provider))
}
extern "system" fn add_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::XAsyncGetResult(
        block,
        (&raw const ADD).cast(),
        size_of::<Handle>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}
/// A player's local id is its number.
extern "system" fn get_local_id(_: This, user: Handle, out: *mut u64) -> HRESULT {
    match player_of(user) {
        Some(player) => put(out, player),
        None => USER_NOT_FOUND,
    }
}
extern "system" fn find_by_local_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    found(Some(id), out)
}
extern "system" fn get_id(_: This, user: Handle, out: *mut u64) -> HRESULT {
    match player_of(user) {
        Some(player) => put(out, xuid_of(player)),
        None => USER_NOT_FOUND,
    }
}
extern "system" fn find_by_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    found(id.checked_sub(XUID).map(|n| n + 1), out)
}
extern "system" fn get_is_guest(_: This, _: Handle, out: *mut bool) -> HRESULT {
    put(out, false)
}
/// 0: signed in.
extern "system" fn get_state(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 0)
}
/// The user's gamertag as the component asked for (`XUserGamertagComponent`):
/// it has no suffix, so the modern suffix is empty and every other component
/// (classic, modern, unique modern) is the name itself.
extern "system" fn get_gamertag(
    _: This,
    user: Handle,
    component: u32,
    size: usize,
    buffer: *mut u8,
    used: *mut usize,
) -> HRESULT {
    const MODERN_SUFFIX: u32 = 2;
    let name = gamertag_of(player_of(user).unwrap_or_else(current));
    let text = match component {
        MODERN_SUFFIX => "",
        _ => name.as_str(),
    };
    put_string(text, size, buffer, used)
}

/// Granted; deny reason 0 (none).
extern "system" fn check_privilege(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    has: *mut bool,
    reason: *mut u32,
) -> HRESULT {
    if !reason.is_null() {
        // SAFETY: checked non-null.
        unsafe { reason.write(0) };
    }
    put(has, true)
}

/// 3: adult.
extern "system" fn get_age_group(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 3)
}

static RESOLVE: u8 = 0;
static TOKEN: u8 = 0;

/// Every privilege is granted, so there is nothing to resolve.
extern "system" fn resolve_privilege_async(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished(block, (&raw const RESOLVE).cast(), S_OK)
}
extern "system" fn resolve_privilege_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const RESOLVE).cast(), 0, none, none.cast())
}

/// The documented "failed to get token": tokens come from the service.
pub const FAILED_TO_GET_TOKEN: HRESULT = 0x8924_5111_u32 as i32;

#[allow(clippy::too_many_arguments)]
extern "system" fn token_async(
    _: This,
    _: Handle,
    _options: u32,
    method: *const c_char,
    url: *const c_char,
    _header_count: usize,
    _headers: *const c_void,
    body_size: usize,
    body: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    let method = text(method).unwrap_or_default();
    let url = text(url).unwrap_or_default();
    tracing::debug!(url, "token and signature: offline");
    // An achievements progress update carries the progress in its body
    // (`crate::achievements`); the reply to the title stays the same.
    if crate::achievements::is_update(&method, &url)
        && !body.is_null()
        && (1..=crate::achievements::MAX_BODY).contains(&body_size)
    {
        // SAFETY: the title hands a body of `body_size` bytes, valid for the
        // call; it is only read, and only here.
        let body = unsafe { std::slice::from_raw_parts(body.cast::<u8>(), body_size) };
        crate::achievements::noted_update(body);
    } else if crate::achievements::is_endpoint(&url) {
        tracing::debug!(method, body_size, "achievements: update not read");
    }
    xasync::finished(block, (&raw const TOKEN).cast(), FAILED_TO_GET_TOKEN)
}
extern "system" fn token_size(_: This, block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    xasync::XAsyncGetResultSize(block, out)
}
extern "system" fn token_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    buffer: *mut c_void,
    _data: *mut *const c_void,
    used: *mut usize,
) -> HRESULT {
    xasync::XAsyncGetResult(block, (&raw const TOKEN).cast(), size, buffer, used)
}

/// No change event is sent (a picked player reaches the title as its add's
/// result) and no device is ever associated, so these callbacks are never
/// called.
extern "system" fn register(
    _: This,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _token: u64, _wait: bool) -> bool {
    true
}

/// No input device belongs to a user.
extern "system" fn find_for_device(_: This, _device: *const c_void, _: *mut Handle) -> HRESULT {
    USER_NOT_FOUND
}

// Unset slots (no title seen calls them): maximum users, gamer pictures,
// the UTF-16 token calls, issue resolution.
static VTABLE: Methods<35> = Methods([
    missing::<0> as *const (),             // 0x00 QueryInterface
    add_ref as *const (),                  // 0x08 AddRef
    add_ref as *const (),                  // 0x10 Release: the object is static
    duplicate as *const (),                // 0x18
    close as *const (),                    // 0x20
    compare as *const (),                  // 0x28
    missing::<6> as *const (),             // 0x30 maximum users
    add_async as *const (),                // 0x38
    add_result as *const (),               // 0x40
    get_local_id as *const (),             // 0x48
    find_by_local_id as *const (),         // 0x50
    get_id as *const (),                   // 0x58
    find_by_id as *const (),               // 0x60
    get_is_guest as *const (),             // 0x68
    get_state as *const (),                // 0x70
    get_gamertag as *const (),             // 0x78 older gamertag slot
    missing::<16> as *const (),            // 0x80 gamer picture: begin
    missing::<17> as *const (),            // 0x88 result size
    missing::<18> as *const (),            // 0x90 result
    get_age_group as *const (),            // 0x98
    check_privilege as *const (),          // 0xa0
    resolve_privilege_async as *const (),  // 0xa8 with UI
    resolve_privilege_result as *const (), // 0xb0
    token_async as *const (),              // 0xb8 token and signature
    token_size as *const (),               // 0xc0
    token_result as *const (),             // 0xc8
    missing::<26> as *const (),            // 0xd0 the same, UTF-16: begin
    missing::<27> as *const (),            // 0xd8 result size
    missing::<28> as *const (),            // 0xe0 result
    missing::<29> as *const (),            // 0xe8 resolve issue with UI: begin
    missing::<30> as *const (),            // 0xf0 result
    missing::<31> as *const (),            // 0xf8 the same, UTF-16: begin
    missing::<32> as *const (),            // 0x100 result
    register as *const (),                 // 0x108 change event
    unregister as *const (),               // 0x110
]);

static GAMERTAG_VTABLE: Methods<4> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    get_gamertag as *const (), // 0x18
]);

static DEVICE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    find_for_device as *const (), // 0x18
    register as *const (),        // 0x20 device association changed
    unregister as *const (),      // 0x28
]);

#[cfg(test)]
mod player_tests {
    use super::*;

    #[test]
    fn player_one_keeps_the_id_and_name_saves_were_made_with() {
        assert_eq!(xuid_of(1), 0x0009_0000_0000_0001);
        assert_eq!(xuid_of(1), XUID);
        assert_eq!(default_gamertag(1), "Player");
    }

    #[test]
    fn each_player_has_an_id_and_a_saves_folder_of_its_own() {
        assert_eq!(format!("{:016X}", xuid_of(2)), "0009000000000002");
        assert_eq!(default_gamertag(2), "Player 2");
        let ids: std::collections::HashSet<u64> = (1..=9).map(xuid_of).collect();
        assert_eq!(ids.len(), 9);
    }

    #[test]
    fn the_player_last_picked_is_remembered_with_the_names() {
        let dir = scratch("playing");
        let saves = dir.join("saves");
        assert_eq!(book_in(&saves).playing, None, "player 1 until another is picked");
        rename_in(&saves, 2, "Sam").unwrap();
        remember_in(&saves, 2).unwrap();
        assert_eq!(std::fs::read_to_string(saves.join(NAMES)).unwrap(), "playing=2\r\n2=Sam\r\n");
        assert_eq!(book_in(&saves).playing, Some(2));
        rename_in(&saves, 2, "").unwrap();
        assert_eq!(book_in(&saves).playing, Some(2), "a name changed keeps who plays");
        remember_in(&saves, 1).unwrap();
        assert!(!saves.join(NAMES).exists(), "player 1 and no names: no file");
        // What is not a player is player 1.
        for value in ["", "0", "10", "two", "-1", "1.5"] {
            std::fs::create_dir_all(&saves).unwrap();
            std::fs::write(saves.join(NAMES), format!("playing={value}\n")).unwrap();
            assert_eq!(book_in(&saves).playing, None, "{value:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_handle_that_is_not_ours_opens_nobodys_saves() {
        // No user at all is the player signed in now.
        assert_eq!(xuid_for_saves(std::ptr::null()), Some(xuid()));
        for player in 1..=PLAYERS {
            assert_eq!(xuid_for_saves(handle_of(player).cast()), Some(xuid_of(player)));
        }
        // Not one of ours: a value of the title's own, an address inside a
        // user but not its start, one past the last user, a small number.
        // None of them is the player signed in now, or any other player.
        let stray = 0u64;
        let inside = handle_of(2).cast::<u8>().wrapping_add(1);
        let past = USERS.as_ptr().wrapping_add(USERS.len());
        let small = std::ptr::without_provenance::<c_void>(0x10);
        let not_ours: [*const c_void; 4] =
            [(&raw const stray).cast(), inside.cast(), past.cast(), small];
        for handle in not_ours {
            assert_eq!(xuid_of_handle(handle), None, "{handle:?}");
            assert_eq!(xuid_for_saves(handle), None, "{handle:?}");
        }
    }

    #[test]
    fn each_player_is_a_handle_of_its_own_with_its_id() {
        for player in 1..=PLAYERS {
            let user = handle_of(player);
            assert_eq!(player_of(user), Some(player));
            assert_eq!(xuid_of_handle(user.cast()), Some(xuid_of(player)));
            let mut id = 0u64;
            assert_eq!(get_id(std::ptr::null(), user, &mut id), S_OK);
            assert_eq!(id, xuid_of(player));
            let mut found: Handle = std::ptr::null();
            assert_eq!(find_by_id(std::ptr::null(), id, &mut found), S_OK);
            assert!(std::ptr::eq(found, user));
            assert_eq!(find_by_local_id(std::ptr::null(), player, &mut found), S_OK);
            assert!(std::ptr::eq(found, user));
        }
        assert_ne!(handle_of(1), handle_of(2));
        let mut found: Handle = std::ptr::null();
        assert_eq!(find_by_id(std::ptr::null(), XUID - 1, &mut found), USER_NOT_FOUND);
        assert_eq!(find_by_id(std::ptr::null(), xuid_of(PLAYERS) + 1, &mut found), USER_NOT_FOUND);
        assert_eq!(find_by_local_id(std::ptr::null(), 0, &mut found), USER_NOT_FOUND);
        assert_eq!(player_of(std::ptr::null()), None);
    }

    #[test]
    fn only_an_add_asking_for_the_system_picker_waits_for_ours() {
        // None (0) and AllowGuests (2) ask for the picker; the default
        // user's two (1, 4) do not; and never without an overlay to show it.
        assert!(asks_picker(0, true));
        assert!(asks_picker(2, true));
        assert!(!asks_picker(1, true));
        assert!(!asks_picker(4, true));
        assert!(!asks_picker(5, true));
        assert!(!asks_picker(0, false));
    }

    /// The choice finishes every add waiting: the tests that make one take
    /// turns.
    static ADDING: Mutex<()> = Mutex::new(());

    /// The adds kept for `block`.
    fn adds_on(block: *mut AsyncBlock) -> usize {
        lock(&ADDS).iter().filter(|add| add.block == block as usize).count()
    }

    fn block() -> Box<AsyncBlock> {
        Box::new(AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        })
    }

    #[test]
    fn an_add_cancelled_while_the_choice_finishes_it_stays_cancelled_and_leaves_no_player() {
        let _turn = lock(&ADDING);
        let mut block = block();
        let b: *mut AsyncBlock = &mut *block;
        assert_eq!(begin_add(b, true), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(b, false), xasync::E_PENDING);
        assert_eq!(adds_on(b), 1);
        // The choice takes the add; the title cancels it before it is finished.
        let taken = take_picks(Some(2));
        assert!(taken.iter().any(|&(at, _)| at == b as usize));
        xasync::XAsyncCancel(b);
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        assert_eq!(adds_on(b), 0, "the cancel took the add with the player it was given");
        finish_picks(taken.clone(), Some(2));
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT, "the cancel stays");
        assert_eq!(adds_on(b), 0);
        // The title begins a new add on the same block: the choice finishing
        // late leaves it waiting, and it gets the player of its own choice.
        assert_eq!(begin_add(b, true), S_OK);
        finish_picks(taken, Some(2));
        assert_eq!(xasync::XAsyncGetStatus(b, false), xasync::E_PENDING);
        finish_picks(take_picks(Some(3)), Some(3));
        assert_eq!(xasync::XAsyncGetStatus(b, false), S_OK);
        let mut user: Handle = std::ptr::null();
        assert_eq!(add_result(std::ptr::null(), b, &mut user), S_OK);
        assert_eq!(player_of(user), Some(3));
        assert_eq!(adds_on(b), 0, "read: nothing kept");
    }

    #[test]
    fn a_choice_with_no_add_waiting_signs_nobody_in() {
        let _turn = lock(&ADDING);
        let mut block = block();
        let b: *mut AsyncBlock = &mut *block;
        let before = CURRENT.load(Ordering::Acquire);
        let other = if before == 2 { 3 } else { 2 };
        // The title cancels its add just before the choice is made.
        assert_eq!(begin_add(b, true), S_OK);
        xasync::XAsyncCancel(b);
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        let mut remembered = None;
        choose_with(Some(other), |player| remembered = Some(player));
        assert_eq!(CURRENT.load(Ordering::Acquire), before, "the title was told the add was aborted: no player changes");
        assert_eq!(remembered, None, "and none is written for the next start");
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        // With an add waiting the same choice signs the player in.
        assert_eq!(begin_add(b, true), S_OK);
        choose_with(Some(other), |player| remembered = Some(player));
        assert_eq!(CURRENT.load(Ordering::Acquire), other);
        assert_eq!(remembered, Some(other));
        assert_eq!(xasync::XAsyncGetStatus(b, false), S_OK);
        let mut user: Handle = std::ptr::null();
        assert_eq!(add_result(std::ptr::null(), b, &mut user), S_OK);
        assert_eq!(player_of(user), Some(other));
        CURRENT.store(before, Ordering::Release);
    }

    #[test]
    fn an_add_cancelled_while_the_choice_is_made_signs_nobody_in() {
        let _turn = lock(&ADDING);
        let mut block = block();
        let b: *mut AsyncBlock = &mut *block;
        let before = CURRENT.load(Ordering::Acquire);
        let other = if before == 2 { 3 } else { 2 };
        // The choice takes the only add; the title cancels it before the
        // choice finishes it.
        assert_eq!(begin_add(b, true), S_OK);
        let taken = take_picks(Some(other));
        assert!(taken.iter().any(|&(at, _)| at == b as usize));
        xasync::XAsyncCancel(b);
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        let mut remembered = None;
        finish_choice(taken, Some(other), |player| remembered = Some(player));
        assert_eq!(CURRENT.load(Ordering::Acquire), before, "the title was told the add was aborted: no player changes");
        assert_eq!(remembered, None, "and none is written for the next start");
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        // A cancel that comes once the choice is the add's result is too
        // late: the player is signed in, and the add finishes with it.
        assert_eq!(begin_add(b, true), S_OK);
        choose_with(Some(other), |player| {
            assert_eq!(CURRENT.load(Ordering::Acquire), other, "signed in before it is remembered");
            xasync::XAsyncCancel(b);
            remembered = Some(player);
        });
        assert_eq!(CURRENT.load(Ordering::Acquire), other);
        assert_eq!(remembered, Some(other));
        assert_eq!(xasync::XAsyncGetStatus(b, false), S_OK);
        let mut user: Handle = std::ptr::null();
        assert_eq!(add_result(std::ptr::null(), b, &mut user), S_OK);
        assert_eq!(player_of(user), Some(other));
        assert_eq!(adds_on(b), 0, "read: nothing kept");
        CURRENT.store(before, Ordering::Release);
    }

    #[test]
    fn a_cancelled_picker_or_cancelled_add_keeps_nothing_and_a_silent_add_is_the_player_now() {
        let _turn = lock(&ADDING);
        let mut block = block();
        let b: *mut AsyncBlock = &mut *block;
        // The picker cancelled: the add fails, nothing kept.
        assert_eq!(begin_add(b, true), S_OK);
        finish_picks(take_picks(None), None);
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        assert_eq!(adds_on(b), 0);
        // The title cancels an add still waiting: the same.
        assert_eq!(begin_add(b, true), S_OK);
        xasync::XAsyncCancel(b);
        assert_eq!(xasync::XAsyncGetStatus(b, false), E_ABORT);
        assert_eq!(adds_on(b), 0);
        // A silent add finishes at once with the player signed in now.
        assert_eq!(begin_add(b, false), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(b, false), S_OK);
        let mut user: Handle = std::ptr::null();
        assert_eq!(add_result(std::ptr::null(), b, &mut user), S_OK);
        assert_eq!(player_of(user), Some(current()));
        assert_eq!(adds_on(b), 0);
    }

    #[test]
    fn the_picker_lists_every_player_with_its_saves_and_offers_the_first_without() {
        let dir = std::env::temp_dir().join(format!("larp-seats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for player in [1u64, 2, 4] {
            let container = dir.join(format!("{:016X}", xuid_of(player))).join("scid").join("c");
            std::fs::create_dir_all(&container).unwrap();
            std::fs::write(container.join("1"), b"x").unwrap();
        }
        // A player's folder with no file in it has no saves.
        std::fs::create_dir_all(dir.join(format!("{:016X}", xuid_of(3)))).unwrap();
        let seats = seats_in(&dir, 2);
        assert_eq!(seats.len(), PLAYERS as usize);
        let saved: Vec<u64> = seats.iter().filter(|s| s.saved.is_some()).map(|s| s.player).collect();
        assert_eq!(saved, [1, 2, 4]);
        assert_eq!(seats.iter().filter(|s| s.current).map(|s| s.player).collect::<Vec<_>>(), [2]);
        assert_eq!(seats[1].gamertag, "Player 2");
        assert_eq!(new_player(&seats), Some(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_name_is_kept_beside_the_saves_and_an_empty_one_gives_the_default_back() {
        let dir = scratch("names");
        let saves = dir.join("saves");
        assert_eq!(rename_in(&saves, 2, "  Sam   Lee "), Ok("Sam Lee".to_owned()));
        assert_eq!(rename_in(&saves, 3, "Kim"), Ok("Kim".to_owned()));
        assert_eq!(std::fs::read_to_string(saves.join(NAMES)).unwrap(), "2=Sam Lee\r\n3=Kim\r\n");
        let seats = seats_in(&saves, 1);
        assert_eq!(
            seats.iter().take(3).map(|s| s.gamertag.as_str()).collect::<Vec<_>>(),
            ["Player", "Sam Lee", "Kim"]
        );
        assert_eq!(rename_in(&saves, 3, ""), Ok("Player 3".to_owned()));
        assert_eq!(rename_in(&saves, 2, "Player 2"), Ok("Player 2".to_owned()));
        assert!(!saves.join(NAMES).exists(), "no names, no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_is_refused_unless_it_is_one() {
        assert!(valid_name("").is_err());
        assert!(valid_name(" - ").is_err());
        assert!(valid_name("sixteen chars xx").is_err());
        assert!(valid_name("a=b").is_err());
        assert!(valid_name("Zoë").is_err());
        assert_eq!(valid_name("O'Neil_2.0-x"), Ok("O'Neil_2.0-x".to_owned()));
        let dir = scratch("names-bad");
        let saves = dir.join("saves");
        assert!(rename_in(&saves, 2, "a=b").is_err());
        assert!(rename_in(&saves, 10, "Sam").is_err());
        // A line written by hand that is not a name is passed over.
        std::fs::create_dir_all(&saves).unwrap();
        std::fs::write(saves.join(NAMES), "2=Sam\n0=Zero\nx=y\n4=a=b\n5=Ann\n").unwrap();
        let names = names_in(&saves);
        assert_eq!(names.into_iter().collect::<Vec<_>>(), [(2, "Sam".to_owned()), (5, "Ann".to_owned())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_moves_the_saves_away_and_forgets_the_name_never_the_player_playing() {
        let dir = scratch("remove");
        let (saves, removed) = (dir.join("saves"), dir.join(REMOVED));
        let folder = |p: u64| saves.join(format!("{:016X}", xuid_of(p)));
        for p in [1, 2] {
            std::fs::create_dir_all(folder(p).join("scid")).unwrap();
            std::fs::write(folder(p).join("scid").join("1"), b"x").unwrap();
        }
        rename_in(&saves, 2, "Sam").unwrap();
        assert!(remove_in(&saves, &removed, 1, 1, 7).is_err(), "the player playing stays");
        assert!(folder(1).exists());
        let to = remove_in(&saves, &removed, 2, 1, 7).unwrap().unwrap();
        assert_eq!(to, removed.join("0009000000000002-7"));
        assert!(!folder(2).exists());
        assert_eq!(std::fs::read(to.join("scid").join("1")).unwrap(), b"x", "moved, not deleted");
        assert!(names_in(&saves).is_empty(), "the name goes with them");
        let seats = seats_in(&saves, 1);
        assert_eq!(new_player(&seats), Some(2), "player 2 is the new player again");
        // A player with no saves: nothing to move.
        assert_eq!(remove_in(&saves, &removed, 3, 1, 8), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
