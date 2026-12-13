//! The 5K startup mode for the supported retail title image.

use anyhow::{Context, Result, ensure};
use larp_game::settings::OUTPUT_5K;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Reads the current width and the saved width before choosing which path
/// initializes the game's screen size.
const CONFIGURE_SCREEN_RVA: usize = 0x224_352B;
const CURRENT_WIDTH_RVA: usize = 0xA94_38CC;
const SERIES_S_UPSCALER_RVA: usize = 0x7E_9426;
// Mode 6's two size methods (vtable +0x50 and +0x58). The first
// instruction of each loads the scale from the TAA2 object.
const TAA2_SIZES: [(usize, [u8; 8]); 2] = [
    (0x7E_9440, [0xC5, 0xFA, 0x10, 0x81, 0x90, 0, 0, 0]),
    (0x7E_9380, [0xC5, 0xFA, 0x10, 0x89, 0x94, 0, 0, 0]),
];
static STOCK_SIZES: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
const CONFIGURE_SCREEN_PREFIX: [u8; 12] = [
    0x8B, 0x0D, 0x9B, 0x03, 0x70, 0x08, // mov ecx, [rip + current width]
    0x8B, 0x86, 0x04, 0x02, 0x00, 0x00, // mov eax, [rsi + saved width]
];

fn configure_screen_stub(current_width: u64) -> [u8; 38] {
    let (width, height) = OUTPUT_5K;
    let mut code = [
        0xC7, 0x86, 0x04, 0x02, 0x00, 0x00, 0, 0, 0, 0, // mov dword [rsi + 0x204], width
        0xC7, 0x86, 0x08, 0x02, 0x00, 0x00, 0, 0, 0, 0, // mov dword [rsi + 0x208], height
        0x48, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, // mov rax, address of current width
        0x8B, 0x08, // mov ecx, [rax]
        0xB8, 0, 0, 0, 0,    // mov eax, width
        0xC3, // ret
    ];
    code[6..10].copy_from_slice(&width.to_le_bytes());
    code[16..20].copy_from_slice(&height.to_le_bytes());
    code[22..30].copy_from_slice(&current_width.to_le_bytes());
    code[33..37].copy_from_slice(&width.to_le_bytes());
    code
}

/// TAA2 truncates two thirds of 5120 to 3413. The title allocates its
/// sixteenth-resolution targets rounding down and counts 16-pixel tiles
/// rounding up. Snap the dimensions the title actually computed in both
/// size queries; its allocations and its TAA2 constants consume these.
fn align_taa2_size(output: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let (w, h) = output;
    if (w as u32, h as u32) != OUTPUT_5K || !(1..=w).contains(&size.0) || !(1..=h).contains(&size.1)
    {
        return size;
    }
    let nearest_tile = |side: i32| ((side + 8) / 16).max(1) * 16;
    (nearest_tile(size.0), nearest_tile(size.1))
}

extern "system" fn taa2_size<const QUERY: usize>(
    object: usize,
    width: *mut i32,
    height: *mut i32,
    w: i32,
    h: i32,
) -> i32 {
    type SizeMethod = extern "system" fn(usize, *mut i32, *mut i32, i32, i32) -> i32;
    // SAFETY: the detour publishes the trampoline of this exact method
    // before the title runs. Both methods return the height they write.
    let stock: SizeMethod =
        unsafe { std::mem::transmute(STOCK_SIZES[QUERY].load(Ordering::Acquire)) };
    let result = stock(object, width, height, w, h);
    // SAFETY: the original method just wrote both of these output slots.
    let before = unsafe { (width.read(), height.read()) };
    let after = align_taa2_size((w, h), before);
    if before == after {
        return result;
    }
    unsafe {
        width.write(after.0);
        height.write(after.1);
    }
    if QUERY == 0 {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "resolution: TAA2 render size {}x{} aligned to {}x{} for {w}x{h} output",
                before.0,
                before.1,
                after.0,
                after.1
            );
        }
    }
    after.1
}

/// Seed the screen settings before the game's original startup paths
/// consume them. The mode table is already set by native_output. The comparison,
/// screen-size calls, and their side effects run after the stub returns.
pub fn install_5k(hash: &str, base: usize, series_s: bool) -> Result<()> {
    // These RVAs are for the one retail executable in KNOWN_BUILDS today.
    ensure!(
        hash == super::hooks::RETAIL_BUILD,
        "5120x2880 requires the supported Xbox Series master executable ({hash} is unsupported)"
    );
    let stub = configure_screen_stub((base + CURRENT_WIDTH_RVA) as u64);
    // SAFETY: this exact executable is mapped at `base`, neither site can
    // run yet, and the loader checks the stock bytes before each write.
    unsafe {
        larp_loader::call_stub(base + CONFIGURE_SCREEN_RVA, &CONFIGURE_SCREEN_PREFIX, &stub)
            .context("5120x2880: could not configure the game's screen size")?;
        let size_hooks = [taa2_size::<0> as *const (), taa2_size::<1> as *const ()];
        for (i, (rva, prefix)) in TAA2_SIZES.iter().enumerate() {
            larp_loader::detour(
                base + rva,
                prefix,
                &[],
                size_hooks[i] as usize,
                &STOCK_SIZES[i],
            )
            .context("5120x2880: could not align the game's TAA2 render targets")?;
        }
        if series_s {
            // The console's Series S FSR4 path has tables for 1080p only.
            // Keep the title's other upscaler as the fallback. Larp can
            // still select its host FSR or DLSS through its usual hook.
            larp_loader::patch(
                base + SERIES_S_UPSCALER_RVA,
                &[0x0F, 0x45, 0xC1],
                &[0x90; 3],
            )
            .context("5120x2880: could not select the Series S upscaler fallback")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taa2_uses_a_whole_number_of_tiles_at_5k() {
        assert_eq!(align_taa2_size((5120, 2880), (3413, 1920)), (3408, 1920));
        assert_eq!(align_taa2_size((5120, 2880), (5120, 2880)), (5120, 2880));
        assert_eq!(align_taa2_size((3840, 2160), (2560, 1440)), (2560, 1440));
        assert_eq!(align_taa2_size((2560, 1440), (1706, 960)), (1706, 960));
    }

    #[test]
    fn startup_stub_sets_both_saved_dimensions_and_replays_the_width_loads() {
        let current_width = 0x1234_5678_9ABC_DEF0;
        let code = configure_screen_stub(current_width);
        assert_eq!(
            &code[..10],
            &[0xC7, 0x86, 0x04, 0x02, 0, 0, 0x00, 0x14, 0, 0]
        );
        assert_eq!(
            &code[10..20],
            &[0xC7, 0x86, 0x08, 0x02, 0, 0, 0x40, 0x0B, 0, 0]
        );
        assert_eq!(&code[20..22], &[0x48, 0xB8]);
        assert_eq!(&code[22..30], &current_width.to_le_bytes());
        assert_eq!(&code[30..], &[0x8B, 0x08, 0xB8, 0x00, 0x14, 0, 0, 0xC3]);
        let stock_disp = i32::from_le_bytes(CONFIGURE_SCREEN_PREFIX[2..6].try_into().unwrap());
        assert_eq!(
            (CONFIGURE_SCREEN_RVA + 6).wrapping_add_signed(stock_disp as isize),
            CURRENT_WIDTH_RVA
        );
    }
}
