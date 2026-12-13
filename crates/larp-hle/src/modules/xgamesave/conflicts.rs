//! Save conflicts: a container's folder holding committed versions besides
//! the one in use. [`super::current`] already picks the newest complete
//! version that names this container and leaves the rest alone (a torn
//! newer version, or one that names another container, such as a version
//! copied into the wrong slot's folder). Here those leftovers are found when
//! the title opens its saves and offered in the settings menu (F10, page
//! Saves): keep the version in use, or make another complete version this
//! slot's save. Nothing is deleted: every version not kept moves to
//! `saves\set-aside`, mirroring its place under `saves`.
//!
//! A choice for a slot the title has not read or written in this run is
//! applied at once: every read goes to the disk, so the title gets the chosen
//! version from then on. A slot it has read or written is in its memory, and
//! its next save would retire the chosen version; that choice is applied at
//! the next start, before the title reads anything, and only if the slot
//! still has the version in use it had when the choice was made (a slot the
//! title saved again in the meantime is left as it is and offered again).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::SystemTime;

use super::{MANIFEST, Source, commit, container_dir, current, decode, parse_manifest, saves_lock, version_number};

/// Choices waiting for the next start, beside the users' folders.
const CHOICES: &str = "conflict-choices.txt";
/// Where versions not kept go, beside the users' folders.
const ASIDE: &str = "set-aside";

/// One committed version in a container's folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub number: u64,
    /// The container its manifest names; `None` if the manifest is unreadable.
    pub owner: Option<String>,
    /// Every blob its manifest names is there.
    pub complete: bool,
    pub bytes: u64,
    /// The newest of its files.
    pub modified: Option<SystemTime>,
}

/// What to do with a conflict at the next start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Keep version `n`, the one in use; the others move aside.
    Keep(u64),
    /// Make version `n` this slot's save (as a new version); the others move aside.
    Use(u64),
}

#[derive(Clone, Debug)]
pub struct Conflict {
    /// The container's name, if known (from the version in use, or its folder).
    pub slot: Option<String>,
    /// The container's folder name.
    pub folder: String,
    pub dir: PathBuf,
    /// The version the title gets, if any.
    pub in_use: Option<u64>,
    /// Every committed version, newest number first.
    pub versions: Vec<Candidate>,
    /// The player's choice in this run: applied already if [`Conflict::done`]
    /// is set, else at the next start.
    pub choice: Option<Choice>,
    /// The version in use once the choice was applied in this run.
    pub done: Option<u64>,
    /// The title has read or written this slot in this run, so a choice
    /// waits for the next start.
    pub in_game: bool,
}

impl Conflict {
    pub fn label(&self) -> &str {
        self.slot.as_deref().unwrap_or(&self.folder)
    }

    /// What may be chosen: keeping the version in use, and using any other
    /// complete version (only where the slot's name is known, to write it).
    pub fn choices(&self) -> Vec<Choice> {
        if self.done.is_some() {
            return Vec::new();
        }
        let mut out: Vec<Choice> = self.in_use.map(Choice::Keep).into_iter().collect();
        if self.slot.is_some() {
            out.extend(
                self.versions
                    .iter()
                    .filter(|v| v.complete && Some(v.number) != self.in_use)
                    .map(|v| Choice::Use(v.number)),
            );
        }
        out
    }
}

/// The conflicts found in this run, by folder.
static FOUND: Mutex<Vec<Conflict>> = Mutex::new(Vec::new());
/// The containers' folders the title read or wrote in this run (lowercase).
static TOUCHED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// The saves folder (`runtime::Title::saves`), once the title opened it.
static SAVES: Mutex<Option<PathBuf>> = Mutex::new(None);
static APPLY: Once = Once::new();

fn key(dir: &Path) -> String {
    // By component, so `/` and `\` separators name the same folder.
    let parts: Vec<String> = dir.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    parts.join("/")
}

/// The title reads or writes the container in `dir` (under the saves lock).
pub(super) fn touched(dir: &Path) {
    TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(key(dir));
}

fn is_touched(dir: &Path) -> bool {
    TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|t| t.contains(&key(dir)))
}

/// The conflicts found in this run, with the choices made.
pub fn list() -> Vec<Conflict> {
    let mut list = FOUND.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for c in &mut list {
        c.in_game = is_touched(&c.dir);
    }
    list
}

/// What became of a choice.
#[derive(Debug, PartialEq, Eq)]
pub enum Chosen {
    /// Applied at once: this version is the slot's save now.
    Now(u64),
    /// Written to this choices file, for the next start.
    NextStart(PathBuf),
    /// Applied in part: this version is the slot's save now, but other
    /// versions could not be set aside (why); keeping it is written to the
    /// choices file, which sets them aside at the next start.
    Partly { kept: u64, why: String },
}

