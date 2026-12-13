//! Tracy zones for the submit path: the title's queue calls and present,
//! the frame event wait, the layer's places around a submission ([`enter`]),
//! the stages of a submission one after another inside it ([`submission`],
//! [`to`]), and the waits and host calls inside those ([`within`], [`host`]).
//! `LARP_SUBMIT_TIMES=1` accumulates the same submit-stage markers in release
//! builds, without requiring Tracy.
//!
//! A place entered is a zone until its guard goes; a stage is a zone from
//! its [`to`] until the next one or the end of the place it is in. A place
//! entered inside a stage is a zone inside the stage's, its own stages end
//! with it, and the stage goes on after it: zones end in the order they
//! began.
//! A reader of the trace finds the frames by "the title's present".

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use larp_tracy::Zone;

/// A place or stage with a Tracy zone and, for submit stages, an optional release timer.
#[derive(Clone, Copy)]
pub(crate) enum Place {
    // `Host::submit`, stage by stage.
    /// Waiting for the submission lock.
    Lock,
    /// `plan_card_order`.
    Plan,
    /// `late_blocked` and the settle or wait it asks for.
    Blocked,
    /// The sweep, with the settle made for it.
    Sweep,
    /// `make_waiting`, `shadow::preparing`.
    Begin,
    /// The one write-watch asking, its rechecks and the settles they ask for.
    AskOnce,
    /// `run_deferred` of each list (with its planned fills' wait).
    Steps,
    /// `prelude` of each list.
    Preludes,
    /// `Batch::flush`.
    Flush,
    /// `ask_once_end`, `take_snapshots`, the settle for card results.
    Snapshots,
    PiecesSend,
    TextureSend,
    SmallSend,
    CardBefore,
    /// The host's `ExecuteCommandLists` of the lists, its `Signal`, the
    /// card clock's signal.
    Execute,
    /// After the send: the ranges the flight declares, until the return.
    After,
    /// A submission that is waited for: from its execute to the return.
    Sync,
    // Outside `Host::submit`.
    /// The title's `ExecuteCommandLists`, outside what is below.
    Queue,
    /// `execute_late` around its submission: joining the line of flights.
    Join,
    /// `execute_late` after the join: the settle or wait it asks for
    /// (fewer than 256 lists in the air; bottom-of-pipe writes).
    Most,
    /// `land`: landed flights' lists reset and kept.
    Land,
    /// `queue::release_held`, outside the submissions it makes.
    Release,
    /// The title's present, outside the above.
    Present,
    /// The title's queue `Signal`.
    Signal,
    /// The title's queue `Wait`.
    Wait,
    /// The frame event wait (`frame::wait`, sleeping to the tick).
    FrameWait,
}

/// A wait or host call inside a place ([`within`]).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Waiting for flights to land, or for the card.
    Landings,
    /// Waiting for the submission lock outside a submission.
    Lock,
    /// A host call of the layer's own: list resets and closes,
    /// `ExecuteCommandLists`, `UpdateTileMappings`, signals.
    Host,
}

thread_local! {
    /// The zone of the stage this thread is in.
    static STAGE: RefCell<Option<Zone>> = const { RefCell::new(None) };
    /// The release-build timer for the stage this thread is in.
    static STAGE_TIMER: RefCell<Option<(Place, Instant)>> = const { RefCell::new(None) };
}

