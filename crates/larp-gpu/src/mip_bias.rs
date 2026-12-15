//! Opt-in texture LOD bias for the title's dynamic sampler descriptors.
//!
//! The offset is added to the title's own MipLODBias. Static samplers in root
//! signatures are not changed. Bias is baked at descriptor creation: existing
//! slots are never rewritten. Automatic modes use the selected scale before the
//! first dispatch and measured dimensions afterward; without an active upscaler
//! ratio, automatic modes keep the title's bias; explicit numeric offsets still apply. The default is off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

const SWITCH: &str = "LARP_MIP_BIAS";
const MAX_OFFSET: f32 = 16.0;
#[cfg(any(feature = "diagnostics", test))]
const SUMMARY_SAMPLERS: u64 = 256;
#[cfg(any(feature = "diagnostics", test))]
const SUMMARY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Off,
    Auto,
    AutoSoft,
    Offset(f32),
}

fn parse(value: &str) -> Option<Mode> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
        .trim();
    if value.is_empty() {
        return Some(Mode::Off);
    }
    match larp_core::switch::match_word(value, &["off", "auto", "auto-soft"]) {
        Some("off") => return Some(Mode::Off),
        Some("auto") => return Some(Mode::Auto),
        Some("auto-soft") => return Some(Mode::AutoSoft),
        _ => {}
    }
    value
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| Mode::Offset(value.clamp(-MAX_OFFSET, MAX_OFFSET)))
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var_os(SWITCH) {
        None => Mode::Off,
        Some(value) => match value.to_str() {
            Some(value) => parse(value).unwrap_or_else(|| {
                tracing::warn!(
                    value = %value,
                    "LARP_MIP_BIAS: invalid value; leaving the title's bias unchanged (said once)"
                );
                Mode::Off
            }),
            None => {
                tracing::warn!(
                    value = ?value,
                    "LARP_MIP_BIAS: value is not Unicode text; leaving the title's bias unchanged (said once)"
                );
                Mode::Off
            }
        },
    })
}

fn uses_measured_ratio(mode: Mode) -> bool {
    matches!(mode, Mode::Auto | Mode::AutoSoft)
}

/// Whether dispatch should publish the measured ratio. Off and explicit-offset
/// modes never need per-dispatch ratio work.
pub(crate) fn needs_ratio() -> bool {
    uses_measured_ratio(mode())
}

