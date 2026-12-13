//! The virtual HUD's stage and per-present UI state, and the experimental
//! minimap placement and scale, applied before HUD composition.
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;

static EDGES: AtomicBool = AtomicBool::new(false);
static SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static LIVE: AtomicBool = AtomicBool::new(false);
static ACTIVE_STAGE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HudState {
    #[default]
    OtherMenu,
    Gameplay,
    Pause,
    Startup,
    Loading,
    Video,
    Map,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Frame {
    pub state: HudState,
    pub canvas: Option<(u32, u32)>,
    pub centered: bool,
}

static PROBE: OnceLock<fn() -> HudState> = OnceLock::new();
static FRAME: AtomicU8 = AtomicU8::new(HudState::OtherMenu as u8);
static MOVIE_UNTIL: AtomicU64 = AtomicU64::new(0);
static INTRO_UNTIL: AtomicU64 = AtomicU64::new(0);
static MAP_UNTIL: AtomicU64 = AtomicU64::new(0);

pub fn set_state_probe(probe: fn() -> HudState) {
    if PROBE.set(probe).is_err() {
        tracing::warn!("virtual HUD: a second UI state probe was refused; the first stays");
    }
}

pub fn note_movie() {
    if PROBE.get().is_some() {
        MOVIE_UNTIL.fetch_max(crate::queue::presented().saturating_add(4), Ordering::Relaxed);
    }
}

pub fn note_map_cursor() {
    MAP_UNTIL.fetch_max(crate::queue::presented().saturating_add(2), Ordering::Relaxed);
}

pub fn note_intro() {
    let frame = crate::queue::presented();
    let previous = INTRO_UNTIL.fetch_max(frame.saturating_add(4), Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    if previous == 0 || previous < frame {
        tracing::debug!(frame, "virtual HUD intro playback detected");
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = previous;
}

pub(crate) fn sample_hud(frame: u64) {
    if let Some(probe) = PROBE.get() {
        let state = presented_state(
            probe(),
            frame,
            MOVIE_UNTIL.load(Ordering::Relaxed),
            INTRO_UNTIL.load(Ordering::Relaxed),
            MAP_UNTIL.load(Ordering::Relaxed),
        );
        #[cfg(feature = "diagnostics")]
        if FRAME.load(Ordering::Relaxed) != state as u8 {
            tracing::debug!(frame, ?state, "virtual HUD state changed");
        }
        FRAME.store(state as u8, Ordering::Relaxed);
    }
}

fn presented_state(state: HudState, frame: u64, movie_until: u64, intro_until: u64, map_until: u64) -> HudState {
    match state {
        _ if intro_until != 0 && frame <= intro_until => HudState::Video,
        HudState::Startup if movie_until != 0 && frame <= movie_until => HudState::Video,
        HudState::Pause if map_until != 0 && frame <= map_until => HudState::Map,
        state => state,
    }
}

pub(crate) fn frame() -> Frame {
    Frame {
        state: state(),
        canvas: active_virtual_size(),
        centered: !selected_edges(),
    }
}

pub(crate) fn state() -> HudState {
    match FRAME.load(Ordering::Relaxed) {
        n if n == HudState::Gameplay as u8 => HudState::Gameplay,
        n if n == HudState::Pause as u8 => HudState::Pause,
        n if n == HudState::Startup as u8 => HudState::Startup,
        n if n == HudState::Loading as u8 => HudState::Loading,
        n if n == HudState::Video as u8 => HudState::Video,
        n if n == HudState::Map as u8 => HudState::Map,
        _ => HudState::OtherMenu,
    }
}

pub fn enable_live(stage: (u32, u32)) {
    set_active_virtual_size(stage);
    LIVE.store(true, Ordering::Release);
}

pub fn live() -> bool {
    LIVE.load(Ordering::Acquire)
}

pub fn set_active_virtual_size(stage: (u32, u32)) {
    ACTIVE_STAGE.store(u64::from(stage.0) | u64::from(stage.1) << 32, Ordering::Release);
}

pub fn active_virtual_size() -> Option<(u32, u32)> {
    let value = ACTIVE_STAGE.load(Ordering::Acquire);
    (value != 0).then_some((value as u32, (value >> 32) as u32))
}

pub fn ask_placement(value: f64) {
    EDGES.store(value == 1.0, Ordering::Relaxed);
}

pub fn ask_scale(value: f64) {
    let value = if value.is_finite() { value.clamp(0.5, 1.5) as f32 } else { 1.0 };
    SCALE.store(value.to_bits(), Ordering::Relaxed);
}

const VIRTUAL_HUD: &str = "LARP_EXPERIMENTAL_VIRTUAL_HUD";

/// Whether the virtual HUD is wanted for the run, read once: off unless
/// `LARP_EXPERIMENTAL_VIRTUAL_HUD` is an on word. Every reader of the switch
/// asks here, so all agree; it applies only once installed ([`active_virtual_size`]).
pub fn virtual_hud() -> bool {
    static VIRTUAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VIRTUAL.get_or_init(|| virtual_hud_said(std::env::var_os(VIRTUAL_HUD).as_deref()))
}

fn virtual_hud_said(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::asked_in(VIRTUAL_HUD, value).unwrap_or(false)
}

pub(crate) fn active() -> bool {
    active_virtual_size().is_none()
        && larp_core::NATIVE_OUTPUT.get().is_some()
        && (EDGES.load(Ordering::Relaxed) || f32::from_bits(SCALE.load(Ordering::Relaxed)) != 1.0)
}

/// Virtual dimensions used for layout. A larger virtual surface makes the
/// authored UI proportionally smaller when the title maps it to the output.
/// The centered mode uses the 16:9 authored stage, while the edge mode
/// spans the actual output aspect ratio.
pub(crate) fn virtual_size(output: (u32, u32), edges: bool, scale: f32) -> Option<(u32, u32)> {
    let (width, height) = output;
    if width == 0 || height == 0 || !scale.is_finite() || !(0.5..=1.5).contains(&scale) {
        return None;
    }
    let base_height = 2160.0_f64 / f64::from(scale);
    let base_width = if edges {
        base_height * f64::from(width) / f64::from(height)
    } else {
        base_height * 16.0 / 9.0
    };
    if base_width > 16384.0 || base_height > 16384.0 {
        return None;
    }
    Some((base_width.round() as u32, base_height.round() as u32))
}

/// The width of the 16:9 area the title authors its interface for, at `height`.
pub fn authored_width(height: f32) -> f32 {
    height * 16.0 / 9.0
}

/// The width on each side of the centred 16:9 area of a `width` x `height`
/// stage; 0 when the stage is no wider.
pub fn side_gutter(width: f32, height: f32) -> f32 {
    ((width - authored_width(height)) * 0.5).max(0.0)
}

/// Whether the screen-edge layout was selected for this run.
pub fn selected_edges() -> bool {
    EDGES.load(Ordering::Relaxed)
}

/// Read the choices fixed for this run before title initialization.
pub fn selected_virtual_size(output: (u32, u32)) -> Option<(u32, u32)> {
    virtual_size(output, true, f32::from_bits(SCALE.load(Ordering::Relaxed)))
}

pub(crate) fn viewport(
    original: windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT,
    minimap: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT> {
    if !active() {
        return None;
    }
    let &(width, height) = larp_core::NATIVE_OUTPUT.get()?;
    let edges = EDGES.load(Ordering::Relaxed);
    let scale = f32::from_bits(SCALE.load(Ordering::Relaxed));
    let (left, top, viewport_width, viewport_height) =
        viewport_rect((width, height), minimap, edges, scale)?;
    Some(windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT {
        TopLeftX: left,
        TopLeftY: top,
        Width: viewport_width,
        Height: viewport_height,
        ..original
    })
}

fn viewport_rect(
    output: (u32, u32),
    minimap: bool,
    selected_edges: bool,
    selected_scale: f32,
) -> Option<(f32, f32, f32, f32)> {
    let scale = if minimap { selected_scale } else { 1.0 };
    let edges = minimap && selected_edges;
    let (stage_width, stage_height) = virtual_size(output, edges, 1.0)?;
    let (width, height) = output;
    let ratio = (height as f32 * stage_width as f32) / (width as f32 * stage_height as f32);
    virtual_size(output, edges, scale)?;
    let left = if edges { 0.0 } else { 1920.0 * (1.0 - ratio) };
    Some((
        left,
        2160.0 * (1.0 - scale),
        3840.0 * ratio * scale,
        2160.0 * scale,
    ))
}

#[cfg(test)]
mod tests {
    use super::{HudState, presented_state, side_gutter, viewport_rect, virtual_hud_said, virtual_size};
    use std::ffi::OsStr;

    /// cmd keeps the space in `set LARP_EXPERIMENTAL_VIRTUAL_HUD=1 && larp ...`.
    #[test]
    fn the_virtual_hud_switch_ignores_surrounding_whitespace() {
        let said = |value: &str| virtual_hud_said(Some(OsStr::new(value)));
        for on in ["1", "1 ", " 1", "1\r\n", " on "] {
            assert!(said(on), "{on:?} turns it on");
        }
        for off in ["0", " off ", "", " ", "10"] {
            assert!(!said(off), "{off:?} leaves it off");
        }
        assert!(!virtual_hud_said(None));
    }

    #[test]
    fn the_side_gutter_tracks_the_stage_at_each_hud_scale() {
        assert_eq!(side_gutter(3840.0, 2160.0), 0.0);
        assert_eq!(side_gutter(2560.0, 1600.0), 0.0, "narrower than 16:9");
        assert_eq!(side_gutter(5160.0, 2160.0), 660.0);
        assert_eq!(side_gutter(6880.0, 2880.0), 880.0);
        assert_eq!(side_gutter(7680.0, 2160.0), 1920.0);
    }

    #[test]
    fn recent_video_only_marks_startup_and_leaves_composed_loading_alone() {
        assert_eq!(presented_state(HudState::Startup, 0, 0, 0, 0), HudState::Startup);
        assert_eq!(presented_state(HudState::Startup, 8, 8, 0, 0), HudState::Video);
        assert_eq!(presented_state(HudState::Startup, 9, 8, 0, 0), HudState::Startup);
        assert_eq!(presented_state(HudState::Loading, 8, 8, 0, 0), HudState::Loading);
    }

    #[test]
    fn decoded_intro_does_not_depend_on_the_startup_hud_phase() {
        assert_eq!(presented_state(HudState::OtherMenu, 8, 0, 8, 0), HudState::Video);
        assert_eq!(presented_state(HudState::OtherMenu, 9, 0, 8, 0), HudState::OtherMenu);
        assert_eq!(presented_state(HudState::Loading, 8, 0, 8, 0), HudState::Video);
        assert_eq!(presented_state(HudState::Loading, 9, 0, 8, 0), HudState::Loading);
    }

    #[test]
    fn map_cursor_signal_cannot_reclassify_gameplay_or_a_closed_map() {
        assert_eq!(presented_state(HudState::Pause, 8, 0, 0, 8), HudState::Map);
        assert_eq!(presented_state(HudState::Pause, 9, 0, 0, 8), HudState::Pause);
        assert_eq!(presented_state(HudState::Gameplay, 8, 0, 0, 8), HudState::Gameplay);
    }

    #[test]
    fn virtual_dimensions_preserve_layout_across_aspects_and_scales() {
        assert_eq!(virtual_size((3440, 1440), false, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 1.0), Some((5160, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 0.75), Some((6880, 2880)));
        assert_eq!(virtual_size((5120, 1440), true, 1.0), Some((7680, 2160)));
        assert_eq!(virtual_size((2560, 1440), true, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((0, 1440), true, 1.0), None);
        assert_eq!(virtual_size((3440, 1440), true, f32::NAN), None);
        assert_eq!(virtual_size((16384, 360), true, 0.5), None);
    }

    #[test]
    fn screen_edge_radar_uses_the_selected_ultrawide_viewport() {
        assert_eq!(
            viewport_rect((3440, 1440), true, true, 1.0),
            Some((0.0, 0.0, 3840.0, 2160.0)),
        );
        assert_eq!(
            viewport_rect((3440, 1440), true, true, 0.75),
            Some((0.0, 540.0, 2880.0, 1620.0)),
        );
        assert_eq!(
            viewport_rect((5120, 1440), true, true, 1.0),
            Some((0.0, 0.0, 3840.0, 2160.0)),
        );
        assert_eq!(
            viewport_rect((3840, 2160), true, true, 1.0),
            viewport_rect((3840, 2160), true, false, 1.0),
        );
        let (left, top, width, height) = viewport_rect((3440, 1440), true, false, 1.0).unwrap();
        assert!((left - 491.16).abs() < 0.02);
        assert_eq!(top, 0.0);
        assert!((width - 2857.67).abs() < 0.02);
        assert_eq!(height, 2160.0);
        assert_eq!(
            viewport_rect((3440, 1440), false, true, 1.0),
            viewport_rect((3440, 1440), false, false, 1.0),
        );
    }

    #[test]
    fn viewport_geometry_covers_portrait_bars_and_changed_output_sizes() {
        assert_eq!(
            viewport_rect((1440, 2560), true, true, 1.0),
            Some((0.0, 0.0, 3840.0, 2160.0)),
        );

        let (pillarbox_left, _, pillarbox_width, _) =
            viewport_rect((2560, 1080), true, false, 1.0).unwrap();
        assert!((pillarbox_left - 480.0).abs() < 0.02);
        assert!((pillarbox_width - 2880.0).abs() < 0.02);
        let (letterbox_left, _, letterbox_width, _) =
            viewport_rect((2560, 1600), true, false, 1.0).unwrap();
        assert!((letterbox_left + 213.33).abs() < 0.02);
        assert!((letterbox_width - 4266.67).abs() < 0.02);

        let original = viewport_rect((3440, 1440), true, false, 1.0).unwrap();
        let resized = viewport_rect((5120, 1440), true, false, 1.0).unwrap();
        assert_ne!(original, resized);
        assert!((resized.0 - 960.0).abs() < 0.02);
        assert!((resized.2 - 1920.0).abs() < 0.02);
    }
}
