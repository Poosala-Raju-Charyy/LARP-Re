//! Opt-in `LARP_SUBMIT_AHEAD=1`: offloads the title's queue submissions and
//! subsequent queue `Signal`/`Wait` calls onto a dedicated layer thread
//! (`larp-submit-ahead`), preserving strict call order while letting the
//! title's `ExecuteCommandLists` return as soon as host-side command lists are
//! detached.
//!
//! Ported from `RicerBoy/DropItLikeItsHot` (`1.3 RC4`, GPL-3.0-or-later).
//!
//! What runs where:
//! - On the title's thread, at `ExecuteCommandLists`: what touches the title's
//!   lists (`crate::list::detach`, `detach_parts` from the first list cut at a
//!   memory-value wait, and frame-generation's note of an upscaler dispatch).
//!   The title may reset its lists immediately once the call returns.
//! - On `larp-submit-ahead`, in the order of the title's calls across all
//!   queues: submission preparation and host `ExecuteCommandLists`
//!   (`crate::queue::Ahead::run`), plus any queue `Signal`, `Wait`, or
//!   forwarded PIX marker.
//!
//! Drain points ([`drain`]) where the title thread waits until every call
//! queued so far has executed: `PresentX`, final queue `Release`, queue
//! `Suspend`, blocking `SetEventOnCompletion` with no event handle, and a
//! null-queue `ExecuteCommandLists`. Fences still signal when their flights
//! land after the worker submits them, so title fence waits remain ordered.
//!
//! Disabled automatically when `LARP_GPU_TIMING` is enabled (no late flights).
//! Logs a periodic summary line alongside the frame line ([`line`]).

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Instant;

/// Maximum queued calls before the title thread waits for room (counted).
const MOST_QUEUED: usize = 64;

/// Whether `LARP_SUBMIT_AHEAD=1` is active (opt-in, default off).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !larp_core::switch::on("LARP_SUBMIT_AHEAD") {
            return false;
        }
        if !crate::host::late() {
            tracing::warn!("submit ahead (LARP_SUBMIT_AHEAD): requires late submission, and LARP_GPU_TIMING is set; off");
            return false;
        }
        tracing::info!(
            "submit ahead (LARP_SUBMIT_AHEAD=1): title queue calls run in order on larp-submit-ahead; \
             ExecuteCommandLists returns once host lists are detached"
        );
        true
    })
}

/// A call queued for `larp-submit-ahead`.
enum Work {
    /// A detached title submission.
    Lists(crate::queue::Ahead),
    /// A queue `Signal` or `Wait`.
    Call(Box<dyn FnOnce() + Send>),
}

/// Pending calls in FIFO order, plus monotonic pushed/done counters.
struct Line {
    queue: VecDeque<(Work, Instant)>,
    pushed: u64,
    done: u64,
}

static LINE: Mutex<Line> = Mutex::new(Line {
    queue: VecDeque::new(),
    pushed: 0,
    done: 0,
});
/// Signalled when work is pushed to [`LINE`].
static GIVEN: Condvar = Condvar::new();
/// Signalled when the worker completes work (wakes drains and full-queue waiters).
static RAN: Condvar = Condvar::new();
thread_local! {
    /// True on the `larp-submit-ahead` worker thread.
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

fn lock() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn has_pending() -> bool {
    let line = lock();
    line.pushed != line.done
}

#[cfg(test)]
pub(crate) fn drain_pending(why: Drain) {
    if WORKER.get() {
        return;
    }
    wait_all(why);
}

/// Reason the title thread drained the worker ([`drain`]).
#[derive(Clone, Copy)]
pub(crate) enum Drain {
    Present = 0,
    Fence = 1,
    Release = 2,
    Other = 3,
}

// Per-interval telemetry counters.
const CALLS: usize = 0;
const LISTS: usize = 1;
const OTHER: usize = 2;
const TAKE_US: usize = 3;
const RUN_US: usize = 4;
const DELAY_US: usize = 5;
const DELAY_MOST_US: usize = 6;
const QUEUED_MOST: usize = 7;
const FULL: usize = 8;
const FULL_US: usize = 9;
const RUNS: usize = 10;
/// Drains that waited, and their microseconds, by [`Drain`] (2 slots each).
const DRAINS: usize = 11;
/// Runs begun more than [`LATE_US`] after enqueue.
const LATE: usize = DRAINS + 8;
const N: usize = LATE + 1;

/// Threshold (8 ms, half a 60 FPS frame) past which a queued run is counted late ([`LATE`]).
const LATE_US: u64 = 8_000;

static STATS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

fn add(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

/// Spawns `larp-submit-ahead` once; returns false if spawning failed (calls run inline).
fn started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| match std::thread::Builder::new().name("larp-submit-ahead".into()).spawn(worker) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "submit ahead (LARP_SUBMIT_AHEAD): failed to spawn worker thread; running inline");
            false
        }
    })
}