/// The largest render/display ratio across the two axes. Taking the larger
/// ratio avoids a stronger bias on the axis rounded more by the 16-pixel grid.
pub(crate) fn ratio_from_dimensions(render: [u32; 2], display: [u32; 2]) -> Option<f32> {
    if render.contains(&0) || display.contains(&0) {
        return None;
    }
    let ratio = (render[0] as f32 / display[0] as f32).max(render[1] as f32 / display[1] as f32);
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

/// One coherent render/display ratio for sampler creation. A single atomic
/// value prevents readers from combining dimensions from different dispatches.
pub(crate) struct RatioSnapshot(AtomicU32);

impl RatioSnapshot {
    pub(crate) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Publish a ratio computed from one dispatch's local dimension tuple.
    /// Zero means dimensions are not available and the caller should use the
    /// selected-scale fallback.
    pub(crate) fn publish(&self, render: [u32; 2], display: [u32; 2]) {
        let bits = ratio_from_dimensions(render, display)
            .unwrap_or(0.0)
            .to_bits();
        self.0.store(bits, Relaxed);
    }

    /// Invalidate the previous context until its first dispatch.
    pub(crate) fn clear(&self) {
        self.0.store(0, Relaxed);
    }

    pub(crate) fn load(&self) -> Option<f32> {
        let ratio = f32::from_bits(self.0.load(Relaxed));
        (ratio.is_finite() && ratio > 0.0).then_some(ratio)
    }
}

fn render_ratio() -> Option<f32> {
    crate::dlss::mip_bias_ratio()
}

fn offset(mode: Mode, ratio: Option<f32>) -> f32 {
    let log_ratio = ratio
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        .map(f32::log2);
    let value = match mode {
        Mode::Off => 0.0,
        Mode::Auto => log_ratio.map_or(0.0, |value| value - 1.0),
        Mode::AutoSoft => log_ratio.unwrap_or(0.0),
        Mode::Offset(value) => value,
    };
    if value.is_finite() {
        value.clamp(-MAX_OFFSET, MAX_OFFSET)
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Changed,
    Same,
    Comparison,
    Reduction,
    FlatLod,
    Point,
}

fn apply(mut desc: D3D12_SAMPLER_DESC, offset: f32) -> (D3D12_SAMPLER_DESC, Verdict) {
    if offset == 0.0 {
        return (desc, Verdict::Same);
    }

    let filter = desc.Filter.0 as u32;
    let reduction = (filter >> 7) & 3;
    let verdict = match reduction {
        1 => Verdict::Comparison,
        2 | 3 => Verdict::Reduction,
        _ if desc.MinLOD >= desc.MaxLOD => Verdict::FlatLod,
        // Point minification and magnification are treated as data sampling,
        // even with a linear mip filter. This is a conservative heuristic;
        // anisotropic filters remain eligible.
        _ if filter & 0x40 == 0 && filter & 0x14 == 0 => Verdict::Point,
        _ => {
            let own = if desc.MipLODBias.is_finite() {
                desc.MipLODBias
            } else {
                0.0
            };
            let adjusted = (own + offset).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX);
            if adjusted == desc.MipLODBias {
                Verdict::Same
            } else {
                desc.MipLODBias = adjusted;
                Verdict::Changed
            }
        }
    };
    (desc, verdict)
}

fn adjust_with(
    desc: D3D12_SAMPLER_DESC,
    mode: Mode,
    ratio: Option<f32>,
) -> (D3D12_SAMPLER_DESC, Verdict) {
    if mode == Mode::Off {
        return (desc, Verdict::Same);
    }
    apply(desc, offset(mode, ratio))
}

fn describe(mode: Mode) -> String {
    match mode {
        Mode::Off => "off".into(),
        Mode::Auto => "auto (log2(render/display) - 1)".into(),
        Mode::AutoSoft => "auto-soft (log2(render/display))".into(),
        Mode::Offset(value) => format!("offset {value:+.3}"),
    }
}

/// Adds the configured offset to a title-created sampler. Off by default;
/// the disabled path returns the descriptor unchanged.
pub(crate) fn adjust(desc: D3D12_SAMPLER_DESC) -> D3D12_SAMPLER_DESC {
    let mode = mode();
    if mode == Mode::Off {
        return desc;
    }
    let ratio = matches!(mode, Mode::Auto | Mode::AutoSoft)
        .then(render_ratio)
        .flatten();
    let (adjusted, verdict) = adjust_with(desc, mode, ratio);

    #[cfg(any(feature = "diagnostics", test))]
    stats::record(desc.MipLODBias, verdict, mode, ratio);

    #[cfg(not(any(feature = "diagnostics", test)))]
    {
        let _ = verdict;
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.load(Relaxed) && !LOGGED.swap(true, Relaxed) {
            tracing::info!(
                mode = %describe(mode),
                offset = offset(mode, ratio),
                render_display_ratio = ratio.unwrap_or(0.0),
                "LARP_MIP_BIAS: active"
            );
        }
    }

    adjusted
}

/// Gives diagnostics a periodic chance to emit the sampler histogram even when
/// no sampler has been created since the timeout elapsed.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    stats::report();
}

#[cfg(any(feature = "diagnostics", test))]
mod stats {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    const EDGES: [f32; 6] = [-1.0, -0.5, -0.01, 0.01, 0.5, 1.0];
    const LABELS: [&str; 7] = ["<-1", "-1..-0.5", "-0.5..0", "0", "0..0.5", "0.5..1", ">1"];

    static SUMMARISED: AtomicBool = AtomicBool::new(false);

    #[derive(Default)]
    struct Stats {
        first: Option<Instant>,
        announced: bool,
        summarised: bool,
        total: u64,
        buckets: [u64; 7],
        changed: u64,
        same: u64,
        kept: [u64; 4],
        without_ratio: u64,
    }