/// Why a choice was not applied, or not all of it.
#[derive(Debug, PartialEq, Eq)]
struct NotApplied {
    why: String,
    /// Set when the choice took effect (this version is the slot's save) but
    /// other versions are left: keeping it finishes the choice, with no
    /// further version written.
    kept: Option<u64>,
}

impl From<&str> for NotApplied {
    fn from(why: &str) -> Self {
        NotApplied { why: why.to_owned(), kept: None }
    }
}

impl From<String> for NotApplied {
    fn from(why: String) -> Self {
        NotApplied { why, kept: None }
    }
}

/// Records `choice` for conflict `index` of [`list`]: applied at once if the
/// title has not read or written the slot in this run, else written with
/// every other waiting choice to the choices file. What became of it, or why
/// it was not applied or written.
pub fn choose(index: usize, choice: Option<Choice>) -> Result<Chosen, String> {
    let saves = SAVES.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or("no saves folder")?;
    // The saves lock before the list, as `super::Provider::open` takes them; held throughout, so
    // the title reads either before (and the choice waits) or after (and gets the chosen version).
    let _saves = saves_lock();
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    choose_in(&saves, &mut found, index, choice, is_touched)
}

/// [`choose`] on `found`, with `touched` telling the slots the title read or wrote.
fn choose_in(
    saves: &Path,
    found: &mut [Conflict],
    index: usize,
    choice: Option<Choice>,
    touched: impl Fn(&Path) -> bool,
) -> Result<Chosen, String> {
    let conflict = found.get_mut(index).ok_or("no such conflict")?;
    if choice.is_some_and(|c| !conflict.choices().contains(&c)) {
        return Err("not a choice of this slot".into());
    }
    if let Some(choice) = choice.filter(|_| !touched(&conflict.dir)) {
        if let Err(NotApplied { why, kept }) = apply(saves, &conflict.dir, conflict.in_use, choice) {
            let Some(kept) = kept else { return Err(why) };
            // The chosen save is in use; what is left is set aside at the next start.
            tracing::warn!(slot = conflict.label(), ?choice, why, "game save: conflict choice applied in part");
            conflict.choice = Some(Choice::Keep(kept));
            conflict.in_use = Some(kept);
            conflict.versions = versions(&conflict.dir).into_iter().map(|n| candidate(&conflict.dir, n)).collect();
            write_choices(saves, found).map_err(|e| format!("{why}; {e}"))?;
            return Ok(Chosen::Partly { kept, why });
        }
        tracing::info!(slot = conflict.label(), ?choice, "game save: conflict choice applied at once");
        let using = in_use(&conflict.dir).map(|u| u.0);
        conflict.choice = Some(choice);
        conflict.done = using;
        conflict.in_use = using;
        conflict.versions = versions(&conflict.dir).into_iter().map(|n| candidate(&conflict.dir, n)).collect();
        // A choice for this slot from before is spent.
        write_choices(saves, found).map_err(|e| e.to_string())?;
        return using.map(Chosen::Now).ok_or_else(|| "no version in use after it".into());
    }
    conflict.choice = choice;
    write_choices(saves, found).map(Chosen::NextStart).map_err(|e| e.to_string())
}

/// The title opens a provider (`super::Provider::open`, under the saves
/// lock): the first time in a run, the choices of the last run are applied
/// before anything is read; then `root`'s conflicts are found and shown.
pub(super) fn opened(saves: &Path) {
    *SAVES.lock().unwrap_or_else(|e| e.into_inner()) = Some(saves.to_owned());
    APPLY.call_once(|| {
        let left = apply_choices(saves);
        *LEFT.lock().unwrap_or_else(|e| e.into_inner()) = left;
    });
}

/// Choices applied in part at this start: each slot's folder and the version
/// now in use, kept in the choices file to finish at the next start.
static LEFT: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());

/// A conflict that a choice of the last run left: shown with that choice
/// (keep the version it made the slot's save), which the next start finishes.
fn with_left(mut conflict: Conflict, left: &[(PathBuf, u64)]) -> Conflict {
    let kept = left.iter().find(|(dir, _)| key(dir) == key(&conflict.dir)).map(|(_, n)| *n);
    if let Some(n) = kept.filter(|&n| conflict.in_use == Some(n)) {
        conflict.choice = Some(Choice::Keep(n));
    }
    conflict
}

/// After the provider's containers are listed (and converted): finds the
/// conflicts under `root` and tells the player of new ones.
pub(super) fn scanned(root: &Path) {
    let left = LEFT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let now: Vec<Conflict> = scan(root).into_iter().map(|c| with_left(c, &left)).collect();
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let before = found.len();
    for conflict in now {
        tracing::warn!(
            slot = conflict.label(),
            in_use = ?conflict.in_use,
            versions = ?conflict.versions.iter().map(|v| (v.number, v.owner.clone(), v.complete)).collect::<Vec<_>>(),
            "game save: a slot holds versions besides the one in use; F10, page Saves, chooses"
        );
        match found.iter_mut().find(|c| c.dir == conflict.dir) {
            Some(known) if known.done.is_some() => {}
            Some(known) => {
                let choice = known.choice.filter(|c| conflict.choices().contains(c));
                *known = Conflict { choice, ..conflict };
            }
            None => found.push(conflict),
        }
    }
    if found.len() > before {
        notify(found.len());
    }
}

