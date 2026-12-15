//! Intel XeSS frame generation on larp's upscaler inputs.
//! The Intel SDK ABI and swap-chain setup are adapted from ReVIctory's
//! GPL-3.0-or-later XeFG integration, based on eikkapine/jaxe efc43eac.

use std::ffi::{CStr, c_char, c_void};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_SOURCE, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2, IDXGISwapChain3, IDXGISwapChain4,
};

use windows::core::{GUID, Interface};

const FG_DLL: &str = "libxess_fg.dll";
const XELL_DLL: &str = "libxell.dll";
const SUCCESS: i32 = 0;

// xefg_swapchain.h / xefg_swapchain_d3d12.h (XeSS SDK 3.0.2), xell.h.
// The Windows AMD path requests one generated frame.
const INTERPOLATED_FRAMES: u32 = 1;
const INIT_INVERTED_DEPTH: u32 = 1 << 0;
const RES_HUDLESS_COLOR: u32 = 0;
const RES_DEPTH: u32 = 1;
const RES_MOTION_VECTOR: u32 = 2;
const RV_ONLY_NOW: u32 = 1;
const UI_MODE_AUTO: u32 = 0;
const UI_MODE_NONE: u32 = 1;

#[cfg(test)]
mod hud_probe;
const LOG_WARNING: u32 = 2;
const XELL_SIMULATION_START: u32 = 0;
const XELL_SIMULATION_END: u32 = 1;
const XELL_RENDERSUBMIT_START: u32 = 2;
const XELL_RENDERSUBMIT_END: u32 = 3;
const XELL_PRESENT_START: u32 = 4;
const XELL_PRESENT_END: u32 = 5;

#[repr(C)]
struct InitParams {
    application_swap_chain: *mut c_void,
    init_flags: u32,
    max_interpolated_frames: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
    ui_mode: u32,
}

#[repr(C)]
struct ResourceData {
    kind: u32,
    validity: u32,
    base: [u32; 2],
    size: [u32; 2],
    resource: *mut c_void,
    incoming_state: i32,
}

#[repr(C)]
struct FrameConstants {
    view: [f32; 16],
    projection: [f32; 16],
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset_history: u32,
    frame_render_time: f32,
}

#[repr(C)]
#[derive(Default)]
struct PresentStatus {
    frames_presented: u32,
    frame_gen_result: i32,
    is_frame_gen_enabled: u32,
}

#[repr(C)]
struct SleepParams {
    minimum_interval_us: u32,
    /// Bit 0: latency reduction on.
    bits: u32,
}

const _: () = assert!(size_of::<InitParams>() == 72);
const _: () = assert!(size_of::<ResourceData>() == 40);
const _: () = assert!(size_of::<FrameConstants>() == 152);

type Handle = *mut c_void;
type LogFn = unsafe extern "C" fn(*const c_char, u32, *mut c_void);

struct Module(usize);
impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: this owns one LoadLibraryExW reference.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0 as _) };
    }
}

