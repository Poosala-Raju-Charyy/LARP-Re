//! XGameSave: the user's game saves, kept on the host under the title's
//! data directory, next to persistent local storage (`runtime::Title::
//! saves`), never in the cache. A provider is a folder per user and
//! service configuration, a container a folder in it.
//!
//! An update is all or nothing, as documented: each one writes a complete
//! new version of the container (`v<N>.new/`, unchanged blobs hard-linked
//! from the previous version), flushed to disk, and one directory rename
//! commits it (`v<N>`); the highest committed version is the container.
//! A crash leaves the old version or the new one, never a mix; leftovers
//! are removed on sight. Deleting a container renames it away first.
//!
//! Names are exact: a version's `manifest` holds the container's name, its
//! display name and the blob names (blob `i` is the file `i`), so case,
//! characters the host forbids, reserved device names and length never
//! reach a file name. Beside it, `blobs` holds the number of blob names
//! (u32 LE): a manifest that lost its tail can still parse, with fewer
//! names, and the count tells it from a whole one. Versions written before
//! the count have no `blobs` file and are read as before. A container's
//! folder is its name made safe (and shortened) plus a hash of the exact
//! name, so names differing only in case get different folders. Offline there is no cloud copy, so nothing
//! ever needs a sync.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CString, c_char, c_void};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::xasync::{self, AsyncBlock, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, text,
};
use super::{storage, xuser};
use crate::runtime;

pub const PROVIDER: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the same order as under the provider's
/// own id (older titles).
pub const IID_2026: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

pub static OBJECT: Object = Object::new("game save", &VTABLE);
pub const INTERFACES: &[Interface] =
    &[(PROVIDER, PROVIDER, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

// The public API's error codes.
pub const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
pub const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
pub const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
pub const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
pub const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
pub const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
pub const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// Per user and title, as documented.
const QUOTA: u64 = 256 << 20;
/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;
const MANIFEST: &str = "manifest";
/// The number of blob names in the version's manifest (u32 LE). Not a
/// number, so no blob file can have this name.
const BLOB_COUNT: &str = "blobs";
/// Readable part of a container's folder name, at most.
const READABLE: usize = 100;

/// Every save operation, so none sees another's half-made version.
static SAVES: Mutex<()> = Mutex::new(());

fn saves_lock() -> std::sync::MutexGuard<'static, ()> {
    SAVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// `name` as a file name: letters, digits, `-` and `_` stay, every other
/// byte becomes `%XX`. The result never contains a dot.
fn file_name(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The name behind a file name from [`file_name`]; `None` for other files.
fn decode(file: &str) -> Option<String> {
    if file.contains('.') {
        return None;
    }
    let mut out = Vec::new();
    let mut bytes = file.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

/// The container's folder: its name made safe, cut short, then `~` and a
/// hash of the exact name (64-bit FNV-1a, stable across builds).
fn container_dir(root: &Path, name: &str) -> PathBuf {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut readable = file_name(name);
    readable.truncate(READABLE); // ASCII only
    root.join(format!("{readable}~{hash:016x}"))
}

/// Documented: the path part (up to the last `/`) letters, digits, `_` and
/// `/`; the file part letters, digits, `_`, `.` and `-`, not empty, not
/// ending in `.`, no `..`; 256 characters at most.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    /// Includes occupied newer numbers whose version could not be read.
    highest: u64,
    name: String,
    display: String,
    /// Blob names; blob `i` is the file `i`.
    blobs: Vec<String>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn sizes(&self) -> Vec<(String, u64)> {
        let size = |i| std::fs::metadata(self.blob(i)).map_or(0, |m| m.len());
        let blobs = self.blobs.iter().enumerate();
        blobs.map(|(i, n)| (n.clone(), size(i))).collect()
    }
}

/// The manifest: length-prefixed strings (u32 LE): container name, display
/// name, then each blob name.
fn manifest(name: &str, display: &str, blobs: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in [name, display].into_iter().chain(blobs.iter().copied()) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    out
}

fn parse_manifest(bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len) as usize;
        out.push(String::from_utf8(tail.get(..len)?.to_vec()).ok()?);
        rest = &tail[len..];
    }
    (out.len() >= 2).then_some(out)
}

fn version_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// VIctory's recovery rule: establish a readable version before pruning
/// any older one. A broken newer directory keeps its number, not its priority.
fn current(dir: &Path) -> std::io::Result<Option<Version>> {
    let mut committed = Vec::new();
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(n) = version_number(&file) {
            highest = highest.max(n);
            if entry.file_type()?.is_dir() { committed.push(n); }
        } else if is_staged_leftover(&file) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    committed.sort_unstable_by(|a, b| b.cmp(a));
    for (i, number) in committed.iter().enumerate() {
        let path = dir.join(format!("v{number}"));
        let manifest = match std::fs::read(path.join(MANIFEST)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let Some(mut names) = parse_manifest(&manifest) else { continue };
        let blobs = names.split_off(2);
        let Ok([name, display]) = <[String; 2]>::try_from(names) else { continue };
        // A manifest cut at a string boundary parses with fewer blob names
        // whose files are here; the count, written before it, tells. None:
        // a version written before the count.
        match std::fs::read(path.join(BLOB_COUNT)) {
            Ok(count) if count == (blobs.len() as u32).to_le_bytes() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let expected = container_dir(Path::new(""), &name);
        if !dir.file_name().zip(expected.file_name()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)) {
            continue;
        }
        let complete = (0..blobs.len()).try_fold(true, |ok, b| -> std::io::Result<bool> {
            match std::fs::metadata(path.join(b.to_string())) {
                Ok(m) => Ok(ok && m.is_file()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        })?;
        if !complete { continue; }
        for old in &committed[i + 1..] {
            let _ = std::fs::remove_dir_all(dir.join(format!("v{old}")));
        }
        return Ok(Some(Version { dir: path, highest, name, display, blobs }));
    }
    if highest == 0 { Ok(None) } else {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no complete committed save version"))
    }
}

/// The version of container `name` in `dir`; none for a missing container
/// or another name that hashes alike.
fn current_named(dir: &Path, name: &str) -> std::io::Result<Option<Version>> {
    match current(dir) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where a crash test stops the process (test builds only).
fn step() {
    #[cfg(test)]
    crash_tests::crash_point();
}

/// A blob of a new version: new data, or the previous version's file.
enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
}

/// Link unchanged blobs first. Only the ones that could not be linked need
/// room for another copy while the previous version is still committed.
fn stage_kept(
    staged: &Path,
    blobs: &[(&str, Source<'_>)],
    manifest_len: usize,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    free: impl FnOnce(&Path) -> Option<u64>,
) -> std::io::Result<()> {
    let mut needed = (manifest_len as u64).saturating_add(size_of::<u32>() as u64);
    let mut copies = Vec::new();
    for (i, (_, source)) in blobs.iter().enumerate() {
        match source {
            Source::Data(data) => needed = needed.saturating_add(data.len() as u64),
            Source::Kept(from) => {
                let to = staged.join(i.to_string());
                if link(from, &to).is_err() {
                    needed = needed.saturating_add(std::fs::metadata(from)?.len());
                    copies.push((from, to));
                } else {
                    step();
                }
            }
        }
    }
    if !copies.is_empty() && needed > free(staged).unwrap_or(0) {
        return Err(std::io::ErrorKind::StorageFull.into());
    }
    for (from, to) in copies {
        std::fs::copy(from, to)?;
        step();
    }
    Ok(())
}

/// How long a committing or deleting rename is retried (see
/// [`rename_with_retry`]), and how long a refused attempt waits first.
const RENAME_WAIT: Duration = Duration::from_secs(2);
const RENAME_DELAY: Duration = Duration::from_millis(10);

/// Names tried for a container being deleted past a held `.gone`
/// leftover (`<container>.gone`, then `<container>.<k>.gone`): one stuck
/// leftover must not fail every later delete of that container.
const SPARE_GONE_NAMES: u32 = 8;

fn gone_candidate(dir: &Path, k: u32) -> PathBuf {
    match k {
        0 => dir.with_extension("gone"),
        k => dir.with_extension(format!("{k}.gone")),
    }
}

/// The first of `candidates` that is free once any leftover there is
/// removed: missing is free, a plain file is removed so its name stays
/// usable, and anything else blocking the name -- held open, access
/// denied -- is stepped past: using it would fail the same way every
/// time, so one stuck leftover must not fail every later save.
fn first_free(mut candidates: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.find(|candidate| match std::fs::remove_dir_all(candidate) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => std::fs::remove_file(candidate).is_ok(),
    })
}

/// The name a deleted container is renamed to: the first spare `.gone`
/// name whose leftover is gone (or was never there). A leftover still
/// blocked is stepped past; the containers sweep removes held leftovers
/// later, as it does any `.gone` folder. If every spare name is blocked
/// the delete fails here instead of burning the rename retry wait on a
/// name that cannot be taken.
fn free_gone_name(dir: &Path) -> std::io::Result<PathBuf> {
    first_free((0..SPARE_GONE_NAMES).map(|k| gone_candidate(dir, k)))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "every .gone name is blocked by a leftover another program holds",
            )
        })
}

/// Spare staging names tried past a held `v<N>.new` leftover (see
/// [`free_staged_name`]).
const SPARE_STAGED_NAMES: u32 = 8;

fn staged_candidate(dir: &Path, number: u64, k: u32) -> PathBuf {
    match k {
        0 => dir.join(format!("v{number}.new")),
        k => dir.join(format!("v{number}.{k}.new")),
    }
}

/// The staging folder a commit writes to: the first spare staging name
/// whose leftover is gone (or was never there), stepped past exactly as
/// [`free_gone_name`] steps past a held `.gone` leftover. A `v<N>.new`
/// folder a failed commit left behind and another program still holds
/// must not fail every later save of this container; `current` cleans
/// leftover staging folders up once nothing holds them. If every spare
/// name is blocked the commit fails here, before touching any occupied
/// folder: writing into a held leftover could truncate the committed
/// version its files are hard-linked to.
fn free_staged_name(dir: &Path, number: u64) -> std::io::Result<PathBuf> {
    first_free((0..SPARE_STAGED_NAMES).map(|k| staged_candidate(dir, number, k)))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "every staging name is blocked by a leftover another program holds",
            )
        })
}

