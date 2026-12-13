//! An opt-in record of the frames that took too long (`LARP_SPIKE_MS`, off by
//! default; set e.g. `50` to turn it on).
//!
//! The one-second frame line says what a frame costs on average; a hitch is
//! hidden in it. Here the host hands us the counters it already keeps once
//! per presented frame, and a frame whose interval crosses the threshold is
//! said with the counters' deltas for that interval: where the time went,
//! and what the title did meanwhile. The
//! record is off unless `LARP_SPIKE_MS` says otherwise, and the work on a
//! frame is a comparison against the last interval; a [`Spike`] is built,
//! and its line allocated, only when one is recorded.

use std::sync::OnceLock;
use std::time::Duration;

/// A snapshot of the counters a hitch's line is made of.
///
/// The fields are named as the one-second lines name them, so the host can
/// fill this from what it already reads there; each is either cumulative
/// since the start or reset by the one-second line, and [`Counters::delta`]
/// turns either into the interval's share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    /// CARD_CLOCK_US: idle, idle while the submitting thread worked, the
    /// submitting thread stood for the card, both queues running, graphics
    /// queue held, compute queue held (microseconds).
    pub card: [u64; 6],
    /// SUBMISSION_US: preparing, waiting for the card (microseconds).
    pub submissions: [u64; 2],
    /// PREPARING: copy microseconds, bytes.
    pub preparing: [u64; 2],
    /// COPY_BACK: copy-back microseconds, bytes.
    pub copy_back: [u64; 2],
    /// MADE, LOADED, MADE_HERE, making_now, waiting, KEPT_MS.
    pub pipelines: [u64; 6],
    /// TRANSLATION_NS: translated, waited for another thread's translation.
    pub translations: [u64; 2],
    /// HEAP_BUFFER_PASSES, HEAP_BUFFER_MICROS.
    pub heap: [u64; 2],
    /// Pager per-frame: refused, commits, decommits, SYSTEM_NS.
    pub pager: [u64; 4],
    /// Draws, dispatches, submissions started (cumulative).
    pub work: [u64; 3],
    /// Time in the one-second sweep (cumulative microseconds).
    pub sweep_us: u64,
    /// Whether both card-clock threads watched the queues: until they do,
    /// `card`'s idle share is 0 because it is unknown, not because the card
    /// was never idle.
    pub card_clock: bool,
}

/// `now` minus `last` for one counter array: a reset counter can be lower
/// than the snapshot before it, which is a fresh count, not a negative one.
fn sub<const N: usize>(now: [u64; N], last: [u64; N]) -> [u64; N] {
    std::array::from_fn(|i| now[i].saturating_sub(last[i]))
}

impl Counters {
    /// This snapshot's share since `last`.
    ///
    /// Everything is cumulative or reset by the one-second line, so the
    /// interval is the difference; `making_now` and `waiting` are gauges,
    /// though, and their current values are what a hitch is about.
    pub(crate) fn delta(&self, last: &Counters) -> Counters {
        let mut pipelines = sub(self.pipelines, last.pipelines);
        pipelines[3] = self.pipelines[3];
        pipelines[4] = self.pipelines[4];
        Counters {
            card: sub(self.card, last.card),
            submissions: sub(self.submissions, last.submissions),
            preparing: sub(self.preparing, last.preparing),
            copy_back: sub(self.copy_back, last.copy_back),
            pipelines,
            translations: sub(self.translations, last.translations),
            heap: sub(self.heap, last.heap),
            pager: sub(self.pager, last.pager),
            work: sub(self.work, last.work),
            sweep_us: self.sweep_us.saturating_sub(last.sweep_us),
            card_clock: self.card_clock,
        }
    }

    /// Makes this snapshot ready to be the `last` of the next interval,
    /// after the one-second line has swapped its counters to zero.
    ///
    /// Only what that line takes is cleared; translations, pipelines, work
    /// and the sweep are cumulative since the start and stay.
    pub(crate) fn taken(&mut self) {
        self.card = [0; 6];
        self.submissions = [0; 2];
        self.preparing = [0; 2];
        self.copy_back = [0; 2];
        self.heap = [0; 2];
        self.pager = [0; 4];
    }
}

