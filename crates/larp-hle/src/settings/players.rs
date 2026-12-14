//! The player picker: what the title's "change profile" shows (an add that
//! asks for the system's account picker, `modules::xuser`). The players with
//! saves, the one signed in marked, and a new player (the first with no saves
//! yet: their saves start in a folder of their own). Up and down move, A or
//! Enter picks, B or Esc keeps the player the title had; X (or F2) names the
//! player on the cursor, Y (or Delete) removes one, asked first. Shown over
//! the picture in the menu's place; the title gets no input while it is open.
//! The hints name the buttons as the title's prompts do ([`name_picker_buttons`]):
//! a PlayStation pad's symbols, the Xbox letters, or the keyboard's keys.
//!
//! A name is typed on the keys drawn in the panel (the pad) or on the
//! keyboard; removing moves the player's saves out of the game's sight
//! (`xuser::remove`), never deletes them.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime};

use larp_core::i18n::{display_width, format, text};
use larp_gpu::overlay::{Band, Panel, Row, Span, Tone};

use super::menu::{BACK, CONFIRM, DOWN, LEFT, NEXT_PAGE, PREV_PAGE, RESET, RESET_ALL, RIGHT, UP};
use crate::modules::xuser::{self, NAME_MAX, Seat};

/// A line of the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choice {
    pub player: u64,
    /// The player's name, or "New player" for one with no saves.
    pub label: String,
    /// When its saves last changed, as an age ("saved 3 hours ago").
    pub saved: String,
    /// The player signed in now.
    pub current: bool,
    /// The new player's line (no saves yet).
    pub new: bool,
    /// The player's own name, empty while it has the default one.
    pub name: String,
}

/// What the picker is doing: listing the players, typing a player's name,
/// or asking whether to remove the player on the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    List,
    Naming(Naming),
    Removing,
}

/// A name being typed: the text, the key the cursor is on (`row` 0 to 3 the
/// characters of [`GRID`], 4 the [`SPECIALS`]), and the letters' case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Naming {
    pub player: u64,
    pub text: String,
    pub row: usize,
    pub col: usize,
    /// Every letter upper case (the "Aa" key, LB or RB).
    pub caps: bool,
    /// The next letter upper case (a name's first).
    pub shift: bool,
}

/// The picker as it stands: its lines, the one the cursor is on, what it
/// does, and a line about the last change (or why it was refused).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Picker {
    pub choices: Vec<Choice>,
    pub cursor: usize,
    pub mode: Mode,
    pub note: Option<String>,
}

/// What a poll did with the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Still open.
    Open,
    /// A player picked, or `None`: cancelled.
    Picked(Option<u64>),
    /// Name the player so.
    Rename(u64, String),
    /// Remove the player's saves.
    Remove(u64),
}

/// A key of the keyboard as the picker reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Char(char),
    Delete,
    Done,
    Cancel,
    Rename,
    Remove,
}

/// The characters drawn to type a name with the pad, the letters in the
/// case [`Naming`] says.
const GRID: [&str; 4] = ["ABCDEFGHIJ", "KLMNOPQRST", "UVWXYZ-_.'", "0123456789"];
const COLS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Special {
    Case,
    Space,
    Delete,
    Done,
}
/// The row under the characters.
const SPECIALS: [(&str, Special); 4] =
    [("Aa", Special::Case), ("Space", Special::Space), ("Delete", Special::Delete), ("Done", Special::Done)];
/// Where each special key stands over the characters' columns, for moving
/// up and down.
const SPECIAL_UNDER: [usize; 4] = [1, 3, 6, 8];

/// The lines for `seats` at `now`: every player with saves and the one
/// signed in, in order, then a new player when there is one left.
pub(super) fn choices(seats: &[Seat], now: SystemTime) -> Vec<Choice> {
    let own_name = |s: &Seat| {
        if s.gamertag == xuser::default_gamertag(s.player) { String::new() } else { s.gamertag.clone() }
    };
    let mut choices: Vec<Choice> = seats
        .iter()
        .filter(|s| s.saved.is_some() || s.current)
        .map(|s| Choice {
            player: s.player,
            label: s.gamertag.clone(),
            saved: match s.saved {
                Some(at) => saved_age(now.duration_since(at).unwrap_or_default()),
                None => text("players.no_saves").to_owned(),
            },
            current: s.current,
            new: false,
            name: own_name(s),
        })
        .collect();
    if let Some(s) = seats.iter().find(|s| s.saved.is_none() && !s.current) {
        choices.push(Choice {
            player: s.player,
            label: text("players.new").to_owned(),
            saved: format("players.new_about", &[&s.gamertag]),
            current: false,
            new: true,
            name: own_name(s),
        });
    }
    choices
}

