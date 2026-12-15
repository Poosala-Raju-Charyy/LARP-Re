//! UI state and loading viewport for the verified retail widescreen layout.

use std::sync::atomic::{AtomicU8, Ordering};

use larp_gpu::hud_layout::{self, HudState};
use larp_loader::callhook::{self, Regs};

use crate::mapmouse::ptr_ok;
use crate::uistate::{
    self, Component, HUD_PAUSE_MENU, HUD_QUICK_SELECT, HUD_SHOP_MENU, HudTable, LOCAL_PLAYER, MENU_PAUSE,
    UI_FRONTEND_ACTIVE, USER_PAUSE,
};

const EXTRA_PAUSE: usize = 0x0745_3ed0;
const LOADING_VIEWPORT_CALL: usize = 0x0404_21ab;
const SET_MOVIE_VIEWPORT: usize = 0x013c_ba40;
const MAP_MARKER_UPDATE: (usize, usize) = (0x0107_7596, 0x009e_eca0);
static LOADING_VIEWPORT: LoadingViewport = LoadingViewport(AtomicU8::new(LoadingViewport::UNSET));
const UI_MODAL_MGR: usize = 0x09e2_4df8;

fn title_hud_state() -> HudState {
    let Some(base) = crate::runtime::main_image() else {
        return HudState::OtherMenu;
    };
    if loading_ui_active(base) {
        return HudState::Loading;
    }
    // SAFETY (each read below): `base` is the verified retail image; every
    // address is in its `.data` or in an object one of its pointers leads to.
    if unsafe { uistate::read::<u64>(base + LOCAL_PLAYER) } == Some(0) {
        return HudState::Startup;
    }
    if crate::mapmouse::is_map_active() {
        return HudState::Map;
    }
    if unsafe { uistate::read::<u8>(base + UI_FRONTEND_ACTIVE) } != Some(0) {
        return HudState::OtherMenu;
    }
    let table = unsafe { HudTable::of(base) };
    let component = |hash| table.and_then(|table| table.component(hash));
    if component(HUD_PAUSE_MENU).is_some_and(|pause| matches!(pause.state, 2 | 3)) {
        return HudState::Pause;
    }
    if component(HUD_SHOP_MENU).is_some_and(Component::shown) {
        return HudState::OtherMenu;
    }
    if component(HUD_QUICK_SELECT).is_some_and(Component::shown) {
        return HudState::Gameplay;
    }
    let modal = || unsafe { uistate::pointer(base + UI_MODAL_MGR) };
    if unsafe { uistate::read::<u32>(base + EXTRA_PAUSE) } != Some(0)
        || modal().is_some_and(|modal| unsafe { uistate::read::<u32>(modal + 0x14) } != Some(0))
    {
        return HudState::OtherMenu;
    }
    let paused = |rva| unsafe { uistate::read::<u8>(base + rva) } != Some(0);
    if !paused(USER_PAUSE) && !paused(MENU_PAUSE) {
        HudState::Gameplay
    } else {
        HudState::Pause
    }
}

fn loading_ui_active(base: usize) -> bool {
    // SAFETY: the phase is in the verified retail image's `.data`.
    unsafe { uistate::read::<u32>(base + EXTRA_PAUSE) }
        .is_some_and(|phase| LOADING_VIEWPORT.active(phase))
}

#[derive(Default)]
struct LoadingViewport(AtomicU8);

impl LoadingViewport {
    const UNSET: u8 = 0;
    const PLACED: u8 = 1;
    const PRESENTING: u8 = 2;

    fn placed(&self) {
        self.0.fetch_max(Self::PLACED, Ordering::Release);
    }

    fn active(&self, phase: u32) -> bool {
        let loading = matches!(phase, 2 | 3);
        // A movie can set its viewport before the first loading present.
        let previous = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                match (loading, state) {
                    (true, Self::PLACED) => Some(Self::PRESENTING),
                    (false, Self::PRESENTING) => Some(Self::UNSET),
                    _ => None,
                }
            });
        loading && previous.unwrap_or_else(|state| state) != Self::UNSET
    }
}

fn loading_viewport(stage: (u32, u32), surface: [f32; 2], absolute: bool) -> Option<(f32, f32)> {
    let (width, height) = (stage.0 as f32, stage.1 as f32);
    let author_width = hud_layout::authored_width(height);
    if surface != [width, height] || width <= author_width {
        return None;
    }
    let units = if absolute { 1.0 } else { width };
    Some((hud_layout::side_gutter(width, height) / units, author_width / units))
}

