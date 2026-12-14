//! HDR10 presentation (`LARP_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and configures
//! the swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! The settings' `hdr`, `hdr_paper_white` and `hdr_peak_nits` rows (F10 and
//! `settings.ini`) ask for the same things as the variables. A variable
//! wins over its row, and that is decided in one place for all three:
//! `larp_hle::settings` gives the `ask_*` functions here the variable's
//! value where one is set, else the row's. What was asked is then taken
//! first for all three ([`hdr_wanted`], [`nits_wanted`]); the variable is
//! read here only with nothing asked (a value the settings do not take,
//! the old `DARNER_*` names).
//!
//! Ported from Darner (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// What the settings ask of HDR10 output: 0 nothing, 1 off, 2 on.
static HDR_ASKED: AtomicU8 = AtomicU8::new(0);
/// The paper white the settings ask for, as an `f32`'s bits; 0 nothing.
static PAPER_WHITE_ASKED: AtomicU32 = AtomicU32::new(0);
/// The peak luminance the settings ask for, as an `f32`'s bits; 0 nothing
/// (the display's own).
static MAX_NITS_ASKED: AtomicU32 = AtomicU32::new(0);

/// The settings' `hdr` row: on, off, or `None` for the layer's default
/// (the variable, else off). The swap chain's colour space is chosen once
/// ([`display_info`]), so it is for the next start.
pub fn ask_hdr(on: Option<bool>) {
    HDR_ASKED.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// The settings' `hdr_paper_white` row, in nits; `None` for the default
/// (the variable, else 150). Live: the composer reads it at every present.
pub fn ask_paper_white(nits: Option<f32>) {
    PAPER_WHITE_ASKED.store(asked_bits(nits, PAPER_WHITE_RANGE), Ordering::Relaxed);
}

/// The settings' `hdr_peak_nits` row: the peak luminance the title is told
/// the display has, which its own tone mapping aims at; `None` for the
/// display's own (the variable, else what DXGI reports). Read once
/// ([`display_info`]), so it is for the next start.
pub fn ask_max_nits(nits: Option<f32>) {
    MAX_NITS_ASKED.store(asked_bits(nits, MAX_NITS_RANGE), Ordering::Relaxed);
}

const PAPER_WHITE_RANGE: (f32, f32) = (80.0, 500.0);
const MAX_NITS_RANGE: (f32, f32) = (200.0, 10_000.0);

/// A value asked for as kept in its atomic: within `range`, 0 for none or
/// one that is not a number.
fn asked_bits(nits: Option<f32>, range: (f32, f32)) -> u32 {
    match nits {
        Some(v) if v.is_finite() => v.clamp(range.0, range.1).to_bits(),
        _ => 0,
    }
}

/// What [`asked_bits`] kept.
fn asked_nits(bits: u32) -> Option<f32> {
    (bits != 0).then(|| f32::from_bits(bits))
}

/// A number of nits: what the settings ask (the variable's value where one
/// is set, else the row's), else the variable as read here, as
/// [`hdr_wanted`] decides on and off.
fn nits_wanted(asked: Option<f32>, env: Option<f32>) -> Option<f32> {
    asked.or(env)
}

/// The peak a `LARP_HDR_MAX_NITS` value gives: none for one that is not a
/// number, else the number within 200..=10000.
fn env_max_nits(value: Option<&str>) -> Option<f32> {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|n| n.clamp(MAX_NITS_RANGE.0, MAX_NITS_RANGE.1))
}

/// Whether HDR10 output is on: what the settings ask (0 nothing, 1 off,
/// 2 on), else the variable.
fn hdr_wanted(asked: u8, env_on: bool) -> bool {
    match asked {
        1 => false,
        2 => true,
        _ => env_on,
    }
}

/// Whether HDR10 output was opted in, by `LARP_HDR=1` or the settings'
/// `hdr` row.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let env_on = *ON.get_or_init(|| {
        std::env::var("LARP_HDR").is_ok_and(|v| larp_core::switch::on_off(&v) == Some(true))
            || std::env::var("DARNER_HDR").is_ok_and(|v| larp_core::switch::on_off(&v) == Some(true))
    });
    hdr_wanted(HDR_ASKED.load(Ordering::Relaxed), env_on)
}