/// The suffix of a counted relative-time key. Russian also uses the
/// singular form after 21, 31 and so on; Russian and Polish have a separate
/// form after 2-4, except in the teens.
fn count_suffix(language: &str, n: u64) -> &'static str {
    match language {
        "ru" if n % 10 == 1 && n % 100 != 11 => "",
        "ru" | "pl" if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) => "_few",
        "ru" | "pl" => "_many",
        _ => "",
    }
}

fn saved_count(unit: &str, n: u64) -> String {
    let key = format!("players.saved_{unit}{}", count_suffix(larp_core::i18n::language(), n));
    format(&key, &[&n])
}

/// When the saves last changed, in words.
fn saved_age(ago: Duration) -> String {
    let minutes = ago.as_secs() / 60;
    match minutes {
        0 => text("players.saved_now").to_owned(),
        1 => text("players.saved_minute").to_owned(),
        2..=59 => saved_count("minutes", minutes),
        60..=119 => text("players.saved_hour").to_owned(),
        120..=1439 => saved_count("hours", minutes / 60),
        1440..=2879 => text("players.saved_day").to_owned(),
        _ => saved_count("days", minutes / 1440),
    }
}

/// The picker for `seats`, the cursor on the player signed in.
pub(super) fn open(seats: &[Seat], now: SystemTime) -> Picker {
    let choices = choices(seats, now);
    let cursor = choices.iter().position(|c| c.current).unwrap_or(0);
    Picker { choices, cursor, mode: Mode::List, note: None }
}

/// The list again after a name or a removal: the lines from `seats`, the
/// cursor on `player` if it is still listed (else on the one signed in),
/// and `note` under the title.
pub(super) fn refresh(p: &mut Picker, seats: &[Seat], now: SystemTime, player: u64, note: Option<String>) {
    p.choices = choices(seats, now);
    p.cursor = p
        .choices
        .iter()
        .position(|c| c.player == player)
        .or_else(|| p.choices.iter().position(|c| c.current))
        .unwrap_or(0);
    p.mode = Mode::List;
    p.note = note;
}

impl Picker {
    /// Whether a name is being typed (the keyboard then types).
    pub(super) fn naming(&self) -> bool {
        matches!(self.mode, Mode::Naming(_))
    }
}

// Virtual keys (WinUser.h).
const VK_BACK: u8 = 0x08;
const VK_RETURN: u8 = 0x0D;
const VK_SHIFT: u8 = 0x10;
const VK_ESCAPE: u8 = 0x1B;
const VK_SPACE: u8 = 0x20;
const VK_DELETE: u8 = 0x2E;
const VK_F2: u8 = 0x71;
const VK_LSHIFT: u8 = 0xA0;
const VK_RSHIFT: u8 = 0xA1;
const VK_OEM_MINUS: u8 = 0xBD;
const VK_OEM_PERIOD: u8 = 0xBE;
const VK_OEM_7: u8 = 0xDE;

/// The keys pressed this poll (`fresh`), with `held` every key down, as the
/// picker reads them: while a name is typed, letters, digits, space and
/// - _ . ' type, Backspace deletes, Enter is done, Esc goes back; else F2
/// names and Delete removes. Also the menu actions those keys give as well
/// (`gameinput`'s keys: Enter, Esc, Space, F, Q, E), which are not to act
/// again.
pub(super) fn keyboard(fresh: &[u8], held: &[u8], naming: bool) -> (Vec<Key>, u32) {
    let shift = held.iter().any(|&v| matches!(v, VK_SHIFT | VK_LSHIFT | VK_RSHIFT));
    let mut keys = Vec::new();
    let mut taken = 0;
    for &vk in fresh {
        let key = if naming {
            match vk {
                b'A'..=b'Z' => Some(Key::Char(if shift { vk as char } else { vk.to_ascii_lowercase() as char })),
                b'0'..=b'9' => Some(Key::Char(vk as char)),
                VK_SPACE => Some(Key::Char(' ')),
                VK_OEM_MINUS => Some(Key::Char(if shift { '_' } else { '-' })),
                VK_OEM_PERIOD => Some(Key::Char('.')),
                VK_OEM_7 => Some(Key::Char('\'')),
                VK_BACK => Some(Key::Delete),
                VK_RETURN => Some(Key::Done),
                VK_ESCAPE => Some(Key::Cancel),
                _ => None,
            }
        } else {
            match vk {
                VK_F2 => Some(Key::Rename),
                VK_DELETE => Some(Key::Remove),
                _ => None,
            }
        };
        if let Some(key) = key {
            keys.push(key);
            taken |= match vk {
                VK_RETURN => CONFIRM,
                VK_ESCAPE => BACK,
                VK_SPACE => RESET,
                b'F' => RESET_ALL,
                b'Q' => PREV_PAGE,
                b'E' => NEXT_PAGE,
                _ => 0,
            };
        }
    }
    (keys, taken)
}