struct Api {
    _fg_module: Module,
    _xell_module: Module,
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    set_logging: unsafe extern "C" fn(Handle, u32, LogFn, *mut c_void) -> i32,
    set_latency: unsafe extern "C" fn(Handle, Handle) -> i32,
    init_from_desc: unsafe extern "C" fn(
        Handle,
        HWND,
        *const DXGI_SWAP_CHAIN_DESC1,
        *const c_void,
        *mut c_void,
        *mut c_void,
        *const InitParams,
    ) -> i32,
    swap_chain_ptr: unsafe extern "C" fn(Handle, *const GUID, *mut *mut c_void) -> i32,
    set_enabled: unsafe extern "C" fn(Handle, u32) -> i32,
    set_ui_composition: Option<unsafe extern "C" fn(Handle, u32) -> i32>,
    tag_resource: unsafe extern "C" fn(Handle, *mut c_void, u32, *const ResourceData) -> i32,
    tag_constants: unsafe extern "C" fn(Handle, u32, *const FrameConstants) -> i32,
    set_present_id: unsafe extern "C" fn(Handle, u32) -> i32,
    last_status: unsafe extern "C" fn(Handle, *mut PresentStatus) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    xell_create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    xell_sleep_mode: unsafe extern "C" fn(Handle, *const SleepParams) -> i32,
    xell_marker: unsafe extern "C" fn(Handle, u32, u32) -> i32,
    xell_destroy: unsafe extern "C" fn(Handle) -> i32,
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn pe_header_fields(dos: &[u8; 64], pe: &[u8; 26]) -> Result<(u16, u16, u16), String> {
    if &dos[..2] != b"MZ" {
        return Err("missing DOS MZ signature".to_owned());
    }
    if &pe[..4] != b"PE\0\0" {
        return Err("missing PE signature".to_owned());
    }
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    let characteristics = u16::from_le_bytes([pe[22], pe[23]]);
    let optional_magic = u16::from_le_bytes([pe[24], pe[25]]);
    Ok((machine, optional_magic, characteristics))
}

fn validate_pe_amd64_headers(dos: &[u8; 64], pe: &[u8; 26]) -> Result<(), String> {
    let (machine, optional_magic, characteristics) = pe_header_fields(dos, pe)?;
    if machine != 0x8664 || optional_magic != 0x020b || characteristics & 0x2000 == 0 {
        return Err(format!(
            "expected AMD64 PE32+ DLL (machine 0x8664, magic 0x020b, DLL flag), got 0x{machine:04x}/0x{optional_magic:04x}/0x{characteristics:04x}"
        ));
    }
    Ok(())
}

fn validate_pe_amd64(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos)
        .map_err(|error| format!("{}: incomplete DOS header: {error}", path.display()))?;
    if &dos[..2] != b"MZ" {
        return Err(format!("{}: missing DOS MZ signature", path.display()));
    }
    let pe_offset = u32::from_le_bytes([dos[0x3c], dos[0x3d], dos[0x3e], dos[0x3f]]) as u64;
    file.seek(SeekFrom::Start(pe_offset))
        .map_err(|error| format!("{}: invalid PE header offset: {error}", path.display()))?;
    let mut pe = [0u8; 26];
    file.read_exact(&mut pe)
        .map_err(|error| format!("{}: incomplete PE header: {error}", path.display()))?;
    validate_pe_amd64_headers(&dos, &pe).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod pe_tests {
    use super::*;

    fn headers(machine: u16, optional_magic: u16, characteristics: u16) -> ([u8; 64], [u8; 26]) {
        let mut dos = [0u8; 64];
        dos[..2].copy_from_slice(b"MZ");
        dos[0x3c..0x40].copy_from_slice(&64u32.to_le_bytes());
        let mut pe = [0u8; 26];
        pe[..4].copy_from_slice(b"PE\0\0");
        pe[4..6].copy_from_slice(&machine.to_le_bytes());
        pe[22..24].copy_from_slice(&characteristics.to_le_bytes());
        pe[24..26].copy_from_slice(&optional_magic.to_le_bytes());
        (dos, pe)
    }

    #[test]
    fn accepts_amd64_pe32_plus() {
        let (dos, pe) = headers(0x8664, 0x020b, 0x2000);
        assert!(validate_pe_amd64_headers(&dos, &pe).is_ok());
    }

    #[test]
    fn rejects_x86_and_pe32_images() {
        let (dos, pe) = headers(0x014c, 0x010b, 0x2000);
        assert!(validate_pe_amd64_headers(&dos, &pe).is_err());
    }

    #[test]
    fn rejects_non_dll_images() {
        let (dos, pe) = headers(0x8664, 0x020b, 0);
        assert!(validate_pe_amd64_headers(&dos, &pe).is_err());
    }

    #[test]
    fn rejects_invalid_dos_and_pe_signatures() {
        let (mut dos, mut pe) = headers(0x8664, 0x020b, 0x2000);
        dos[0] = 0;
        assert!(validate_pe_amd64_headers(&dos, &pe).is_err());
        dos[0] = b'M';
        pe[0] = 0;
        assert!(validate_pe_amd64_headers(&dos, &pe).is_err());
    }
}

/// Loads Intel's frame generation and latency reduction from the launcher directory.
fn load(dir: &Path) -> Result<Api, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    let open = |name: &str| -> Result<_, String> {
        let path = std::path::absolute(dir.join(name)).map_err(|e| e.to_string())?;
        if !path.is_file() {
            return Err(format!("no {name} in {}", dir.display()));
        }
        validate_pe_amd64(&path)?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated path; its own folder and System32 only.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(format!(
                "{name} did not load ({})",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Module(module as usize))
    };
    // Module owns each LoadLibraryExW reference. If the second load or any export
    // lookup fails, the error path drops every earlier module and calls FreeLibrary.
    let xell = open(XELL_DLL)?;
    let fg = open(FG_DLL)?;
    let find = |module: &Module, name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module.0 as _, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("no {} export", name.to_string_lossy()))
    };
    // SAFETY: the SDK's exports, with the signatures of its headers.
    let api = unsafe {
        use std::mem::transmute as t;
        Api {
            create: t(find(&fg, c"xefgSwapChainD3D12CreateContext")?),
            set_logging: t(find(&fg, c"xefgSwapChainSetLoggingCallback")?),
            set_latency: t(find(&fg, c"xefgSwapChainSetLatencyReduction")?),
            init_from_desc: t(find(&fg, c"xefgSwapChainD3D12InitFromSwapChainDesc")?),
            swap_chain_ptr: t(find(&fg, c"xefgSwapChainD3D12GetSwapChainPtr")?),
            set_enabled: t(find(&fg, c"xefgSwapChainSetEnabled")?),
            set_ui_composition: find(&fg, c"xefgSwapChainSetUiCompositionState")
                .ok()
                .map(|f| t(f)),
            tag_resource: t(find(&fg, c"xefgSwapChainD3D12TagFrameResource")?),
            tag_constants: t(find(&fg, c"xefgSwapChainTagFrameConstants")?),
            set_present_id: t(find(&fg, c"xefgSwapChainSetPresentId")?),
            last_status: t(find(&fg, c"xefgSwapChainGetLastPresentStatus")?),
            destroy: t(find(&fg, c"xefgSwapChainDestroy")?),
            xell_create: t(find(&xell, c"xellD3D12CreateContext")?),
            xell_sleep_mode: t(find(&xell, c"xellSetSleepMode")?),
            xell_marker: t(find(&xell, c"xellAddMarkerData")?),
            xell_destroy: t(find(&xell, c"xellDestroyContext")?),
            _fg_module: fg,
            _xell_module: xell,
        }
    };
    Ok(api)
}