// Whether a `LARP_HDR` value asks for HDR10 is the shared switch
// reader's on-words (`larp_core::switch::on_off`: `1`, `on`, `true`,
// `yes`, any case, surrounding spaces left out -- a cmd line's
// `set LARP_HDR=1 && ...` leaves `1 `, which kept HDR off with nothing
// said). Anything else (`0`, `off`, `false`, `no`, blank, or a word
// nobody listed) does not ask, silently, as `LARP_HDR_PAPER_WHITE`'s
// reader also does for values that are not numbers.

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    };
    use windows::Win32::Graphics::Dxgi::DXGI_OUTPUT_DESC1;
    use windows::Win32::Graphics::Gdi::HMONITOR;

    use super::{
        OutputCandidate, is_primary_rect, luminance_from_desc, pick_output,
        swap_chain_color_space,
    };
    use super::{
        HDR_ASKED, MAX_NITS_RANGE, PAPER_WHITE_RANGE, ask_hdr, asked_bits, asked_nits, env_max_nits, env_paper_white,
        hdr_wanted, nits_wanted,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn the_settings_row_has_the_last_word_on_hdr_and_nothing_asked_leaves_the_variable() {
        assert!(!hdr_wanted(0, false), "off by default");
        assert!(hdr_wanted(0, true));
        assert!(!hdr_wanted(1, true));
        assert!(hdr_wanted(2, false));
    }

    #[test]
    fn on_off_paper_white_and_peak_are_decided_the_same_way() {
        // What the settings ask goes first for each (they hand over the
        // variable's value where one is set), the variable read here last.
        assert_eq!(nits_wanted(Some(203.0), Some(150.0)), Some(203.0));
        assert_eq!(nits_wanted(None, Some(150.0)), Some(150.0));
        assert_eq!(nits_wanted(None, None), None);
        for (asked, env) in [(Some(true), false), (Some(false), true), (None, true), (None, false)] {
            let code = match asked {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            };
            let nits = nits_wanted(asked.map(|on| if on { 1.0 } else { 0.0 }), Some(if env { 1.0 } else { 0.0 }));
            assert_eq!(hdr_wanted(code, env), nits == Some(1.0), "asked {asked:?}, variable {env}");
        }
    }

    #[test]
    fn the_peak_variable_is_a_number_within_its_range_or_nothing() {
        assert_eq!(env_max_nits(None), None);
        assert_eq!(env_max_nits(Some("bright")), None);
        assert_eq!(env_max_nits(Some("NaN")), None);
        assert_eq!(env_max_nits(Some(" 1450 ")), Some(1450.0));
        assert_eq!(env_max_nits(Some("50")), Some(200.0));
        assert_eq!(env_max_nits(Some("99999")), Some(10_000.0));
    }

    #[test]
    fn the_hdr_row_is_kept_as_asked_for_the_one_read_at_the_titles_question() {
        // `larp_hle::settings::load` asks before a title thread runs; the
        // title's question (`display_info`) reads this once.
        ask_hdr(Some(true));
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 2);
        ask_hdr(Some(false));
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 1);
        ask_hdr(None);
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_value_asked_for_is_kept_within_its_range_and_none_is_none() {
        assert_eq!(asked_nits(asked_bits(None, PAPER_WHITE_RANGE)), None);
        assert_eq!(asked_nits(asked_bits(Some(f32::NAN), PAPER_WHITE_RANGE)), None);
        assert_eq!(asked_nits(asked_bits(Some(203.0), PAPER_WHITE_RANGE)), Some(203.0));
        assert_eq!(asked_nits(asked_bits(Some(20.0), PAPER_WHITE_RANGE)), Some(80.0));
        assert_eq!(asked_nits(asked_bits(Some(900.0), PAPER_WHITE_RANGE)), Some(500.0));
        assert_eq!(asked_nits(asked_bits(Some(1500.0), MAX_NITS_RANGE)), Some(1500.0));
        assert_eq!(asked_nits(asked_bits(Some(50.0), MAX_NITS_RANGE)), Some(200.0));
        assert_eq!(asked_nits(asked_bits(Some(1e9), MAX_NITS_RANGE)), Some(10_000.0));
    }

    #[test]
    fn the_paper_white_is_150_unless_the_variable_says_a_number() {
        assert_eq!(env_paper_white(None), 150.0);
        assert_eq!(env_paper_white(Some("abc")), 150.0);
        assert_eq!(env_paper_white(Some("NaN")), 150.0);
        assert_eq!(env_paper_white(Some(" 203 ")), 203.0);
        assert_eq!(env_paper_white(Some("50")), 80.0);
        assert_eq!(env_paper_white(Some("2000")), 500.0);
    }

    #[test]
    fn hdr_is_asked_for_by_1_or_a_switch_on_word() {
        // Through the shared switch reader `hdr_enabled` uses.
        let asked_on = |v: &str| larp_core::switch::on_off(v) == Some(true);
        // `set LARP_HDR=1 && larp.exe ...` in cmd leaves `1 `.
        for v in [
            "1", "1 ", " 1", "\t1\r\n", "on", "ON", " on ", "true", "TRUE", " true ", "yes", "YES",
        ] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in [
            "", "0", " 0 ", "10", "2", "off", "OFF", "false", "no", "garbage",
        ] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }

    fn out(monitor: usize, attached: bool, primary: bool, hdr: bool) -> OutputCandidate {
        OutputCandidate {
            monitor,
            attached,
            primary,
            hdr,
        }
    }

    fn make_desc(
        monitor: usize,
        coords: [i32; 4],
        attached: bool,
        hdr: bool,
        nits: [f32; 3],
    ) -> DXGI_OUTPUT_DESC1 {
        DXGI_OUTPUT_DESC1 {
            DesktopCoordinates: RECT {
                left: coords[0],
                top: coords[1],
                right: coords[2],
                bottom: coords[3],
            },
            AttachedToDesktop: attached.into(),
            Monitor: HMONITOR(monitor as *mut _),
            ColorSpace: if hdr {
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            },
            MinLuminance: nits[0],
            MaxLuminance: nits[1],
            MaxFullFrameLuminance: nits[2],
            ..Default::default()
        }
    }

    #[test]
    fn mixed_sdr_primary_and_hdr_secondary_follows_presentation_monitor() {
        const SDR_PRIMARY: usize = 0x1001;
        const HDR_SECONDARY: usize = 0x2002;
        let descs = [
            make_desc(
                SDR_PRIMARY,
                [0, 0, 2560, 1440],
                true,
                false,
                [0.1, 300.0, 250.0],
            ),
            make_desc(
                HDR_SECONDARY,
                [2560, 0, 6400, 2160],
                true,
                true,
                [0.005, 800.0, 450.0],
            ),
        ];
        let candidates: Vec<OutputCandidate> =
            descs.iter().map(OutputCandidate::from_desc).collect();

        // Window on the SDR primary stays SDR even though an HDR secondary exists.
        let picked_primary = pick_output(&candidates, Some(SDR_PRIMARY));
        assert_eq!(picked_primary, Some(0));
        assert_eq!(
            picked_primary.and_then(|i| luminance_from_desc(&descs[i], None)),
            None
        );

        // Window on the HDR secondary picks that monitor and uses its own luminance.
        let picked_secondary = pick_output(&candidates, Some(HDR_SECONDARY));
        assert_eq!(picked_secondary, Some(1));
        assert_eq!(
            picked_secondary.and_then(|i| luminance_from_desc(&descs[i], None)),
            Some([0.005, 800.0, 450.0]),
        );

        let settings = asked_bits(Some(350.0), MAX_NITS_RANGE);
        assert_eq!(super::selected_luminance(&descs[1], settings, Some("900")), Some([0.005, 350.0, 350.0]));
        assert_eq!(super::selected_luminance(&descs[1], 0, Some("900")), Some([0.005, 900.0, 450.0]));
        assert_eq!(super::selected_luminance(&descs[0], settings, Some("900")), None);

        // When target HMONITOR is unavailable (e.g. None or 0), fallback still prefers
        // the attached primary display (SDR) over an HDR secondary.
        assert_eq!(pick_output(&candidates, None), Some(0));
        assert_eq!(pick_output(&candidates, Some(0)), Some(0));
    }

    #[test]
    fn mixed_hdr_primary_and_sdr_secondary_follows_presentation_monitor() {
        const HDR_PRIMARY: usize = 0x1001;
        const SDR_SECONDARY: usize = 0x2002;
        let descs = [
            make_desc(
                HDR_PRIMARY,
                [0, 0, 3840, 2160],
                true,
                true,
                [0.001, 1000.0, 400.0],
            ),
            make_desc(
                SDR_SECONDARY,
                [-1920, 0, 0, 1080],
                true,
                false,
                [0.1, 250.0, 200.0],
            ),
        ];
        let candidates: Vec<OutputCandidate> =
            descs.iter().map(OutputCandidate::from_desc).collect();

        let on_secondary = pick_output(&candidates, Some(SDR_SECONDARY));
        assert_eq!(on_secondary, Some(1));
        assert_eq!(
            on_secondary.and_then(|i| luminance_from_desc(&descs[i], None)),
            None
        );

        let on_primary = pick_output(&candidates, Some(HDR_PRIMARY));
        assert_eq!(on_primary, Some(0));
        assert_eq!(
            on_primary.and_then(|i| luminance_from_desc(&descs[i], None)),
            Some([0.001, 1000.0, 400.0]),
        );
    }

    #[test]
    fn pick_output_handles_dual_hdr_headless_adapter_and_fallbacks() {
        const MON_A: usize = 0x1001;
        const MON_B: usize = 0x2002;

        // Dual HDR: selecting each target picks that monitor's output.
        let dual_hdr = [out(MON_A, true, false, true), out(MON_B, true, true, true)];
        assert_eq!(pick_output(&dual_hdr, Some(MON_A)), Some(0));
        assert_eq!(pick_output(&dual_hdr, Some(MON_B)), Some(1));
        // Without a target monitor, attached primary wins over attached secondary.
        assert_eq!(pick_output(&dual_hdr, None), Some(1));

        // Attached primary beats detached output even without target match.
        assert_eq!(
            pick_output(
                &[
                    out(MON_A, false, false, true),
                    out(MON_B, true, true, false)
                ],
                None
            ),
            Some(1),
        );

        // Attached beats detached when primary is false and both are HDR.
        assert_eq!(
            pick_output(
                &[
                    out(MON_A, false, false, true),
                    out(MON_B, true, false, true)
                ],
                None
            ),
            Some(1),
        );

        // Multi-adapter / headless adapter 0: null HMONITOR on Wine/virtual driver
        // falls back to attached primary HDR (index 1).
        assert_eq!(
            pick_output(
                &[out(0, false, false, false), out(0, true, true, true)],
                Some(MON_A),
            ),
            Some(1),
        );

        // Defensive fallback: a driver/Wine stub reporting HDR10 without AttachedToDesktop.
        assert_eq!(pick_output(&[out(0, false, false, true)], None), Some(0));

        // Ties keep the earliest enumerated output.
        assert_eq!(
            pick_output(
                &[out(MON_A, true, true, true), out(MON_A, true, true, true)],
                Some(MON_A)
            ),
            Some(0),
        );

        // No outputs at all: nothing to query.
        assert_eq!(pick_output(&[], Some(MON_A)), None);
    }

    #[test]
    fn swap_chain_color_space_follows_submitted_plane_encoding() {
        assert_eq!(
            swap_chain_color_space(true, DXGI_FORMAT_R10G10B10A2_UNORM, true),
            (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, true)
        );
        assert_eq!(
            swap_chain_color_space(true, DXGI_FORMAT_R10G10B10A2_UNORM, false),
            (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, false)
        );
        assert_eq!(
            swap_chain_color_space(true, DXGI_FORMAT_R8G8B8A8_UNORM, true),
            (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, false)
        );
        assert_eq!(
            swap_chain_color_space(false, DXGI_FORMAT_R10G10B10A2_UNORM, true),
            (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, false)
        );
    }

    #[test]
    fn primary_rect_requires_origin_and_positive_extent() {
        assert!(is_primary_rect(0, 0, 2560, 1440));
        // Zero-initialized/empty rects must not count as the primary monitor.
        assert!(!is_primary_rect(0, 0, 0, 0));
        assert!(!is_primary_rect(0, 0, 2560, 0));
        // Offset secondary monitors are not primary.
        assert!(!is_primary_rect(2560, 0, 5120, 1440));
        assert!(!is_primary_rect(-1920, 0, 0, 1080));
    }
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// The paper white a `LARP_HDR_PAPER_WHITE` value gives: 150 for none or
/// one that is not a number, else the number within 80..=500.
fn env_paper_white(value: Option<&str>) -> f32 {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(150.0)
        .clamp(PAPER_WHITE_RANGE.0, PAPER_WHITE_RANGE.1)
}