/// Enqueues `work` in FIFO order behind previously queued calls.
fn push(work: Work) {
    if !started() {
        run(work);
        return;
    }
    let mut line = lock();
    if line.queue.len() >= MOST_QUEUED {
        let began = Instant::now();
        let _waiting = crate::stall::doing(crate::stall::Doing::LineWait, 0);
        add(FULL, 1);
        #[cfg(test)]
        FULL_REACHED.notify_all();
        while line.queue.len() >= MOST_QUEUED {
            line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
        }
        add(FULL_US, began.elapsed().as_micros() as u64);
    }
    line.queue.push_back((work, Instant::now()));
    line.pushed += 1;
    STATS[QUEUED_MOST].fetch_max(line.queue.len() as u64, Relaxed);
    drop(line);
    GIVEN.notify_one();
}

#[cfg(test)]
static FULL_REACHED: Condvar = Condvar::new();

static ADMISSION: Mutex<()> = Mutex::new(());

/// Serializes preparation and admission of every queue operation.
fn push_prepared(prepare: impl FnOnce() -> Work) {
    let waiting = crate::stall::doing(crate::stall::Doing::LineWait, 0);
    let admission = ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
    drop(waiting);
    push(prepare());
    drop(admission);
}

/// Detaches a title submission under the same admission lock as queue calls.
pub(crate) fn push_lists(take: impl FnOnce() -> crate::queue::Ahead, began: Instant) {
    push_prepared(|| {
        let ahead = take();
        add(CALLS, 1);
        add(LISTS, ahead.lists() as u64);
        Work::Lists(ahead)
    });
    add(TAKE_US, began.elapsed().as_micros() as u64);
}

/// Enqueues a queue operation through the same admission lock as submissions.
pub(crate) fn push_call(call: impl FnOnce() + Send + 'static) {
    add(OTHER, 1);
    push_prepared(|| Work::Call(Box::new(call)));
}

/// Waits until every call enqueued before this point has run.
/// No-op on the worker thread itself or when the switch is off.
pub(crate) fn drain(why: Drain) {
    if !on() || WORKER.get() {
        return;
    }
    wait_all(why);
}

fn wait_all(why: Drain) {
    let began = Instant::now();
    let _waiting = crate::stall::doing(crate::stall::Doing::LineWait, why as u64);
    let admission = ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
    let mut line = lock();
    let target = line.pushed;
    drop(admission);
    if line.done >= target {
        return;
    }
    while line.done < target {
        line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    add(DRAINS + 2 * why as usize, 1);
    add(
        DRAINS + 2 * why as usize + 1,
        began.elapsed().as_micros() as u64,
    );
}

fn run(work: Work) {
    match work {
        Work::Lists(ahead) => ahead.run(),
        Work::Call(call) => call(),
    }
}

/// Worker loop for `larp-submit-ahead`: executes queued calls in strict FIFO order.
fn worker() {
    WORKER.set(true);
    crate::host::frame_thread();
    // Keep the default NORMAL priority until exact-head hardware A/B justifies a boost.
    loop {
        let (work, at) = {
            let mut line = lock();
            while line.queue.is_empty() {
                let _idle = crate::stall::doing(crate::stall::Doing::Idle, 0);
                line = GIVEN.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            let Some((work, at)) = line.queue.pop_front() else {
                continue;
            };
            (work, at)
        };
        let delay = at.elapsed().as_micros() as u64;
        add(RUNS, 1);
        add(DELAY_US, delay);
        STATS[DELAY_MOST_US].fetch_max(delay, Relaxed);
        if delay > LATE_US {
            add(LATE, 1);
        }
        let began = Instant::now();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(work))).is_err() {
            // Mirror the title-thread FFI boundary where unwinding is impossible.
            tracing::error!(
                "submit ahead (LARP_SUBMIT_AHEAD): a queued title call panicked on larp-submit-ahead; aborting"
            );
            std::process::abort();
        }
        add(RUN_US, began.elapsed().as_micros() as u64);
        {
            let mut line = lock();
            line.done += 1;
        }
        RAN.notify_all();
    }
}

