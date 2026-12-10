//! Fixes for FSR 3.1 frame generation, each swapping one of AMD's passes for a
//! patched build ([`swap`]):
//!
//! - `LARP_FG_EDGE_FIX`: a screen-edge fade, against the smeared band along
//!   the screen's edges while the camera moves.
//!
//! FSR 3.1's generator in the shipped DLL only; FSR 4's ML generator is left alone.

pub(crate) mod swap;

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::ID3D12Device;

pub(crate) fn edge_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch("LARP_FG_EDGE_FIX", "screen-edge fade"))
}

pub(crate) fn wanted() -> swap::Wanted {
    swap::Wanted { edge: edge_on() }
}

/// Hooks the new host `device` for the fixes that are on, before any other
/// thread has it; with every fix off it is left alone.
pub(crate) fn prepare(device: &ID3D12Device) {
    if wanted().any() {
        swap::install(device);
    }
}

fn switch(variable: &str, what: &str) -> bool {
    let on = std::env::var(variable)
        .map_or(true, |v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"));
    tracing::info!("FSR frame generation {what}: {}", if on { "on" } else { "off" });
    on
}