fn rollback_setup(
    api: &Api,
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    fg: Handle,
    xell: Handle,
) {
    if !fg.is_null() {
        // SAFETY: this is the non-null XeFG handle returned by the matching create call.
        let code = unsafe { (api.destroy)(fg) };
        if code != SUCCESS {
            tracing::warn!(code, "XeFG: setup rollback could not destroy its context; retaining device and queue");
            std::mem::forget((device.clone(), queue.clone()));
            return;
        }
    }
    if !xell.is_null() {
        // SAFETY: XeFG was destroyed (or never created), so this owned XeLL handle can be released.
        let code = unsafe { (api.xell_destroy)(xell) };
        if code != SUCCESS {
            tracing::warn!(code, "XeFG: setup rollback could not destroy XeLL; retaining device and queue");
            std::mem::forget((device.clone(), queue.clone()));
        }
    }
}

unsafe extern "C" fn log(message: *const c_char, level: u32, _: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the SDK passes a NUL-terminated message for this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    if level >= 3 {
        tracing::warn!(%text, "XeSS frame generation");
    } else {
        tracing::info!(%text, "XeSS frame generation");
    }
}

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static READY: AtomicBool = AtomicBool::new(false);
static INITIALIZATION_FAILED: AtomicBool = AtomicBool::new(false);
static GENERATED: AtomicU32 = AtomicU32::new(0);

fn sdk() -> Result<&'static Api, &'static str> {
    API.get_or_init(|| {
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let dir = exe
            .parent()
            .ok_or_else(|| "could not find the LARP executable directory".to_owned())?
            .join("xess");
        load(&dir)
    })
    .as_ref()
    .map_err(String::as_str)
}

pub(crate) fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

pub(crate) fn hudless_wanted() -> bool {
    ready()
        && crate::dlssfg::xefg_requested()
        && crate::dlssfg::asked_count() != 0
        && API.get().is_some_and(|api| {
            api.as_ref()
                .is_ok_and(|api| api.set_ui_composition.is_some())
        })
}

pub(crate) fn generated_each() -> u32 {
    GENERATED.load(Ordering::Relaxed)
}

pub(crate) fn status() -> String {
    let generated = generated_each();
    let key = if INITIALIZATION_FAILED.load(Ordering::Acquire) {
        "status.xefg_fallback"
    } else if !ready() {
        "status.xefg_starting"
    } else if generated > 0 {
        return larp_core::i18n::format("status.xefg_active", &[&(generated + 1)]);
    } else {
        "status.xefg_waiting"
    };
    larp_core::i18n::text(key).to_owned()
}

/// Rebuild the unjittered, reverse-Z projection solely from the upscaler
/// dispatch when the game hasn't published a matching viewport pose.
pub(crate) fn dispatch_matrices(
    render: [u32; 2],
    planes: [f32; 2],
    fov: f32,
) -> Option<([f32; 16], [f32; 16])> {
    let near = planes[0].min(planes[1]);
    let far = planes[0].max(planes[1]);
    if !planes.iter().all(|p| !p.is_nan())
        || !near.is_finite()
        || near <= 0.0
        || far <= near
        || !(0.01..3.1).contains(&fov)
        || render.contains(&0)
    {
        return None;
    }
    let sy = (fov * 0.5).tan().recip();
    let sx = sy * render[1] as f32 / render[0] as f32;
    let a = near / (far - near);
    let b = near * (1.0 + a);
    let view = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let projection = [
        sx, 0.0, 0.0, 0.0, 0.0, sy, 0.0, 0.0, 0.0, 0.0, a, -1.0, 0.0, 0.0, b, 0.0,
    ];
    Some((view, projection))
}