/// SDR UI paper white brightness in nits on an HDR10 output: the settings'
/// `hdr_paper_white` row, else `LARP_HDR_PAPER_WHITE` (80..=500), else 150.
pub fn paper_white() -> f32 {
    static NITS: OnceLock<f32> = OnceLock::new();
    let env = || {
        *NITS.get_or_init(|| {
            let value = std::env::var("LARP_HDR_PAPER_WHITE").or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE")).ok();
            env_paper_white(value.as_deref())
        })
    };
    asked_nits(PAPER_WHITE_ASKED.load(Ordering::Relaxed)).unwrap_or_else(env)
}

/// Returns whether a Win32 desktop coordinate rectangle corresponds to the
/// primary monitor (origin at `(0, 0)` with non-empty extent).
fn is_primary_rect(left: i32, top: i32, right: i32, bottom: i32) -> bool {
    left == 0 && top == 0 && right > 0 && bottom > 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutputCandidate {
    monitor: usize,
    attached: bool,
    primary: bool,
    hdr: bool,
}

impl OutputCandidate {
    fn from_desc(desc: &DXGI_OUTPUT_DESC1) -> Self {
        let attached = desc.AttachedToDesktop.as_bool();
        let r = desc.DesktopCoordinates;
        Self {
            monitor: desc.Monitor.0 as usize,
            attached,
            primary: attached && is_primary_rect(r.left, r.top, r.right, r.bottom),
            hdr: desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        }
    }

    fn rank(self, target_monitor: Option<usize>) -> (bool, bool, bool, bool) {
        let matches_target = target_monitor.is_some_and(|m| m != 0 && self.monitor == m);
        (matches_target, self.attached, self.primary, self.hdr)
    }
}

/// Picks the DXGI output matching `target_monitor` when known, falling back across
/// all adapters in order: `(attached, primary, in_hdr10_mode)`.
///
/// Exact `HMONITOR` matching keeps a window on an SDR primary display in SDR even
/// when an HDR secondary display is present, and selects the secondary's output
/// when the window opens there. When `HMONITOR` is unavailable (e.g., virtual/Wine
/// drivers returning null), fallback prefers attached primary outputs while still
/// finding displays attached to secondary adapters.
///
/// Ties keep the earliest enumerated output.
fn pick_output(candidates: &[OutputCandidate], target_monitor: Option<usize>) -> Option<usize> {
    let mut best: Option<(usize, (bool, bool, bool, bool))> = None;
    for (idx, candidate) in candidates.iter().enumerate() {
        let rank = candidate.rank(target_monitor);
        if best.is_none_or(|(_, best_rank)| rank > best_rank) {
            best = Some((idx, rank));
        }
    }
    best.map(|(idx, _)| idx)
}

fn presentation_monitor(hwnd: Option<HWND>) -> Option<usize> {
    // SAFETY: `MonitorFromWindow` accepts any `HWND` (or fallback); `MonitorFromPoint`
    // queries the Win32 primary monitor at `(0, 0)`.
    let hmon = unsafe {
        match hwnd {
            Some(hwnd) => MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
        }
    };
    (hmon.0 as usize != 0).then_some(hmon.0 as usize)
}

fn output_name(desc: &DXGI_OUTPUT_DESC1) -> String {
    let end = desc
        .DeviceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.DeviceName.len());
    String::from_utf16_lossy(&desc.DeviceName[..end])
}