fn of(place: Place) -> Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return Zone::off();
    }
    Zone::at(match place {
        Place::Lock => at!("submit: the submission lock"),
        Place::Plan => at!("submit: plan_card_order"),
        Place::Blocked => at!("submit: late_blocked"),
        Place::Sweep => at!("submit: sweep"),
        Place::Begin => at!("submit: make_waiting"),
        Place::AskOnce => at!("submit: the write-watch asking"),
        Place::Steps => at!("submit: steps (copies, refreshes, fills)"),
        Place::Preludes => at!("submit: preludes"),
        Place::Flush => at!("submit: flushes"),
        Place::Snapshots => at!("submit: snapshots"),
        Place::PiecesSend => at!("submit: pieces_send"),
        Place::TextureSend => at!("submit: texture_send"),
        Place::SmallSend => at!("submit: small_send"),
        Place::CardBefore => at!("submit: card_before"),
        Place::Execute => at!("submit: execute and signal"),
        Place::After => at!("submit: after the send"),
        Place::Sync => at!("submit: waited-for submission"),
        Place::Queue => at!("the title's ExecuteCommandLists"),
        Place::Join => at!("execute_late: join the line"),
        Place::Most => at!("execute_late: the wait under 256 lists"),
        Place::Land => at!("land: lists reset"),
        Place::Release => at!("release_held"),
        Place::Present => at!("the title's present"),
        Place::Signal => at!("the title's queue Signal"),
        Place::Wait => at!("the title's queue Wait"),
        Place::FrameWait => at!("frame event wait"),
    })
}

/// A place's zone and the stage it interrupts, until the guard goes.
#[must_use]
pub(crate) struct Opened {
    zone: Option<Zone>,
    outer: Option<Zone>,
    timer_outer: Option<Place>,
}

/// In `place` until the guard goes.
pub(crate) fn enter(place: Place) -> Opened {
    let timing = times();
    if !larp_tracy::ON && !timing {
        return Opened { zone: None, outer: None, timer_outer: None };
    }
    let zone = larp_tracy::ON.then(|| of(place));
    let outer = larp_tracy::ON.then(|| STAGE.with(|s| s.take())).flatten();
    let timer_outer = timing.then(|| {
        STAGE_TIMER.with(|s| {
            s.take().map(|(place, since)| {
                record(place, since);
                place
            })
        })
    }).flatten();
    Opened { zone, outer, timer_outer }
}

/// `Host::submit` until the guard goes: its first stage is the lock.
pub(crate) fn submission() -> Opened {
    let timing = times();
    if !larp_tracy::ON && !timing {
        return Opened { zone: None, outer: None, timer_outer: None };
    }
    let zone = larp_tracy::ON.then(|| larp_tracy::zone!("submission"));
    let outer = larp_tracy::ON.then(|| STAGE.with(|s| s.replace(Some(of(Place::Lock))))).flatten();
    let timer_outer = timing.then(|| {
        STAGE_TIMER.with(|s| {
            s.replace(Some((Place::Lock, Instant::now()))).map(|(place, since)| {
                record(place, since);
                place
            })
        })
    }).flatten();
    Opened { zone, outer, timer_outer }
}

impl Drop for Opened {
    fn drop(&mut self) {
        if larp_tracy::ON {
            // Its last stage, then itself, then the stage it interrupted
            // goes on: zones end in the order they began.
            drop(STAGE.with(|s| s.take()));
            drop(self.zone.take());
            let outer = self.outer.take();
            STAGE.with(|s| *s.borrow_mut() = outer);
        }
        if times() {
            STAGE_TIMER.with(|s| {
                if let Some((place, since)) = s.take() {
                    record(place, since);
                }
                if let Some(place) = self.timer_outer.take() {
                    *s.borrow_mut() = Some((place, Instant::now()));
                }
            });
        }
    }
}

/// The next stage of a submission (or the next part of a place).
pub(crate) fn to(place: Place) {
    let timing = times();
    if !larp_tracy::ON && !timing {
        return;
    }
    if timing {
        STAGE_TIMER.with(|s| {
            let next = stage_index(place).map(|_| (place, Instant::now()));
            if let Some((previous, since)) = s.replace(next) {
                record(previous, since);
            }
        });
    }
    if larp_tracy::ON {
        drop(STAGE.with(|s| s.take()));
        let next = of(place);
        STAGE.with(|s| *s.borrow_mut() = Some(next));
    }
}