pub(crate) struct Frame<'a> {
    pub depth: &'a ID3D12Resource,
    pub motion: &'a ID3D12Resource,
    pub hudless: Option<(&'a ID3D12Resource, [u32; 2], &'static str)>,
    pub render: [u32; 2],
    pub view: [f32; 16],
    pub projection: [f32; 16],
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub reset: bool,
}

fn ui_mode(can_toggle_composition: bool) -> u32 {
    // AUTO lets the SDK choose the composition mode from the inputs actually
    // tagged this frame. BACKBUFFER_HUDLESS requires a tag even with UI composition off.
    if can_toggle_composition { UI_MODE_AUTO } else { UI_MODE_NONE }
}

#[cfg(test)]
#[test]
fn hudless_init_allows_frames_without_a_hudless_tag() {
    assert_eq!(ui_mode(true), 0); // XEFG_SWAPCHAIN_UI_MODE_AUTO
    assert_eq!(ui_mode(false), 1); // XEFG_SWAPCHAIN_UI_MODE_NONE
}

// On a rejected toggle, keep the last known SDK state and retry on the next frame.
fn update_ui_composition(
    current: &mut bool,
    wanted: bool,
    set: impl FnOnce(bool) -> bool,
) -> Option<bool> {
    if *current == wanted {
        return Some(false);
    }
    if !set(wanted) {
        return None;
    }
    *current = wanted;
    Some(true)
}

#[cfg(test)]
#[test]
fn hud_composition_follows_input_and_retries_a_failed_toggle() {
    let mut enabled = false;
    assert_eq!(
        update_ui_composition(&mut enabled, false, |_| unreachable!()),
        Some(false)
    );
    assert_eq!(
        update_ui_composition(&mut enabled, true, |on| on),
        Some(true)
    );
    assert_eq!(update_ui_composition(&mut enabled, false, |_| false), None);
    assert!(enabled);
    assert_eq!(
        update_ui_composition(&mut enabled, false, |on| !on),
        Some(true)
    );
    assert!(!enabled);
}

#[derive(Default)]
struct Completion {
    value: u64,
    state: FenceState,
}

#[derive(Default)]
enum FenceState {
    #[default]
    Complete,
    Unsignalled,
    Pending,
}

impl Completion {
    fn work_added(&mut self) {
        self.state = FenceState::Unsignalled;
    }

    fn after_wait<T>(
        &mut self,
        signal: impl FnOnce(u64) -> bool,
        wait: impl FnOnce(u64) -> bool,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        if matches!(self.state, FenceState::Unsignalled) {
            let value = self.value + 1;
            if !signal(value) {
                return None;
            }
            self.value = value;
            self.state = FenceState::Pending;
        }
        if matches!(self.state, FenceState::Pending) {
            if !wait(self.value) {
                return None;
            }
            self.state = FenceState::Complete;
        }
        Some(action())
    }
}