fn output_desc_for_monitor(target_monitor: Option<usize>) -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: `CreateDXGIFactory1` returns a newly created COM factory;
    // `EnumAdapters1` and `EnumOutputs` terminate with `DXGI_ERROR_NOT_FOUND`;
    // `IDXGIOutput6::GetDesc1` writes into a stack-allocated `DXGI_OUTPUT_DESC1`.
    let descs = unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        // Enumerate every output across every DXGI adapter: adapter 0 may have
        // no attached outputs (multi-GPU, passthrough VM with the display on
        // another card, or an iGPU enumerated before the dGPU), and on
        // multi-monitor setups the window's presentation monitor may not be
        // output 0 on adapter 0.
        let mut descs = Vec::new();
        for adapter_idx in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(adapter_idx) else {
                break;
            };
            for output_idx in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_idx) else {
                    break;
                };
                if let Some(desc) = output
                    .cast::<IDXGIOutput6>()
                    .ok()
                    .and_then(|o6| o6.GetDesc1().ok())
                {
                    descs.push(desc);
                }
            }
        }
        descs
    };
    let candidates: Vec<OutputCandidate> = descs.iter().map(OutputCandidate::from_desc).collect();
    pick_output(&candidates, target_monitor).map(|idx| descs[idx])
}

fn selected_luminance(d: &DXGI_OUTPUT_DESC1, settings: u32, env: Option<&str>) -> Option<[f32; 3]> {
    luminance_from_desc(d, nits_wanted(asked_nits(settings), env_max_nits(env)))
}