/// The notice's name at the top of the picture, and how long it stays.
const NOTICE: &str = "save conflicts";
const NOTICE_SECONDS: u32 = 30;

/// A notice at the top of the picture for a while (until the menu opens).
fn notify(count: usize) {
    use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};
    let text = larp_core::i18n::format("menu.saves.notice", &[&count]);
    let columns = larp_core::i18n::display_width(&text) as u16 + 2;
    let panel = Panel {
        columns,
        rows: vec![Row { band: Band::Plain, spans: vec![Span { column: 1, text, tone: Tone::Later }] }],
    };
    // Under a name of its own, so it stands in a list with the pipelines' progress instead of taking
    // turns with it.
    overlay::show_notice(NOTICE, panel);
    std::thread::spawn(|| {
        larp_tracy::thread_name("larp: save conflict notice");
        for _ in 0..NOTICE_SECONDS * 4 {
            if crate::settings::is_open() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        overlay::hide_notice(NOTICE);
    });
}

/// The version numbers committed in `dir` (folders only), newest first.
fn versions(dir: &Path) -> Vec<u64> {
    let mut out: Vec<u64> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| version_number(&e.file_name().to_string_lossy()))
        .collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out
}

fn candidate(dir: &Path, number: u64) -> Candidate {
    let path = dir.join(format!("v{number}"));
    let names = std::fs::read(path.join(MANIFEST)).ok().and_then(|b| parse_manifest(&b));
    let (owner, blobs) = match names {
        Some(mut names) => {
            let blobs = names.split_off(2);
            (Some(names.swap_remove(0)), Some(blobs.len()))
        }
        None => (None, None),
    };
    let mut bytes = 0;
    let mut complete = blobs.is_some();
    for i in 0..blobs.unwrap_or(0) {
        match std::fs::metadata(path.join(i.to_string())) {
            Ok(m) if m.is_file() => bytes += m.len(),
            _ => complete = false,
        }
    }
    let modified = std::fs::read_dir(&path)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max();
    Candidate { number, owner, complete, bytes, modified }
}

/// The container's name of folder `dir`: the version in use's, else the
/// folder's readable part where it is the whole name (its hash agrees).
fn slot_name(dir: &Path, in_use: Option<&str>) -> Option<String> {
    if let Some(name) = in_use {
        return Some(name.to_owned());
    }
    let folder = dir.file_name()?.to_str()?;
    let (readable, _) = folder.rsplit_once('~')?;
    let name = decode(readable)?;
    let expected = container_dir(Path::new(""), &name);
    expected.file_name()?.to_str()?.eq_ignore_ascii_case(folder).then_some(name)
}

/// The version in use in `dir`: its number, name and display name.
fn in_use(dir: &Path) -> Option<(u64, String, String)> {
    let v = current(dir).ok().flatten()?;
    let number = version_number(v.dir.file_name()?.to_str()?)?;
    Some((number, v.name, v.display))
}

/// The conflicts among the containers under a provider's `root`.
fn scan(root: &Path) -> Vec<Conflict> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let dir = entry.path();
        let folder = entry.file_name().to_string_lossy().into_owned();
        if !dir.is_dir() || !folder.contains('~') || folder.ends_with(".gone") {
            continue;
        }
        let using = in_use(&dir);
        let numbers = versions(&dir);
        let in_use = using.as_ref().map(|u| u.0);
        if numbers.iter().all(|&n| Some(n) == in_use) {
            continue;
        }
        out.push(Conflict {
            slot: slot_name(&dir, using.as_ref().map(|u| u.1.as_str())),
            folder,
            in_use,
            versions: numbers.iter().map(|&n| candidate(&dir, n)).collect(),
            dir,
            choice: None,
            done: None,
            in_game: false,
        });
    }
    out.sort_by(|a, b| a.label().cmp(b.label()));
    out
}

/// One line a choice: the folder under `saves` (with `/`), the version in
/// use when it was made (`-` for none), and the choice.
fn write_choices(saves: &Path, found: &[Conflict]) -> std::io::Result<PathBuf> {
    let path = saves.join(CHOICES);
    let mut text = String::new();
    for c in found.iter().filter(|c| c.done.is_none()) {
        let Some(choice) = c.choice else { continue };
        let Ok(rel) = c.dir.strip_prefix(saves) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let in_use = c.in_use.map_or("-".to_owned(), |n| n.to_string());
        let choice = match choice {
            Choice::Keep(n) => format!("keep {n}"),
            Choice::Use(n) => format!("use {n}"),
        };
        text.push_str(&format!("{rel}\t{in_use}\t{choice}\n"));
    }
    if text.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    } else {
        std::fs::write(&path, text)?;
    }
    Ok(path)
}

