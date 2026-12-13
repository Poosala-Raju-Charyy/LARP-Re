//! Every shader of the title's shader archive translated during the menu's
//! hold, by the pipeline workers, as part of the same queue the title is
//! held on (`pipeline::make`): each record of `shaders.rpf` the cache lacks
//! is translated, and for each pixel program no earlier run created, the
//! variant that takes the quad mask.
//!
//! The title creates most of its pipelines while it loads, and the list of
//! earlier runs (`pipeline::created`) names those: 19,061 distinct
//! containers in one player's list, all but 4 byte for byte records of
//! `shaders.rpf`, which holds 25,889. The rest it creates in play as areas
//! stream in, and their first translation held a draw for up to 20 s; a
//! pipeline made of shaders already translated did not hitch. Pipelines
//! themselves are not here: their state is only known when the title
//! creates them.
//!
//! In the hold, not beside play: a pass on threads of its own in play
//! contended with the title for memory and CPU (with the game held to
//! 8 GiB, p99 75 -> 232 ms). Here each record is one more job counted with
//! the queued pipelines, made by the same workers (their count capped by
//! installed RAM) once no pipeline is queued, so the hold and the
//! render-phase barrier wait for it as for them, and the progress across
//! the top counts it.
//!
//! The archive's table of contents is encrypted, its payloads are not: the
//! shader database lies in it as is, and its records are found by their
//! marker (`larp_game::sgd5`). The file is mapped, not read, so only the
//! records being translated are resident, and unmapped when the pass ends.
//! Heaviest first: the largest programs are those whose translation takes
//! seconds.
//!
//! A pass every record of which completed, with nothing to retry, leaves a
//! mark named by all a translation depends on (the translator's sources and
//! settings, the host's limits, this executable and the archive): the runs
//! after it, with nothing changed, do not queue it again.
//!
//! `LARP_SHADER_WARM=0` (or `off`) leaves the pass out.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use larp_game::sgd5;
use larp_shader::HwStage;

use crate::pipeline::Catalog;

/// The archive and the folder of the mark ([`use_archive`]).
static ARCHIVE: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// From the start on: the shaders of `archive` are translated in the menu's
/// hold, the mark of a finished pass kept in `marks`.
pub fn use_archive(archive: PathBuf, marks: PathBuf) {
    let _ = ARCHIVE.set((archive, marks));
}

/// `LARP_SHADER_WARM`: off only for `0` or `off`.
fn enabled() -> bool {
    enabled_from(std::env::var("LARP_SHADER_WARM").ok().as_deref())
}

fn enabled_from(value: Option<&str>) -> bool {
    !matches!(value.map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off"))
}

/// A pass ready to be handed to the workers ([`publish`]).
pub(crate) struct Pass {
    archive: Catalog,
    /// The records' offsets in the archive, heaviest first.
    order: Vec<usize>,
    /// The short hashes of the containers earlier runs created
    /// (`ListedRead::shader_shorts`): their quad mask variants are made at
    /// the start when a draw asked for one.
    listed: HashSet<u64>,
    mark: PathBuf,
    began: Instant,
    /// The next record to hand out.
    next: AtomicUsize,
    tally: Tally,
    failures: Mutex<Vec<String>>,
}

impl Pass {
    /// The records the workers are to translate.
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }
}