/// One recorded hitch, with the counters' deltas over its interval.
///
/// The host fills [`Spike::submitting`] after [`Recorder::frame`] returns.
pub(crate) struct Spike {
    pub frame: u64,
    pub present: u64,
    pub ms: f64,
    pub prev_ms: f64,
    /// The interval was over five seconds: a pause, an alt-tab or a freeze,
    /// counted apart from the hitches.
    pub long: bool,
    pub counters: Counters, // deltas for this interval
    pub submitting: String, // filled by the host after frame()
}

/// A value with no line breaks: the submitting text must not split the
/// hitch's report.
fn flat(text: &str) -> String {
    text.replace('\n', " ").replace('\r', " ")
}

impl Spike {
    /// The hitch as one report for the log.
    ///
    /// The order follows the question a reader asks: how long, against what
    /// the card and our CPU were doing, then each counter that can explain
    /// the rest.
    pub(crate) fn line(&self) -> String {
        let c = &self.counters;
        let clock = if c.card_clock {
            let busy = (self.ms - c.card[0] as f64 / 1000.0).max(0.0);
            let our = c.card[1] as f64 / 1000.0;
            let idle = c.card[0].saturating_sub(c.card[1]) as f64 / 1000.0;
            format!(
                "card busy {busy:.1} ms, our CPU {our:.1} ms, title idle {idle:.1} ms; \
                 submitting stood {:.1} ms",
                c.card[2] as f64 / 1000.0
            )
        } else {
            "card clock unknown (no card clock)".to_owned()
        };
        let head = format!(
            "{}: {:.1} ms (previous {:.1} ms) at title frame {}, present {}; {clock}",
            if self.long { "gap" } else { "hitch" },
            self.ms,
            self.prev_ms,
            self.frame,
            self.present,
        );
        let counters = format!(
            "  prepare {:.1} ms; copies {:.1} ms {:.2} MB; copy-back {:.1} ms {:.2} MB; \
             lasting pipeline waits {:.1} ms; sweep {:.1} ms",
            c.submissions[0] as f64 / 1000.0,
            c.preparing[0] as f64 / 1000.0,
            c.preparing[1] as f64 / 1e6,
            c.copy_back[0] as f64 / 1000.0,
            c.copy_back[1] as f64 / 1e6,
            c.pipelines[5] as f64,
            c.sweep_us as f64 / 1000.0,
        );
        let channels = format!(
            "  heap {:.1} ms ({} passes); pager {:.1} ms ({} commits, {} decommits, {} refused); \
             translations {:.1} ms; pipelines {} made, {} loaded, {} made here, {} making, {} waiting; \
             draws {}, dispatches {}, submissions {}",
            c.heap[1] as f64 / 1000.0,
            c.heap[0],
            c.pager[3] as f64 / 1e6,
            c.pager[1],
            c.pager[2],
            c.pager[0],
            c.translations[0].saturating_add(c.translations[1]) as f64 / 1e6,
            c.pipelines[0],
            c.pipelines[1],
            c.pipelines[2],
            c.pipelines[3],
            c.pipelines[4],
            c.work[0],
            c.work[1],
            c.work[2],
        );
        let mut report = format!("{head}\n{counters}\n{channels}");
        if !self.submitting.is_empty() {
            report.push_str("; ");
            report.push_str(&flat(&self.submitting));
        }
        report
    }

    /// What the hitch is attributed to, by the card's counter.
    ///
    /// The card's idle share separates a title that could not feed the card
    /// from our CPU's work; half the frame's microseconds spent in one place
    /// names it. Without the card clock the cause is mixed.
    pub(crate) fn cause(&self) -> Cause {
        let ms_us = (self.ms * 1000.0).round() as u64;
        let card = &self.counters.card;
        if !self.counters.card_clock {
            return Cause::Mixed;
        }
        if card[1].saturating_mul(2) >= ms_us {
            Cause::OurCpu
        } else if ms_us.saturating_sub(card[0]).saturating_mul(2) >= ms_us {
            Cause::CardBusy
        } else if card[0].saturating_sub(card[1]).saturating_mul(2) >= ms_us {
            Cause::TitleIdle
        } else {
            Cause::Mixed
        }
    }
}