    impl Stats {
        fn add(&mut self, own: f32, verdict: Verdict) {
            self.total += 1;
            let own = if own.is_finite() { own } else { 0.0 };
            let bucket = EDGES
                .iter()
                .position(|&edge| own < edge)
                .unwrap_or(EDGES.len());
            self.buckets[bucket] += 1;
            match verdict {
                Verdict::Changed => self.changed += 1,
                Verdict::Same => self.same += 1,
                Verdict::Comparison => self.kept[0] += 1,
                Verdict::Reduction => self.kept[1] += 1,
                Verdict::FlatLod => self.kept[2] += 1,
                Verdict::Point => self.kept[3] += 1,
            }
        }

        fn should_summarise(&self, now: Instant) -> bool {
            !self.summarised
                && (self.total >= SUMMARY_SAMPLERS
                    || self
                        .first
                        .is_some_and(|first| now.duration_since(first) >= SUMMARY_AFTER))
        }

        fn summary(&self) -> String {
            let histogram = LABELS
                .iter()
                .zip(self.buckets)
                .map(|(label, count)| format!("{label}: {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "LARP_MIP_BIAS: {} samplers; incoming title biases {histogram}; changed {}, unchanged {}, kept: comparison {}, min/max {}, flat LOD {}, point {}; automatic samplers created without an active ratio {}",
                self.total,
                self.changed,
                self.same,
                self.kept[0],
                self.kept[1],
                self.kept[2],
                self.kept[3],
                self.without_ratio
            )
        }
    }

    fn stats() -> &'static Mutex<Stats> {
        static STATS: OnceLock<Mutex<Stats>> = OnceLock::new();
        STATS.get_or_init(Mutex::default)
    }

    pub(super) fn record(own: f32, verdict: Verdict, mode: Mode, ratio: Option<f32>) {
        if SUMMARISED.load(Relaxed) {
            return;
        }
        let mut stats = stats().lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        stats.first.get_or_insert(now);
        if !stats.announced {
            stats.announced = true;
            tracing::info!(
                mode = %describe(mode),
                offset = offset(mode, ratio),
                render_display_ratio = ratio.unwrap_or(0.0),
                "LARP_MIP_BIAS: active"
            );
        }
        if ratio.is_none() && matches!(mode, Mode::Auto | Mode::AutoSoft) {
            stats.without_ratio += 1;
        }
        stats.add(own, verdict);
        if stats.should_summarise(now) {
            stats.summarised = true;
            SUMMARISED.store(true, Relaxed);
            tracing::info!("{}", stats.summary());
        }
    }