fn wait_for_fence(value: u64, deadline: Instant, completed: impl Fn() -> u64) -> bool {
    loop {
        match completed() {
            // D3D12 uses UINT64_MAX to report a removed device.
            u64::MAX => return false,
            done if done >= value => return true,
            _ if Instant::now() >= deadline => return false,
            _ => std::thread::sleep(Duration::from_micros(200)),
        }
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use crate::host::retire_presenter;
    use std::cell::Cell;

    #[test]
    fn resize_waits_for_confirmed_completion() {
        let mut completion = Completion::default();
        completion.work_added();
        let resize_calls = Cell::new(0);
        let resize = || resize_calls.set(resize_calls.get() + 1);
        assert_eq!(
            completion.after_wait(|_| false, |_| unreachable!(), resize),
            None
        );
        assert_eq!(
            completion.after_wait(
                |value| value == 1,
                |value| wait_for_fence(value, Instant::now(), || 0),
                resize,
            ),
            None
        );
        assert_eq!(
            completion.after_wait(
                |_| unreachable!(),
                |value| wait_for_fence(value, Instant::now(), || u64::MAX),
                resize,
            ),
            None
        );
        assert_eq!(resize_calls.get(), 0);
        assert_eq!(
            completion.after_wait(
                |_| unreachable!(),
                |value| wait_for_fence(value, Instant::now(), || 1),
                resize,
            ),
            Some(())
        );
        assert_eq!(resize_calls.get(), 1);
    }

    struct CountDrop<'a>(&'a Cell<u32>);

    impl Drop for CountDrop<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    struct TestPresenter<'a> {
        completion: Completion,
    // True while the SDK still owns a live proxy swap-chain reference.
    proxy_live: bool,
        proxy: Option<CountDrop<'a>>,
        // Mirrors HostList::hold: the input is owned by the command list.
        _lists: [(CountDrop<'a>, CountDrop<'a>); 1],
    }

    #[test]
    fn deferred_shutdown_keeps_the_proxy_lists_and_inputs_alive() {
        let proxy_drops = Cell::new(0);
        let list_drops = Cell::new(0);
        let input_drops = Cell::new(0);
        let signals = Cell::new(0);
        let sdk_destroys = Cell::new(0);
        let mut completion = Completion::default();
        completion.work_added();
        let mut presenter = Some(TestPresenter {
            completion,
            proxy: Some(CountDrop(&proxy_drops)),
            _lists: [(CountDrop(&list_drops), CountDrop(&input_drops))],
        });
        let completed = Cell::new(0);
        let shutdown = |p: &mut TestPresenter<'_>| {
            p.completion.after_wait(
                |value| {
                    assert_eq!(value, 1);
                    signals.set(signals.get() + 1);
                    true
                },
                |value| wait_for_fence(value, Instant::now(), || completed.get()),
                || {
                    drop(p.proxy.take());
                    assert_eq!(proxy_drops.get(), 1);
                    assert_eq!(list_drops.get(), 0);
                    assert_eq!(input_drops.get(), 0);
                    sdk_destroys.set(sdk_destroys.get() + 1);
                },
            )
        };

        for _ in 0..2 {
            assert_eq!(retire_presenter(&mut presenter, shutdown), None);
            assert!(presenter.is_some());
            assert_eq!(proxy_drops.get(), 0);
            assert_eq!(list_drops.get(), 0);
            assert_eq!(input_drops.get(), 0);
            assert_eq!(sdk_destroys.get(), 0);
        }

        completed.set(1);
        assert_eq!(retire_presenter(&mut presenter, shutdown), Some(()));
        assert_eq!(retire_presenter(&mut presenter, shutdown), None);
        assert_eq!(signals.get(), 1);
        assert_eq!(proxy_drops.get(), 1);
        assert_eq!(list_drops.get(), 1);
        assert_eq!(input_drops.get(), 1);
        assert_eq!(sdk_destroys.get(), 1);
    }

    #[test]
    fn new_work_requires_a_new_signal_even_if_the_old_wait_is_pending() {
        let mut completion = Completion::default();
        completion.work_added();
        assert_eq!(
            completion.after_wait(|value| value == 1, |_| false, || unreachable!()),
            None::<()>
        );
        completion.work_added();
        assert_eq!(
            completion.after_wait(|value| value == 2, |value| value == 2, || ()),
            Some(())
        );
    }
}

pub(crate) struct Presentation {
    api: &'static Api,
    fg: Handle,
    xell: Handle,
    queue: ID3D12CommandQueue,
    graphics_turn: std::sync::Arc<crate::host::GraphicsTurn>,
    fence: ID3D12Fence,
    completion: Completion,
    /// True while the SDK owns a live proxy swap-chain reference.
    proxy_live: bool,
    enabled: bool,
    ui_composition: bool,
    id: u32,
    last_frame: Option<u64>,
    last_present: Option<Instant>,
    logged_presents: bool,
    logged_inputs: bool,
    last_diagnostic: Option<(&'static str, i32)>,
}

// SAFETY: the host presenter mutex owns and serializes the SDK handles.
unsafe impl Send for Presentation {}

impl Drop for Presentation {
    fn drop(&mut self) {
        if self.fg.is_null() && self.xell.is_null() {
            return;
        }
        // Presenter::drop releases the proxy before destroying XeFG. If that retirement
        // could not reach the release step, keep the context and queue alive until exit.
        if self.proxy_live {
            tracing::warn!("XeFG: keeping the live proxy context and queue until process exit");
            std::mem::forget((self.queue.clone(), self.fence.clone()));
        } else if self.shutdown(|| ()).is_none() {
            tracing::warn!("XeFG: keeping the unretired context and its queue until process exit");
            std::mem::forget((self.queue.clone(), self.fence.clone()));
        }
    }
}

impl Presentation {
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        graphics_turn: std::sync::Arc<crate::host::GraphicsTurn>,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
        supported: bool,
    ) -> Option<(IDXGISwapChain3, Self)> {
        if !supported {
            tracing::warn!("XeFG: this backend is enabled for native Windows AMD adapters only");
            INITIALIZATION_FAILED.store(true, Ordering::Release);
            return None;
        }
        let proxy = Self::create_proxy(factory, device, graphics_turn, queue, hwnd, desc);
        INITIALIZATION_FAILED.store(proxy.is_none(), Ordering::Release);
        proxy
    }