/// What a hitch is attributed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// Our CPU worked for half the hitch or more.
    OurCpu,
    /// The card was busy for half the hitch or more (our CPU was not).
    CardBusy,
    /// The card stood idle for half the hitch or more: the title did not feed it.
    TitleIdle,
    /// No one share is half the hitch.
    Mixed,
}

impl Cause {
    /// The cause's words for the summary.
    fn text(self) -> &'static str {
        match self {
            Cause::OurCpu => "our CPU",
            Cause::CardBusy => "card busy",
            Cause::TitleIdle => "title idle",
            Cause::Mixed => "mixed",
        }
    }
}

/// What the recorder reads from the environment once.
#[derive(Clone, Copy)]
struct Config {
    /// The interval at or above which a frame is a hitch; 0 disables.
    threshold_ms: u64,
    /// How many hitch lines a run prints; the rest go to the summary.
    most: u64,
}

/// `LARP_SPIKE_MS` and `LARP_SPIKE_MOST`, read once.
static CONFIG: OnceLock<Config> = OnceLock::new();

fn config() -> &'static Config {
    CONFIG.get_or_init(|| Config {
        threshold_ms: parse_threshold(std::env::var("LARP_SPIKE_MS").ok().as_deref()),
        most: parse_most(std::env::var("LARP_SPIKE_MOST").ok().as_deref()),
    })
}

/// `LARP_SPIKE_MS` in milliseconds: 0 (off) when unset, empty, junk or a
/// turn-off word. A positive number turns the record on.
fn parse_threshold(value: Option<&str>) -> u64 {
    let Some(value) = value else { return 0 };
    let value = value.trim();
    if value.is_empty()
        || value.eq_ignore_ascii_case("off")
        || value.eq_ignore_ascii_case("false")
        || value.eq_ignore_ascii_case("no")
    {
        return 0;
    }
    value.parse().unwrap_or(0)
}

/// `LARP_SPIKE_MOST`: 8 when unset or junk, clamped to 1..=32 so the log
/// cannot be flooded and a run always prints at least one line.
fn parse_most(value: Option<&str>) -> u64 {
    value
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(8)
        .clamp(1, 32)
}

/// Whether the hitch record is on (`LARP_SPIKE_MS` positive).
pub(crate) fn on() -> bool {
    config().threshold_ms != 0
}

/// Records the frames that cross the threshold, and the summary per line.
pub(crate) struct Recorder {
    threshold_ms: u64,
    most: u64,
    /// The counters of the last presented frame, for the next interval's delta.
    last: Counters,
    /// The last interval, which a hitch line shows as its previous.
    last_interval: Option<Duration>,
    /// Hitches recorded since the start (also the ordinal of the last).
    ordinal: u64,
    /// Since the last report: hitches, their milliseconds, and the worst;
    /// intervals over five seconds (a pause, alt-tab or freeze) apart.
    since_n: u64,
    since_ms: f64,
    since_worst: Option<(f64, u64, Cause)>,
    since_gaps: u64,
    since_gap_ms: f64,
    since_gap_worst: Option<(f64, u64)>,
    /// Report calls to skip before the next summary (the five-second line
    /// calls this; a minute between summaries).
    skip_reports: u8,
    /// Since the start, for the report's tail.
    run_n: u64,
    run_ms: f64,
    run_gaps: u64,
    run_gap_ms: f64,
}

impl Recorder {
    /// A recorder configured by the environment.
    pub(crate) fn new() -> Recorder {
        let config = config();
        Recorder::with(config.threshold_ms, config.most)
    }

    /// A recorder with `threshold_ms` and `most` given (tests, and callers
    /// that must not depend on the environment).
    pub(crate) fn with(threshold_ms: u64, most: u64) -> Recorder {
        Recorder {
            threshold_ms,
            most: most.clamp(1, 32),
            last: Counters::default(),
            last_interval: None,
            ordinal: 0,
            since_n: 0,
            since_ms: 0.0,
            since_worst: None,
            since_gaps: 0,
            since_gap_ms: 0.0,
            since_gap_worst: None,
            skip_reports: 0,
            run_n: 0,
            run_ms: 0.0,
            run_gaps: 0,
            run_gap_ms: 0.0,
        }
    }