/// What `pressed` (menu actions, `super::menu`) and `keys` (the keyboard,
/// [`keyboard`]) do.
pub(super) fn act(p: &mut Picker, pressed: u32, keys: &[Key]) -> Step {
    match p.mode {
        Mode::List => list(p, pressed, keys),
        Mode::Removing => {
            let player = p.choices[p.cursor].player;
            if pressed & CONFIRM != 0 {
                p.mode = Mode::List;
                return Step::Remove(player);
            }
            if pressed & BACK != 0 {
                p.mode = Mode::List;
            }
            Step::Open
        }
        Mode::Naming(_) => naming(p, pressed, keys),
    }
}

fn list(p: &mut Picker, pressed: u32, keys: &[Key]) -> Step {
    let last = p.choices.len().saturating_sub(1);
    if pressed & (UP | DOWN) != 0 {
        p.note = None;
    }
    if pressed & UP != 0 {
        p.cursor = if p.cursor == 0 { last } else { p.cursor - 1 };
    }
    if pressed & DOWN != 0 {
        p.cursor = if p.cursor >= last { 0 } else { p.cursor + 1 };
    }
    if pressed & CONFIRM != 0 {
        return Step::Picked(p.choices.get(p.cursor).map(|c| c.player));
    }
    if pressed & BACK != 0 {
        return Step::Picked(None);
    }
    let Some(c) = p.choices.get(p.cursor) else { return Step::Open };
    if pressed & RESET != 0 || keys.contains(&Key::Rename) {
        p.note = None;
        p.mode = Mode::Naming(Naming {
            player: c.player,
            shift: c.name.is_empty(),
            text: c.name.clone(),
            row: 0,
            col: 0,
            caps: false,
        });
    } else if pressed & RESET_ALL != 0 || keys.contains(&Key::Remove) {
        if c.current {
            p.note = Some(format("players.remove_current", &[&c.label]));
        } else if c.new {
            p.note = Some(text("players.remove_new").to_owned());
        } else {
            p.note = None;
            p.mode = Mode::Removing;
        }
    }
    Step::Open
}

fn naming(p: &mut Picker, pressed: u32, keys: &[Key]) -> Step {
    let Mode::Naming(n) = &mut p.mode else { return Step::Open };
    let mut done = false;
    let mut cancel = false;
    for &key in keys {
        match key {
            Key::Char(c) => n.push(c),
            Key::Delete => {
                n.text.pop();
            }
            Key::Done => done = true,
            Key::Cancel => cancel = true,
            Key::Rename | Key::Remove => {}
        }
    }
    if pressed & (UP | DOWN | LEFT | RIGHT) != 0 {
        n.step(pressed);
    }
    if pressed & (PREV_PAGE | NEXT_PAGE) != 0 {
        n.caps = !n.caps;
        n.shift = false;
    }
    if pressed & RESET != 0 {
        n.text.pop();
    }
    if pressed & RESET_ALL != 0 {
        done = true;
    }
    if pressed & CONFIRM != 0 {
        if n.row < GRID.len() {
            let c = GRID[n.row].as_bytes()[n.col] as char;
            n.push(if n.upper() { c } else { c.to_ascii_lowercase() });
        } else {
            match SPECIALS[n.col].1 {
                Special::Case => {
                    n.caps = !n.caps;
                    n.shift = false;
                }
                Special::Space => n.push(' '),
                Special::Delete => {
                    n.text.pop();
                }
                Special::Done => done = true,
            }
        }
    }
    if pressed & BACK != 0 {
        cancel = true;
    }
    if cancel {
        p.mode = Mode::List;
        return Step::Open;
    }
    if done {
        return Step::Rename(n.player, n.text.clone());
    }
    Step::Open
}

impl Naming {
    fn upper(&self) -> bool {
        self.caps || self.shift
    }

    /// One more character, up to a name's length; a letter ends the
    /// first-letter shift.
    fn push(&mut self, c: char) {
        if self.text.chars().count() < NAME_MAX {
            self.text.push(c);
            if c.is_ascii_alphabetic() {
                self.shift = false;
            }
        }
    }

    /// The cursor moved over the keys, round at the edges; between the
    /// characters and the special keys by the columns they stand over.
    fn step(&mut self, pressed: u32) {
        let specials = GRID.len();
        let width = if self.row == specials { SPECIALS.len() } else { COLS };
        if pressed & LEFT != 0 {
            self.col = (self.col + width - 1) % width;
        }
        if pressed & RIGHT != 0 {
            self.col = (self.col + 1) % width;
        }
        let to_specials = |col: usize| col * SPECIALS.len() / COLS;
        if pressed & UP != 0 {
            (self.row, self.col) = match self.row {
                0 => (specials, to_specials(self.col)),
                r if r == specials => (specials - 1, SPECIAL_UNDER[self.col]),
                r => (r - 1, self.col),
            };
        }
        if pressed & DOWN != 0 {
            (self.row, self.col) = match self.row {
                r if r == specials => (0, SPECIAL_UNDER[self.col]),
                r if r == specials - 1 => (specials, to_specials(self.col)),
                r => (r + 1, self.col),
            };
        }
    }
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span { column, text: text.into(), tone }
}