    fn create_proxy(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        graphics_turn: std::sync::Arc<crate::host::GraphicsTurn>,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Option<(IDXGISwapChain3, Self)> {
        let api = sdk()
            .map_err(|error| tracing::warn!(%error, "XeFG: runtime unavailable; using native presentation"))
            .ok()?;
        // SAFETY: this fence is initialized on the same device as the XeFG queue.
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|error| tracing::warn!(%error, "XeFG: could not create a completion fence"))
            .ok()?;
        let mut xell = null_mut();
        // SAFETY: live device; the SDK returns an owned XeLL context.
        let code = unsafe { (api.xell_create)(device.as_raw(), &mut xell) };
        if code < SUCCESS || xell.is_null() {
            rollback_setup(api, device, queue, null_mut(), xell);
            tracing::warn!(
                code,
                "XeFG: XeLL context could not be created; using native presentation"
            );
            return None;
        }
        let sleep = SleepParams {
            minimum_interval_us: 0,
            bits: 1,
        };
        let mut fg = null_mut();
        // SAFETY: the device and the XeLL context live through setup.
        let code = unsafe {
            let code = (api.xell_sleep_mode)(xell, &sleep);
            if code >= SUCCESS {
                (api.create)(device.as_raw(), &mut fg)
            } else {
                code
            }
        };
        if code < SUCCESS || fg.is_null() {
            rollback_setup(api, device, queue, fg, xell);
            tracing::warn!(
                code,
                "XeFG: device or low latency initialization failed; using native presentation"
            );
            return None;
        }
        let mut made = Self {
            api,
            fg,
            xell,
            queue: queue.clone(),
            graphics_turn,
            fence,
            completion: Completion::default(),
            proxy_live: false,
            enabled: false,
            ui_composition: false,
            id: 1,
            last_frame: None,
            last_present: None,
            logged_presents: false,
            logged_inputs: false,
            last_diagnostic: None,
        };
        let params = InitParams {
            application_swap_chain: null_mut(),
            init_flags: INIT_INVERTED_DEPTH,
            max_interpolated_frames: INTERPOLATED_FRAMES,
            creation_node_mask: 0,
            visible_node_mask: 0,
            temp_buffer_heap: null_mut(),
            buffer_heap_offset: 0,
            temp_texture_heap: null_mut(),
            texture_heap_offset: 0,
            pipeline_library: null_mut(),
            ui_mode: ui_mode(api.set_ui_composition.is_some()),
        };
        let mut chain = null_mut();
        // SAFETY: the API is loaded and owns its proxy; inputs are live native objects.
        let code = unsafe {
            (api.set_logging)(fg, LOG_WARNING, log, null_mut());
            let code = (api.set_latency)(fg, xell);
            let code = if code >= SUCCESS {
                made.completion.work_added();
                (api.init_from_desc)(
                    fg,
                    hwnd,
                    desc,
                    null(),
                    queue.as_raw(),
                    factory.as_raw(),
                    &params,
                )
            } else {
                code
            };
            if code >= SUCCESS {
                (api.swap_chain_ptr)(fg, &IDXGISwapChain4::IID, &mut chain)
            } else {
                code
            }
        };
        if code < SUCCESS || chain.is_null() {
            if !chain.is_null() {
                // SAFETY: a non-null interface returned by the SDK is ours to release.
                drop(unsafe { IDXGISwapChain4::from_raw(chain) });
            }
            tracing::warn!(
                code,
                "XeFG: proxy swap chain initialization failed; using native presentation"
            );
            return None;
        }
        // SAFETY: SDK returned an owned COM reference.
        let proxy = unsafe { IDXGISwapChain4::from_raw(chain) }.cast().ok()?;
        made.proxy_live = true;
        READY.store(true, Ordering::Release);
        tracing::info!(
            max_multiplier = INTERPOLATED_FRAMES + 1,
            "XeFG: proxy swap chain initialized"
        );
        Some((proxy, made))
    }

    fn enable(&mut self, on: bool) -> bool {
        if on == self.enabled {
            return true;
        }
        // SAFETY: initialized context under the presenter mutex.
        let code = unsafe { (self.api.set_enabled)(self.fg, u32::from(on)) };
        if code == SUCCESS {
            self.enabled = on;
        } else {
            self.diagnostic(if on { "enable" } else { "disable" }, code);
        }
        if !on {
            self.last_frame = None;
            GENERATED.store(0, Ordering::Relaxed);
        }
        code == SUCCESS
    }

    fn after_queue_completion<T>(
        &mut self,
        signal: impl FnOnce(&ID3D12Fence, u64) -> bool,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        if !self.enable(false) {
            return None;
        }
        self.last_present = None;
        let fence = &self.fence;
        self.completion.after_wait(
            |value| signal(fence, value),
            |value| {
                // SAFETY: the fence is live and owned by this presenter. Device removal
                // returns UINT64_MAX and exits immediately; a slow frame gets a real budget.
                let complete = wait_for_fence(
                    value,
                    Instant::now() + Duration::from_secs(2),
                    || unsafe { fence.GetCompletedValue() },
                );
                if !complete {
                    let completed = unsafe { fence.GetCompletedValue() };
                    if completed == u64::MAX {
                        tracing::warn!("XeFG: device removed while waiting for graphics queue completion");
                    } else {
                        tracing::warn!(
                            value,
                            completed,
                            "XeFG: graphics queue did not complete within 2 seconds; retaining the presenter for retry"
                        );
                    }
                }
                complete
            },
            action,
        )
    }