/// The pass, or `None` when it is off, done by an earlier run, or the
/// archive does not open or holds no record. Read on the thread that
/// queues the listed pipelines, before any of its records is counted.
pub(crate) fn prepare(listed: HashSet<u64>) -> Option<Pass> {
    let (archive_path, marks) = ARCHIVE.get()?;
    if !enabled() {
        tracing::info!("shader warm: off (LARP_SHADER_WARM=0)");
        return None;
    }
    let began = Instant::now();
    let mark = marks.join(format!("warm-{}.done", identity(archive_path).to_hex()));
    if mark.is_file() {
        tracing::info!("shader warm: done by an earlier run with this translator and archive");
        return None;
    }
    if let Err(e) = std::fs::create_dir_all(marks) {
        tracing::warn!(error = %e, "shader warm: no folder for its mark, the pass is left out");
        return None;
    }
    // Mapped whatever `LARP_CATALOG_MMAP` says: a copy would be the whole
    // archive. A failed mapping falls back to one.
    let archive = match Catalog::open_with(archive_path, true, |b| b.len() as u64) {
        Ok(c) if !c.is_missing() => c,
        Ok(_) => {
            tracing::info!(archive = %archive_path.display(), "shader warm: no archive, the pass is left out");
            return None;
        }
        Err(e) => {
            tracing::warn!(archive = %archive_path.display(), error = %e, "shader warm: the archive does not open");
            return None;
        }
    };
    if !archive.mapped() {
        tracing::warn!("shader warm: the archive could not be mapped, the pass is left out");
        return None;
    }
    let mut records: Vec<(usize, usize)> =
        sgd5::records(archive.bytes()).map(|r| (r.offset, r.packed_len())).collect();
    if records.is_empty() {
        tracing::warn!(archive = %archive_path.display(), "shader warm: no shader record in the archive");
        return None;
    }
    // Heaviest first: the packed size stands for the program's.
    records.sort_by_key(|&(_, len)| std::cmp::Reverse(len));
    let order = records.into_iter().map(|(offset, _)| offset).collect();
    Some(Pass {
        archive,
        order,
        listed,
        mark,
        began,
        next: AtomicUsize::new(0),
        tally: Tally::default(),
        failures: Mutex::new(Vec::new()),
    })
}

/// The pass the workers take records of ([`take`]); `None` once each was
/// handed out. The last job's drop unmaps the archive.
static PASS: Mutex<Option<Arc<Pass>>> = Mutex::new(None);

/// Hands `pass` to the workers. Its records must already be counted with
/// the queue's waiting ones (`pipeline::make`), under the queue's lock, so
/// that no worker can finish one before it is counted.
pub(crate) fn publish(pass: Pass) {
    tracing::info!(
        records = pass.len(),
        "shader warm: the archive's shaders are queued with the pipelines, the hold waits for them"
    );
    TOTAL.store(pass.len(), Ordering::Relaxed);
    *lock(&PASS) = Some(Arc::new(pass));
}

/// The records of the published pass, and how many of their jobs ended:
/// for the progress across the top (`pipeline::make`).
static TOTAL: AtomicUsize = AtomicUsize::new(0);
static ENDED: AtomicUsize = AtomicUsize::new(0);

/// `(ended, records)` of the pass ([`publish`]); `(0, 0)` without one.
pub(crate) fn progress() -> (u64, u64) {
    (ENDED.load(Ordering::Relaxed) as u64, TOTAL.load(Ordering::Relaxed) as u64)
}

/// One record for a worker, after every queued pipeline.
pub(crate) struct Job {
    pass: Arc<Pass>,
    index: usize,
}

/// The next record, if the pass has one left. Called under the queue's
/// lock: [`publish`] and this never take it the other way round.
pub(crate) fn take() -> Option<Job> {
    let mut slot = lock(&PASS);
    let pass = slot.as_ref()?;
    let index = pass.next.fetch_add(1, Ordering::Relaxed);
    if index >= pass.order.len() {
        // Each handed out: the jobs in hand keep the pass till they end.
        *slot = None;
        return None;
    }
    Some(Job { pass: pass.clone(), index })
}

impl Job {
    /// Translates the record. A panic is caught and counted: the job still
    /// ends, so the queue's count still falls ([`Tally::panicked`] holds
    /// the mark back). The job that completes the pass says so and leaves
    /// the mark when it is due ([`mark_due`]).
    pub(crate) fn run(self) {
        self.run_with(|pass, offset| match sgd5::record_at(pass.archive.bytes(), offset) {
            Some(r) => warm(&r, &pass.listed, &pass.tally, &pass.failures),
            None => {
                pass.tally.unsupported.fetch_add(1, Ordering::Relaxed);
                lock(&pass.failures).push(format!("@{offset:#x}: no record"));
            }
        });
    }