fn plain(column: u16, text: impl Into<String>, tone: Tone) -> Row {
    Row { band: Band::Plain, spans: vec![span(column, text, tone)] }
}

fn rule() -> Row {
    Row { band: Band::Rule, spans: Vec::new() }
}

/// The buttons the picker's hints name: those of the prompts the title
/// shows, chosen once at the start (`LARP_PROMPTS`, `apps/larp` `run.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerButtons {
    /// The pad's A, B, X, Y, LB and RB: the title's own prompts.
    Xbox,
    /// A PlayStation pad's cross, circle, square, triangle, L1 and R1.
    PlayStation,
    /// The keyboard's keys only: the key-cap prompts.
    Keys,
    /// A Nintendo pad's B, A, Y, X, L and R, by place: its B is where the
    /// Xbox pad's A is.
    Nintendo,
}

static BUTTONS: AtomicU8 = AtomicU8::new(PickerButtons::Xbox as u8);

/// The picker's hints name `buttons` from now on.
pub fn name_picker_buttons(buttons: PickerButtons) {
    BUTTONS.store(buttons as u8, Ordering::Relaxed);
}

fn buttons() -> PickerButtons {
    match BUTTONS.load(Ordering::Relaxed) {
        b if b == PickerButtons::PlayStation as u8 => PickerButtons::PlayStation,
        b if b == PickerButtons::Keys as u8 => PickerButtons::Keys,
        b if b == PickerButtons::Nintendo as u8 => PickerButtons::Nintendo,
        _ => PickerButtons::Xbox,
    }
}

/// The hint lines of each of the picker's panels.
struct Hints {
    list: Vec<String>,
    naming: Vec<String>,
    removing: Vec<String>,
}

/// The hints naming `buttons`. The PlayStation symbols are characters the
/// overlay's own font (Consolas) has, each as wide as a letter: the cross
/// as U+00D7, the circle U+25CB, the square U+25A1, the triangle U+2206.
fn hints(buttons: PickerButtons) -> Hints {
    let pad = |confirm, cancel, rename, remove, case| Hints {
        list: vec![
            format("players.hint.list_pad", &[&confirm, &cancel]),
            format("players.hint.name_pad", &[&rename, &remove]),
        ],
        naming: vec![
            format("players.hint.naming_pad", &[&confirm, &rename, &case, &remove, &cancel]),
            text("players.hint.naming_keyboard").to_owned(),
        ],
        removing: vec![format("players.hint.remove_pad", &[&confirm, &cancel])],
    };
    match buttons {
        PickerButtons::Xbox => pad("A", "B", "X", "Y", "LB / RB"),
        PickerButtons::PlayStation => pad("\u{d7}", "\u{25cb}", "\u{25a1}", "\u{2206}", "L1 / R1"),
        PickerButtons::Nintendo => pad("B", "A", "Y", "X", "L / R"),
        PickerButtons::Keys => Hints {
            list: vec![text("players.hint.list_keys").to_owned(), text("players.hint.name_keys").to_owned()],
            naming: vec![text("players.hint.naming_keys").to_owned()],
            removing: vec![text("players.hint.remove_keys").to_owned()],
        },
    }
}

fn hint_rows(rows: &mut Vec<Row>, lines: &[String]) {
    rows.extend(lines.iter().map(|line| plain(1, line.as_str(), Tone::Dim)));
}

/// The picker's panel.
pub(super) fn panel(p: &Picker) -> Panel {
    let rows = match &p.mode {
        Mode::List => list_rows(p),
        Mode::Naming(n) => naming_rows(p, n),
        Mode::Removing => removing_rows(p),
    };
    Panel { columns: 0, rows }.fit(48)
}

fn note_rows(p: &Picker, rows: &mut Vec<Row>) {
    if let Some(note) = &p.note {
        rows.push(plain(1, note.as_str(), Tone::Later));
    }
}