    pub(crate) fn resize<T>(&mut self, resize_proxy: impl FnOnce() -> T) -> Option<T> {
        let turn = std::sync::Arc::clone(&self.graphics_turn);
        let queue = self.queue.clone();
        self.resize_with_signal(
            move |fence, value| {
                crate::host::with_graphics_turn(&turn, crate::queues::GRAPHICS, || unsafe {
                    queue.Signal(fence, value)
                })
                .map_err(|error| {
                    tracing::debug!(%error, "XeFG: could not signal the completion fence");
                })
                .is_ok()
            },
            resize_proxy,
        )
    }

    pub(crate) fn resize_with_signal<T>(
        &mut self,
        signal: impl FnOnce(&ID3D12Fence, u64) -> bool,
        resize_proxy: impl FnOnce() -> T,
    ) -> Option<T> {
        let result = self.after_queue_completion(signal, resize_proxy)?;
        self.completion.work_added();
        Some(result)
    }

    pub(crate) fn shutdown(&mut self, release_proxy: impl FnOnce()) -> Option<()> {
        let turn = std::sync::Arc::clone(&self.graphics_turn);
        let queue = self.queue.clone();
        self.shutdown_with_signal(
            move |fence, value| {
                crate::host::with_graphics_turn(&turn, crate::queues::GRAPHICS, || unsafe {
                    queue.Signal(fence, value)
                })
                .map_err(|error| {
                    tracing::debug!(%error, "XeFG: could not signal the completion fence");
                })
                .is_ok()
            },
            release_proxy,
        )
    }

    pub(crate) fn shutdown_with_signal(
        &mut self,
        signal: impl FnOnce(&ID3D12Fence, u64) -> bool,
        release_proxy: impl FnOnce(),
    ) -> Option<()> {
        if !self.fg.is_null() {
            // Intel's XeSS-FG guide documents that interpolation uses the initialization queue,
            // while ResizeBuffers1/destroy use an SDK-managed queue with no public fence. This
            // fence covers our resource-tagging command lists; the SDK owns its internal queue.
            // Shutdown stops tagging, releases the proxy, destroys XeFG while XeLL is alive,
            // and only then destroys XeLL.
            self.after_queue_completion(signal, release_proxy)?;
            self.proxy_live = false;
            // SAFETY: application-tagged queue work completed and the proxy reference was released.
            let code = unsafe { (self.api.destroy)(self.fg) };
            if code != SUCCESS {
                tracing::warn!(code, "XeFG: the SDK did not destroy the context; retaining XeLL");
                return None;
            }
            self.fg = null_mut();
            READY.store(false, Ordering::Release);
            GENERATED.store(0, Ordering::Relaxed);
        }
        if !self.xell.is_null() {
            // SAFETY: XeFG is destroyed, so its XeLL context can now be released.
            let code = unsafe { (self.api.xell_destroy)(self.xell) };
            if code != SUCCESS {
                tracing::warn!(code, "XeFG: the SDK did not destroy XeLL; retaining its handle");
                return None;
            }
            self.xell = null_mut();
        }
        Some(())
    }