fn parse_choice(line: &str) -> Option<(&str, Option<u64>, Choice)> {
    let mut parts = line.trim_end_matches('\r').split('\t');
    let (rel, in_use, choice) = (parts.next()?, parts.next()?, parts.next()?);
    let in_use = if in_use == "-" { None } else { Some(in_use.parse().ok()?) };
    let choice = match choice.split_once(' ')? {
        ("keep", n) => Choice::Keep(n.parse().ok()?),
        ("use", n) => Choice::Use(n.parse().ok()?),
        _ => return None,
    };
    (!rel.is_empty() && !rel.split('/').any(|p| p == "..")).then_some((rel, in_use, choice))
}

/// Applies the choices file under `saves`, then removes it.
fn apply_choices(saves: &Path) -> Vec<(PathBuf, u64)> {
    let path = saves.join(CHOICES);
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    // Choices that took effect but left versions: kept as "keep" for the next start.
    let mut left = Vec::new();
    let mut again = String::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Some((rel, was, choice)) = parse_choice(line) else {
            tracing::warn!(line, "game save: a line of the conflict choices not understood");
            continue;
        };
        let dir = saves.join(rel);
        match apply(saves, &dir, was, choice) {
            Ok(_) => tracing::info!(slot = rel, ?choice, "game save: conflict choice applied"),
            Err(NotApplied { why, kept: Some(kept) }) => {
                tracing::warn!(slot = rel, ?choice, kept, why, "game save: conflict choice applied in part; the rest at the next start");
                again.push_str(&format!("{rel}\t{kept}\tkeep {kept}\n"));
                left.push((dir, kept));
            }
            Err(NotApplied { why, kept: None }) => {
                tracing::warn!(slot = rel, ?choice, why, "game save: conflict choice not applied")
            }
        }
    }
    let done = if again.is_empty() { std::fs::remove_file(&path) } else { std::fs::write(&path, again) };
    if let Err(e) = done {
        tracing::warn!(path = %path.display(), %e, "game save: conflict choices not updated");
    }
    left
}

/// Applies `choice` for the slot in `dir` if its version in use is still
/// `was`: the version in use after it, or why not (and, if the choice took
/// effect but versions are left, the version in use).
fn apply(saves: &Path, dir: &Path, was: Option<u64>, choice: Choice) -> Result<u64, NotApplied> {
    let now = in_use(dir);
    if now.as_ref().map(|n| n.0) != was {
        return Err("the slot changed since the choice (saved again); offered again".into());
    }
    let keep = match choice {
        Choice::Keep(n) if Some(n) == was => n,
        Choice::Keep(_) => return Err("not the version in use".into()),
        Choice::Use(n) => {
            let slot = slot_name(dir, now.as_ref().map(|n| n.1.as_str())).ok_or("the slot's name is not known")?;
            let from = dir.join(format!("v{n}"));
            let mut names = std::fs::read(from.join(MANIFEST))
                .ok()
                .and_then(|b| parse_manifest(&b))
                .ok_or("its manifest is unreadable")?;
            let blobs = names.split_off(2);
            if !candidate(dir, n).complete {
                return Err("some of its blobs are missing".into());
            }
            let display = now.map(|n| n.2).filter(|d| !d.is_empty()).unwrap_or_else(|| names.swap_remove(1));
            let next = versions(dir).first().copied().unwrap_or(0).checked_add(1).ok_or("no version number left")?;
            let sources: Vec<(&str, Source<'_>)> = blobs
                .iter()
                .enumerate()
                .map(|(i, b)| (b.as_str(), Source::Kept(from.join(i.to_string()))))
                .collect();
            // Every version but `n` goes aside before the commit: once `next` is committed, a read
            // of the slot retires its older versions that name it (`current`), deleting them. `n`
            // names another slot or none (an older complete version of this slot is retired
            // already), so it waits safely until after the commit. A failure before the commit
            // puts back what moved and leaves the slot as it was.
            let mut moved = Vec::new();
            for v in versions(dir).into_iter().filter(|&v| v != n) {
                match set_aside(saves, dir, v) {
                    Ok(target) => moved.push((v, target)),
                    Err(e) => return Err(put_back(dir, &moved, format!("v{v} not set aside: {e}")).into()),
                }
            }
            if let Err(e) = commit(dir, next, &slot, &display, &sources) {
                return Err(put_back(dir, &moved, format!("v{next} not written: {e}")).into());
            }
            next
        }
    };
    // Every other version is tried, so one that cannot move does not hold back the rest.
    let failed: Vec<String> = versions(dir)
        .into_iter()
        .filter(|&n| n != keep)
        .filter_map(|n| set_aside(saves, dir, n).err().map(|e| format!("v{n} not set aside: {e}")))
        .collect();
    if failed.is_empty() {
        Ok(keep)
    } else {
        Err(NotApplied { why: failed.join("; "), kept: Some(keep) })
    }
}

/// Moves the versions in `moved` (number, place under set-aside) back into
/// `dir` after a choice failed part-way: `why`, with any version that could
/// not be put back and where it is.
fn put_back(dir: &Path, moved: &[(u64, PathBuf)], why: String) -> String {
    let stuck: Vec<String> = moved
        .iter()
        .filter_map(|(v, from)| {
            let e = std::fs::rename(from, dir.join(format!("v{v}"))).err()?;
            tracing::warn!(from = %from.display(), %e, "game save: a version set aside for a failed choice not put back");
            Some(format!("v{v} is in {} ({e})", from.display()))
        })
        .collect();
    if stuck.is_empty() { why } else { format!("{why}; {}", stuck.join("; ")) }
}

/// Moves version `n` of `dir` to the same place under `saves\set-aside`, and
/// says where.
fn set_aside(saves: &Path, dir: &Path, n: u64) -> std::io::Result<PathBuf> {
    let rel = dir.strip_prefix(saves).map_err(|_| std::io::Error::other("not under the saves folder"))?;
    let to = saves.join(ASIDE).join(rel);
    std::fs::create_dir_all(&to)?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut target = to.join(format!("v{n}-{stamp}"));
    let mut i = 1;
    while target.exists() {
        target = to.join(format!("v{n}-{stamp}-{i}"));
        i += 1;
    }
    std::fs::rename(dir.join(format!("v{n}")), &target)?;
    tracing::info!(from = %dir.join(format!("v{n}")).display(), to = %target.display(), "game save: version set aside");
    Ok(target)
}

/// A time as the host's local date and time, `yyyy-mm-dd hh:mm`.
pub fn local_time(t: SystemTime) -> String {
    let Ok(since) = t.duration_since(SystemTime::UNIX_EPOCH) else { return String::new() };
    // 100-ns ticks since 1601, as Windows counts them.
    let ticks = since.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let local = to_local(ticks);
    let secs = (local / 10_000_000) as i64 - 11_644_473_600;
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", rest / 3600, rest % 3600 / 60)
}

#[cfg(windows)]
fn to_local(ticks: u64) -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    let utc = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut local = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    // SAFETY: two valid FILETIMEs on the stack.
    if unsafe { FileTimeToLocalFileTime(&utc, &mut local) } == 0 {
        return ticks;
    }
    u64::from(local.dwLowDateTime) | (u64::from(local.dwHighDateTime) << 32)
}