    /// [`Job::run`] with the work on the record at `offset` given: tests
    /// make it fail.
    fn run_with(self, work: impl FnOnce(&Pass, usize)) {
        let pass = &*self.pass;
        let offset = pass.order[self.index];
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(pass, offset)));
        if ran.is_err() {
            pass.tally.panicked.fetch_add(1, Ordering::Relaxed);
        }
        ENDED.fetch_add(1, Ordering::Relaxed);
        if pass.tally.completed.fetch_add(1, Ordering::AcqRel) + 1 == pass.order.len() {
            finish(pass);
        }
    }
}

/// What a pass counted. `unsupported`: the translator's own refusals, which
/// the title's use of the shader meets the same way. `retry`: failures of
/// the cache around a translation that works ([`Failure::Retry`]).
#[derive(Default)]
struct Tally {
    translated: AtomicUsize,
    cached: AtomicUsize,
    unsupported: AtomicUsize,
    quads: AtomicUsize,
    quads_unsupported: AtomicUsize,
    retry: AtomicUsize,
    /// Jobs whose translation panicked: not known to be done.
    panicked: AtomicUsize,
    /// Jobs that ran to their end, whatever came of them.
    completed: AtomicUsize,
}

/// Whether a pass leaves its mark: only when every record's job ran to its
/// end, none panicked, and nothing is to be retried. A pass whose workers
/// never took some records, or lost one, is not done.
fn mark_due(completed: usize, records: usize, retry: usize, panicked: usize) -> bool {
    records > 0 && completed == records && retry == 0 && panicked == 0
}

fn finish(pass: &Pass) {
    let get = |n: &AtomicUsize| n.load(Ordering::Relaxed);
    let t = &pass.tally;
    let (retry, panicked) = (get(&t.retry), get(&t.panicked));
    tracing::info!(
        records = pass.order.len(),
        translated = get(&t.translated),
        already_cached = get(&t.cached),
        unsupported = get(&t.unsupported),
        quad_mask_variants = get(&t.quads),
        quad_mask_unsupported = get(&t.quads_unsupported),
        retry,
        panicked,
        s = pass.began.elapsed().as_secs(),
        "shader warm: every shader of the archive is translated"
    );
    for f in lock(&pass.failures).iter().take(20) {
        tracing::debug!("shader warm: {f}");
    }
    if !mark_due(get(&t.completed), pass.order.len(), retry, panicked) {
        // A failure of the cache (a write, a full disk) or a panic, not the
        // translator's refusal: without a mark, the next run tries again.
        tracing::warn!(retry, panicked, "shader warm: not every shader is cached, the next run tries again");
        return;
    }
    if let Err(e) = std::fs::write(&pass.mark, b"") {
        tracing::warn!(error = %e, "shader warm: the mark of a finished pass is not written");
    }
}

/// Why a translation through the cache failed. The cache's error is text,
/// the same for the translator's refusal and its own I/O, so the
/// translator is asked again without the cache: a refusal again is the
/// shader's, a translation is the cache's failure.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The translator refuses the shader: deterministic, not retried.
    Unsupported,
    /// The translator makes it, the cache did not keep it: retried by a
    /// later pass.
    Retry,
}

fn classify<T, E>(direct: &Result<T, E>) -> Failure {
    if direct.is_ok() { Failure::Retry } else { Failure::Unsupported }
}