fn list_rows(p: &Picker) -> Vec<Row> {
    const LABEL_AT: u16 = 3;
    const SAVED_AT: u16 = 20;
    let mut rows = vec![
        Row { band: Band::Title, spans: vec![span(1, text("players.title"), Tone::Heading)] },
        plain(1, text("players.about"), Tone::Dim),
    ];
    note_rows(p, &mut rows);
    rows.push(rule());
    for (i, c) in p.choices.iter().enumerate() {
        let selected = i == p.cursor;
        let mut spans = vec![
            span(1, if selected { ">" } else { " " }, Tone::Heading),
            span(LABEL_AT, c.label.as_str(), if selected { Tone::Heading } else { Tone::Text }),
            span(SAVED_AT, c.saved.as_str(), Tone::Dim),
        ];
        if c.current {
            spans.push(span(SAVED_AT + 26, text("players.playing_now"), Tone::Now));
        }
        rows.push(Row { band: if selected { Band::Selected } else { Band::Plain }, spans });
    }
    rows.push(rule());
    hint_rows(&mut rows, &hints(buttons()).list);
    rows
}

fn naming_rows(p: &Picker, n: &Naming) -> Vec<Row> {
    const KEYS_AT: u16 = 3;
    const KEY_WIDTH: u16 = 4;
    let label = |key: &str, selected: bool| if selected { format!("[{key}]") } else { format!(" {key} ") };
    let mut rows = vec![
        Row {
            band: Band::Title,
            spans: vec![span(1, format("players.name_title", &[&xuser::default_gamertag(n.player)]), Tone::Heading)],
        },
        plain(3, format!("{}_", n.text), Tone::Value),
    ];
    note_rows(p, &mut rows);
    rows.push(rule());
    for (r, keys) in GRID.iter().enumerate() {
        let spans = keys
            .chars()
            .enumerate()
            .map(|(c, key)| {
                let key = if n.upper() { key } else { key.to_ascii_lowercase() };
                let selected = n.row == r && n.col == c;
                let tone = if selected { Tone::Heading } else { Tone::Text };
                span(KEYS_AT - 1 + c as u16 * KEY_WIDTH, label(&key.to_string(), selected), tone)
            })
            .collect();
        rows.push(Row { band: Band::Plain, spans });
    }
    let mut column = KEYS_AT - 1;
    let spans = SPECIALS
        .iter()
        .enumerate()
        .map(|(c, (_, special))| {
            let key = match special {
                Special::Case => "Aa",
                Special::Space => text("players.key.space"),
                Special::Delete => text("players.key.delete"),
                Special::Done => text("players.key.done"),
            };
            let selected = n.row == GRID.len() && n.col == c;
            let at = column;
            column += display_width(key) as u16 + 4;
            span(at, label(key, selected), if selected { Tone::Heading } else { Tone::Text })
        })
        .collect();
    rows.push(Row { band: Band::Plain, spans });
    rows.push(rule());
    hint_rows(&mut rows, &hints(buttons()).naming);
    rows.push(plain(1, text("players.name_empty"), Tone::Dim));
    rows
}