#[cfg(not(windows))]
fn to_local(ticks: u64) -> u64 {
    ticks
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{Container, S_OK, Update, manifest, names_this, read};

    /// A saves folder with a provider root in it, removed at the end.
    struct Saves(PathBuf);
    impl Saves {
        fn new(what: &str) -> Self {
            let unique = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
            Saves(std::env::temp_dir().join(format!("larp-conflict-{what}-{}-{unique}", std::process::id())))
        }
        fn root(&self) -> PathBuf {
            self.0.join("0009000000000001").join("config")
        }
    }
    impl Drop for Saves {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Slot `test` with its own save at v1 and another slot's at v11, as a
    /// copy into the wrong folder leaves it.
    fn stray(saves: &Saves) -> PathBuf {
        let dir = container_dir(&saves.root(), "test");
        commit(&dir, 1, "test", "Test", &[("data", Source::Data(b"own"))]).unwrap();
        commit(&dir, 11, "other", "Other", &[("data", Source::Data(b"stray"))]).unwrap();
        dir
    }

    fn data(dir: &Path) -> Vec<u8> {
        let c = Container { dir: dir.to_owned(), name: "test".into() };
        read(&c, None).unwrap().remove(0).1
    }

    /// Version `n` of `dir` written by hand: `manifest` as given (none: no
    /// manifest file) and `blobs` blob files.
    fn raw_version(dir: &Path, n: u64, manifest: Option<&[u8]>, blobs: usize) {
        let path = dir.join(format!("v{n}"));
        std::fs::create_dir_all(&path).unwrap();
        if let Some(bytes) = manifest {
            std::fs::write(path.join(MANIFEST), bytes).unwrap();
        }
        for i in 0..blobs {
            std::fs::write(path.join(i.to_string()), b"blob").unwrap();
        }
    }

    /// One length-prefixed manifest string, as `manifest` writes them.
    fn entry(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(bytes);
        out
    }

    fn choose_now(saves: &Saves, choice: Choice) {
        let mut found = scan(&saves.root());
        found[0].choice = Some(choice);
        write_choices(&saves.0, &found).unwrap();
        apply_choices(&saves.0);
        assert!(!saves.0.join(CHOICES).exists());
    }

    #[test]
    fn a_stray_version_is_a_conflict_with_both_choices() {
        let saves = Saves::new("scan");
        let dir = stray(&saves);
        let found = scan(&saves.root());
        assert_eq!(found.len(), 1);
        let c = &found[0];
        assert_eq!(c.slot.as_deref(), Some("test"));
        assert_eq!(c.in_use, Some(1));
        assert_eq!(c.versions.iter().map(|v| v.number).collect::<Vec<_>>(), [11, 1]);
        assert_eq!(c.versions[0].owner.as_deref(), Some("other"));
        assert_eq!(c.choices(), [Choice::Keep(1), Choice::Use(11)]);
        assert_eq!(data(&dir), b"own");
    }

    #[test]
    fn keeping_sets_the_others_aside() {
        let saves = Saves::new("keep");
        let dir = stray(&saves);
        choose_now(&saves, Choice::Keep(1));
        assert_eq!(versions(&dir), [1]);
        assert_eq!(data(&dir), b"own");
        let aside = saves.0.join(ASIDE).join(dir.strip_prefix(&saves.0).unwrap());
        assert_eq!(std::fs::read_dir(aside).unwrap().count(), 1);
        assert!(scan(&saves.root()).is_empty());
    }

    #[test]
    fn using_the_other_makes_it_this_slots_save() {
        let saves = Saves::new("use");
        let dir = stray(&saves);
        choose_now(&saves, Choice::Use(11));
        assert_eq!(versions(&dir), [12]);
        assert_eq!(data(&dir), b"stray");
        assert_eq!(in_use(&dir).unwrap(), (12, "test".into(), "Test".into()));
        assert!(scan(&saves.root()).is_empty());
    }

    #[test]
    fn a_slot_saved_again_since_the_choice_is_left_alone() {
        let saves = Saves::new("changed");
        let dir = stray(&saves);
        let mut found = scan(&saves.root());
        found[0].choice = Some(Choice::Use(11));
        write_choices(&saves.0, &found).unwrap();
        let update = Update { dir: dir.clone(), name: "test".into(), display: None,
            changes: vec![("data".into(), Some(b"newer".to_vec()))] };
        assert_eq!(update.submit(), S_OK);
        apply_choices(&saves.0);
        assert_eq!(data(&dir), b"newer");
        assert_eq!(scan(&saves.root()).len(), 1, "offered again");
    }

    #[test]
    fn a_slot_with_no_readable_version_can_still_take_a_stray() {
        let saves = Saves::new("none");
        let dir = container_dir(&saves.root(), "test");
        commit(&dir, 3, "other", "Other", &[("data", Source::Data(b"stray"))]).unwrap();
        let found = scan(&saves.root());
        assert_eq!(found[0].in_use, None);
        assert_eq!(found[0].choices(), [Choice::Use(3)]);
        choose_now(&saves, Choice::Use(3));
        assert_eq!(data(&dir), b"stray");
    }

    #[test]
    fn a_slot_the_title_has_not_read_takes_the_choice_at_once() {
        let saves = Saves::new("now");
        let dir = stray(&saves);
        let mut found = scan(&saves.root());
        let chosen = choose_in(&saves.0, &mut found, 0, Some(Choice::Use(11)), |_| false);
        assert_eq!(chosen, Ok(Chosen::Now(12)));
        assert_eq!(data(&dir), b"stray");
        assert_eq!(versions(&dir), [12]);
        assert!(!saves.0.join(CHOICES).exists(), "nothing left for the next start");
        assert_eq!(found[0].done, Some(12));
        assert_eq!(found[0].choices(), [], "nothing more to choose");
    }

    #[test]
    fn a_slot_the_title_has_read_takes_the_choice_at_the_next_start() {
        let saves = Saves::new("later");
        let dir = stray(&saves);
        let mut found = scan(&saves.root());
        let chosen = choose_in(&saves.0, &mut found, 0, Some(Choice::Use(11)), |d| d == dir);
        assert_eq!(chosen, Ok(Chosen::NextStart(saves.0.join(CHOICES))));
        assert_eq!(data(&dir), b"own", "unchanged until the next start");
        apply_choices(&saves.0);
        assert_eq!(data(&dir), b"stray");
    }

    #[test]
    fn the_first_manifest_entry_is_the_container_identity() {
        // The order on disk: identity, display name, blob names.
        let bytes = manifest("test", "other", &["other", "test"]);
        assert_eq!(parse_manifest(&bytes).unwrap(), ["test", "other", "other", "test"]);

        // Each version names both containers; only its first entry says whose it is.
        let saves = Saves::new("identity");
        let dir = container_dir(&saves.root(), "test");
        commit(&dir, 1, "test", "other", &[("other", Source::Data(b"own"))]).unwrap();
        commit(&dir, 11, "other", "test", &[("test", Source::Data(b"stray"))]).unwrap();
        assert!(names_this(&dir, &dir.join("v1")));
        assert!(!names_this(&dir, &dir.join("v11")));
        assert_eq!(in_use(&dir).unwrap(), (1, "test".into(), "other".into()), "the newer v11 is another slot's");
        assert_eq!(data(&dir), b"own");

        let found = scan(&saves.root());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].slot.as_deref(), Some("test"));
        let owners: Vec<_> = found[0].versions.iter().map(|v| (v.number, v.owner.clone())).collect();
        assert_eq!(owners, [(11, Some("other".into())), (1, Some("test".into()))]);

        // Using v11 writes this slot's identity first, whatever v11's other entries say.
        choose_now(&saves, Choice::Use(11));
        let names = parse_manifest(&std::fs::read(dir.join("v12").join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(names, ["test", "other", "test"]);
        assert_eq!(data(&dir), b"stray");
    }

    #[test]
    fn unreadable_manifests_are_listed_but_never_offered() {
        let saves = Saves::new("malformed");
        let dir = container_dir(&saves.root(), "test");
        commit(&dir, 1, "test", "Test", &[("data", Source::Data(b"own"))]).unwrap();
        let mut invalid_utf8 = entry(b"test");
        invalid_utf8.extend(entry(&[0xff, 0xfe]));
        let mut truncated = entry(b"test");
        truncated.extend(100u32.to_le_bytes());
        truncated.extend(b"abc");
        let mut torn_prefix = manifest("test", "Test", &["data"]);
        torn_prefix.extend([1, 0]);
        let malformed: [(u64, Option<&[u8]>); 6] = [
            (2, None),                 // no manifest file
            (3, Some(&[])),            // empty
            (4, Some(&truncated)),     // a string longer than the file
            (5, Some(&invalid_utf8)),  // not UTF-8
            (6, Some(&entry(b"test"))), // the identity alone, no display name
            (7, Some(&torn_prefix)),   // a length cut short at the end
        ];
        for (n, bytes) in malformed {
            raw_version(&dir, n, bytes, 1);
        }
        // A readable manifest naming a blob that is not there.
        raw_version(&dir, 8, Some(&manifest("test", "Test", &["data", "more"])), 1);

        // The game still gets the last good version; nothing is deleted.
        assert_eq!(data(&dir), b"own");
        assert_eq!(versions(&dir), [8, 7, 6, 5, 4, 3, 2, 1]);

        let mut found = scan(&saves.root());
        assert_eq!(found.len(), 1);
        let c = &found[0];
        assert_eq!((c.slot.as_deref(), c.in_use), (Some("test"), Some(1)));
        for v in &c.versions {
            match v.number {
                1 => assert!(v.complete && v.owner.as_deref() == Some("test")),
                8 => assert!(!v.complete && v.owner.as_deref() == Some("test"), "v8 is readable, parts missing"),
                n => assert!(!v.complete && v.owner.is_none(), "v{n} reads as unreadable"),
            }
        }
        assert_eq!(c.choices(), [Choice::Keep(1)], "no unreadable or incomplete version to use");

        // Asked for anyway (a choices file from elsewhere): refused, nothing changes.
        assert_eq!(choose_in(&saves.0, &mut found, 0, Some(Choice::Use(5)), |_| false), Err("not a choice of this slot".into()));
        assert_eq!(apply(&saves.0, &dir, Some(1), Choice::Use(5)), Err("its manifest is unreadable".into()));
        assert_eq!(apply(&saves.0, &dir, Some(1), Choice::Use(8)), Err("some of its blobs are missing".into()));
        assert_eq!(versions(&dir).len(), 8);

        // Keeping v1 sets every other version aside, readable or not.
        assert_eq!(choose_in(&saves.0, &mut found, 0, Some(Choice::Keep(1)), |_| false), Ok(Chosen::Now(1)));
        assert_eq!(versions(&dir), [1]);
        let aside = saves.0.join(ASIDE).join(dir.strip_prefix(&saves.0).unwrap());
        assert_eq!(std::fs::read_dir(aside).unwrap().count(), 7);
        assert_eq!(data(&dir), b"own");
    }

    #[test]
    fn a_slot_with_only_unreadable_versions_offers_nothing_to_use() {
        let saves = Saves::new("only-malformed");
        let dir = container_dir(&saves.root(), "test");
        raw_version(&dir, 2, Some(b"\x05\x00"), 1);
        raw_version(&dir, 3, None, 0);
        let found = scan(&saves.root());
        assert_eq!(found.len(), 1);
        // The slot's name comes from its folder; with no version in use, nothing can be kept or used.
        assert_eq!((found[0].slot.as_deref(), found[0].in_use), (Some("test"), None));
        assert_eq!(found[0].choices(), []);
        // The game gets an error for the slot, not another slot's data.
        let c = Container { dir: dir.clone(), name: "test".into() };
        assert!(read(&c, None).is_err());
    }

    /// Makes setting any version aside fail: a file where the set-aside folder goes.
    fn block_set_aside(saves: &Saves) {
        std::fs::write(saves.0.join(ASIDE), b"").unwrap();
    }

    /// Holds a file of version `n` open: Windows does not rename a folder
    /// while a file in it is open, so only that version cannot be set aside.
    #[cfg(windows)]
    fn hold(dir: &Path, n: u64) -> std::fs::File {
        std::fs::File::open(dir.join(format!("v{n}")).join("0")).unwrap()
    }

    fn aside_count(saves: &Saves, dir: &Path) -> usize {
        let aside = saves.0.join(ASIDE).join(dir.strip_prefix(&saves.0).unwrap());
        std::fs::read_dir(aside).map_or(0, |d| d.count())
    }

    #[cfg(windows)]
    #[test]
    fn a_choice_cut_short_at_startup_finishes_at_the_next_start() {
        let saves = Saves::new("cut-short");
        let dir = stray(&saves);
        let mut found = scan(&saves.root());
        found[0].choice = Some(Choice::Use(11));
        write_choices(&saves.0, &found).unwrap();
        let held = hold(&dir, 11);
        let _ = apply_choices(&saves.0);

        // The chosen save is the slot's and reads; the old one is set aside, not deleted.
        assert_eq!(in_use(&dir).map(|u| u.0), Some(12));
        assert_eq!(data(&dir), b"stray");
        assert_eq!(versions(&dir), [12, 11]);
        assert_eq!(aside_count(&saves, &dir), 1, "v1 set aside");
        // At this start the slot is still offered, with v12 in use.
        let shown = scan(&saves.root());
        assert_eq!((shown.len(), shown[0].in_use), (1, Some(12)));
        // The choice stays in the file as keeping v12.
        let text = std::fs::read_to_string(saves.0.join(CHOICES)).expect("the choice is kept for the next start");
        assert!(text.contains("\t12\tkeep 12"), "choices file: {text:?}");

        // The next start, v11 movable again: finished, with no further version.
        drop(held);
        let _ = apply_choices(&saves.0);
        assert_eq!(versions(&dir), [12]);
        assert_eq!(data(&dir), b"stray");
        assert_eq!(aside_count(&saves, &dir), 2);
        assert!(!saves.0.join(CHOICES).exists());
        assert!(scan(&saves.root()).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_choice_cut_short_at_once_is_shown_and_finished_at_the_next_start() {
        let saves = Saves::new("cut-short-now");
        let dir = stray(&saves);
        let mut found = scan(&saves.root());
        let held = hold(&dir, 11);
        match choose_in(&saves.0, &mut found, 0, Some(Choice::Use(11)), |_| false) {
            Ok(Chosen::Partly { kept, why }) => {
                assert_eq!(kept, 12);
                assert!(why.contains("v11 not set aside"), "why: {why}");
            }
            other => panic!("expected the choice applied in part, got {other:?}"),
        }
        assert_eq!(data(&dir), b"stray");
        assert_eq!((found[0].in_use, found[0].choice, found[0].done), (Some(12), Some(Choice::Keep(12)), None));
        assert_eq!(found[0].choices(), [Choice::Keep(12), Choice::Use(11)], "still a conflict to finish");

        // The next start, still held: the slot comes back with keeping v12 chosen.
        let left = apply_choices(&saves.0);
        assert_eq!(left, [(dir.clone(), 12)]);
        assert_eq!(with_left(scan(&saves.root()).remove(0), &left).choice, Some(Choice::Keep(12)));
        // A leftover naming a version not in use chooses nothing.
        assert_eq!(with_left(scan(&saves.root()).remove(0), &[(dir.clone(), 11)]).choice, None);

        drop(held);
        assert_eq!(apply_choices(&saves.0), []);
        assert_eq!(versions(&dir), [12]);
        assert_eq!(data(&dir), b"stray");
    }

    #[test]
    fn a_choice_that_fails_before_its_commit_changes_nothing() {
        let saves = Saves::new("before-commit");
        let dir = stray(&saves);
        block_set_aside(&saves);
        let err = apply(&saves.0, &dir, Some(1), Choice::Use(11)).unwrap_err();
        assert!(err.why.contains("v1 not set aside"), "why: {}", err.why);
        assert_eq!(err.kept, None, "the choice did not take effect");
        // As before: v1 in use, v11 beside it, no new version.
        assert_eq!(versions(&dir), [11, 1]);
        assert_eq!(data(&dir), b"own");
    }

    #[test]
    fn choice_lines_round_trip_and_refuse_climbing_out() {
        assert_eq!(parse_choice("a/b~1\t1\tkeep 1"), Some(("a/b~1", Some(1), Choice::Keep(1))));
        assert_eq!(parse_choice("a/b~1\t-\tuse 3\r"), Some(("a/b~1", None, Choice::Use(3))));
        assert_eq!(parse_choice("../x\t1\tkeep 1"), None);
        assert_eq!(parse_choice("a\t1\tdrop 1"), None);
    }

    #[test]
    fn dates_read_as_a_calendar() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_796_512_514);
        let text = local_time(t);
        assert!(text.starts_with("2026-12-0"), "{text}");
        assert_eq!(text.len(), 16);
    }
}