/// Whether `name` is a staging leftover: `v<N>.new`, or a stepped
/// `v<N>.<k>.new` from [`free_staged_name`].
fn is_staged_leftover(name: &str) -> bool {
    let Some(base) = name.strip_suffix(".new") else { return false };
    if version_number(base).is_some() {
        return true;
    }
    match base.split_once('.') {
        Some((v, k)) => {
            version_number(v).is_some() && !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Renames `from` to `to` with `rename`, retrying a refused attempt after
/// [`RENAME_DELAY`] until [`RENAME_WAIT`] has passed, then giving the last
/// error back. The commit is one directory rename, and on Windows a folder
/// watcher or indexer holding the staged directory makes that one attempt
/// fail where a moment later it succeeds; the save must not fail for it.
fn rename_with_retry(
    from: &Path,
    to: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    rename_retry(RENAME_WAIT, RENAME_DELAY, || rename(from, to))
}

/// Runs `attempt` until it succeeds, sleeping `delay` between attempts
/// (never past `wait` in all), and gives the last error back once `wait`
/// has passed.
fn rename_retry(
    wait: Duration,
    delay: Duration,
    attempt: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    rename_retry_clocked(wait, delay, attempt, Instant::now, std::thread::sleep)
}

/// [`rename_retry`] with its clock and sleep given: the deadline test
/// drives a fake clock, so expiry never depends on how the test thread
/// was scheduled (a deschedule after the first refused attempt could
/// otherwise read as expiry after one call).
fn rename_retry_clocked(
    wait: Duration,
    delay: Duration,
    mut attempt: impl FnMut() -> std::io::Result<()>,
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> std::io::Result<()> {
    let started = now();
    let mut pause = delay;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Permanent failures (target exists, path too long) fail
                // now: retrying them only stalls every other save behind
                // the saves lock for the full wait. On Windows an access
                // denial counts as transient here (below): it is also how
                // a watcher hold surfaces, and the code alone cannot tell
                // a sharing denial from an ACL denial — a genuinely
                // denied save pays the bounded wait once under the lock.
                if !is_transient_rename_error(&e) {
                    return Err(e);
                }
                let elapsed = now().checked_duration_since(started).unwrap_or(Duration::ZERO);
                if elapsed >= wait {
                    return Err(e);
                }
                // A zero delay waits out the deadline in one sleep, so
                // the loop still terminates however the clock advances.
                let step = if pause.is_zero() {
                    wait - elapsed
                } else {
                    pause.min(wait - elapsed)
                };
                sleep(step);
                pause = (pause * 2).min(Duration::from_millis(100));
            }
        }
    }
}

/// Whether a refused rename is worth retrying. On Windows a watcher or
/// indexer holding the folder surfaces as access denied (5), sharing
/// violation (32) or lock violation (33); those numbers are Windows
/// values only — off Windows they are unrelated errno values (EIO,
/// EPIPE, EDOM) and a permission failure is a permanent EACCES/EPERM,
/// so nothing is retryable there and the rename fails at once instead
/// of stalling every other save behind the saves lock for the wait.
fn is_transient_rename_error(e: &std::io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Writes version `number` of the container in `dir` and commits it.
fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let staged = free_staged_name(dir, number)?;
    std::fs::create_dir_all(dir)?;
    // The OS enforces a fresh, empty staging folder: an occupied leftover
    // that slipped past must fail here, never be written into in place.
    std::fs::create_dir(&staged)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
    let manifest = manifest(name, display, &names);
    stage_kept(
        &staged, blobs, manifest.len(),
        |from, to| std::fs::hard_link(from, to), storage::disk_free,
    )?;
    for (i, (_, source)) in blobs.iter().enumerate() {
        if let Source::Data(data) = source {
            write(staged.join(i.to_string()), data)?;
            step();
        }
    }
    write(staged.join(BLOB_COUNT), &(names.len() as u32).to_le_bytes())?;
    write(staged.join(MANIFEST), &manifest)?;
    step();
    rename_with_retry(&staged, &dir.join(format!("v{number}")), |from, to| {
        std::fs::rename(from, to)
    })?;
    step();
    Ok(())
}

#[cfg(test)]
#[test]
fn save_copy_fallback_checks_all_unlinked_blobs_before_writing() {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-save-copy-{}-{unique}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let old = root.join("old");
    std::fs::write(&old, b"keep").unwrap();
    let blobs = [
        ("new", Source::Data(b"123")),
        ("first copy", Source::Kept(old.clone())),
        ("linked", Source::Kept(old.clone())),
        ("second copy", Source::Kept(old.clone())),
    ];
    let manifest_len = manifest("slot", "", &["new", "first copy", "linked", "second copy"]).len();
    let link = |_: &Path, to: &Path| {
        if to.ends_with("2") {
            // Stand in for a directory entry that needs no new blob data.
            std::fs::File::create_new(to).map(drop)
        } else {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    };
    // The manifest, four-byte blob count, three new bytes and two copies need room.
    // The successful link costs no additional blob data.
    let needed = manifest_len as u64 + 4 + 3 + 4 + 4;
    let staged = root.join("too-small");
    std::fs::create_dir(&staged).unwrap();
    let error = stage_kept(&staged, &blobs, manifest_len, link, |_| Some(needed - 1)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    assert!(!staged.join("1").exists() && !staged.join("3").exists());
    assert_eq!(std::fs::read(&old).unwrap(), b"keep");

    let staged = root.join("fits");
    std::fs::create_dir(&staged).unwrap();
    stage_kept(&staged, &blobs, manifest_len, link, |_| Some(needed)).unwrap();
    assert_eq!(std::fs::metadata(staged.join("2")).unwrap().len(), 0);
    for i in [1, 3] {
        assert_eq!(std::fs::read(staged.join(i.to_string())).unwrap(), b"keep");
    }

    let staged = root.join("other-volume");
    std::fs::create_dir(&staged).unwrap();
    // Across volumes all three kept blobs need copies. Only the destination is short.
    let error = stage_kept(&staged, &blobs, manifest_len,
        |_, _| Err(std::io::ErrorKind::CrossesDevices.into()),
        |dir| Some(if dir == staged { needed } else { u64::MAX }),
    ).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    assert!(std::fs::read_dir(&staged).unwrap().next().is_none());
    let error = stage_kept(&staged, &blobs, manifest_len,
        |_, _| Err(std::io::ErrorKind::CrossesDevices.into()), |_| None,
    ).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    assert!(std::fs::read_dir(&staged).unwrap().next().is_none());
    assert_eq!(std::fs::read(&old).unwrap(), b"keep");
    std::fs::remove_dir_all(root).unwrap();
}

/// The committing rename is retried while a watcher holds the staged
/// directory, and the last error comes back once the wait is over.
/// Windows only: off Windows no rename error is classified transient
/// (see `is_transient_rename_error`), which the next test pins. Every
/// case runs on a fake clock advanced only by the sleeps between
/// attempts, so attempt counts are exact however the test thread was
/// scheduled.
#[cfg(test)]
#[cfg(windows)]
#[test]
fn the_committing_rename_retries_transient_errors_until_it_succeeds() {
    use std::cell::Cell;
    let clock = Cell::new(Instant::now());
    let now = || clock.get();
    let mut sleep = |d: Duration| clock.set(clock.get() + d);
    let wait = Duration::from_secs(2);
    let delay = Duration::from_millis(10);

    // Access denied (5) refused twice, then the rename lands.
    let mut calls = 0;
    rename_retry_clocked(
        wait,
        delay,
        || {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                Ok(())
            }
        },
        now,
        &mut sleep,
    )
    .unwrap();
    assert_eq!(calls, 3);

    // A permanent error (here: not found) is not retried — the save
    // fails at once instead of stalling every other save behind the lock.
    let mut calls = 0;
    let error = rename_retry_clocked(
        wait,
        delay,
        || {
            calls += 1;
            Err::<(), std::io::Error>(std::io::ErrorKind::NotFound.into())
        },
        now,
        &mut sleep,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(calls, 1);

    // A kind-only permission error carries no raw OS code, so it is not
    // one of the transient Windows numbers and fails at once too.
    let mut calls = 0;
    let error = rename_retry_clocked(
        wait,
        delay,
        || {
            calls += 1;
            Err::<(), std::io::Error>(std::io::ErrorKind::PermissionDenied.into())
        },
        now,
        &mut sleep,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(calls, 1);

    // Raw OS codes: sharing violation (32) and lock violation (33)
    // retry; already-exists (183) does not.
    for raw in [32, 33] {
        let mut calls = 0;
        rename_retry_clocked(
            wait,
            delay,
            || {
                calls += 1;
                if calls < 3 {
                    Err(std::io::Error::from_raw_os_error(raw))
                } else {
                    Ok(())
                }
            },
            now,
            &mut sleep,
        )
        .unwrap();
        assert_eq!(calls, 3, "raw {raw} should be retried");
    }
    let mut calls = 0;
    let error = rename_retry_clocked(
        wait,
        delay,
        || {
            calls += 1;
            Err::<(), std::io::Error>(std::io::Error::from_raw_os_error(183))
        },
        now,
        &mut sleep,
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.raw_os_error(), Some(183));

    // A zero delay waits out the deadline instead of spinning: the
    // attempt at elapsed 0 sleeps the rest of the wait, and the next
    // attempt's error comes back.
    let mut calls = 0;
    let error = rename_retry_clocked(
        Duration::from_millis(25),
        Duration::ZERO,
        || {
            calls += 1;
            Err::<(), std::io::Error>(std::io::Error::from_raw_os_error(5))
        },
        now,
        &mut sleep,
    )
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(5));
    assert_eq!(calls, 2);

    // Through the real rename: refused twice, then the staged folder lands.
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-save-rename-{}-{unique}", std::process::id()));
    let staged = root.join("v1.new");
    let target = root.join("v1");
    std::fs::create_dir_all(&staged).unwrap();
    let mut calls = 0;
    rename_retry_clocked(
        wait,
        delay,
        || {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                std::fs::rename(&staged, &target)
            }
        },
        now,
        &mut sleep,
    )
    .unwrap();
    assert_eq!(calls, 3);
    assert!(root.join("v1").is_dir());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
#[cfg(windows)]
#[test]
fn committing_rename_retries_a_real_windows_share_violation() {
    use std::cell::Cell;
    use std::os::windows::fs::OpenOptionsExt as _;

    if larp_core::wine::on_wine() {
        eprintln!("skipped: a held handle does not block a directory rename under Wine");
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("larp-save-real-rename-{}-{unique}", std::process::id()));
    let staged = root.join("v2.new");
    let target = root.join("v2");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("manifest"), b"new save").unwrap();

    // A real Windows handle without FILE_SHARE_DELETE makes the directory
    // rename fail with a sharing/access denial until the handle is released.
    let mut held = Some(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(staged.join("manifest"))
            .unwrap(),
    );
    let clock = Cell::new(Instant::now());
    let mut calls = 0;
    let mut first_error = None;
    rename_retry_clocked(
        Duration::from_secs(2),
        Duration::from_millis(10),
        || {
            calls += 1;
            let result = std::fs::rename(&staged, &target);
            if calls == 1 {
                first_error = result.as_ref().err().and_then(std::io::Error::raw_os_error);
            }
            result
        },
        || clock.get(),
        |delay| {
            clock.set(clock.get() + delay);
            drop(held.take());
        },
    )
    .unwrap();

    assert_eq!(
        calls, 2,
        "the first rename must fail while the handle is held"
    );
    assert!(
        matches!(first_error, Some(5 | 32 | 33)),
        "unexpected Windows lock error: {first_error:?}"
    );
    assert_eq!(std::fs::read(target.join("manifest")).unwrap(), b"new save");
    assert!(!staged.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
#[cfg(windows)]
#[test]
fn timed_out_real_windows_rename_keeps_the_last_good_save_readable() {
    use std::cell::Cell;
    use std::os::windows::fs::OpenOptionsExt as _;

    if larp_core::wine::on_wine() {
        eprintln!("skipped: a held handle does not block a directory rename under Wine");
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("larp-save-timeout-{}-{unique}", std::process::id()));
    let previous = root.join("v1");
    let staged = root.join("v2.new");
    let target = root.join("v2");
    std::fs::create_dir_all(&previous).unwrap();
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(previous.join("manifest"), b"last good").unwrap();
    std::fs::write(staged.join("manifest"), b"new save").unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(staged.join("manifest"))
        .unwrap();

    let clock = Cell::new(Instant::now());
    let mut calls = 0;
    let error = rename_retry_clocked(
        Duration::from_millis(25),
        Duration::from_millis(10),
        || {
            calls += 1;
            std::fs::rename(&staged, &target)
        },
        || clock.get(),
        |delay| clock.set(clock.get() + delay),
    )
    .unwrap_err();
    drop(held);

    assert!(calls > 1, "a real sharing violation must be retried");
    assert!(
        is_transient_rename_error(&error),
        "unexpected Windows lock error: {:?}",
        error.raw_os_error()
    );
    assert_eq!(
        std::fs::read(previous.join("manifest")).unwrap(),
        b"last good"
    );
    assert_eq!(std::fs::read(staged.join("manifest")).unwrap(), b"new save");
    assert!(!target.exists());
    std::fs::remove_dir_all(root).unwrap();
}
/// Expiry is decided on the injected clock alone: attempts at elapsed
/// 0 and 10 ms sleep under the 25 ms wait, the attempt at elapsed 25 ms
/// returns the last error -- three calls however the test thread was
/// scheduled (the wall-clock version of this case could read expiry
/// after a single call if the worker was descheduled first).
#[cfg(test)]
#[cfg(windows)]
#[test]
fn rename_retry_expiry_follows_the_injected_clock() {
    use std::cell::Cell;
    let clock = Cell::new(Instant::now());
    let mut calls = 0;
    let error = rename_retry_clocked(
        Duration::from_millis(25),
        Duration::from_millis(10),
        || {
            calls += 1;
            Err::<(), std::io::Error>(std::io::Error::from_raw_os_error(5))
        },
        || clock.get(),
        |d| clock.set(clock.get() + d),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(calls, 3);
}

/// Off Windows nothing is transient: the Windows numbers 5/32/33 are
/// unrelated errno values there (EIO/EPIPE/EDOM), and a permission
/// failure is permanent, so every refused rename fails at once.
#[cfg(test)]
#[cfg(not(windows))]
#[test]
fn rename_errors_are_never_retried_off_windows() {
    for error in [
        std::io::ErrorKind::PermissionDenied.into(),
        std::io::Error::from_raw_os_error(5),
        std::io::Error::from_raw_os_error(32),
        std::io::Error::from_raw_os_error(33),
    ] {
        let raw = error.raw_os_error();
        let kind = error.kind();
        let mut calls = 0;
        let got = rename_retry(Duration::from_secs(2), Duration::from_millis(10), || {
            calls += 1;
            Err::<(), std::io::Error>(match raw {
                Some(code) => std::io::Error::from_raw_os_error(code),
                None => std::io::Error::from(kind),
            })
        })
        .unwrap_err();
        assert_eq!(calls, 1, "raw {raw:?} must not be retried off Windows");
        assert_eq!(got.raw_os_error(), raw);
        assert_eq!(got.kind(), kind);
    }
}

/// The containers under a provider's root, by exact name; containers in
/// the old one-file-per-blob layout are converted first.
fn containers(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if !path.is_dir() {
            continue;
        }
        if file.ends_with(".gone") {
            let _ = std::fs::remove_dir_all(&path);
        } else if file.contains('~') {
            if let Ok(Some(v)) = current(&path) {
                out.push((v.name, path));
            }
        } else if let Some(name) = decode(&file)
            && let Some(dir) = migrate(root, &name, &path)
        {
            out.push((name, dir));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Moves a container of the old layout (blob files named by encoded name,
/// a `.display` file) into a committed version, then removes it.
fn migrate(root: &Path, name: &str, old: &Path) -> Option<PathBuf> {
    let dir = container_dir(root, name);
    let done = current_named(&dir, name).ok()?.is_some(); // a crash after the commit
    if !done {
        // Every blob is read or nothing is moved: a blob left out here would
        // be deleted with the old folder below, now or at a later open. What
        // cannot be read now (another program holds it) stays where it is.
        let refused = |what: &Path, e: std::io::Error| -> Option<PathBuf> {
            tracing::warn!(
                container = name,
                file = %what.display(),
                %e,
                "game save: not moved to the versioned layout yet"
            );
            None
        };
        let display = match std::fs::read_to_string(old.join(".display")) {
            Ok(display) => display,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return refused(&old.join(".display"), e),
        };
        let mut blobs: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in std::fs::read_dir(old).ok()? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return refused(old, e),
            };
            let Some(blob) = entry.file_name().to_str().and_then(decode) else { continue };
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            match std::fs::read(entry.path()) {
                Ok(data) => blobs.push((blob, data)),
                Err(e) => return refused(&entry.path(), e),
            }
        }
        blobs.sort();
        let sources: Vec<_> = blobs
            .iter()
            .map(|(n, d)| (n.as_str(), Source::Data(d)))
            .collect();
        if let Err(e) = commit(&dir, 1, name, &display, &sources) {
            // Not the `game save dir=` failure marker: a failed migration
            // leaves the old layout intact for the next open, and no
            // title save was attempted. The marker is reserved for
            // title-initiated commit failures (see `submit`).
            tracing::warn!(
                dir = %dir.display(),
                error = %e,
                "game save: old-layout migration failed, will retry on next open"
            );
            return None;
        }
    }
    std::fs::remove_dir_all(old).ok()?;
    tracing::debug!(container = name, "game save: moved to the versioned layout");
    Some(dir)
}

fn used_bytes(root: &Path) -> u64 {
    containers(root)
        .iter()
        .filter_map(|(name, dir)| current_named(dir, name).ok().flatten())
        .map(|v| v.sizes().iter().map(|(_, size)| size).sum::<u64>())
        .sum()
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    /// Blob writes (`Some`) and deletions (`None`), in order.
    changes: Vec<(String, Option<Vec<u8>>)>,
}

/// A handle we gave out.
fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: as in `get`; closing ends the handle.
        drop(unsafe { Box::from_raw(handle) });
    }
}

impl Provider {
    /// The provider for the only user and `config` (the service
    /// configuration id), under `saves`. An empty id names no
    /// configuration, like none: as a folder name it would be the user's
    /// folder itself, where the other configurations' folders are.
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves
            .join(format!("{:016X}", xuser::XUID))
            .join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|_| NO_ACCESS)?;
        let _saves = saves_lock();
        containers(&root); // converts old containers now
        Ok(Provider { root })
    }

    fn remaining(&self) -> u64 {
        let _saves = saves_lock();
        remaining(&self.root)
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

/// Quota left under a provider's root, or less if the host disk is fuller.
fn remaining(root: &Path) -> u64 {
    QUOTA
        .saturating_sub(used_bytes(root))
        .min(storage::disk_free(root).unwrap_or(0))
}

/// Why an update writing `written` bytes, `replaced` of them over blobs it
/// replaces, does not fit: past the per-user quota (`used` bytes kept), or
/// past the host disk's `free` bytes, which is not the user's quota (the
/// new version is written before the old one goes, so nothing it replaces
/// counts there).
fn no_room(written: u64, replaced: u64, used: u64, free: u64) -> Option<HRESULT> {
    if written > QUOTA.saturating_sub(used) + replaced {
        Some(QUOTA_EXCEEDED)
    } else if written > free {
        Some(OUT_OF_LOCAL_STORAGE)
    } else {
        None
    }
}

/// The failure marker external watchers (a benchmark harness) key on:
/// every title-initiated submit failure logs it exactly once here, so
/// its absence is meaningful. Migration failures deliberately do not
/// (see `migrate`).
fn log_save_failed(dir: &Path, reason: &str) {
    tracing::error!(dir = %dir.display(), "game save: save failed: {reason}");
}

/// The HRESULT for an I/O failure, without logging it: paths that already
/// logged through [`log_save_failed`] return this instead of [`io_error`],
/// so one failure makes one log line, not two.
fn io_hresult(e: &std::io::Error) -> HRESULT {
    if e.kind() == std::io::ErrorKind::StorageFull {
        OUT_OF_LOCAL_STORAGE
    } else {
        NO_ACCESS
    }
}

fn io_error(dir: &Path, e: &std::io::Error) -> HRESULT {
    tracing::warn!(dir = %dir.display(), %e, "game save: failed");
    io_hresult(e)
}

impl Update {
    /// Applies the update as one new version of the container.
    fn submit(&self) -> HRESULT {
        let _saves = saves_lock();
        let current = match current(&self.dir) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log_save_failed(&self.dir, &e.to_string());
                return io_hresult(&e);
            }
        };
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            // Another container's name hashes alike: never mix the two.
            log_save_failed(&self.dir, "another container's name hashes alike");
            return NO_ACCESS;
        }
        // The blobs after the update: name → new data or the kept file.
        let mut blobs: Vec<(&str, Source<'_>)> = current
            .iter()
            .flat_map(|v| {
                let kept = v.blobs.iter().enumerate();
                kept.map(|(i, n)| (n.as_str(), Source::Kept(v.blob(i))))
            })
            .collect();
        for (name, data) in &self.changes {
            blobs.retain(|(n, _)| n != name);
            if let Some(data) = data {
                blobs.push((name, Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written: usize = blobs
            .iter()
            .map(|(_, s)| match s {
                Source::Data(d) => d.len(),
                Source::Kept(_) => 0,
            })
            .sum();
        if written > MAX_UPDATE {
            log_save_failed(&self.dir, "update too big");
            return UPDATE_TOO_BIG;
        }
        let replaced: u64 = current.as_ref().map_or(0, |v| {
            let sizes = v.sizes();
            let changed = sizes.iter().filter(|(n, _)| self.changes.iter().any(|(c, _)| c == n));
            changed.map(|(_, size)| size).sum()
        });
        let root = self.dir.parent().unwrap_or(&self.dir);
        let free = storage::disk_free(root).unwrap_or(0);
        let used = used_bytes(root);
        if let Some(hr) = no_room(written as u64, replaced, used, free) {
            let which = if hr == QUOTA_EXCEEDED { "quota" } else { "disk" };
            log_save_failed(
                &self.dir,
                &format!(
                    "no room ({which}): writing {written} bytes over {replaced} replaced, {used} bytes used, {free} bytes free"
                ),
            );
            return hr;
        }
        let display = self.display.as_deref();
        let display = display.or(current.as_ref().map(|v| v.display.as_str()));
        let Some(number) = current.as_ref().map_or(Some(1), |v| v.highest.checked_add(1)) else {
            log_save_failed(&self.dir, "version number overflow");
            return NO_ACCESS;
        };
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            // The marker contract lives on `log_save_failed`.
            log_save_failed(&self.dir, &e.to_string());
            return io_hresult(&e);
        }
        // A game save committed: the weather fix counts them (`crate::weather`).
        crate::weather::saved(&self.name);
        // The old version is garbage now; a crash here leaves it for later.
        if let Some(old) = &current {
            let _ = std::fs::remove_dir_all(&old.dir);
            step();
        }
        S_OK
    }
}

#[cfg(all(test, windows))]
#[test]
fn commit_fails_without_touching_the_last_good_save_when_every_staging_name_is_blocked() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-save-staged-blocked-{}-{unique}", std::process::id()));
    let dir = container_dir(&root, "test");
    commit(&dir, 1, "test", "", &[("checkpoint", Source::Data(b"last good"))]).unwrap();
    // Block every spare staging name for v2 with a file held open without
    // sharing, as a scanner or backup tool may hold a leftover, and with
    // v2.new/0 hard-linked to the committed v1/0: writing into that
    // leftover (the old fallback) would truncate the last good save
    // through the link, by copy for a kept slot and by create for a
    // modified one.
    let mut held = Vec::new();
    for k in 0..SPARE_STAGED_NAMES {
        let cand = staged_candidate(&dir, 2, k);
        std::fs::create_dir_all(&cand).unwrap();
        let f = std::fs::write(cand.join("held"), b"held").map(|()| {
            std::fs::OpenOptions::new().read(true).share_mode(0).open(cand.join("held")).unwrap()
        });
        held.push(f);
    }
    std::fs::hard_link(dir.join("v1/0"), dir.join("v2.new/0")).unwrap();
    let kept = commit(&dir, 2, "test", "", &[("checkpoint", Source::Kept(dir.join("v1/0")))]);
    let modified = commit(&dir, 2, "test", "", &[("checkpoint", Source::Data(b"overwritten"))]);
    drop(held);
    assert!(kept.is_err(), "kept commit unexpectedly succeeded");
    assert!(modified.is_err(), "modified commit unexpectedly succeeded");
    assert_eq!(std::fs::read(dir.join("v1/0")).unwrap(), b"last good");

    // Once one blocked staging slot is released, a retry must succeed
    // without modifying the previous committed version.
    let retry_slot = staged_candidate(&dir, 2, SPARE_STAGED_NAMES - 1);
    std::fs::remove_dir_all(&retry_slot).unwrap();
    commit(
        &dir,
        2,
        "test",
        "",
        &[("checkpoint", Source::Kept(dir.join("v1/0")))],
    )
    .unwrap();
    assert_eq!(std::fs::read(dir.join("v1/0")).unwrap(), b"last good");
    assert_eq!(std::fs::read(dir.join("v2/0")).unwrap(), b"last good");

    // The failed first attempt's held leftover is swept once it is free;
    // current() also prunes v1 now that v2 is the newest complete version.
    current(&dir).unwrap();
    assert!(!staged_candidate(&dir, 2, 0).exists());

    commit(
        &dir,
        3,
        "test",
        "",
        &[("checkpoint", Source::Data(b"retried save"))],
    )
    .unwrap();
    assert_eq!(std::fs::read(dir.join("v2/0")).unwrap(), b"last good");
    assert_eq!(std::fs::read(dir.join("v3/0")).unwrap(), b"retried save");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(test)]
#[test]
fn a_bad_newer_version_does_not_displace_the_last_complete_save() {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-recover-{}-{unique}", std::process::id()));
    let dir = container_dir(&root, "test");
    commit(&dir, 1, "test", "", &[("checkpoint", Source::Data(b"last good"))]).unwrap();
    std::fs::create_dir(dir.join("v2")).unwrap();
    std::fs::write(dir.join("v2/manifest"), b"torn").unwrap();
    std::fs::create_dir(dir.join("v3")).unwrap();
    std::fs::write(dir.join("v3/manifest"), manifest("test", "", &["missing"])).unwrap();
    commit(&dir, 4, "another slot", "", &[("checkpoint", Source::Data(b"wrong slot"))]).unwrap();
    std::fs::create_dir(dir.join("v09")).unwrap();
    let c = Container { dir: dir.clone(), name: "test".into() };
    assert_eq!(read(&c, None).unwrap()[0].1, b"last good");
    let update = Update { dir: dir.clone(), name: "test".into(), display: None,
        changes: vec![("checkpoint".into(), Some(b"next".to_vec()))] };
    assert_eq!(update.submit(), S_OK);
    assert!(dir.join("v5/manifest").is_file());
    assert_eq!(read(&c, None).unwrap()[0].1, b"next");
    assert!(dir.join("v09").is_dir());
    std::fs::remove_dir_all(root).unwrap();
}

/// A newer version whose manifest lost its tail (#5210) does not displace
/// the last complete save. Cut at a string boundary, the manifest still
/// parses, with fewer blob names (or none) whose files the version holds,
/// and before the count it was read as the whole save, pruning the older one.
#[cfg(test)]
#[test]
fn a_newer_version_with_a_torn_manifest_does_not_displace_the_last_complete_save() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("larp-torn-{}-{unique}", std::process::id()));
    let full = manifest("slot", "Slot", &["a", "b", "c"]);
    let mut displaced = Vec::new();
    for cut in 0..full.len() {
        let root = base.join(cut.to_string());
        let dir = container_dir(&root, "slot");
        let old = [
            ("a", Source::Data(b"old a")),
            ("b", Source::Data(b"old b")),
            ("c", Source::Data(b"old c")),
        ];
        commit(&dir, 1, "slot", "Slot", &old).unwrap();
        let new = [
            ("a", Source::Data(b"new a")),
            ("b", Source::Data(b"new b")),
            ("c", Source::Data(b"new c")),
        ];
        commit(&dir, 2, "slot", "Slot", &new).unwrap();
        std::fs::write(dir.join("v2").join(MANIFEST), &full[..cut]).unwrap();
        let c = Container {
            dir: dir.clone(),
            name: "slot".into(),
        };
        let read = read(&c, None);
        if !dir.join("v1").is_dir()
            || read
                .as_ref()
                .map_or(true, |b| b.len() != 3 || b[0].1 != b"old a")
        {
            displaced.push(cut);
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(
        displaced,
        [0_usize; 0],
        "cuts of {} bytes that displaced v1",
        full.len()
    );
}

/// The count sits beside the manifest, which keeps its bytes, so a build
/// without the count still reads the saves this one writes. A version from
/// before the count (no `blobs` file) and an empty save still load; a count
/// that does not match, or was itself cut short, is skipped.
#[cfg(test)]
#[test]
fn the_blob_count_keeps_old_and_empty_saves_readable() {
    assert_eq!(
        manifest("s", "", &["ab"]),
        b"\x01\0\0\0s\0\0\0\0\x02\0\0\0ab"
    );
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("larp-count-{}-{unique}", std::process::id()));
    let names = |dir: &Path, name: &str| {
        let c = Container {
            dir: dir.to_owned(),
            name: name.into(),
        };
        read(&c, None)
            .unwrap()
            .into_iter()
            .map(|(n, d)| (n, String::from_utf8(d).unwrap()))
            .collect::<Vec<_>>()
    };

    // Written before the count.
    let dir = container_dir(&root, "old");
    commit(&dir, 1, "old", "", &[("a", Source::Data(b"kept"))]).unwrap();
    assert_eq!(
        std::fs::read(dir.join("v1").join(BLOB_COUNT)).unwrap(),
        1_u32.to_le_bytes()
    );
    std::fs::remove_file(dir.join("v1").join(BLOB_COUNT)).unwrap();
    assert_eq!(names(&dir, "old"), [("a".to_owned(), "kept".to_owned())]);

    // An empty save is a whole one.
    let dir = container_dir(&root, "empty");
    commit(&dir, 1, "empty", "", &[("a", Source::Data(b"first"))]).unwrap();
    commit(&dir, 2, "empty", "", &[]).unwrap();
    assert!(names(&dir, "empty").is_empty());
    assert!(!dir.join("v1").exists());

    // A count that does not match the manifest, or is cut short.
    for count in [&2_u32.to_le_bytes()[..], &[1, 0][..], &[][..]] {
        let dir = container_dir(&root.join(count.len().to_string()), "bad");
        commit(&dir, 1, "bad", "", &[("a", Source::Data(b"good"))]).unwrap();
        commit(&dir, 2, "bad", "", &[("a", Source::Data(b"newer"))]).unwrap();
        std::fs::write(dir.join("v2").join(BLOB_COUNT), count).unwrap();
        assert_eq!(
            names(&dir, "bad"),
            [("a".to_owned(), "good".to_owned())],
            "count {count:?}"
        );
        assert!(dir.join("v1").is_dir());
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// A blob of the old layout that cannot be read now (another program
/// holds it open) stops the move: the old folder stays as it is, and the
/// move is made whole at a later open. Before, the blob was left out of the
/// new version, and the next open deleted the old folder with it.
#[cfg(all(test, windows))]
#[test]
fn a_blob_that_cannot_be_read_is_not_lost_when_the_old_layout_is_moved() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-migrate-{}-{unique}", std::process::id()));
    let old = root.join(file_name("slot"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"first").unwrap();
    std::fs::write(old.join(file_name("b")), b"second").unwrap();
    std::fs::write(old.join(".display"), b"Slot").unwrap();
    {
        // Open with no sharing, as a scanner or a backup tool may hold it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(old.join(file_name("b")));
        let _held = held.unwrap();
        let _ = migrate(&root, "slot", &old);
    }
    let found = containers(&root);
    let c = Container { dir: container_dir(&root, "slot"), name: "slot".into() };
    let blobs = read(&c, None);
    let _ = std::fs::remove_dir_all(&root);
    let blobs = blobs.expect("the container is there");
    let names: Vec<&str> = blobs.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(blobs[1].1, b"second");
    assert_eq!(found.len(), 1, "{found:?}");
}

/// If a crash happens after `migrate` commits `v1` to the new folder and before
/// it removes the old one, `containers` sees both folders on the next scan and
/// must still report the container once (not double-count it in `used_bytes` or
/// emit duplicate entries during enumeration).
#[cfg(test)]
#[test]
fn crash_after_migration_commit_does_not_duplicate_container() {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-mig-dedup-{}-{unique}", std::process::id()));
    let old = root.join(file_name("slot"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"data").unwrap();
    let dir = container_dir(&root, "slot");
    commit(&dir, 1, "slot", "", &[("a", Source::Data(b"data"))]).unwrap();

    let found = containers(&root);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0], ("slot".to_owned(), dir.clone()));
    assert!(!old.exists(), "old folder should be removed during recovery");

    // Re-create the crash-after-commit state to verify `used_bytes` does not double-count.
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"data").unwrap();
    let used = used_bytes(&root);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(used, 4);
}

/// Deletes a container: renamed away (one step), then removed.
fn delete(root: &Path, name: &str) -> HRESULT {
    let _saves = saves_lock();
    let dir = container_dir(root, name);
    match current_named(&dir, name) {
        Ok(Some(_)) => {}
        Ok(None) => return S_OK,
        Err(e) => return io_error(&dir, &e),
    }
    let gone = match free_gone_name(&dir) {
        Ok(gone) => gone,
        Err(e) => return io_error(&dir, &e),
    };
    step();
    match rename_with_retry(&dir, &gone, |from, to| std::fs::rename(from, to)) {
        Ok(()) => {}
        // Vanished between the existence check and the rename: the
        // delete already happened, which is the idempotent outcome
        // this path promises (see the `Ok(None)` arm above).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return io_error(&dir, &e),
    }
    step();
    let _ = std::fs::remove_dir_all(&gone);
    S_OK
}

/// Reads the named blobs (all of them for `None`) of a container.
fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&c.dir, &c.name)
        .map_err(|e| io_error(&c.dir, &e))?
        .ok_or(BLOB_NOT_FOUND)?;
    let names = names.unwrap_or_else(|| version.blobs.clone());
    names
        .into_iter()
        .map(|name| {
            let i = version.blobs.iter().position(|b| *b == name).ok_or(BLOB_NOT_FOUND)?;
            let data = read_blob(&c.dir, &version.blob(i), &name)?;
            Ok((name, data))
        })
        .collect()
}

/// Reads one blob file. The API's size field is a `u32`, so a blob past
/// `u32::MAX` is refused from its metadata, before anything is allocated.
fn read_blob(dir: &Path, file: &Path, name: &str) -> Result<Vec<u8>, HRESULT> {
    let mut file = std::fs::File::open(file).map_err(|e| io_error(dir, &e))?;
    let len = file.metadata().map_err(|e| io_error(dir, &e))?.len();
    if reportable_size(len).is_none() {
        tracing::warn!(
            dir = %dir.display(),
            blob = name,
            len,
            "game save: blob too large to read"
        );
        return Err(NO_ACCESS);
    }
    let mut data = Vec::with_capacity(len as usize);
    std::io::Read::read_to_end(&mut file, &mut data).map_err(|e| io_error(dir, &e))?;
    Ok(data)
}

/// One blob as the public API lays it out: name, size, data.
const BLOB: usize = 24;

/// Blobs laid out as the title reads them: the blob array, then each name
/// (NUL-terminated) and its data, with pointers `base` plus offset.
/// The size field is checked, never cast: a blob past `u32::MAX` is an
/// error (`read` already refuses those, so this is the final invariant).
fn layout(blobs: &[(String, Vec<u8>)], base: usize) -> Result<Vec<u8>, HRESULT> {
    let mut out = vec![0u8; blobs.len() * BLOB];
    for (i, (name, data)) in blobs.iter().enumerate() {
        let name_at = base + out.len();
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        let data_at = base + out.len();
        out.extend_from_slice(data);
        let size = reportable_size(data.len() as u64).ok_or(NO_ACCESS)?;
        let entry = &mut out[i * BLOB..(i + 1) * BLOB];
        entry[..8].copy_from_slice(&name_at.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[16..].copy_from_slice(&data_at.to_le_bytes());
    }
    Ok(out)
}

/// The names a title passes (`count` strings, or all blobs if null).
fn names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() {
        return None;
    }
    // SAFETY: the title passes `count` strings.
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    Some(names.iter().map(|&n| text(n).unwrap_or_default()).collect())
}

type This = *const Object;
type ContainerCallback = extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
pub struct ContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: i64,
    pub needs_sync: bool,
}