    pub(super) fn report() {
        if SUMMARISED.load(Relaxed) {
            return;
        }
        let mut stats = stats().lock().unwrap_or_else(|error| error.into_inner());
        if stats.should_summarise(Instant::now()) {
            stats.summarised = true;
            SUMMARISED.store(true, Relaxed);
            tracing::info!("{}", stats.summary());
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn summary_becomes_due_after_timeout_without_another_sampler() {
            let now = Instant::now();
            let mut stats = Stats::default();
            stats.first = Some(now);
            stats.total = 86;
            assert!(!stats.should_summarise(now));
            assert!(stats.should_summarise(now + SUMMARY_AFTER));
        }

        #[test]
        fn histogram_buckets_incoming_biases_and_verdicts() {
            let mut stats = Stats::default();
            for (own, verdict) in [
                (-2.0, Verdict::Changed),
                (-1.0, Verdict::Changed),
                (0.0, Verdict::Same),
                (0.0, Verdict::Point),
                (0.4, Verdict::Comparison),
                (7.0, Verdict::Reduction),
                (f32::NAN, Verdict::FlatLod),
            ] {
                stats.add(own, verdict);
            }
            assert_eq!(stats.buckets, [1, 1, 0, 3, 1, 0, 1]);
            assert_eq!(
                (stats.total, stats.changed, stats.same, stats.kept),
                (7, 2, 1, [1, 1, 1, 1])
            );
            assert!(stats.summary().contains("7 samplers"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear_desc(comparison: i32) -> D3D12_SAMPLER_DESC {
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER(0x15),
            MipLODBias: 0.25,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC(comparison),
            MaxLOD: 1000.0,
            ..Default::default()
        }
    }

    fn console_desc(compare: u32) -> D3D12_SAMPLER_DESC {
        let mut words = [0u32; 27];
        words[1] = 1;
        words[2] = 1;
        words[3] = 2;
        words[10] = 1000.0f32.to_bits();
        words[16] = compare;
        crate::sampler::console(&words, false)
    }

    #[test]
    fn switch_parses_modes_and_clamps_numeric_offsets() {
        assert_eq!(parse(""), Some(Mode::Off));
        assert_eq!(parse("off"), Some(Mode::Off));
        assert_eq!(parse(" auto "), Some(Mode::Auto));
        assert_eq!(parse("AUTO-SOFT"), Some(Mode::AutoSoft));
        assert_eq!(parse("\"auto\""), Some(Mode::Auto));
        assert_eq!(parse(" \"AUTO-SOFT\" "), Some(Mode::AutoSoft));
        assert_eq!(parse("\"-1.5\""), Some(Mode::Offset(-1.5)));
        assert_eq!(parse("-1.5"), Some(Mode::Offset(-1.5)));
        assert_eq!(parse("0.5"), Some(Mode::Offset(0.5)));
        assert_eq!(parse("-99"), Some(Mode::Offset(-MAX_OFFSET)));
        assert_eq!(parse("99"), Some(Mode::Offset(MAX_OFFSET)));
        assert_eq!(parse("NaN"), None);
        assert_eq!(parse("inf"), None);
        assert_eq!(parse("nonsense"), None);
    }

    #[test]
    fn automatic_offsets_follow_the_render_to_display_ratio() {
        let close = |actual: f32, expected: f32| (actual - expected).abs() < 1e-3;
        assert!(close(offset(Mode::Auto, Some(0.5)), -2.0));
        assert!(close(offset(Mode::Auto, Some(0.6667)), -1.585));
        assert!(close(offset(Mode::AutoSoft, Some(0.5)), -1.0));
        assert!(close(offset(Mode::AutoSoft, Some(0.6667)), -0.585));
        for ratio in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f32::NAN),
            Some(f32::INFINITY),
        ] {
            assert_eq!(offset(Mode::Auto, ratio), 0.0, "{ratio:?}");
            assert_eq!(offset(Mode::AutoSoft, ratio), 0.0, "{ratio:?}");
        }
        assert_eq!(offset(Mode::Offset(-1.5), None), -1.5);
        assert_eq!(offset(Mode::Off, Some(0.5)), 0.0);
    }

    #[test]
    fn only_automatic_modes_need_a_measured_ratio() {
        assert!(uses_measured_ratio(Mode::Auto));
        assert!(uses_measured_ratio(Mode::AutoSoft));
        assert!(!uses_measured_ratio(Mode::Off));
        assert!(!uses_measured_ratio(Mode::Offset(1.0)));
    }

    #[test]
    fn ratio_uses_the_more_conservative_axis_and_rejects_zero_dimensions() {
        assert_eq!(ratio_from_dimensions([960, 540], [1920, 1080]), Some(0.5));
        assert_eq!(
            ratio_from_dimensions([960, 544], [1920, 1080]),
            Some(544.0 / 1080.0)
        );
        assert_eq!(ratio_from_dimensions([0, 540], [1920, 1080]), None);
        assert_eq!(ratio_from_dimensions([960, 540], [1920, 0]), None);
    }

    #[test]
    fn ratio_snapshot_never_exposes_mixed_dimensions_during_updates() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let snapshot = Arc::new(RatioSnapshot::new());
        let a = ([800, 600], [1600, 900]);
        let b = ([1200, 900], [2400, 1800]);
        let expected_a = ratio_from_dimensions(a.0, a.1).unwrap();
        let expected_b = ratio_from_dimensions(b.0, b.1).unwrap();
        assert_ne!(expected_a, expected_b);
        snapshot.publish(a.0, a.1);

        let running = Arc::new(AtomicBool::new(true));
        let ready = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));
        let writer_snapshot = Arc::clone(&snapshot);
        let writer_running = Arc::clone(&running);
        let writer_ready = Arc::clone(&ready);
        let writer_barrier = Arc::clone(&barrier);
        let writer = std::thread::spawn(move || {
            writer_barrier.wait();
            writer_snapshot.publish(a.0, a.1);
            writer_snapshot.publish(b.0, b.1);
            writer_ready.store(true, Ordering::Release);
            let mut use_b = false;
            while writer_running.load(Ordering::Relaxed) {
                let (render, display) = if use_b { b } else { a };
                writer_snapshot.publish(render, display);
                use_b = !use_b;
                std::hint::spin_loop();
            }
        });