/// A wait or host call, a zone until it goes.
pub(crate) fn within(kind: Kind) -> Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return Zone::off();
    }
    Zone::at(match kind {
        Kind::Landings => at!("wait: landings or the card"),
        Kind::Lock => at!("wait: the submission lock"),
        Kind::Host => at!("host call"),
    })
}

/// `f`, a host call of the layer's own ([`Kind::Host`]).
pub(crate) fn host<R>(f: impl FnOnce() -> R) -> R {
    let _host = within(Kind::Host);
    f()
}

const STAGES: usize = 17;

/// Each submit thread owns its counters; align the allocations so concurrent sweeps do not
/// contend on adjacent cache lines. The registry is touched only at thread registration and
/// at the periodic report, never for an individual stage.
#[repr(align(64))]
struct StageCounters {
    values: [AtomicU64; STAGES],
    active: AtomicBool,
}

struct LocalStageCounters(Arc<StageCounters>);

impl Drop for LocalStageCounters {
    fn drop(&mut self) {
        // Release: pairs with the Acquire in `drain_counters`, publishing the final stage updates.
        self.0.active.store(false, Ordering::Release);
    }
}

static STAGE_COUNTERS: OnceLock<Mutex<Vec<Arc<StageCounters>>>> = OnceLock::new();

thread_local! {
    static LOCAL_STAGE_COUNTERS: LocalStageCounters = {
        let counters = Arc::new(StageCounters {
            values: std::array::from_fn(|_| AtomicU64::new(0)),
            active: AtomicBool::new(true),
        });
        STAGE_COUNTERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Arc::clone(&counters));
        LocalStageCounters(counters)
    };
}

/// Whether release-build submit-stage timings were requested.
pub(crate) fn times() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_SUBMIT_TIMES"))
}

/// The `Host::submit` stages measured in release builds. Places outside the submit path are
/// deliberately excluded, even when they have Tracy zones of their own.
fn stage_index(place: Place) -> Option<usize> {
    Some(match place {
        Place::Lock => 0,
        Place::Plan => 1,
        Place::Blocked => 2,
        Place::Sweep => 3,
        Place::Begin => 4,
        Place::AskOnce => 5,
        Place::Steps => 6,
        Place::Preludes => 7,
        Place::Flush => 8,
        Place::Snapshots => 9,
        Place::PiecesSend => 10,
        Place::TextureSend => 11,
        Place::SmallSend => 12,
        Place::CardBefore => 13,
        Place::Execute => 14,
        Place::After => 15,
        Place::Sync => 16,
        _ => return None,
    })
}

fn stage_name(index: usize) -> &'static str {
    match index {
        0 => "lock",
        1 => "plan",
        2 => "blocked",
        3 => "sweep",
        4 => "begin",
        5 => "ask-once",
        6 => "steps",
        7 => "preludes",
        8 => "flush",
        9 => "snapshots",
        10 => "pieces-send",
        11 => "texture-send",
        12 => "small-send",
        13 => "card-before",
        14 => "execute",
        15 => "after",
        16 => "sync",
        _ => "unknown",
    }
}

fn record(place: Place, since: Instant) {
    if let Some(index) = stage_index(place) {
        let micros = since.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        LOCAL_STAGE_COUNTERS.with(|counters| {
            counters.0.values[index].fetch_add(micros, Ordering::Relaxed);
        });
    }
}

fn drain_counters(counters: &mut Vec<Arc<StageCounters>>) -> [u64; STAGES] {
    let mut values: [u64; STAGES] = [0; STAGES];
    counters.retain(|counters| {
        for (value, counter) in values.iter_mut().zip(counters.values.iter()) {
            *value = (*value).saturating_add(counter.swap(0, Ordering::Relaxed));
        }
        // Acquire: if the thread exited, its preceding counter updates must be visible below.
        let active = counters.active.load(Ordering::Acquire);
        if !active {
            // The thread may have finished its last record between the first swap and this
            // check. Drain once more after observing its exit before retiring its counters.
            for (value, counter) in values.iter_mut().zip(counters.values.iter()) {
                *value = (*value).saturating_add(counter.swap(0, Ordering::Relaxed));
            }
        }
        active
    });
    values
}