    pub(crate) fn before_present(
        &mut self,
        list: &windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
        frame: u64,
        input: Option<Frame<'_>>,
    ) {
        self.completion.work_added();
        let now = Instant::now();
        let interval = self
            .last_present
            .replace(now)
            .map(|last| now.duration_since(last));
        // SAFETY: marker IDs match the frame subsequently presented through this proxy.
        unsafe {
            for marker in [
                XELL_SIMULATION_START,
                XELL_SIMULATION_END,
                XELL_RENDERSUBMIT_START,
            ] {
                (self.api.xell_marker)(self.xell, self.id, marker);
            }
        }
        if let Some(input) = input {
            let frame_ms = interval.map_or(0.0, |elapsed| elapsed.as_secs_f32() * 1000.0);
            let tag = |kind, resource: &ID3D12Resource, size| ResourceData {
                kind,
                validity: RV_ONLY_NOW,
                base: [0, 0],
                size,
                resource: resource.as_raw(),
                incoming_state: D3D12_RESOURCE_STATE_COPY_SOURCE.0,
            };
            // RV_ONLY_NOW records a copy of the HUD-less texture on this list.
            let has_hudless = input.hudless.is_some_and(|(resource, size, _)| {
                // SAFETY: the caller transitioned and retained this texture for the list.
                let code = unsafe {
                    (self.api.tag_resource)(
                        self.fg,
                        list.as_raw(),
                        self.id,
                        &tag(RES_HUDLESS_COLOR, resource, size),
                    )
                };
                if code != SUCCESS {
                    self.diagnostic("HUD-less input", code);
                }
                code == SUCCESS
            });
            let ui_changed = update_ui_composition(&mut self.ui_composition, has_hudless, |on| {
                // SAFETY: the initialized SDK context is exclusively owned here.
                self.api
                    .set_ui_composition
                    .is_some_and(|set| unsafe { set(self.fg, u32::from(on)) == SUCCESS })
            });
            let constants = FrameConstants {
                view: input.view,
                projection: input.projection,
                jitter: input.jitter,
                motion_scale: input.motion_scale,
                reset_history: u32::from(
                    input.reset
                        || ui_changed == Some(true)
                        || self.last_frame.and_then(|last| last.checked_add(1)) != Some(frame),
                ),
                frame_render_time: frame_ms,
            };
            // SAFETY: both textures are in COPY_SOURCE state and the caller
            // holds a reference until this command list has executed.
            let code = unsafe {
                let mut code = (self.api.tag_resource)(
                    self.fg,
                    list.as_raw(),
                    self.id,
                    &tag(RES_DEPTH, input.depth, input.render),
                );
                if code >= SUCCESS {
                    code = (self.api.tag_resource)(
                        self.fg,
                        list.as_raw(),
                        self.id,
                        &tag(RES_MOTION_VECTOR, input.motion, input.render),
                    );
                }
                if code >= SUCCESS {
                    code = (self.api.tag_constants)(self.fg, self.id, &constants);
                }
                code
            };
            if code == SUCCESS && ui_changed.is_some() && self.enable(true) {
                if ui_changed == Some(true) {
                    let source = input.hudless.filter(|_| has_hudless).map(|(_, _, source)| source);
                    tracing::info!(
                        source = source.unwrap_or("composited back buffer"),
                        "XeFG: UI composition changed"
                    );
                }
                if !self.logged_inputs {
                    tracing::info!(render = ?input.render, "XeFG: frame inputs accepted");
                    self.logged_inputs = true;
                }
                self.last_frame = Some(frame);
            } else {
                if code != SUCCESS {
                    self.diagnostic("frame inputs", code);
                }
                if ui_changed.is_none() {
                    tracing::debug!(
                        "XeFG: UI composition toggle failed; skipping interpolation for this frame"
                    );
                }
                self.enable(false);
            }
        } else {
            self.enable(false);
        }
        // SAFETY: matching frame ID for the previously tagged resources.
        let code = unsafe {
            (self.api.xell_marker)(self.xell, self.id, XELL_RENDERSUBMIT_END);
            (self.api.set_present_id)(self.fg, self.id)
        };
        if code != SUCCESS {
            self.diagnostic("present ID", code);
            self.enable(false);
        }
    }

    fn diagnostic(&mut self, operation: &'static str, code: i32) {
        if self.last_diagnostic.is_none() {
            tracing::warn!(operation, code, "XeFG: SDK returned a non-success result");
            self.last_diagnostic = Some((operation, code));
        }
    }

    pub(crate) fn present_starting(&mut self) {
        // SAFETY: the next call is Present on this same swap chain.
        unsafe { (self.api.xell_marker)(self.xell, self.id, XELL_PRESENT_START) };
    }

    pub(crate) fn presented(&mut self, success: bool) -> u32 {
        let mut status = PresentStatus::default();
        // SAFETY: the present attempt for this ID has returned.
        let code = unsafe {
            (self.api.xell_marker)(self.xell, self.id, XELL_PRESENT_END);
            (self.api.last_status)(self.fg, &mut status)
        };
        self.id = self.id.wrapping_add(1).max(1);
        let generated = if success
            && code == SUCCESS
            && status.frame_gen_result == SUCCESS
            && status.is_frame_gen_enabled != 0
        {
            status
                .frames_presented
                .saturating_sub(1)
                .min(INTERPOLATED_FRAMES)
        } else {
            0
        };
        GENERATED.store(generated, Ordering::Relaxed);
        if self.enabled && code == SUCCESS && status.frame_gen_result < SUCCESS {
            self.diagnostic("interpolation", status.frame_gen_result);
            self.enable(false);
        } else if self.enabled && code != SUCCESS {
            self.diagnostic("present status", code);
        }
        if generated > 0 && !self.logged_presents {
            tracing::info!(
                frames_presented = status.frames_presented,
                requested_multiplier = INTERPOLATED_FRAMES + 1,
                "XeFG: SDK reported presented frames"
            );
            self.logged_presents = true;
        }
        generated
    }
}