        barrier.wait();
        while !ready.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        for _ in 0..100_000 {
            let observed = snapshot.load().expect("a published ratio is available");
            assert!(
                observed == expected_a || observed == expected_b,
                "observed a mixed-dimension ratio: {observed}"
            );
        }
        running.store(false, Ordering::Relaxed);
        writer.join().unwrap();

        snapshot.clear();
        assert_eq!(snapshot.load(), None);
    }

    #[test]
    fn offset_adds_to_the_titles_bias_and_clamps_to_d3d12_limits() {
        let own = linear_desc(0);
        let (adjusted, verdict) = apply(own, -1.5);
        assert_eq!((adjusted.MipLODBias, verdict), (-1.25, Verdict::Changed));
        assert_eq!(adjusted.Filter, own.Filter);
        assert_eq!(adjusted.ComparisonFunc, own.ComparisonFunc);
        assert_eq!(adjusted.MaxLOD, own.MaxLOD);

        let (adjusted, _) = apply(own, -100.0);
        assert_eq!(adjusted.MipLODBias, D3D12_MIP_LOD_BIAS_MIN);
        let (adjusted, _) = apply(own, 100.0);
        assert_eq!(adjusted.MipLODBias, D3D12_MIP_LOD_BIAS_MAX);

        let mut nan = own;
        nan.MipLODBias = f32::NAN;
        let (unchanged, verdict) = apply(nan, 0.0);
        assert_eq!(verdict, Verdict::Same);
        assert!(unchanged.MipLODBias.is_nan());
    }

    #[test]
    fn ordinary_samplers_with_none_or_always_comparison_func_are_adjusted() {
        for comparison in [0, 8] {
            let (adjusted, verdict) = apply(linear_desc(comparison), -1.0);
            assert_eq!(verdict, Verdict::Changed, "ComparisonFunc={comparison}");
            assert_eq!(adjusted.MipLODBias, -0.75);
        }

        let (console_always, verdict) = apply(console_desc(8), -1.0);
        assert_eq!(verdict, Verdict::Changed);
        assert_eq!(console_always.MipLODBias, -1.0);
    }

    #[test]
    fn comparison_and_reduction_filters_are_kept_by_filter_bits() {
        let mut comparison = linear_desc(0);
        comparison.Filter = D3D12_FILTER(0x95);
        assert_eq!(apply(comparison, -1.0).1, Verdict::Comparison);

        for filter in [0x115, 0x195] {
            let mut reduction = linear_desc(0);
            reduction.Filter = D3D12_FILTER(filter);
            assert_eq!(apply(reduction, -1.0).1, Verdict::Reduction);
        }
    }

    #[test]
    fn flat_lod_and_point_samplers_are_kept() {
        let mut flat = linear_desc(0);
        flat.MinLOD = 3.0;
        flat.MaxLOD = 3.0;
        assert_eq!(apply(flat, -1.0).1, Verdict::FlatLod);

        let mut point = linear_desc(0);
        point.Filter = D3D12_FILTER(0);
        assert_eq!(apply(point, -1.0).1, Verdict::Point);
        point.Filter = D3D12_FILTER(1);
        assert_eq!(apply(point, -1.0).1, Verdict::Point);

        for filter in [0x54, 0x55] {
            point.Filter = D3D12_FILTER(filter);
            assert_eq!(apply(point, -1.0).1, Verdict::Changed);
        }
    }

    #[test]
    fn disabled_mode_returns_the_descriptor_unchanged() {
        let mut desc = linear_desc(8);
        desc.MipLODBias = f32::NAN;
        let (unchanged, verdict) = adjust_with(desc, Mode::Off, Some(0.5));
        assert_eq!(verdict, Verdict::Same);
        assert!(unchanged.MipLODBias.is_nan());
        assert_eq!(unchanged.ComparisonFunc, desc.ComparisonFunc);
    }
}