/// Logs per-frame `LARP_SUBMIT_AHEAD` telemetry alongside the periodic frame line.
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let s: [u64; N] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed));
    let per = |v: u64| v as f64 / frames;
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let runs = s[RUNS].max(1);
    let drain = |d: Drain| {
        (
            per(s[DRAINS + 2 * d as usize]),
            ms(s[DRAINS + 2 * d as usize + 1]),
        )
    };
    let (present, fence, release, other) = (
        drain(Drain::Present),
        drain(Drain::Fence),
        drain(Drain::Release),
        drain(Drain::Other),
    );
    tracing::info!(
        "submit ahead (LARP_SUBMIT_AHEAD), a frame over {frames:.0} frames: {:.1} title submissions ({:.1} lists) \
         and {:.1} signals and waits behind them; on the title's threads {:.3} ms taking the lists, {:.3} ms waiting \
         at present ({:.1}), {:.3} at a fence ({:.1}), {:.3} at queue release ({:.1}), {:.3} elsewhere ({:.1}), \
         {:.3} for room in a full line ({:.1}); on larp-submit-ahead {:.3} ms running them, begun {:.3} ms after \
         enqueue on average and {:.3} at most, {} runs over 8 ms late; at most {} calls waiting",
        per(s[CALLS]),
        per(s[LISTS]),
        per(s[OTHER]),
        ms(s[TAKE_US]),
        present.1,
        present.0,
        fence.1,
        fence.0,
        release.1,
        release.0,
        other.1,
        other.0,
        ms(s[FULL_US]),
        per(s[FULL]),
        ms(s[RUN_US]),
        s[DELAY_US] as f64 / 1e3 / runs as f64,
        s[DELAY_MOST_US] as f64 / 1e3,
        s[LATE],
        s[QUEUED_MOST],
    );
}

#[cfg(test)]
mod tests {
    use super::{Drain, Work, push_prepared, wait_all};
    use std::sync::{Arc, Mutex};

    #[test]
    fn preparation_reserves_order_before_detaching() {
        let _serial = super::test_guard();
        wait_all(Drain::Other);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let prepared_seen = Arc::clone(&seen);
        let preparing = std::thread::spawn(move || {
            push_prepared(|| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Work::Call(Box::new(move || {
                    prepared_seen.lock().unwrap().push("submit")
                }))
            });
        });
        entered_rx.recv().unwrap();
        let reserved = super::ADMISSION.try_lock().is_err();
        let trailing_seen = Arc::clone(&seen);
        let trailing = std::thread::spawn(move || {
            super::push_call(move || trailing_seen.lock().unwrap().push("signal"));
        });
        drop(release_tx);
        preparing.join().unwrap();
        trailing.join().unwrap();
        wait_all(Drain::Other);
        assert!(
            reserved,
            "preparation must reserve queue admission before detaching"
        );
        assert_eq!(*seen.lock().unwrap(), vec!["submit", "signal"]);
    }

    /// Fill the bounded FIFO while its worker is blocked, then admit one more call.
    #[test]
    fn calls_run_in_order_and_a_drain_waits_for_them() {
        let _serial = super::test_guard();
        wait_all(Drain::Other);
        super::STATS[super::QUEUED_MOST].store(0, super::Relaxed);
        let full_before = super::STATS[super::FULL].load(super::Relaxed);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        super::push_call(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.recv().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for i in 0..super::MOST_QUEUED {
            let seen = Arc::clone(&seen);
            super::push_call(move || seen.lock().unwrap().push(i));
        }
        let trailing_seen = Arc::clone(&seen);
        let producer = std::thread::spawn(move || {
            super::push_call(move || trailing_seen.lock().unwrap().push(super::MOST_QUEUED));
            let _line = super::lock();
            super::FULL_REACHED.notify_all();
        });
        {
            let mut line = super::lock();
            while super::STATS[super::FULL].load(super::Relaxed) == full_before
                && line.queue.len() <= super::MOST_QUEUED
            {
                line = super::FULL_REACHED
                    .wait(line)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        drop(release_tx);
        producer.join().unwrap();
        wait_all(Drain::Other);
        assert_eq!(
            *seen.lock().unwrap(),
            (0..=super::MOST_QUEUED).collect::<Vec<_>>()
        );
        assert!(super::STATS[super::QUEUED_MOST].load(super::Relaxed) <= super::MOST_QUEUED as u64);
    }
}