fn format_report(frames: f64, values: [u64; STAGES]) -> Option<String> {
    if !frames.is_finite() || frames <= 0.0 {
        return None;
    }
    let mut stages: Vec<_> = values.into_iter().enumerate().filter(|(_, micros)| *micros > 0).collect();
    stages.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    stages.truncate(10);
    if stages.is_empty() {
        return None;
    }
    let stages = stages
        .into_iter()
        .map(|(index, micros)| format!("{} {:.2} ms", stage_name(index), micros as f64 / 1000.0 / frames))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!("host submit stages (LARP_SUBMIT_TIMES), per frame over {frames:.0} frames: {stages}"))
}

/// Writes the top submit stages beside the release-build frame line, every report interval.
pub(crate) fn report(frames: f64) {
    if !times() || !frames.is_finite() || frames <= 0.0 {
        return;
    }
    let mut counters = STAGE_COUNTERS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let values = drain_counters(&mut counters);
    drop(counters);
    if let Some(line) = format_report(frames, values) {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
mod submit_times_tests {
    use super::{Place, STAGES, StageCounters, drain_counters, format_report, stage_index};

    #[test]
    fn sums_resets_and_retires_per_thread_counters() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let first = Arc::new(StageCounters {
            values: std::array::from_fn(|_| AtomicU64::new(0)),
            active: AtomicBool::new(true),
        });
        let second = Arc::new(StageCounters {
            values: std::array::from_fn(|_| AtomicU64::new(0)),
            active: AtomicBool::new(true),
        });
        first.values[5].store(12_000, Ordering::Relaxed);
        second.values[5].store(3_000, Ordering::Relaxed);
        second.values[14].store(4_000, Ordering::Relaxed);
        let mut registry = vec![Arc::clone(&first), Arc::clone(&second)];

        let values = drain_counters(&mut registry);
        assert_eq!(values[5], 15_000);
        assert_eq!(values[14], 4_000);
        assert_eq!(first.values[5].load(Ordering::Relaxed), 0);
        assert_eq!(second.values[14].load(Ordering::Relaxed), 0);

        first.values[5].store(7, Ordering::Relaxed);
        first.active.store(false, Ordering::Release);
        let retired = drain_counters(&mut registry);
        assert_eq!(retired[5], 7);
        assert_eq!(registry.len(), 1);
        second.active.store(false, Ordering::Release);
        assert_eq!(drain_counters(&mut registry), [0; STAGES]);
        assert!(registry.is_empty());
    }

    #[test]
    fn only_submit_places_are_timed() {
        assert_eq!(stage_index(Place::AskOnce), Some(5));
        assert_eq!(stage_index(Place::Execute), Some(14));
        assert_eq!(stage_index(Place::Sync), Some(16));
        assert_eq!(stage_index(Place::Present), None);
        assert_eq!(stage_index(Place::Queue), None);
        assert_eq!(stage_index(Place::Most), None);
    }

    #[test]
    fn reports_top_stages_as_ms_per_frame() {
        let mut values = [0; STAGES];
        values[5] = 12_000;
        values[6] = 8_000;
        values[14] = 4_000;
        let line = format_report(4.0, values).unwrap();
        assert!(line.contains("ask-once 3.00 ms"), "{line}");
        assert!(line.contains("steps 2.00 ms"), "{line}");
        assert!(line.contains("execute 1.00 ms"), "{line}");
        assert!(format_report(0.0, [0; STAGES]).is_none());
        assert!(format_report(4.0, [0; STAGES]).is_none());
    }
}