#[repr(C)]
pub struct BlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

/// Calls `callback` with the information of each container that passes
/// `keep` until it returns false; never under our lock (it may call us).
fn report(root: &Path, keep: impl Fn(&str) -> bool, context: *mut c_void, callback: ContainerCallback) {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let _saves = saves_lock();
        containers(root)
            .into_iter()
            .filter(|(name, _)| keep(name))
            .filter_map(|(name, dir)| current_named(&dir, &name).ok().flatten())
            .map(|v| {
                let modified = std::fs::metadata(v.dir.join(MANIFEST))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                let size = v.sizes().iter().map(|(_, s)| s).sum();
                let count = v.blobs.len() as u32;
                (cstring(&v.name), cstring(&v.display), count, size, modified)
            })
            .collect()
    };
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !callback(&info, context) {
            break;
        }
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let saves = runtime::title().saves();
    let result = if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Err(NO_ACCESS)
    } else {
        Provider::open(&saves, text(config).as_deref()).map(|p| xasync::bytes(give(p)))
    };
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .map(|p| xasync::bytes(p.remaining() as i64));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    xasync::finished(block, (&raw const DELETE).cast(), hr)
}
extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast())
}

/// Reports the container if it exists; a missing one is no error, the
/// callback just does not run.
extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    report(&p.root, |n| n == name, context, callback);
    S_OK
}

extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    report(&p.root, |_| true, context, callback);
    S_OK
}

/// The container exists once an update to it is submitted.
extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

/// The size `enumerate_blobs` may report: the API's field is a `u32`, so a
/// larger blob has no honest size and is left out rather than wrapped.
fn reportable_size(size: u64) -> Option<u32> {
    u32::try_from(size).ok()
}

extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let blobs = {
        let _saves = saves_lock();
        let version = current_named(&c.dir, &c.name).ok().flatten();
        version.map(|v| v.sizes()).unwrap_or_default()
    };
    for (name, size) in blobs.into_iter().filter(|(n, _)| n.starts_with(&prefix)) {
        let Some(size) = reportable_size(size) else {
            tracing::warn!(
                container = &c.name,
                blob = &name,
                size,
                "game save: blob too large to report, skipped"
            );
            continue;
        };
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    let bytes = match layout(&blobs, out as usize) {
        Ok(bytes) => bytes,
        Err(hr) => return hr,
    };
    if out.is_null() || size < bytes.len() {
        return BUFFER_TOO_SMALL;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    put(count, blobs.len() as u32)
}

/// Read at once; the result holds the layout with pointers relative to the
/// title's buffer, fixed up when the title takes it.
extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => read(c, names(blob_names, count)).and_then(|blobs| layout(&blobs, 0)),
        None => Err(E_INVALIDARG),
    };
    xasync::finished_with(block, (&raw const READ).cast(), result)
}
extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    // The documented error for a small buffer; the result stays for a
    // retry with a larger one.
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Update,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        }),
    )
}
extern "system" fn close_update(_: This, update: *mut Update) {
    take(update);
}