    /// Whether frames are recorded at all.
    pub(crate) fn enabled(&self) -> bool {
        self.threshold_ms != 0
    }

    /// A frame was presented: record it if its interval crosses the
    /// threshold. The flag is whether it is one of the first [`Self::most`]
    /// hitches, whose full line the host prints; later ones are counted
    /// and summarized.
    pub(crate) fn frame(
        &mut self,
        interval: Duration,
        frame: u64,
        present: u64,
        counters: Counters,
    ) -> Option<(Spike, bool)> {
        if !self.enabled() {
            return None;
        }
        let ms = interval.as_secs_f64() * 1000.0;
        let prev_ms = self
            .last_interval
            .map_or(0.0, |last| last.as_secs_f64() * 1000.0);
        let delta = counters.delta(&self.last);
        self.last = counters;
        self.last_interval = Some(interval);
        // A gap is preserved whatever the hitch threshold is: the point of
        // the gap path is to keep a long pause, not to apply the normal
        // hitch cutoff to it. `LARP_SPIKE_MS=0` still turns the record off.
        let long = interval > Duration::from_secs(5);
        if interval < Duration::from_millis(self.threshold_ms) && !long {
            return None;
        }
        self.ordinal += 1;
        let ordinal = self.ordinal;
        let spike = Spike {
            frame,
            present,
            ms,
            prev_ms,
            long,
            counters: delta,
            submitting: String::new(),
        };
        Some((spike, ordinal <= self.most))
    }

    /// Records a hitch after the host has filled in its submitting text.
    ///
    /// The lines a run prints are capped by [`Self::frame`], but every hitch
    /// is counted here, so the summary is the census.
    pub(crate) fn note(&mut self, spike: &Spike) {
        if spike.long {
            self.since_gaps += 1;
            self.since_gap_ms += spike.ms;
            self.run_gaps += 1;
            self.run_gap_ms += spike.ms;
            if self
                .since_gap_worst
                .is_none_or(|(worst, _)| spike.ms > worst)
            {
                self.since_gap_worst = Some((spike.ms, spike.frame));
            }
            return;
        }
        let cause = spike.cause();
        self.since_n += 1;
        self.since_ms += spike.ms;
        self.run_n += 1;
        self.run_ms += spike.ms;
        if self
            .since_worst
            .is_none_or(|(worst, _, _)| spike.ms > worst)
        {
            self.since_worst = Some((spike.ms, spike.frame, cause));
        }
    }

    /// The summary of the hitches since the last report, if any.
    ///
    /// It counts every hitch, including those past [`Self::most`], because
    /// the lines a run prints are a sample and the summary is the census.
    /// A report is emitted at most once a minute: the five-second line calls
    /// this, and a sustained low frame rate must not flood the log.
    pub(crate) fn report(&mut self) -> Option<String> {
        // Count every call, including quiet stretches: a summary one minute
        // after the last one is due then, not one minute of reports later.
        self.skip_reports = self.skip_reports.saturating_sub(1);
        if self.since_n == 0 && self.since_gaps == 0 {
            return None;
        }
        if self.skip_reports > 0 {
            return None;
        }
        self.skip_reports = 12;
        let mut parts = Vec::new();
        if self.since_n > 0 {
            let (worst, frame, cause) = self.since_worst.unwrap_or((0.0, 0, Cause::Mixed));
            parts.push(format!(
                "hitches: {} >= {} ms since the last report, {:.1} s in all, the worst {:.1} ms at frame {} \
                 ({})",
                self.since_n,
                self.threshold_ms,
                self.since_ms / 1000.0,
                worst,
                frame,
                cause.text(),
            ));
        }
        if self.since_gaps > 0 {
            let (worst, frame) = self.since_gap_worst.unwrap_or((0.0, 0));
            parts.push(format!(
                "gaps over 5 s: {} ({:.1} s in all, the longest {:.1} ms at frame {frame})",
                self.since_gaps,
                self.since_gap_ms / 1000.0,
                worst,
            ));
        }
        parts.push(format!(
            "{} hitches and {} gaps since the start ({:.1} s and {:.1} s)",
            self.run_n,
            self.run_gaps,
            self.run_ms / 1000.0,
            self.run_gap_ms / 1000.0,
        ));
        self.since_n = 0;
        self.since_ms = 0.0;
        self.since_worst = None;
        self.since_gaps = 0;
        self.since_gap_ms = 0.0;
        self.since_gap_worst = None;
        Some(parts.join("; "))
    }