/// The first 8 bytes of a BLAKE3 digest, big-endian: the short hash the
/// list of earlier runs keys its containers by.
fn short(full: &blake3::Hash) -> u64 {
    let b = full.as_bytes();
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Translates one record unless the cache has it (the cache reads a hit
/// back, which costs little beside a translation), and the quad mask
/// variant of a pixel program the list does not name.
fn warm(r: &sgd5::Record<'_>, listed: &HashSet<u64>, tally: &Tally, failures: &Mutex<Vec<String>>) {
    let label = || format!("{} @{:#x}", r.name.unwrap_or("?"), r.offset);
    let Some(container) = r.unpack() else {
        // The archive's bytes: the same on every run.
        tally.unsupported.fetch_add(1, Ordering::Relaxed);
        lock(failures).push(format!("{}: corrupt record", label()));
        return;
    };
    let full = blake3::hash(&container);
    let (_, before) = crate::shader_cache::counts();
    let stage = match crate::shader_cache::host_shader(&container, Some(full.as_bytes())) {
        Ok((shader, _)) => {
            // A translation counted meanwhile may be another worker's: only
            // a statistic.
            let (_, after) = crate::shader_cache::counts();
            let n = if after <= before { &tally.cached } else { &tally.translated };
            n.fetch_add(1, Ordering::Relaxed);
            shader.stage
        }
        Err(e) => {
            let direct = larp_shader::emit::translate(&container);
            match classify(&direct) {
                Failure::Unsupported => tally.unsupported.fetch_add(1, Ordering::Relaxed),
                Failure::Retry => tally.retry.fetch_add(1, Ordering::Relaxed),
            };
            lock(failures).push(format!("{}: {e}", label()));
            match direct {
                Ok(shader) => shader.stage,
                Err(_) => return,
            }
        }
    };
    // Only for a pixel program the list does not name: those it names have
    // their variants made at the start when a draw asked for one
    // (`pipeline::created` quads), and 12,101 pixel programs would double
    // the pass for the few hundred variants draws ask for. The stage is the
    // translation's: the container's DXIL part holds no program header to
    // read it from.
    if stage != HwStage::Ps || listed.contains(&short(&full)) {
        return;
    }
    match crate::shader_cache::host_shader_quad_masked(&container, Some(full.as_bytes())) {
        Ok(_) => {
            tally.quads.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            match classify(&larp_shader::emit::translate_quad_masked(&container)) {
                Failure::Unsupported => tally.quads_unsupported.fetch_add(1, Ordering::Relaxed),
                Failure::Retry => tally.retry.fetch_add(1, Ordering::Relaxed),
            };
            lock(failures).push(format!("{} (quad mask): {e}", label()));
        }
    }
}

/// What a finished pass depends on: what the shader cache keys its
/// translations on (`shader_cache::build`, its sources included, and the
/// rules by hash, compiled into this executable), and the archive.
fn identity(archive: &Path) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    let mut text = |s: &str| {
        hash.update(&(s.len() as u64).to_le_bytes());
        hash.update(s.as_bytes());
    };
    for source in larp_shader::sources().iter().copied() {
        text(source);
    }
    text(include_str!("shader_cache.rs"));
    text(include_str!("shader_warm.rs"));
    text(env!("CARGO_PKG_VERSION"));
    text(if cfg!(feature = "diagnostics") { "diagnostics" } else { "release" });
    for name in larp_shader::SWITCHES {
        text(name);
        text(&std::env::var(name).unwrap_or_default());
    }
    // The translation reads these (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    for v in [
        larp_shader::emit::loop_limit(),
        larp_shader::emit::view_heap_limit(),
        larp_shader::emit::view_title_limit(),
        larp_shader::emit::shader_opt(),
        u32::from(larp_shader::emit::host_uses_wave32()),
        u32::from(larp_shader::emit::host_nvidia()),
    ] {
        hash.update(&v.to_le_bytes());
    }
    let stamp = |hash: &mut blake3::Hasher, path: Option<PathBuf>| {
        let meta = path.and_then(|p| std::fs::metadata(p).ok());
        hash.update(&meta.as_ref().map_or(0, |m| m.len()).to_le_bytes());
        let modified = meta.and_then(|m| m.modified().ok());
        let since = modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        hash.update(&since.map_or(0, |d| d.as_nanos()).to_le_bytes());
    };
    stamp(&mut hash, std::env::current_exe().ok());
    stamp(&mut hash, Some(archive.to_path_buf()));
    hash.finalize()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_unless_turned_off() {
        assert!(enabled_from(None));
        assert!(enabled_from(Some("")));
        assert!(enabled_from(Some("1")));
        assert!(enabled_from(Some("on")));
        assert!(!enabled_from(Some("0")));
        assert!(!enabled_from(Some(" OFF ")));
    }

    #[test]
    fn a_failure_the_translator_repeats_is_unsupported_otherwise_retried() {
        assert_eq!(classify::<(), &str>(&Err("unsupported opcode")), Failure::Unsupported);
        assert_eq!(classify::<(), &str>(&Ok(())), Failure::Retry);
    }

    #[test]
    fn the_mark_waits_for_every_record_every_retry_and_no_panic() {
        assert!(mark_due(10, 10, 0, 0));
        // A record never taken or not ended (a worker lost, the run ended).
        assert!(!mark_due(9, 10, 0, 0));
        assert!(!mark_due(0, 10, 0, 0));
        assert!(!mark_due(10, 10, 1, 0));
        assert!(!mark_due(10, 10, 0, 1));
        // Nothing in the archive is no pass.
        assert!(!mark_due(0, 0, 0, 0));
    }

    #[test]
    fn the_short_hash_is_the_lists_key() {
        let full = blake3::hash(b"container");
        let listed = u64::from_str_radix(&full.to_hex()[..16], 16).unwrap();
        assert_eq!(short(&full), listed);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "larp-shader-warm-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A pass of `n` records, its mark in `dir`.
    fn pass_of(n: usize, dir: &Path) -> Arc<Pass> {
        let file = dir.join("archive.bin");
        std::fs::write(&file, [0u8; 64]).unwrap();
        Arc::new(Pass {
            archive: Catalog::open_with(&file, false, |b| b.len() as u64).unwrap(),
            order: (0..n).collect(),
            listed: HashSet::new(),
            mark: dir.join("warm.done"),
            began: Instant::now(),
            next: AtomicUsize::new(0),
            tally: Tally::default(),
            failures: Mutex::new(Vec::new()),
        })
    }

    fn take_from(pass: &Arc<Pass>) -> Option<Job> {
        let index = pass.next.fetch_add(1, Ordering::Relaxed);
        (index < pass.order.len()).then(|| Job { pass: pass.clone(), index })
    }

    #[test]
    fn a_panic_on_the_last_record_taken_ends_its_job_but_leaves_no_mark() {
        let dir = temp_dir("panic");
        let pass = pass_of(3, &dir);
        let jobs: Vec<Job> = std::iter::from_fn(|| take_from(&pass)).collect();
        assert_eq!(jobs.len(), 3);
        assert!(take_from(&pass).is_none(), "every record is taken");
        for job in jobs {
            let last = job.index == 2;
            job.run_with(|_, _| assert!(!last, "the translator panics"));
        }
        assert_eq!(pass.tally.completed.load(Ordering::Relaxed), 3);
        assert_eq!(pass.tally.panicked.load(Ordering::Relaxed), 1);
        assert!(!pass.mark.exists(), "a pass with a panicked record is not done");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn records_taken_but_not_ended_leave_no_mark_and_all_ended_do() {
        let dir = temp_dir("ended");
        let pass = pass_of(2, &dir);
        let first = take_from(&pass).unwrap();
        let second = take_from(&pass).unwrap();
        first.run_with(|_, _| {});
        assert!(!pass.mark.exists(), "one record is still being translated");
        second.run_with(|_, _| {});
        assert!(pass.mark.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cache_failure_holds_the_mark() {
        let dir = temp_dir("retry");
        let pass = pass_of(1, &dir);
        take_from(&pass).unwrap().run_with(|p, _| {
            p.tally.retry.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!pass.mark.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_archives_records_are_taken_once_each_then_the_pass_is_let_go() {
        let dir = temp_dir("take");
        let pass = pass_of(2, &dir);
        *lock(&PASS) = Some(pass.clone());
        let taken: Vec<usize> = std::iter::from_fn(take).map(|j| j.index).collect();
        assert_eq!(taken, [0, 1]);
        assert!(lock(&PASS).is_none());
        assert!(take().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
