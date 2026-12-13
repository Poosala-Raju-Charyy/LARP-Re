//! Opt-in replay of the graphics PSOs which cost the most on first use.
//! The sidecar only ranks logical keys. Driver blobs still go through Store.
mod plan;
use super::{HOLD, LISTED_QUEUED, MAKING, NOT_QUEUED, Pending, QUEUE, SHARED};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{
    Arc, Mutex, OnceLock,
    mpsc::{self, SyncSender},
};
use std::time::{Duration, Instant};

type Sample = (String, Duration);
const FIRST_USE_LOG: &str = "larp_gpu::first_use";

enum Sampler {
    #[cfg(feature = "diagnostics")]
    TraceOnly,
    Rank(SyncSender<Sample>),
}

static SAMPLER: OnceLock<Sampler> = OnceLock::new();
static WORKER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);

pub(super) fn enabled() -> bool {
    SAMPLER.get().is_some() && !STOP.load(Relaxed)
}

fn requested(replay: bool, trace: bool, all_resident: bool, keep_drawn: bool) -> bool {
    (replay || trace) && !all_resident && !keep_drawn
}

pub(in crate::pipeline) fn start(dir: &Path) {
    let replay = larp_core::switch::exact_on("LARP_PSO_LOOKAHEAD", "1");
    let trace = cfg!(feature = "diagnostics")
        && tracing::enabled!(target: FIRST_USE_LOG, tracing::Level::TRACE);
    if !requested(
        replay,
        trace,
        super::keep_graphics_pipelines(),
        super::keep_drawn_pipelines_enabled(),
    ) || super::preload_asked(std::env::var("LARP_PRELOAD").ok().as_deref())
    {
        return;
    }
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if SAMPLER.get().is_some() || STOP.load(Acquire) {
        return;
    }
    // Use the same clock in both arms without opening the ranking or starting a worker.
    #[cfg(feature = "diagnostics")]
    if !replay {
        let _ = SAMPLER.set(Sampler::TraceOnly);
        return;
    }
    let (tx, rx) = mpsc::sync_channel(4096);
    let path = dir.join("pso-first-use-v1.txt");
    let mut builder = std::thread::Builder::new().name("larp-pipelines-lookahead".into());
    if let Some(stack) = super::worker_stack() {
        builder = builder.stack_size(stack);
    }
    match builder.spawn(move || run(rx, path)) {
        Ok(thread) => {
            *worker = Some(thread);
            let _ = SAMPLER.set(Sampler::Rank(tx));
        }
        Err(e) => tracing::warn!(error=%e, "PSO lookahead: could not start worker"),
    }
}

pub(in crate::pipeline) fn stop() {
    STOP.store(true, Release);
    let worker = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(thread) = worker {
        // Withdraw an unclaimed offer. A worker already making it must finish
        // (or be accounted for by the crash watcher) before the writer exits.
        QUEUE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .withdraw_prefetch();
        let _ = thread.join();
    }
}

// Exactly one first ask (asked CAS) and one successful publication (made.set).
// The second event reports the sample, even when the first draw ran out of
// budget and never asks again. The sample belongs to the frame that asked.
#[derive(Default)]
pub(super) struct FirstUse(AtomicU64);

impl FirstUse {
    const READY: u64 = u64::MAX;

    fn ask(&self, now_us: u64) -> Option<Duration> {
        // Zero means neither event has happened. Reserve it even at epoch 0.
        // Release publishes Pending::asked to the worker acquiring this timestamp.
        let old = self.0.compare_exchange(0, now_us + 1, Release, Relaxed);
        (old == Err(Self::READY)).then_some(Duration::ZERO)
    }

    fn complete(&self, now_us: u64) -> Option<Duration> {
        // Acquire pairs with ask() before the trace reads the original request frame.
        match self.0.swap(Self::READY, Acquire) {
            0 | Self::READY => None,
            // Zero cost is reserved for an object ready before its first ask.
            stamp => Some(Duration::from_micros(
                now_us.saturating_sub(stamp - 1).max(1),
            )),
        }
    }
}

pub(super) fn first_ask(p: &Pending) {
    if let Some(cost) = p.first_use.ask(crate::host::now_us()) {
        used(p, cost);
    }
}

pub(super) fn completed(p: &Pending) {
    if let Some(cost) = p.first_use.complete(crate::host::now_us()) {
        used(p, cost);
    }
}