    /// The one-second line took its counters: the next delta starts at zero.
    pub(crate) fn taken(&mut self) {
        self.last.taken();
    }

    /// How many hitch lines a run prints.
    #[cfg(test)]
    pub(crate) fn most(&self) -> u64 {
        self.most
    }
}

#[cfg(test)]
mod tests {
    use super::{Cause, Counters, Recorder, Spike, parse_most, parse_threshold};
    use std::time::Duration;

    fn spike(ms: f64) -> Spike {
        Spike {
            frame: 123,
            present: 456,
            ms,
            prev_ms: 16.7,
            long: false,
            counters: Counters::default(),
            submitting: String::new(),
        }
    }

    #[test]
    fn parses_the_threshold() {
        assert_eq!(parse_threshold(None), 0);
        assert_eq!(parse_threshold(Some("")), 0);
        assert_eq!(parse_threshold(Some("0")), 0);
        assert_eq!(parse_threshold(Some(" 0 ")), 0);
        assert_eq!(parse_threshold(Some("off")), 0);
        assert_eq!(parse_threshold(Some("OFF")), 0);
        assert_eq!(parse_threshold(Some("false")), 0);
        assert_eq!(parse_threshold(Some("no")), 0);
        assert_eq!(parse_threshold(Some(" 50 ")), 50);
        assert_eq!(parse_threshold(Some("junk")), 0);
        assert_eq!(parse_threshold(Some("-1")), 0);
    }

    #[test]
    fn parses_most_and_clamps() {
        assert_eq!(parse_most(None), 8);
        assert_eq!(parse_most(Some("")), 8);
        assert_eq!(parse_most(Some("0")), 1);
        assert_eq!(parse_most(Some("1")), 1);
        assert_eq!(parse_most(Some(" 8 ")), 8);
        assert_eq!(parse_most(Some("32")), 32);
        assert_eq!(parse_most(Some("99")), 32);
        assert_eq!(parse_most(Some("junk")), 8);
    }