fn map_marker_viewport(
    stage: (u32, u32),
    surface: [f32; 2],
    viewport: [f32; 4],
) -> Option<(f32, f32)> {
    let [width, height] = [stage.0 as f32, stage.1 as f32];
    let [left, top, size, view_height] = viewport;
    let gutter = hud_layout::side_gutter(width, height);
    (surface == [width, height]
        && gutter > 0.0
        && top == 0.0
        && view_height == height
        && (left - gutter).abs() <= 1.0
        && (size - (width - 2.0 * gutter)).abs() <= 1.0)
        .then_some((0.0, width))
}

unsafe extern "C" fn loading_viewport_before(regs: *mut Regs) {
    let Some(stage) = hud_layout::active_virtual_size() else { return };
    // SAFETY: this checked call site passes a live movie in rcx.
    unsafe {
        if !ptr_ok((*regs).rcx) {
            return;
        }
        let movie = (*regs).rcx as *mut u8;
        let absolute = *movie.add(0xcc) & 4 != 0;
        let surface = movie.add(0xa0).cast::<[f32; 2]>().read_unaligned();
        if let Some((left, width)) = loading_viewport(stage, surface, absolute) {
            movie.add(0x90).cast::<f32>().write_unaligned(left);
            movie.add(0xa8).cast::<f32>().write_unaligned(width);
            LOADING_VIEWPORT.placed();
        }
    }
}

unsafe extern "C" fn map_marker_update_before(regs: *mut Regs) {
    let Some(stage) = hud_layout::active_virtual_size() else { return };
    // SAFETY: the checked update call holds the map movie wrapper's lock.
    unsafe {
        if !ptr_ok((*regs).rcx) {
            return;
        }
        let wrapper = (*regs).rcx as *mut u8;
        let movie = wrapper.add(0x38).cast::<*mut u8>().read_unaligned();
        if !ptr_ok(movie as u64) || *movie.add(0xcc) & 0x84 != 0x84 {
            return;
        }
        let [left, top] = movie.add(0x90).cast::<[f32; 2]>().read_unaligned();
        let [width, height] = movie.add(0xa8).cast::<[f32; 2]>().read_unaligned();
        let surface = movie.add(0xa0).cast::<[f32; 2]>().read_unaligned();
        if let Some((left, width)) = map_marker_viewport(stage, surface, [left, top, width, height]) {
            movie.add(0x90).cast::<f32>().write_unaligned(left);
            movie.add(0xa8).cast::<f32>().write_unaligned(width);
            // The movie update consumes the pending viewport flag.
            *movie.add(0xcc) |= 0x40;
        }
    }
}

/// # Safety
/// The verified retail Series X image must be mapped and its threads stopped.
pub unsafe fn install(base: usize) -> Result<(), String> {
    let hooks = [
        (LOADING_VIEWPORT_CALL, SET_MOVIE_VIEWPORT, loading_viewport_before as callhook::Before),
        (MAP_MARKER_UPDATE.0, MAP_MARKER_UPDATE.1, map_marker_update_before as callhook::Before),
    ];
    // SAFETY: the executable was verified and no title thread runs yet.
    unsafe {
        for (site, target, before) in hooks {
            callhook::redirect_call(base + site, base + target, before).map_err(|error| error.to_string())?;
        }
    }
    hud_layout::set_state_probe(title_hud_state);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_map_markers_use_the_full_wide_stage() {
        let wide = (7680, 2160);
        assert_eq!(
            map_marker_viewport(wide, [7680.0, 2160.0], [1920.0, 0.0, 3840.0, 2160.0]),
            Some((0.0, 7680.0)),
        );
        assert_eq!(
            map_marker_viewport((6880, 2880), [6880.0, 2880.0], [880.0, 0.0, 5120.0, 2880.0]),
            Some((0.0, 6880.0)),
        );
        assert_eq!(
            map_marker_viewport(wide, [7680.0, 2160.0], [0.0, 0.0, 7680.0, 2160.0]),
            None,
        );
        assert_eq!(
            map_marker_viewport(wide, [994.0, 624.0], [0.0, 0.0, 994.0, 624.0]),
            None,
        );
        assert_eq!(
            map_marker_viewport((3840, 2160), [3840.0, 2160.0], [0.0, 0.0, 3840.0, 2160.0]),
            None,
        );
    }

    #[test]
    fn loading_viewport_fits_the_current_stage_at_each_hud_scale() {
        assert_eq!(loading_viewport((7680, 2160), [7680.0, 2160.0], false), Some((0.25, 0.5)));
        assert_eq!(loading_viewport((6880, 2880), [6880.0, 2880.0], true), Some((880.0, 5120.0)));
        assert_eq!(loading_viewport((7680, 2160), [3840.0, 2160.0], true), None);
    }

    #[test]
    fn loading_state_clears_after_the_movie_phase() {
        let viewport = LoadingViewport::default();
        assert!(!viewport.active(2));
        viewport.placed();
        assert!(viewport.active(2));
        assert!(viewport.active(3));
        assert!(!viewport.active(0));
        assert!(!viewport.active(2));
    }
}