fn used(p: &Pending, elapsed: Duration) {
    // Trace before the lossy ranking channel. Ready-at-request samples cost zero.
    #[cfg(feature = "diagnostics")]
    tracing::trace!(
        target: FIRST_USE_LOG,
        pso = %p.key(),
        request_frame = p.asked.load(Relaxed),
        first_use_us = elapsed.as_micros(),
        "pipelines: first graphics use"
    );
    if let Some(Sampler::Rank(tx)) = SAMPLER.get() {
        // Drop a ranking hint rather than wait for channel space at a draw.
        let _ = tx.try_send((p.key.clone(), elapsed));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Pause,
    Skip,
    Taken,
}

// The ranking thread offers one key at a time. Only an idle pipeline worker
// takes it, with the same priority boost and driver guard as a normal job.
// Keep the reply under QUEUE so the watcher can finish a parked worker's job.
pub(super) struct Offer {
    p: Arc<Pending>,
    worker: Option<usize>,
    reply: SyncSender<Claim>,
}

impl super::Queue {
    pub(super) fn take_prefetch(
        &mut self,
        worker: usize,
        paused: impl FnOnce() -> bool,
    ) -> Option<Arc<Pending>> {
        let offer = self.prefetch.as_mut()?;
        if offer.worker.is_some() {
            return None;
        }
        let p = &offer.p;
        let result = claim(p, worker, paused);
        if result == Claim::Taken {
            offer.worker = Some(worker);
            return Some(p.clone());
        }
        let _ = offer.reply.try_send(result);
        self.prefetch = None;
        None
    }

    fn withdraw_prefetch(&mut self) {
        self.prefetch.take_if(|offer| offer.worker.is_none());
    }

    fn finish_prefetch(&mut self, worker: usize) -> bool {
        let Some(offer) = self.prefetch.take_if(|o| o.worker == Some(worker)) else {
            return false;
        };
        let _ = offer.reply.try_send(Claim::Taken);
        true
    }
}

// Called under QUEUE, which also orders the draw's start(REQUESTED).
fn claim(p: &Pending, worker: usize, paused: impl FnOnce() -> bool) -> Claim {
    if !p.warmed.load(Relaxed)
        || p.computes()
        || p.queue_state.load(Relaxed) != NOT_QUEUED
        || p.asked.load(Relaxed) != u64::MAX
        || p.made.get().is_some()
    {
        return Claim::Skip;
    }
    if paused() {
        return Claim::Pause;
    }
    p.queue_state.store(MAKING, Relaxed);
    // The waiting draw reads this maker in boost_maker_in, as for Queue::pop.
    p.maker.store(super::worker_id(worker), Release);
    Claim::Taken
}

pub(super) fn paused() -> bool {
    super::waiting() != 0 || super::DRAWN_COMMIT_LOW.load(Relaxed) || HOLD.load(Acquire)
}

fn submit(p: &Arc<Pending>) -> Claim {
    if !super::workers() {
        return Claim::Skip;
    }
    let (reply, result) = mpsc::sync_channel(1);
    {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        // stop() takes QUEUE after setting STOP, so it either sees this
        // offer or prevents it. Never wait for a reply while holding QUEUE.
        if STOP.load(Acquire) || paused() {
            return Claim::Pause;
        }
        queue.prefetch = Some(Offer {
            p: p.clone(),
            worker: None,
            reply,
        });
        super::AVAILABLE.notify_one();
    }
    result.recv().unwrap_or(Claim::Pause)
}

// Only the ordinary queue increments WAITING. Its jobs alone call finished().
pub(super) fn finish(worker: usize) -> bool {
    QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish_prefetch(worker)
}

// If a request has arrived while making this pipeline, the worker owns it
// until DONE is signalled. Otherwise leave the first draw free to retry.
pub(super) fn release_failed(p: &Pending) -> bool {
    let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if p.asked.load(Relaxed) != u64::MAX {
        return false;
    }
    p.queue_state.store(NOT_QUEUED, Relaxed);
    true
}

fn save(path: &Path, plan: &plan::Plan) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = std::fs::write(&tmp, plan.encode()).and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

#[derive(Default)]
struct Replay {
    keys: std::collections::VecDeque<String>,
    already_ready: usize,
    not_found: usize,
    prefetched: u64,
}

impl Replay {
    // Ready and terminally failed objects both advance without a memory query.
    fn skip_made(&mut self, made: Option<bool>) -> bool {
        if let Some(success) = made {
            self.already_ready += usize::from(success);
        }
        made.is_some()
    }

    fn step(
        &mut self,
        lookup: impl FnOnce(&str) -> Option<Arc<Pending>>,
        low_commit: impl FnOnce() -> bool,
        submit: impl FnOnce(&Arc<Pending>) -> Claim,
    ) {
        let Some(key) = self.keys.front() else { return };
        if let Some(p) = lookup(key) {
            if !self.skip_made(p.made.get().map(Option::is_some)) {
                if low_commit() {
                    return;
                }
                match submit(&p) {
                    Claim::Pause => return,
                    Claim::Skip => {}
                    Claim::Taken => {
                        self.prefetched += u64::from(p.made.get().is_some_and(Option::is_some));
                    }
                }
            }
        } else {
            self.not_found += 1;
        }
        self.keys.pop_front();
    }
}

fn run(rx: mpsc::Receiver<Sample>, path: PathBuf) {
    super::set_own_thread_priority(false);
    let mut plan = std::fs::metadata(&path)
        .ok()
        .filter(|m| m.len() <= 128 * 1024)
        .and_then(|_| std::fs::read_to_string(&path).ok())
        .map(|s| plan::Plan::parse(&s))
        .unwrap_or_default();
    let mut ranked = Replay {
        keys: plan.order().into(),
        ..Replay::default()
    };
    let mut dirty = false;
    let mut report = Instant::now();
    let (mut ready_first, mut waited_first, mut over_20ms) = (0u64, 0u64, 0u64);
    tracing::info!(candidates = ranked.keys.len(), "PSO lookahead: started");
    loop {
        let quit = STOP.load(Acquire);
        let replay =
            !quit && ranked.keys.front().is_some() && LISTED_QUEUED.load(Acquire) && !paused();
        let delay = if replay || quit {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        for (key, cost) in rx
            .recv_timeout(delay)
            .ok()
            .into_iter()
            .chain(rx.try_iter().take(4096))
        {
            plan.used(&key, cost);
            if cost.is_zero() {
                ready_first += 1;
            } else {
                waited_first += 1;
            }
            if cost >= Duration::from_millis(20) {
                over_20ms += 1;
            }
            dirty = true;
        }
        if quit || report.elapsed() >= Duration::from_secs(20) {
            if dirty {
                match save(&path, &plan) {
                    Ok(()) => dirty = false,
                    Err(e) => tracing::warn!(error=%e, "PSO lookahead: could not save ranking"),
                }
            }
            tracing::info!(
                prefetched = ranked.prefetched,
                ready_first,
                waited_first,
                over_20ms,
                already_ready = ranked.already_ready,
                not_found = ranked.not_found,
                remaining = ranked.keys.len(),
                commit_low = super::DRAWN_COMMIT_LOW.load(Relaxed),
                "PSO lookahead: totals"
            );
            report = Instant::now();
        }
        if quit {
            break;
        }
        if !replay || paused() || STOP.load(Acquire) {
            continue;
        }
        ranked.step(
            |key| {
                SHARED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()?
                    .get(key)
                    .cloned()
            },
            || {
                super::refresh_drawn_commit_guard();
                super::DRAWN_COMMIT_LOW.load(Relaxed)
            },
            submit,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_keeps_the_top_key_until_claimed() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        p.warmed.store(true, Relaxed);
        let mut ranked = Replay {
            keys: vec!["hot".into(), "next".into()].into(),
            ..Replay::default()
        };
        let find = |_: &str| Some(p.clone());
        ranked.step(find, || true, |_| panic!("low commit"));
        assert_eq!(ranked.keys.front().unwrap(), "hot");
        ranked.step(find, || false, |p| claim(p, 2, || true));
        assert_eq!(ranked.keys.front().unwrap(), "hot");
        ranked.step(find, || false, |p| claim(p, 2, || false));
        assert_eq!(p.queue_state.load(Relaxed), MAKING);
        assert_eq!(ranked.keys.front().unwrap(), "next");
        ranked.step(|_| None, || panic!("missing"), |_| panic!("missing"));
        assert_eq!((ranked.not_found, ranked.keys.len()), (1, 0));
    }

    #[test]
    fn a_draw_can_raise_the_worker_taking_a_warm_key() {
        let p = Pending::new(Vec::new(), None);
        p.warmed.store(true, Relaxed);
        assert_eq!(claim(&p, 2, || false), Claim::Taken);
        let locks = std::array::from_fn::<_, 3, _>(|_| Mutex::new(()));
        let marks = std::array::from_fn::<_, 3, _>(|_| super::super::AtomicU8::new(0));
        assert!(super::super::boost_maker_in(
            &p,
            &locks,
            &marks,
            |slot| slot == 2
        ));
    }

    #[test]
    fn a_failed_ranking_rename_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("larp-ranking-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("pso-first-use-v1.txt");
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let plan = plan::Plan::default();
        std::fs::create_dir(&path).unwrap();
        let result = save(&path, &plan);
        let orphan = tmp.exists();
        std::fs::remove_dir(&path).unwrap();
        if orphan {
            std::fs::remove_file(&tmp).unwrap();
        }
        save(&path, &plan).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), plan.encode());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert!(result.is_err());
        assert!(!orphan);
    }

    #[test]
    fn a_fully_ready_ranking_needs_no_replay() {
        let mut ranked = Replay::default();
        for _ in 0..plan::LIMIT {
            assert!(ranked.skip_made(Some(true)));
        }
        assert!(ranked.skip_made(Some(false)));
        assert!(!ranked.skip_made(None));
        assert_eq!(ranked.already_ready, plan::LIMIT);
    }

    #[test]
    fn lookahead_respects_drawn_residency_and_commit_floor() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        let mut ranked = Replay {
            keys: vec!["new".into(), "failed".into()].into(),
            ..Replay::default()
        };
        ranked.step(|_| Some(p.clone()), || true, |_| panic!("low commit"));
        assert_eq!(ranked.keys.len(), 2);
        ranked.step(|_| Some(p.clone()), || false, |p| claim(p, 1, || false));
        assert_eq!(ranked.keys.len(), 1);
        assert!(p.made.set(None).is_ok());
        ranked.step(
            |_| Some(p.clone()),
            || panic!("failed"),
            |_| panic!("failed"),
        );
        assert!(ranked.keys.is_empty());
        assert_eq!((ranked.already_ready, ranked.prefetched), (0, 0));
    }

    #[test]
    fn tracing_can_measure_the_control_with_the_same_residency_gates() {
        assert!(requested(false, true, false, false));
        assert!(requested(true, true, false, false));
        assert!(!requested(false, true, true, false));
        assert!(!requested(false, true, false, true));
    }

    #[test]
    fn full_residency_does_not_start_a_redundant_worker() {
        assert!(!requested(false, false, false, false));
        assert!(!requested(true, false, true, false));
    }

    #[test]
    fn default_drawn_retention_skips_sampling_and_replay() {
        let keep = super::super::parse_keep_drawn_pipelines;
        assert!(!requested(true, false, false, keep(None)));
        assert!(!requested(true, false, false, keep(Some("1"))));
        assert!(requested(true, false, false, keep(Some("0"))));
    }

    fn offer(queue: &mut super::super::Queue, p: &Arc<Pending>) -> mpsc::Receiver<Claim> {
        let (reply, rx) = mpsc::sync_channel(1);
        queue.prefetch = Some(Offer {
            p: p.clone(),
            worker: None,
            reply,
        });
        rx
    }

    #[test]
    fn a_parked_worker_replies_once_without_finishing_a_counted_job() {
        let mut queue = super::super::Queue::new();
        let p = Arc::new(Pending::new(Vec::new(), None));
        p.warmed.store(true, Relaxed);
        let rx = offer(&mut queue, &p);
        let (job, speculative) = queue.next_job(2, || false).unwrap();
        assert!(speculative && Arc::ptr_eq(&job, &p));
        assert!(queue.next_job(3, || false).is_none());
        queue.withdraw_prefetch();
        assert!(!queue.finish_prefetch(3));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        // The crash watcher publishes failure before completing the offer.
        assert!(p.made.set(None).is_ok());
        assert!(queue.finish_prefetch(2));
        assert_eq!(rx.try_recv(), Ok(Claim::Taken));
        assert!(!queue.finish_prefetch(2));
    }

    #[test]
    fn a_draw_outranks_an_offer_and_shutdown_withdraws_an_unclaimed_one() {
        let mut queue = super::super::Queue::new();
        let p = Arc::new(Pending::new(Vec::new(), None));
        p.warmed.store(true, Relaxed);
        let rx = offer(&mut queue, &p);
        assert!(queue.next_job(1, || true).is_none());
        assert_eq!(rx.try_recv(), Ok(Claim::Pause));
        assert_eq!(p.queue_state.load(Relaxed), NOT_QUEUED);
        let rx = offer(&mut queue, &p);
        assert_eq!(queue.push(&p, super::super::REQUESTED), Some(true));
        let (job, speculative) = queue.next_job(1, || false).unwrap();
        assert!(!speculative && Arc::ptr_eq(&job, &p));
        assert!(!queue.finish_prefetch(1));
        assert!(queue.next_job(1, || false).is_none());
        assert_eq!(rx.try_recv(), Ok(Claim::Skip));
        let rx = offer(&mut queue, &p);
        queue.withdraw_prefetch();
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn a_dropped_first_draw_is_ranked_when_the_worker_finishes_without_a_retry() {
        use super::super::{WAIT_BUDGET, run_with_frame_budget};
        let spent = Mutex::new((None, Duration::ZERO));
        let sample = FirstUse::default();
        run_with_frame_budget(&spent, WAIT_BUDGET, 1, |_| {
            assert_eq!(sample.ask(0), None);
            run_with_frame_budget(&spent, WAIT_BUDGET, 1, |_| panic!("no budget left"));
        });
        let cost = sample.complete(650_000).unwrap();
        assert_eq!(cost, Duration::from_millis(650));
        let key = "a".repeat(32);
        let mut ranking = plan::Plan::default();
        ranking.used(&key, cost);
        assert_eq!(plan::Plan::parse(&ranking.encode()).order(), [key]);
    }

    #[test]
    fn a_budget_timeout_and_retry_keep_the_original_ask_time() {
        let sample = FirstUse::default();
        assert_eq!(sample.ask(10_000), None);
        assert_eq!(sample.ask(18_000), None);
        assert_eq!(sample.complete(41_000), Some(Duration::from_millis(31)));
        assert_eq!(sample.complete(45_000), None);
    }

    #[test]
    fn an_unasked_prefetch_only_counts_when_used() {
        let sample = FirstUse::default();
        assert_eq!(sample.complete(100), None);
        assert_eq!(sample.ask(800), Some(Duration::ZERO));
    }

    #[test]
    fn racing_first_ask_and_publication_report_once() {
        let sample = FirstUse::default();
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                gate.wait();
                sample.complete(42_000)
            });
            gate.wait();
            let ask = sample.ask(10_000);
            let made = worker.join().unwrap();
            assert!(
                matches!((ask, made), (Some(Duration::ZERO), None))
                    || (ask, made) == (None, Some(Duration::from_millis(32)))
            );
        });
    }

    #[test]
    fn a_panicked_prefetch_releases_only_an_unrequested_claim() {
        let p = Pending::new(Vec::new(), None);
        p.warmed.store(true, Relaxed);
        let fail = |_: &Pending, _: bool| -> () {
            std::panic::resume_unwind(Box::new("simulated pipeline panic"))
        };

        assert_eq!(claim(&p, 0, || false), Claim::Taken);
        p.catch_make(true, fail);
        assert!(p.made.get().is_none());
        assert_eq!(claim(&p, 0, || false), Claim::Taken);

        p.asked.store(8, Relaxed);
        p.catch_make(true, fail);
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn respects_queue_ownership_and_releases_failed_guesses() {
        let p = Pending::new(Vec::new(), None);
        assert_eq!(claim(&p, 0, || false), Claim::Skip);
        p.warmed.store(true, Relaxed);
        assert_eq!(claim(&p, 0, || true), Claim::Pause);
        for state in [super::super::QUEUED, super::super::REQUESTED, MAKING] {
            p.queue_state.store(state, Relaxed);
            assert_eq!(claim(&p, 0, || false), Claim::Skip);
            assert_eq!(p.queue_state.load(Relaxed), state);
        }
        p.queue_state.store(NOT_QUEUED, Relaxed);
        assert_eq!(claim(&p, 0, || false), Claim::Taken);
        assert_eq!(claim(&p, 0, || false), Claim::Skip);
        assert!(release_failed(&p));
        assert!(p.made.get().is_none());
        assert_eq!(claim(&p, 0, || false), Claim::Taken);
        p.asked.store(8, Relaxed);
        assert!(!release_failed(&p));
        assert_eq!(p.queue_state.load(Relaxed), MAKING);
        p.queue_state.store(NOT_QUEUED, Relaxed);
        assert_eq!(claim(&p, 0, || false), Claim::Skip);
    }
}