fn luminance_from_desc(d: &DXGI_OUTPUT_DESC1, override_max: Option<f32>) -> Option<[f32; 3]> {
    if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
        return None;
    }
    let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
        d.MinLuminance
    } else {
        0.001
    };
    let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
        d.MaxLuminance
    } else {
        1000.0
    };
    let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
        d.MaxFullFrameLuminance
    } else {
        max
    };
    if let Some(m) = override_max {
        max = m;
        max_full = max_full.min(m);
    }
    Some([min, max, max_full])
}

fn display_info_from_desc(desc: Option<DXGI_OUTPUT_DESC1>) -> Option<[f32; 3]> {
    static LAST_LOGGED: Mutex<Option<(usize, i32, bool)>> = Mutex::new(None);
    let log_key = match &desc {
        Some(d) => (d.Monitor.0 as usize, d.ColorSpace.0, true),
        None => (0, 0, false),
    };
    let should_log = {
        let mut last = LAST_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        if *last == Some(log_key) {
            false
        } else {
            *last = Some(log_key);
            true
        }
    };
    let Some(d) = desc else {
        if should_log {
            tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
        }
        return None;
    };
    let name = output_name(&d);
    if should_log {
        tracing::info!(
            asked_by = if HDR_ASKED.load(Ordering::Relaxed) == 2 { "the settings (the hdr row, or LARP_HDR through it)" } else { "the variable" },
            output = %name,
            attached = d.AttachedToDesktop.as_bool(),
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
    }
    let env = std::env::var("LARP_HDR_MAX_NITS").or_else(|_| std::env::var("DARNER_HDR_MAX_NITS")).ok();
    let info = selected_luminance(&d, MAX_NITS_ASKED.load(Ordering::Relaxed), env.as_deref());
    if info.is_none() && should_log {
        tracing::warn!(
            output = %name,
            color_space = d.ColorSpace.0,
            "HDR: Windows display is not in HDR mode; falling back to SDR"
        );
    }
    info
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `LARP_HDR=1` and the presentation monitor at HDR-request time is in HDR
/// mode.
///
/// Evaluated when the title queries `XDisplayTryEnableHdrMode`
/// (`try_enable_hdr`); moving the window later does not automatically
/// re-trigger title HDR negotiation, while [`apply_swap_chain`] keeps the swap
/// chain color space aligned with the title's submitted base-plane encoding
/// (`plane_hdr10`).
pub fn display_info() -> Option<[f32; 3]> {
    if !hdr_enabled() {
        return None;
    }
    let target = presentation_monitor(crate::host::presentation_window());
    display_info_from_desc(output_desc_for_monitor(target))
}

fn swap_chain_color_space(
    hdr_enabled: bool,
    format: DXGI_FORMAT,
    plane_hdr10: bool,
) -> (DXGI_COLOR_SPACE_TYPE, bool) {
    let want_hdr = hdr_enabled && format == DXGI_FORMAT_R10G10B10A2_UNORM && plane_hdr10;
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    (cs, want_hdr)
}

/// Configures the swap chain color space to match the encoding the title is
/// submitting (`plane_hdr10`, from the base plane's HDR10 color-space tag)
/// when `LARP_HDR=1` is active and the back buffer is 10-bit
/// (`DXGI_FORMAT_R10G10B10A2_UNORM`).
///
/// Following the submitted plane's encoding rather than re-querying the
/// current monitor keeps the swap chain in HDR10 (`G2084_P2020`) if the title
/// enabled HDR on an HDR display and later presents or resizes on an SDR
/// display while still submitting PQ frames (letting DWM tone-map instead of
/// mislabeling PQ pixels as SDR), and likewise avoids labeling SDR 10-bit
/// frames as PQ if moved onto an HDR display.
pub(crate) fn apply_swap_chain(
    swap_chain: &IDXGISwapChain3,
    format: DXGI_FORMAT,
    plane_hdr10: bool,
) {
    let (cs, want_hdr) = swap_chain_color_space(hdr_enabled(), format, plane_hdr10);
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    let was_active = HDR_ACTIVE.swap(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    } else if was_active {
        tracing::info!("swap chain: SDR (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709) active");
    }
}