    #[test]
    fn delta_subtracts_counters_but_keeps_the_gauges() {
        let last = Counters {
            card: [10, 4, 3, 2, 1, 0],
            submissions: [7, 8],
            preparing: [1, 2],
            copy_back: [3, 4],
            pipelines: [10, 20, 30, 7, 9, 40],
            translations: [5, 6],
            heap: [2, 3],
            pager: [1, 2, 3, 4],
            work: [11, 12, 13],
            sweep_us: 100,
            card_clock: true,
        };
        let now = Counters {
            card: [15, 6, 5, 4, 3, 1],
            submissions: [9, 10],
            preparing: [11, 12],
            copy_back: [13, 14],
            pipelines: [14, 25, 36, 42, 77, 50],
            translations: [15, 16],
            heap: [5, 6],
            pager: [5, 6, 7, 8],
            work: [21, 22, 23],
            sweep_us: 250,
            card_clock: true,
        };
        let delta = now.delta(&last);
        assert_eq!(delta.card, [5, 2, 2, 2, 2, 1]);
        assert_eq!(delta.submissions, [2, 2]);
        assert_eq!(delta.preparing, [10, 10]);
        assert_eq!(delta.copy_back, [10, 10]);
        // making_now and waiting are gauges: the current values, not differences.
        assert_eq!(delta.pipelines, [4, 5, 6, 42, 77, 10]);
        assert_eq!(delta.translations, [10, 10]);
        assert_eq!(delta.heap, [3, 3]);
        assert_eq!(delta.pager, [4, 4, 4, 4]);
        assert_eq!(delta.work, [10, 10, 10]);
        assert_eq!(delta.sweep_us, 150);
        assert!(delta.card_clock);
        // A counter reset below the previous snapshot is zero, not negative.
        let zero = Counters::default().delta(&now);
        assert_eq!(zero.card, [0; 6]);
        assert_eq!(zero.pipelines, [0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn taken_clears_only_the_swapped_counters() {
        let mut counters = Counters {
            card: [1, 2, 3, 4, 5, 6],
            submissions: [7, 8],
            preparing: [9, 10],
            copy_back: [11, 12],
            pipelines: [13, 14, 15, 16, 17, 18],
            translations: [19, 20],
            heap: [21, 22],
            pager: [23, 24, 25, 26],
            work: [27, 28, 29],
            sweep_us: 30,
            card_clock: true,
        };
        counters.taken();
        assert_eq!(counters.card, [0; 6]);
        assert_eq!(counters.submissions, [0; 2]);
        assert_eq!(counters.preparing, [0; 2]);
        assert_eq!(counters.copy_back, [0; 2]);
        assert_eq!(counters.heap, [0; 2]);
        assert_eq!(counters.pager, [0; 4]);
        assert_eq!(counters.pipelines, [13, 14, 15, 16, 17, 18]);
        assert_eq!(counters.translations, [19, 20]);
        assert_eq!(counters.work, [27, 28, 29]);
        assert_eq!(counters.sweep_us, 30);
    }

    #[test]
    fn line_says_a_synthetic_400_ms_hitch() {
        let mut spike = spike(400.0);
        spike.counters = Counters {
            card: [390_000, 2_000, 1_000, 0, 0, 0],
            submissions: [1_500, 900],
            preparing: [1_200, 3_000_000],
            copy_back: [800, 2_000_000],
            pipelines: [12, 7, 3, 2, 1, 7_000],
            translations: [400_000, 100_000],
            heap: [4, 2_500],
            pager: [1, 2, 3, 4_000],
            work: [100, 50, 8],
            sweep_us: 1_500,
            card_clock: true,
        };
        let line = spike.line();
        assert!(line.starts_with("hitch: "), "{line}");
        assert!(line.contains("hitch: 400.0 ms"), "{line}");
        assert!(line.contains("card busy"), "{line}");
        assert!(line.contains("our CPU"), "{line}");
        assert!(line.contains("title idle"), "{line}");
        assert!(line.contains("lasting pipeline waits 7000.0 ms"), "{line}");
        assert!(line.contains("pipelines"), "{line}");
        assert_eq!(line.lines().count(), 3, "{line}");
        assert!(line.lines().all(|l| l.chars().count() <= 300), "{line}");
    }

    #[test]
    fn line_says_the_submitting_thread() {
        let mut spike = spike(80.0);
        spike.submitting = "render thread".into();
        let line = spike.line();
        assert!(line.contains("; render thread"), "{line}");
        assert_eq!(line.lines().count(), 3, "{line}");
    }

    #[test]
    fn cause_our_cpu() {
        let mut spike = spike(400.0);
        spike.counters.card_clock = true;
        spike.counters.card[1] = 200_000;
        assert_eq!(spike.cause(), Cause::OurCpu);
    }

    #[test]
    fn cause_card_busy() {
        let mut spike = spike(400.0);
        spike.counters.card_clock = true;
        spike.counters.card[0] = 100_000;
        assert_eq!(spike.cause(), Cause::CardBusy);
    }

    #[test]
    fn cause_title_idle() {
        let mut spike = spike(400.0);
        spike.counters.card_clock = true;
        spike.counters.card[0] = 300_000;
        assert_eq!(spike.cause(), Cause::TitleIdle);
    }

    #[test]
    fn cause_mixed() {
        let mut spike = spike(400.0);
        spike.counters.card_clock = true;
        spike.counters.card[0] = 250_000;
        spike.counters.card[1] = 100_000;
        assert_eq!(spike.cause(), Cause::Mixed);
    }

    #[test]
    fn cause_without_a_card_clock_is_mixed() {
        let mut spike = spike(400.0);
        spike.counters.card[0] = 400_000;
        assert_eq!(spike.cause(), Cause::Mixed);
    }

    #[test]
    fn recorder_caps_the_lines_but_reports_every_hitch() {
        let mut recorder = Recorder::with(50, 2);
        assert!(recorder.enabled());
        assert_eq!(recorder.most(), 2);
        let mut printed = Vec::new();
        for i in 0..3u64 {
            let (spike, line) = recorder
                .frame(Duration::from_millis(100), i, i + 1, Counters::default())
                .expect("a 100 ms frame is a hitch");
            assert_eq!(spike.frame, i);
            assert_eq!(spike.present, i + 1);
            if i > 0 {
                assert!((spike.prev_ms - 100.0).abs() < 1e-9, "{}", spike.prev_ms);
            }
            recorder.note(&spike);
            printed.push(line);
        }
        assert_eq!(printed, [true, true, false]);
        let report = recorder.report().expect("three hitches");
        assert!(report.contains("hitches: 3 >= 50 ms"), "{report}");
        assert!(report.contains("the worst 100.0 ms"), "{report}");
        assert!(
            report.contains("3 hitches and 0 gaps since the start"),
            "{report}"
        );
        assert_eq!(recorder.report(), None);
    }

    #[test]
    fn a_gap_is_recorded_even_below_a_high_threshold() {
        let mut recorder = Recorder::with(10_000, 8);
        recorder.frame(Duration::ZERO, 0, 1, Counters::default());
        let (spike, _) = recorder
            .frame(Duration::from_secs(6), 1, 2, Counters::default())
            .expect("a gap over five seconds is recorded below a 10 s threshold");
        assert!(spike.long);
        assert!(spike.line().starts_with("gap: "), "{}", spike.line());
        recorder.note(&spike);
        let report = recorder.report().expect("one gap");
        assert!(report.contains("gaps over 5 s: 1"), "{report}");
    }

    #[test]
    fn the_first_interval_is_baselined_not_cumulative() {
        let mut recorder = Recorder::with(10, 8);
        let counters = Counters {
            pipelines: [1_834, 900, 700, 3, 4, 8_000],
            ..Counters::default()
        };
        // The first present has no interval: it only sets the baseline.
        assert!(recorder.frame(Duration::ZERO, 0, 1, counters).is_none());
        let (spike, _) = recorder
            .frame(Duration::from_millis(100), 1, 2, counters)
            .expect("a 100 ms frame is a hitch");
        assert_eq!(spike.counters.pipelines[0], 0);
        assert_eq!(spike.counters.pipelines[5], 0);
    }

    #[test]
    fn a_gap_longer_than_five_seconds_is_counted_apart() {
        let mut recorder = Recorder::with(50, 8);
        recorder.frame(Duration::ZERO, 0, 1, Counters::default());
        let (spike, _) = recorder
            .frame(Duration::from_secs(6), 1, 2, Counters::default())
            .expect("a gap over five seconds is recorded");
        assert!(spike.long);
        assert!(spike.line().starts_with("gap: "), "{}", spike.line());
        recorder.note(&spike);
        let report = recorder.report().expect("one gap");
        assert!(report.contains("gaps over 5 s: 1"), "{report}");
        assert!(!report.contains("hitches:"), "{report}");
    }

    #[test]
    fn the_summary_is_at_most_once_a_minute() {
        let mut recorder = Recorder::with(50, 8);
        let record = |recorder: &mut Recorder| {
            let (spike, _) = recorder
                .frame(Duration::from_millis(100), 1, 2, Counters::default())
                .expect("a 100 ms frame is a hitch");
            recorder.note(&spike);
            recorder.report()
        };
        assert!(record(&mut recorder).is_some());
        for _ in 0..11 {
            assert!(record(&mut recorder).is_none());
        }
        assert!(record(&mut recorder).is_some());
    }

    #[test]
    fn quiet_calls_count_toward_the_summary_interval() {
        let mut recorder = Recorder::with(50, 8);
        let record = |recorder: &mut Recorder| {
            let (spike, _) = recorder
                .frame(Duration::from_millis(100), 1, 2, Counters::default())
                .expect("a 100 ms frame is a hitch");
            recorder.note(&spike);
            recorder.report()
        };
        assert!(record(&mut recorder).is_some(), "the first hitch reports");
        // Twelve quiet polls (no hitches) still consume the minute's skips.
        for _ in 0..12 {
            assert!(recorder.report().is_none());
        }
        // The next hitch reports at once rather than waiting another minute.
        assert!(record(&mut recorder).is_some(), "a hitch after a quiet minute reports");
    }
}