fn removing_rows(p: &Picker) -> Vec<Row> {
    let label = p.choices.get(p.cursor).map_or("", |c| c.label.as_str());
    let mut rows = vec![
        Row {
            band: Band::Title,
            spans: vec![span(1, format("players.remove_title", &[&label]), Tone::Heading)],
        },
        plain(1, text("players.remove_saves_1"), Tone::Text),
        plain(1, text("players.remove_saves_2"), Tone::Text),
    ];
    note_rows(p, &mut rows);
    rows.push(rule());
    hint_rows(&mut rows, &hints(buttons()).removing);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn seat(player: u64, saved: Option<u64>, current: bool) -> Seat {
        Seat {
            player,
            gamertag: xuser::default_gamertag(player),
            saved: saved.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
            current,
        }
    }

    fn picker(n: u64) -> Picker {
        let seats: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, (p <= n).then_some(0), p == 1)).collect();
        open(&seats, SystemTime::UNIX_EPOCH)
    }

    #[test]
    fn players_with_saves_then_a_new_one() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let seats: Vec<Seat> = (1..=xuser::PLAYERS)
            .map(|p| match p {
                1 => seat(1, Some(100_000 - 3 * 3600), false),
                2 => seat(2, Some(100_000 - 90), true),
                _ => seat(p, None, false),
            })
            .collect();
        let p = open(&seats, now);
        let shown: Vec<(u64, &str, &str)> =
            p.choices.iter().map(|c| (c.player, c.label.as_str(), c.saved.as_str())).collect();
        assert_eq!(
            shown,
            [
                (1, "Player", "saved 3 hours ago"),
                (2, "Player 2", "saved a minute ago"),
                (3, "New player", "starts as Player 3, with saves of its own"),
            ]
        );
        assert_eq!(p.cursor, 1, "the cursor starts on the player signed in");
        assert!(p.choices.iter().all(|c| c.name.is_empty()), "no player has a name of its own");
    }

    #[test]
    fn a_named_player_shows_its_name() {
        let mut seats: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, (p <= 2).then_some(0), p == 1)).collect();
        seats[1].gamertag = "Sam".to_owned();
        seats[2].gamertag = "Kim".to_owned();
        let c = choices(&seats, SystemTime::UNIX_EPOCH);
        assert_eq!((c[1].label.as_str(), c[1].name.as_str()), ("Sam", "Sam"));
        assert_eq!(c[2].saved, "starts as Kim, with saves of its own");
        assert_eq!((c[0].label.as_str(), c[0].name.as_str()), ("Player", ""));
    }

    #[test]
    fn a_signed_in_player_without_saves_is_listed_and_not_offered_again() {
        let now = SystemTime::UNIX_EPOCH;
        let seats: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, None, p == 1)).collect();
        let c = choices(&seats, now);
        assert_eq!(c.iter().map(|c| c.player).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(c[0].saved, "no saves yet");
        assert_eq!(c[1].label, "New player");
        // Every player with saves: no new one.
        let all: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, Some(0), p == 1)).collect();
        assert_eq!(choices(&all, now).len(), xuser::PLAYERS as usize);
    }

    #[test]
    fn up_down_wrap_a_picks_b_cancels() {
        let mut p = picker(3);
        assert_eq!(p.choices.len(), 4);
        assert_eq!(act(&mut p, UP, &[]), Step::Open);
        assert_eq!(p.cursor, 3);
        assert_eq!(act(&mut p, DOWN, &[]), Step::Open);
        assert_eq!(p.cursor, 0);
        assert_eq!(act(&mut p, DOWN, &[]), Step::Open);
        assert_eq!(act(&mut p, CONFIRM, &[]), Step::Picked(Some(2)));
        assert_eq!(act(&mut p, BACK, &[]), Step::Picked(None));
        assert_eq!(act(&mut p, 0, &[]), Step::Open);
    }

    #[test]
    fn a_name_typed_with_the_pad() {
        let mut p = picker(2);
        p.cursor = 1;
        assert_eq!(act(&mut p, RESET, &[]), Step::Open);
        assert!(p.naming());
        // A, the first letter upper case, then right and b lower case.
        act(&mut p, CONFIRM, &[]);
        act(&mut p, RIGHT, &[]);
        act(&mut p, CONFIRM, &[]);
        // Up from the first row: the special keys, "Aa" over the first
        // columns.
        act(&mut p, UP, &[]);
        let Mode::Naming(n) = &p.mode else { panic!() };
        assert_eq!((n.row, n.col), (4, 0));
        act(&mut p, RIGHT, &[]);
        act(&mut p, CONFIRM, &[]);
        // Down from the special keys: the first row again.
        act(&mut p, DOWN, &[]);
        let Mode::Naming(n) = &p.mode else { panic!() };
        assert_eq!((n.row, n.col, n.text.as_str()), (0, 3, "Ab "));
        // X deletes, LB the case: "Ab" then "D".
        act(&mut p, RESET, &[]);
        act(&mut p, PREV_PAGE, &[]);
        act(&mut p, CONFIRM, &[]);
        assert_eq!(act(&mut p, RESET_ALL, &[]), Step::Rename(2, "AbD".to_owned()));
        // B leaves the name and the list is back.
        assert_eq!(act(&mut p, BACK, &[]), Step::Open);
        assert_eq!(p.mode, Mode::List);
    }

    #[test]
    fn a_name_typed_on_the_keyboard() {
        let mut p = picker(2);
        p.cursor = 1;
        let (keys, taken) = keyboard(&[VK_F2], &[VK_F2], false);
        assert_eq!((keys.as_slice(), taken), ([Key::Rename].as_slice(), 0));
        act(&mut p, 0, &keys);
        assert!(p.naming());
        let shift = [VK_SHIFT, b'S'];
        let (keys, _) = keyboard(&[b'S'], &shift, true);
        act(&mut p, 0, &keys);
        let (keys, taken) = keyboard(&[b'F', VK_SPACE, b'2', VK_OEM_MINUS], &[b'F', VK_SPACE, b'2', VK_OEM_MINUS], true);
        // F and Space type: their menu actions are not to act too.
        assert_eq!(taken, RESET_ALL | RESET);
        act(&mut p, 0, &keys);
        let (keys, _) = keyboard(&[VK_BACK], &[VK_BACK], true);
        act(&mut p, 0, &keys);
        let (keys, taken) = keyboard(&[VK_RETURN], &[VK_RETURN], true);
        assert_eq!(taken, CONFIRM);
        assert_eq!(act(&mut p, 0, &keys), Step::Rename(2, "Sf 2".to_owned()));
        let (keys, _) = keyboard(&[VK_ESCAPE], &[VK_ESCAPE], true);
        act(&mut p, 0, &keys);
        assert_eq!(p.mode, Mode::List);
    }

    #[test]
    fn a_name_keeps_to_its_length() {
        let mut p = picker(1);
        act(&mut p, RESET, &[]);
        for _ in 0..NAME_MAX + 5 {
            act(&mut p, CONFIRM, &[]);
        }
        let Mode::Naming(n) = &p.mode else { panic!() };
        assert_eq!(n.text.chars().count(), NAME_MAX);
        assert_eq!(&n.text[..2], "Aa", "only the first letter upper case");
    }

    #[test]
    fn a_named_player_starts_from_its_name() {
        let mut seats: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, (p <= 2).then_some(0), p == 1)).collect();
        seats[1].gamertag = "Sam".to_owned();
        let mut p = open(&seats, SystemTime::UNIX_EPOCH);
        p.cursor = 1;
        act(&mut p, RESET, &[]);
        let Mode::Naming(n) = &p.mode else { panic!() };
        assert_eq!((n.text.as_str(), n.shift), ("Sam", false));
    }

    #[test]
    fn removing_is_asked_and_never_the_player_playing_or_the_new_one() {
        let mut p = picker(2);
        // The player signed in: refused, with a line why.
        assert_eq!(act(&mut p, RESET_ALL, &[]), Step::Open);
        assert_eq!(p.mode, Mode::List);
        assert!(p.note.as_deref().unwrap().contains("plays now"));
        // The new player: nothing to remove.
        act(&mut p, UP, &[]);
        assert!(p.choices[p.cursor].new);
        let (keys, _) = keyboard(&[VK_DELETE], &[VK_DELETE], false);
        act(&mut p, 0, &keys);
        assert_eq!(p.mode, Mode::List);
        assert!(p.note.as_deref().unwrap().contains("no saves"));
        // Player 2: asked; B keeps them, A removes them.
        act(&mut p, UP, &[]);
        act(&mut p, RESET_ALL, &[]);
        assert_eq!(p.mode, Mode::Removing);
        assert_eq!(act(&mut p, BACK, &[]), Step::Open);
        assert_eq!(p.mode, Mode::List);
        act(&mut p, RESET_ALL, &[]);
        assert_eq!(act(&mut p, CONFIRM, &[]), Step::Remove(2));
        assert_eq!(p.mode, Mode::List);
    }

    #[test]
    fn after_a_change_the_list_again_with_a_line() {
        let mut p = picker(3);
        p.cursor = 2;
        act(&mut p, RESET_ALL, &[]);
        // Player 3 removed: the list without them, the cursor on the one
        // signed in.
        let seats: Vec<Seat> = (1..=xuser::PLAYERS).map(|p| seat(p, (p <= 2).then_some(0), p == 1)).collect();
        refresh(&mut p, &seats, SystemTime::UNIX_EPOCH, 3, Some("removed".to_owned()));
        assert_eq!(p.mode, Mode::List);
        assert_eq!(p.choices.iter().map(|c| c.player).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(p.choices[2].new, "player 3 is the new one again");
        assert_eq!(p.cursor, 2);
        assert_eq!(p.note.as_deref(), Some("removed"));
    }

    #[test]
    fn every_panel_fits() {
        let mut p = picker(3);
        for buttons in [PickerButtons::PlayStation, PickerButtons::Keys, PickerButtons::Nintendo, PickerButtons::Xbox] {
            name_picker_buttons(buttons);
            for mode in [
                Mode::List,
                Mode::Removing,
                Mode::Naming(Naming { player: 2, text: "x".repeat(NAME_MAX), row: 4, col: 3, caps: false, shift: false }),
            ] {
                p.mode = mode;
                p.note = Some("a line".to_owned());
                let panel = panel(&p);
                assert!((48..=72).contains(&panel.columns));
                assert!(!panel.rows.is_empty());
            }
        }
    }

    #[test]
    fn hints_name_the_buttons_of_the_title_s_prompts() {
        let all = |b| {
            let h = hints(b);
            h.list.into_iter().chain(h.naming).chain(h.removing).collect::<Vec<String>>()
        };
        let symbols = ['\u{d7}', '\u{25cb}', '\u{25a1}', '\u{2206}'];
        let xbox_names = ["A /", "B /", "X /", "Y /", "A:", "B:", "X:", "Y:", "LB"];
        let ps = all(PickerButtons::PlayStation).concat();
        for symbol in symbols {
            assert!(ps.contains(symbol), "{symbol:?}");
        }
        for name in xbox_names {
            assert!(!ps.contains(name), "{name}");
        }
        let keys = all(PickerButtons::Keys).concat();
        for name in xbox_names.iter().chain(&["L1", "R1"]) {
            assert!(!keys.contains(name), "{name}");
        }
        assert!(!keys.contains(symbols), "no pad symbol on the keyboard's hints");
        let xbox = all(PickerButtons::Xbox).concat();
        assert!(xbox.contains("A / Enter") && xbox.contains("LB / RB"));
        // a Nintendo pad's labels by place: its B confirms, where the Xbox pad's A is
        let nintendo = all(PickerButtons::Nintendo).concat();
        assert!(nintendo.contains("B / Enter") && nintendo.contains("L / R"));
        assert!(!nintendo.contains("A / Enter") && !nintendo.contains("LB"));
        for b in [PickerButtons::Xbox, PickerButtons::PlayStation, PickerButtons::Keys, PickerButtons::Nintendo] {
            let h = hints(b);
            assert_eq!((h.list.len(), h.removing.len()), (2, 1), "{b:?}");
            assert!(!h.naming.is_empty(), "{b:?}");
            for line in all(b) {
                // Each character is one the overlay's font draws in one cell.
                for c in line.chars() {
                    assert!(c.is_ascii() || symbols.contains(&c), "{c:?} in {line:?}");
                    assert_eq!(larp_core::i18n::char_width(c), 1, "{c:?}");
                }
            }
        }
    }

    #[test]
    fn ages_in_words() {
        let m = |n: u64| saved_age(Duration::from_secs(n * 60));
        assert_eq!(m(0), "saved just now");
        assert_eq!(m(1), "saved a minute ago");
        assert_eq!(m(45), "saved 45 minutes ago");
        assert_eq!(m(61), "saved an hour ago");
        assert_eq!(m(5 * 60), "saved 5 hours ago");
        assert_eq!(m(30 * 60), "saved a day ago");
        assert_eq!(m(3 * 1440), "saved 3 days ago");
    }

    #[test]
    fn slavic_count_forms_follow_the_number() {
        assert_eq!(count_suffix("ru", 21), "");
        assert_eq!(count_suffix("ru", 22), "_few");
        assert_eq!(count_suffix("ru", 25), "_many");
        assert_eq!(count_suffix("ru", 111), "_many");
        assert_eq!(count_suffix("pl", 21), "_many");
        assert_eq!(count_suffix("pl", 22), "_few");
        assert_eq!(count_suffix("pl", 25), "_many");
        assert_eq!(count_suffix("pl", 112), "_many");
        assert_eq!(count_suffix("en", 22), "");
        assert_eq!(count_suffix("tr", 22), "");
    }

    fn player_messages(source: &str) -> BTreeMap<&str, &str> {
        source
            .lines()
            .filter_map(|line| {
                let line = line.trim().trim_end_matches(',');
                let (key, value) = line.split_once("\": \"")?;
                let key = key.strip_prefix('"')?;
                if !key.starts_with("players.") {
                    return None;
                }
                Some((key, value.strip_suffix('"').expect("a player message ends in a quote")))
            })
            .collect()
    }

    #[test]
    fn every_players_key_is_in_every_locale_and_fits_the_text_budget() {
        let catalogs = [
            ("en", include_str!("../../../../locales/en.json")),
            ("de", include_str!("../../../../locales/de.json")),
            ("es", include_str!("../../../../locales/es.json")),
            ("fr", include_str!("../../../../locales/fr.json")),
            ("it", include_str!("../../../../locales/it.json")),
            ("pl", include_str!("../../../../locales/pl.json")),
            ("pt-BR", include_str!("../../../../locales/pt-BR.json")),
            ("ru", include_str!("../../../../locales/ru.json")),
            ("tr", include_str!("../../../../locales/tr.json")),
            ("zh-CN", include_str!("../../../../locales/zh-CN.json")),
            ("zh-TW", include_str!("../../../../locales/zh-TW.json")),
        ];
        let english = player_messages(catalogs[0].1);
        assert_eq!(english.len(), 48, "the complete players.* key set");
        for (language, source) in catalogs {
            let messages = player_messages(source);
            assert_eq!(messages.keys().collect::<Vec<_>>(), english.keys().collect::<Vec<_>>(), "{language}");
            for (key, message) in messages {
                assert!(!message.is_empty(), "{language} {key}");
                let sample = if key.starts_with("players.hint.") {
                    message
                        .replace("{0}", "A")
                        .replace("{1}", "B")
                        .replace("{2}", "LB / RB")
                        .replace("{3}", "Y")
                        .replace("{4}", "B")
                } else if key.starts_with("players.saved_") {
                    let count = if key.starts_with("players.saved_days") { "888" } else { "55" };
                    message.replace("{0}", count)
                } else {
                    message.replace("{0}", "Player 2").replace("{1}", "removed-saves")
                };
                let budget = if key.starts_with("players.saved_") || key == "players.no_saves" {
                    25 // SAVED_AT + 25 leaves a gap before "playing now" at 46.
                } else if key == "players.new" {
                    17
                } else {
                    72
                };
                assert!(display_width(&sample) <= budget, "{language} {key}: {} columns", display_width(&sample));
            }
        }
    }
}
