//! The video memory of the largest NVIDIA adapter, read before the host
//! device is made (for `apps/larp` `nvheap_auto.rs`, which sizes the shader
//! heap it offers by it).

use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

/// MiB of dedicated video memory of the largest NVIDIA adapter, or none when
/// there is none or DXGI cannot be asked.
pub fn nvidia_vram_mb() -> Option<u64> {
    // SAFETY: plain DXGI calls on objects they return; nothing is kept.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        (0..)
            .map_while(|i| factory.EnumAdapters1(i).ok())
            .filter_map(|adapter| adapter.GetDesc1().ok())
            .filter(|desc| desc.VendorId == 0x10de && desc.DedicatedVideoMemory > 0)
            .map(|desc| (desc.DedicatedVideoMemory >> 20) as u64)
            .max()
    }
}