extern "system" fn write_blob(
    _: This,
    update: *mut Update,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        // SAFETY: the title passes `size` bytes.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    update.changes.push((name, Some(data)));
    S_OK
}

extern "system" fn delete_blob(_: This, update: *mut Update, name: *const c_char) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            update.changes.push((name, None));
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

extern "system" fn submit_async(_: This, update: *const Update, block: *mut AsyncBlock) -> HRESULT {
    let hr = get(update).map_or(E_INVALIDARG, Update::submit);
    xasync::finished(block, (&raw const SUBMIT).cast(), hr)
}
extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast())
}

static VTABLE: Methods<30> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),         // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing::<7> as *const (),         // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing::<10> as *const (),        // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing::<15> as *const (),        // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing::<18> as *const (),        // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing::<27> as *const (),        // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

/// A process killed in the middle of a save leaves the old container or
/// the new one, whole. The test runs the save in a child process (this test
/// binary, `crash_child`) that stops for good at the n-th step ([`step`]),
/// for every n until the save finishes, and reads what is left.
/// (Ported from VIctory, GPL-3.0-or-later.)
#[cfg(test)]
mod crash_tests {
    use std::io::BufRead as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static STEPS: AtomicU32 = AtomicU32::new(0);

    /// In a child process of the crash test, stops for good at the step
    /// `XGAMESAVE_TEST_STOP` names and says so.
    pub(super) fn crash_point() {
        let Ok(stop) = std::env::var("XGAMESAVE_TEST_STOP") else {
            return;
        };
        if stop.parse() == Ok(STEPS.fetch_add(1, Ordering::SeqCst) + 1) {
            println!("STOPPED");
            let _ = std::io::stdout().flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }

    /// A folder of its own under the temp folder.
    fn scratch(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-save-{name}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn update(root: &Path, display: &str, changes: &[(&str, Option<&str>)]) -> HRESULT {
        Update {
            name: "Slot".into(),
            dir: container_dir(root, "Slot"),
            display: Some(display.into()),
            changes: changes
                .iter()
                .map(|(n, d)| (n.to_string(), d.map(|d| d.as_bytes().to_vec())))
                .collect(),
        }
        .submit()
    }

    /// The container `Slot`: display name and blobs.
    fn state(root: &Path) -> Option<(String, Vec<(String, String)>)> {
        let c = Provider { root: root.into() }.container("Slot");
        let display = current_named(&c.dir, "Slot").unwrap()?.display;
        let blobs = read(&c, None).unwrap();
        let text = |(n, d): (String, Vec<u8>)| (n, String::from_utf8(d).unwrap());
        Some((display, blobs.into_iter().map(text).collect()))
    }

    /// A `.gone` leftover another program still holds (open with no
    /// sharing) must not fail the delete: the container steps past it
    /// to the next spare name and is removed there; the held leftover
    /// stays for the containers sweep. On POSIX the held folder is
    /// unlinkable despite the open handle, so the delete simply reuses
    /// its name -- either way it succeeds and the container is gone.
    #[test]
    fn a_delete_whose_gone_folder_stays_held_does_not_fail() {
        let root = scratch("held-gone");
        assert_eq!(update(&root, "one", &[("a", Some("old a"))]), S_OK);
        let dir = container_dir(&root, "Slot");
        let gone = dir.with_extension("gone");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(gone.join("held"), b"stuck").unwrap();
        #[cfg(windows)]
        let _held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(gone.join("held"))
                .unwrap()
        };
        #[cfg(not(windows))]
        let _held: Option<()> = None;
        assert_eq!(delete(&root, "Slot"), S_OK);
        assert_eq!(state(&root), None);
        // On Windows the held leftover stepped past is still there;
        // POSIX unlinks it under the open handle, so the name is free.
        #[cfg(windows)]
        assert!(gone.exists(), "the held leftover is stepped past, not removed");
        drop(_held);
        // The containers sweep removes the leftover once released.
        containers(&root);
        assert!(!gone.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same blocker as a plain file at the `.gone` name: removing
    /// it as a directory fails, so the name must be stepped past (or
    /// the file removed) instead of failing every later delete.
    #[test]
    fn a_delete_whose_gone_name_is_a_file_does_not_fail() {
        let root = scratch("file-gone");
        assert_eq!(update(&root, "one", &[("a", Some("old a"))]), S_OK);
        let dir = container_dir(&root, "Slot");
        std::fs::write(dir.with_extension("gone"), b"stray").unwrap();
        assert_eq!(delete(&root, "Slot"), S_OK);
        assert_eq!(state(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A held `v<N>.new` leftover from a failed commit must not fail
    /// every later save: staging steps past the held name (as a held
    /// `.gone` leftover is stepped past), and once released the next
    /// save's sweep removes the leftover. On POSIX the held folder is
    /// unlinkable despite the open handle, so the plain name is reused
    /// -- either way the saves land.
    #[test]
    fn a_save_whose_staging_folder_stays_held_does_not_fail() {
        let root = scratch("held-staging");
        assert_eq!(update(&root, "one", &[("a", Some("old a"))]), S_OK);
        let dir = container_dir(&root, "Slot");
        // The next save stages v2; hold a leftover v2.new folder open.
        let staged = dir.join("v2.new");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("held"), b"stuck").unwrap();
        #[cfg(windows)]
        let _held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(staged.join("held"))
                .unwrap()
        };
        #[cfg(not(windows))]
        let _held: Option<()> = None;
        assert_eq!(update(&root, "two", &[("a", Some("new a"))]), S_OK);
        assert_eq!(state(&root).map(|(display, _)| display), Some("two".to_string()));
        drop(_held);
        // The sweep in `current` removes the leftover once released.
        assert_eq!(update(&root, "three", &[("a", Some("newer a"))]), S_OK);
        assert!(!staged.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn old_state() -> Option<(String, Vec<(String, String)>)> {
        Some(("one".into(), vec![
            ("a".into(), "old a".into()), ("b".into(), "old b".into()), ("d".into(), "kept".into()),
        ]))
    }

    /// Run by the crash test in a child process; does nothing otherwise.
    #[test]
    fn crash_child() {
        let (Ok(root), Ok(op)) = (std::env::var("XGAMESAVE_TEST_CHILD"), std::env::var("XGAMESAVE_TEST_OP")) else {
            return;
        };
        let root = PathBuf::from(root);
        let hr = if op == "update" {
            update(&root, "two", &[("a", Some("new a")), ("b", None), ("c", Some("new c"))])
        } else {
            delete(&root, "Slot")
        };
        assert_eq!(hr, S_OK);
        println!("FINISHED");
    }

    /// Kills a process in the middle of an update (and of a deletion) at
    /// every step: what is left is the whole old container or the whole
    /// new one.
    #[test]
    fn a_kill_at_any_step_leaves_old_or_new() {
        let new = Some(("two".into(), vec![
            ("a".into(), "new a".into()), ("c".into(), "new c".into()), ("d".into(), "kept".into()),
        ]));
        for (op, after) in [("update", new), ("delete", None)] {
            let mut seen = (0, 0);
            for stop in 1.. {
                assert!(stop < 100, "{op}: never finished");
                let root = scratch("crash");
                let initial = [("a", Some("old a")), ("b", Some("old b")), ("d", Some("kept"))];
                assert_eq!(update(&root, "one", &initial), S_OK);
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "modules::xgamesave::crash_tests::crash_child", "--nocapture"])
                    .args(["--test-threads=1"])
                    .env("XGAMESAVE_TEST_CHILD", &root)
                    .env("XGAMESAVE_TEST_OP", op)
                    .env("XGAMESAVE_TEST_STOP", stop.to_string())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = std::io::BufReader::new(child.stdout.take().unwrap());
                let mut finished = false;
                for line in out.lines() {
                    let line = line.unwrap();
                    if line.contains("STOPPED") {
                        break;
                    }
                    finished |= line.contains("FINISHED");
                }
                let _ = child.kill();
                child.wait().unwrap();
                let left = state(&root);
                let _ = std::fs::remove_dir_all(&root);
                if left == old_state() {
                    seen.0 += 1;
                } else {
                    assert_eq!(left, after, "{op}, killed at step {stop}");
                    seen.1 += 1;
                }
                if finished {
                    break;
                }
            }
            assert!(seen.0 > 0 && seen.1 > 1, "{op}: {seen:?}");
        }
    }

    /// A kept blob that cannot be hard-linked (NTFS allows 1024 links to a
    /// file) is copied into the new version with its exact bytes.
    #[cfg(windows)]
    #[test]
    fn a_kept_blob_past_the_link_limit_is_copied() {
        let root = scratch("links-root");
        let links = scratch("links");
        assert_eq!(update(&root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
        const NTFS: &str = "the temp folder must be on NTFS, which allows 1024 links to a file";
        let old_b = container_dir(&root, "Slot").join("v1").join("1");
        for i in 0..1023 {
            std::fs::hard_link(&old_b, links.join(i.to_string())).expect(NTFS);
        }
        // Under Wine the temp folder is on a Linux file system, which allows far
        // more links to a file. The blob never runs out of links there, so the
        // copy cannot be reached.
        let Err(full) = std::fs::hard_link(&old_b, links.join("full")) else {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&links);
            eprintln!("skipped: the temp folder allows more than 1024 links to a file");
            return;
        };
        assert_eq!(full.kind(), std::io::ErrorKind::TooManyLinks, "{NTFS}");

        assert_eq!(update(&root, "two", &[("a", Some("new a"))]), S_OK);

        let new = ("two".into(), vec![("a".into(), "new a".into()), ("b".into(), "old b".into())]);
        let left = state(&root);
        let old_gone = !old_b.exists();
        let kept = std::fs::read(links.join("0")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&links);
        assert_eq!(left, Some(new));
        assert!(old_gone);
        assert_eq!(kept, b"old b");
    }
}

/// A blob past `u32::MAX` has no honest size for the API's `u32` field:
/// it must be refused, not reported as a wrapped value. Before the fix the
/// inline `size as u32` reported 1 for 4 GiB plus 1 byte.
#[cfg(test)]
#[test]
fn oversized_blob_is_refused_not_wrapped() {
    assert_eq!(reportable_size(4_294_967_297), None);
    // The pre-fix `size as u32` reported this wrapped value.
    assert_eq!(4_294_967_297_u64 as u32, 1);
    assert_eq!(reportable_size(u32::MAX as u64), Some(u32::MAX));
    assert_eq!(reportable_size(16 * 1024 * 1024), Some(16 * 1024 * 1024));
}

/// The by-name read path (`read_blobs` and `read_async` both go through
/// `read_blob` then `layout`) refuses a blob past `u32::MAX` from its
/// metadata, before allocating. `set_len` extends the file without writing
/// any data, and the check fails before any byte is read. Before the fix the
/// file was read whole and `layout` wrote `len as u32`, which is 1 here.
#[cfg(test)]
#[test]
fn oversized_blob_read_is_refused_before_allocating() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-bigblob-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let big = dir.join("0");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(u64::from(u32::MAX) + 2).unwrap();
    drop(f);
    let small = dir.join("1");
    std::fs::write(&small, b"abc").unwrap();

    let refused = read_blob(&dir, &big, "big");
    let kept = read_blob(&dir, &small, "small");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(refused, Err(NO_ACCESS));
    assert_eq!(kept, Ok(b"abc".to_vec()));
}

/// `layout` writes the exact size for a blob that fits, and the checked
/// conversion it uses refuses what the old `as u32` cast wrapped.
#[cfg(test)]
#[test]
fn layout_writes_checked_size() {
    let out = layout(&[("a".to_string(), vec![7; 5])], 0).unwrap();
    assert_eq!(&out[8..12], &5u32.to_le_bytes());
    assert_eq!(reportable_size(u64::from(u32::MAX) + 2), None);
}
