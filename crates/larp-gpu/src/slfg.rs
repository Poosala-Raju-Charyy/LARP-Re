//! DLSS Frame Generation and Reflex through NVIDIA Streamline: the second
//! frame generation backend, ported from Darner (`darner-gpu::streamline`,
//! its Linux/NVIDIA fork "ultimate"), where it is the path that shows
//! generated frames under Proton.
//!
//! `LARP_FG_BACKEND` picks the backend of DLSS frame generation:
//!
//! - `streamline` (opt-in, never the default): Streamline's `sl.interposer.dll`
//!   and its plugins (`sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll`,
//!   `sl.common.dll`, `nvngx_dlssg.dll`) are loaded from a folder
//!   ([`dir`]) when the host device is made; the direct queue is made through
//!   Streamline's device proxy and the swap chain through its DXGI factory
//!   proxy, so the swap chain is Streamline's and DLSS-G generates and paces
//!   the frames itself at each of our presents. Every present is tagged with
//!   the copies of the frame's depth and motion vectors that
//!   [`crate::dlssfg`] takes at the title's upscaler dispatch, and with
//!   constants made from the same camera. Reflex's sleep and PCL markers
//!   ([`crate::reflex`]) go through Streamline (DLSS-G needs them).
//! - `ngx` (the default, on Windows and under Wine alike): larp's own path, NGX's frame generation
//!   evaluated by the layer and paced by its own thread ([`crate::dlssfg`]).
//!
//! `LARP_STREAMLINE_DIR` names the folder; without it the first of
//! `<exe>\streamline` and `<exe>\dlss` that
//! holds `sl.interposer.dll`. `LARP_STREAMLINE_VERIFY=0` skips the
//! signature check of the interposer. `LARP_STREAMLINE_LOG=<folder>`:
//! Streamline's own verbose log there. `LARP_SL_BUFFERS` (2..8, default 4):
//! back buffers of the swap chain while Streamline owns it.
//!
//! How many frames are generated follows the layer's frame generation
//! setting (its menu: 2x to 6x), within what DLSS-G says this card gives.
//! Anything missing leaves our plain present as it was, with a warning.
//!
//! With MFG Unlocker asked for (`LARP_MFG_UNLOCKER`), `LARP_FG_BACKEND` not
//! set and Streamline's files found ([`find_runtime`]), `larp run` picks
//! this backend itself ([`prefer`]): the unlocker lets DLSS frame generation
//! through only once Streamline has started (`slInit`, `slSetD3DDevice`),
//! and refuses every creation on the `ngx` path (`0xBAD00001`).
//!
//! Without `LARP_FG_BACKEND=streamline` (or that pick) nothing of this module runs:
//! [`init`] is not called, nothing is loaded, and every hook in
//! `crate::host`, `crate::dlssfg` and `crate::reflex` sees it as off.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id).
const PROJECT_ID: &CStr = c"4e1b7a3c-52d9-4f60-8c2e-91a7d3b5f04c";
const ENGINE_VERSION: &CStr = c"larp 0.1";
/// Frame generation wants viewport 0.
const VIEWPORT_FG: u32 = 0;
/// `D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE`: the state of rest of
/// the input copies of `crate::dlssfg`.
const INPUT_STATE: u32 = 0x40;

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// Whether DLSS frame generation goes through Streamline: only with
/// `LARP_FG_BACKEND=streamline` (or `sl`), or when `larp run` picked it for
/// MFG Unlocker ([`prefer`]). Else larp's own NGX path, on Windows and
/// under Wine alike.
pub fn backend_streamline() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = asks_streamline(std::env::var_os("LARP_FG_BACKEND").as_deref());
        if on {
            tracing::info!("frame generation: Streamline backend asked for (LARP_FG_BACKEND=streamline)");
        }
        on || PREFERRED.load(Acquire)
    })
}

/// `LARP_FG_BACKEND` names Streamline (`streamline` or `sl`), as
/// [`larp_core::switch::word`] reads it.
fn asks_streamline(value: Option<&std::ffi::OsStr>) -> bool {
    let backends = ["ngx", "streamline", "sl"];
    let backend = larp_core::switch::word_in("LARP_FG_BACKEND", value, &backends);
    matches!(backend, Some("streamline" | "sl"))
}

/// [`prefer`] was called.
static PREFERRED: AtomicBool = AtomicBool::new(false);

/// Picks the Streamline backend without `LARP_FG_BACKEND`: `larp run` does
/// when MFG Unlocker is asked for, the variable is not set and
/// [`find_runtime`] found Streamline (the unlocker lets DLSS frame
/// generation through only after Streamline's start). Call before the host
/// device is made; later it changes nothing.
pub fn prefer() {
    PREFERRED.store(true, Release);
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

struct Sl {
    _library: Library,
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    set_tag_for_frame: abi::SlSetTagForFrame,
    get_feature_requirements: abi::SlGetFeatureRequirements,
    get_feature_version: abi::SlGetFeatureVersion,
    upgrade_interface: abi::SlUpgradeInterface,
    set_constants: abi::SlSetConstants,
    get_native_interface: abi::SlGetNativeInterface,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
}

static SL: OnceLock<Sl> = OnceLock::new();

#[derive(Default)]
struct Functions {
    dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    dlssg_get_state: Option<abi::SlDlssgGetState>,
    reflex_set_options: Option<abi::SlReflexSetOptions>,
    reflex_sleep: Option<abi::SlReflexSleep>,
    pcl_set_marker: Option<abi::SlPclSetMarker>,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
/// slInit said DLSS-G and Reflex are supported on this adapter.
static SUPPORTED: AtomicBool = AtomicBool::new(false);
/// The device was handed over and the functions found.
static FG_READY: AtomicBool = AtomicBool::new(false);
static REFLEX_READY: AtomicBool = AtomicBool::new(false);
/// Our swap chain is Streamline's proxy.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// Why Streamline is not in, for the menu's status.
static WHY_NOT: OnceLock<String> = OnceLock::new();
/// The card Streamline's support was checked on ([`default_adapter`]).
static CHECKED_ON: OnceLock<windows::Win32::Foundation::LUID> = OnceLock::new();

struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();

/// Frame generation through Streamline can run: device and swap chain are
/// its proxies.
pub(crate) fn live() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire)
}

/// The device was handed to Streamline for frame generation (its swap chain
/// is made through it when the presenter is made).
pub(crate) fn ready() -> bool {
    FG_READY.load(Acquire)
}

/// Reflex goes through Streamline ([`crate::reflex`]).
pub(crate) fn reflex_ready() -> bool {
    REFLEX_READY.load(Acquire)
}

/// The back buffers of a swap chain Streamline owns.
pub(crate) fn buffers() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("LARP_SL_BUFFERS").ok().and_then(|v| v.trim().parse::<u32>().ok()).filter(|n| (2..=8).contains(n)).unwrap_or(4)
    })
}

/// The folder Streamline is loaded from: `LARP_STREAMLINE_DIR`, else the
/// first of the usual places that holds the interposer.
pub fn dir() -> Option<PathBuf> {
    if let Some(v) = larp_core::config::env_path("LARP_STREAMLINE_DIR") {
        return Some(v);
    }
    usual_dirs().into_iter().find(|d| d.join(INTERPOSER).is_file())
}

/// The usual places of Streamline's folder, in the order they are tried.
fn usual_dirs() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        candidates.push(exe_dir.join("streamline"));
        candidates.push(exe_dir.join("dlss"));
    }
    if let Some(dlss) = larp_core::config::env_path("LARP_DLSS_PATH") {
        candidates.push(dlss);
    }
    candidates
}

/// What Streamline loads from its folder for frame generation, besides the
/// interposer: the plugins of the features [`init`] asks for.
const PLUGINS: [&str; 4] = ["sl.common.dll", "sl.dlss_g.dll", "sl.reflex.dll", "sl.pcl.dll"];

/// A file of Streamline's that is not there, and the folders it was looked
/// for in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingFile {
    pub file: &'static str,
    pub searched: Vec<PathBuf>,
}

/// The folder [`dir`] gives if the interposer and every plugin of frame
/// generation are in it, else the first file missing. Nothing is loaded or
/// verified here: [`init`] does both.
pub fn find_runtime() -> Result<PathBuf, MissingFile> {
    let Some(dir) = dir().filter(|d| d.join(INTERPOSER).is_file()) else {
        let searched = match larp_core::config::env_path("LARP_STREAMLINE_DIR") {
            Some(v) => vec![v],
            None => usual_dirs(),
        };
        return Err(MissingFile { file: INTERPOSER, searched });
    };
    match PLUGINS.iter().find(|file| !dir.join(file).is_file()) {
        Some(&file) => Err(MissingFile { file, searched: vec![dir] }),
        None => Ok(dir),
    }
}

/// Loads Streamline and asks for DLSS-G, Reflex and PCL; call once, before
/// the host device is made, and only with [`backend_streamline`] (the
/// caller checks; this checks again). Fails soft: logged, and the plain
/// present stays.
pub(crate) fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if !backend_streamline() {
            return;
        }
        match load_and_init() {
            Ok(()) => {}
            Err(why) => {
                tracing::warn!("Streamline frame generation (LARP_FG_BACKEND=streamline): {why}; larp's own present stays");
                let _ = WHY_NOT.set(why);
            }
        }
    });
}

/// The folder `LARP_STREAMLINE_LOG` names, or `None` when it is unset,
/// empty or `0`. Only the `0` compare trims: `cmd` keeps the space of
/// `set LARP_STREAMLINE_LOG=0 && ...` in the value, and that must still
/// switch the log off instead of naming a folder called `0 `. Any other
/// value is the folder as written, surrounding spaces included.
fn log_folder(value: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    value
        .filter(|v| {
            !v.is_empty()
                && larp_core::switch::match_word(&v.to_string_lossy(), &["0"]).is_none()
        })
        .map(PathBuf::from)
}

fn load_and_init() -> Result<(), String> {
    let dir = dir().ok_or_else(|| {
        format!("no {INTERPOSER} found (LARP_STREAMLINE_DIR, <exe>\\streamline, <exe>\\dlss)")
    })?;
    let path = std::path::absolute(dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in {}", dir.display()));
    }
    if std::env::var("LARP_STREAMLINE_VERIFY").is_ok_and(|v| {
        larp_core::switch::match_word(&v, &["0"]).is_some()
    }) {
        tracing::warn!("Streamline: the interposer's signature is not checked (LARP_STREAMLINE_VERIFY=0)");
    } else {
        verify_signature(&path)?;
    }
    let loaded = load(&path)?;
    let _ = SL.set(loaded);
    let sl = SL.get().ok_or("Streamline was loaded twice")?;
    let dlss_dir = crate::dlss::model_folder().map(PathBuf::from).filter(|d| d.is_dir());
    let search_dirs = plugin_search_paths(&dir, dlss_dir.as_deref());
    let wide_dirs: Vec<Vec<u16>> = search_dirs.iter().map(|p| wide(p)).collect();
    let paths: Vec<*const u16> = wide_dirs.iter().map(|w| w.as_ptr()).collect();
    let log_dir = log_folder(std::env::var_os("LARP_STREAMLINE_LOG").as_deref());
    let log_wide = log_dir.as_deref().map(wide);
    let features = [abi::FEATURE_DLSS_G, abi::FEATURE_REFLEX, abi::FEATURE_PCL];
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: paths.len() as u32,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = default_adapter();
    let luid = adapter.as_ref().map(|a| a.1);
    if let Some(luid) = luid {
        let _ = CHECKED_ON.set(luid);
    }
    let supported = |feature: u32, name: &str| -> bool {
        let Some(luid) = luid else { return false };
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        let needs = requirements(sl, feature);
        if code == abi::RESULT_OK {
            tracing::info!(requirements = needs, "Streamline: {name} is supported on this GPU");
            true
        } else {
            tracing::warn!(requirements = needs, "Streamline: {name} is not supported here: {} ({code})", abi::result_name(code));
            false
        }
    };
    let framegen = supported(abi::FEATURE_DLSS_G, "DLSS Frame Generation");
    let reflex = supported(abi::FEATURE_REFLEX, "Reflex");
    tracing::info!(
        library = %path.display(),
        adapter = adapter.as_ref().map_or("?", |a| a.0.as_str()),
        framegen,
        reflex,
        "Streamline loaded (manual hooking, no downloads)"
    );
    if !(framegen && reflex) {
        return Err("DLSS Frame Generation or Reflex is not supported on this adapter (see above)".into());
    }
    SUPPORTED.store(true, Release);
    Ok(())
}

fn requirements(sl: &Sl, feature: u32) -> String {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    // SAFETY: a structure to fill.
    if unsafe { (sl.get_feature_requirements)(feature, &mut r) } != 0 {
        return "?".into();
    }
    format!(
        "OS {} (needs {}), driver {} (needs {}){}{}",
        r.os_version_detected,
        r.os_version_required,
        r.driver_version_detected,
        r.driver_version_required,
        if r.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
        if r.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
    )
}

/// The card the host device is made on first (`host::create_host_device`,
/// #852): the first hardware card of DXGI's high-performance order, else
/// DXGI's first card. On a hybrid laptop DXGI's first card is often the
/// integrated GPU, which Streamline was asked about before (#617).
fn default_adapter() -> Option<(String, windows::Win32::Foundation::LUID)> {
    // SAFETY: plain factory and adapter queries.
    unsafe {
        let mut listed = Vec::new();
        if let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) {
            // As in create_host_device: the order ends at the first error.
            while let Ok(adapter) = factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                listed.len() as u32,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            ) {
                listed.push(adapter.GetDesc1().ok());
            }
        }
        let desc = match first_tried(&listed) {
            // A card without a description is tried there too; it has no
            // LUID to check here.
            Some(at) => listed[at]?,
            None => CreateDXGIFactory1::<IDXGIFactory1>()
                .ok()?
                .EnumAdapters1(0)
                .ok()?
                .GetDesc1()
                .ok()?,
        };
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Some((String::from_utf16_lossy(&desc.Description[..len]), desc.AdapterLuid))
    }
}

/// The place of the first card of `listed` that `create_host_device` tries:
/// not a software adapter (a card without a description is tried too).
fn first_tried(listed: &[Option<DXGI_ADAPTER_DESC1>]) -> Option<usize> {
    listed.iter().position(|desc| {
        desc.is_none_or(|desc| desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) == 0)
    })
}

/// Matches Streamline's per-present `setDynamicMFGParams failed` log line on
/// Wine/dxvk-nvapi, which lacks `NvAPI_D3D_SetReflexSync`.
fn is_wine_rsync_mfg_noise(text: &str) -> bool {
    text.contains("setDynamicMFGParams failed")
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    if text.contains("since it is was not requested by the host") {
        return;
    }
    if is_wine_rsync_mfg_noise(text) && crate::host::on_wine() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                target: "streamline",
                "{text} (suppressed on subsequent presents: Wine/dxvk-nvapi lacks NvAPI_D3D_SetReflexSync)"
            );
        });
        return;
    }
    static SAID: AtomicU64 = AtomicU64::new(0);
    match kind {
        abi::LOG_ERROR | abi::LOG_WARN => {
            // A bound: Streamline repeats itself every frame when unhappy.
            let n = SAID.fetch_add(1, Relaxed);
            if n < 200 || n.is_multiple_of(1000) {
                if kind == abi::LOG_ERROR {
                    tracing::error!(target: "streamline", "{text}");
                } else {
                    tracing::warn!(target: "streamline", "{text}");
                }
            }
        }
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Plugin and NGX feature search folders passed to `slInit`: Streamline's own
/// folder always comes first (so Streamline loads its plugins from there),
/// followed by the DLSS model folder (`LARP_DLSS_PATH` / `<exe>\dlss`) when
/// distinct. Streamline's `sl.common` forwards all `paths_to_plugins` entries
/// to `NVSDK_NGX_FeatureCommonInfo::PathListInfo` on `slSetD3DDevice`, so
/// omitting the DLSS folder causes larp's subsequent NGX DLSS Super Resolution
/// init to fail with `0xBAD00004` (`FeatureNotFound`) unless `nvngx_dlss.dll`
/// is duplicated into `<exe>\streamline` (issue #1080).
fn plugin_search_paths(streamline_dir: &Path, dlss_dir: Option<&Path>) -> Vec<PathBuf> {
    let primary = std::path::absolute(streamline_dir).unwrap_or_else(|_| streamline_dir.to_path_buf());
    let mut dirs = vec![primary.clone()];
    if let Some(dlss) = dlss_dir {
        let secondary = std::path::absolute(dlss).unwrap_or_else(|_| dlss.to_path_buf());
        if !same_path(&primary, &secondary) {
            dirs.push(secondary);
        }
    }
    dirs
}

fn same_path(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

/// The interposer is NVIDIA's, by its Authenticode signature.
fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "{} is not validly signed ({:#x}; LARP_STREAMLINE_VERIFY=0 skips the check)",
            path.display(),
            code as u32
        ))
    }
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        _library: library,
    })
}

fn log_version(sl: &Sl, feature: u32, name: &str) {
    let mut version = abi::FeatureVersion {
        base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
        version_sl: abi::Version::default(),
        version_ngx: abi::Version::default(),
    };
    // SAFETY: a structure to fill.
    let code = unsafe { (sl.get_feature_version)(feature, &mut version) };
    if code == 0 {
        tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
    }
}

/// Why Streamline stays out: the host device was made on another card than
/// its support was checked on (that card could not make the device the
/// layer needs, and `create_host_device` went on to the next one).
fn another_card(
    checked: Option<windows::Win32::Foundation::LUID>,
    made: windows::Win32::Foundation::LUID,
) -> Option<String> {
    let checked = checked?;
    (checked != made)
        .then(|| "the device was made on a different card from the one checked".to_owned())
}

#[cfg(test)]
mod card_tests {
    use super::{another_card, first_tried};
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE};

    fn luid(low: u32) -> LUID {
        LUID {
            LowPart: low,
            HighPart: 0,
        }
    }

    fn card(low: u32, software: bool) -> DXGI_ADAPTER_DESC1 {
        DXGI_ADAPTER_DESC1 {
            AdapterLuid: luid(low),
            Flags: if software {
                DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32
            } else {
                0
            },
            ..Default::default()
        }
    }

    /// #617: checked on the integrated GPU, device made on the dedicated one.
    #[test]
    fn streamline_stays_out_when_the_device_is_on_another_card() {
        assert_eq!(another_card(Some(luid(1)), luid(1)), None);
        assert_eq!(another_card(None, luid(1)), None);
        assert!(
            another_card(Some(luid(2)), luid(1)).is_some_and(|why| why.contains("different card"))
        );
    }

    #[test]
    fn the_first_hardware_card_of_the_order_is_checked() {
        let order = [
            Some(card(9, true)),
            Some(card(1, false)),
            Some(card(2, false)),
        ];
        assert_eq!(first_tried(&order), Some(1));
        // A card without a description is tried, as create_host_device does.
        assert_eq!(first_tried(&[Some(card(9, true)), None]), Some(1));
        assert_eq!(first_tried(&[Some(card(9, true))]), None);
        assert_eq!(first_tried(&[]), None);
    }
}

/// The host device is made: it is handed to Streamline, and the direct
/// queue is made through Streamline's device proxy. The native queue behind
/// that proxy is returned for the host's own submissions (the swap chain is
/// made on the proxy, [`swap_chain_factory`]); `None`: the host makes its
/// queue as before.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    if !SUPPORTED.load(Acquire) {
        return None;
    }
    // SAFETY: a plain query of the device.
    let made = unsafe { device.GetAdapterLuid() };
    if let Some(why) = another_card(CHECKED_ON.get().copied(), made) {
        SUPPORTED.store(false, Release);
        tracing::warn!("Streamline frame generation: {why}; larp's own present stays");
        let _ = WHY_NOT.set(why);
        return None;
    }
    let sl = SL.get()?;
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != 0 {
        tracing::warn!("Streamline: slSetD3DDevice failed: {} ({code}); frame generation through it stays off", abi::result_name(code));
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!("Streamline: no {} ({}, {code})", name.to_string_lossy(), abi::result_name(code));
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let functions = Functions {
        dlssg_set_options: f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions),
        dlssg_get_state: f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState),
        reflex_set_options: f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions),
        reflex_sleep: f!(abi::FEATURE_REFLEX, c"slReflexSleep", abi::SlReflexSleep),
        pcl_set_marker: f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker),
    };
    log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
    log_version(sl, abi::FEATURE_REFLEX, "Reflex");
    let reflex = functions.reflex_set_options.is_some() && functions.reflex_sleep.is_some() && functions.pcl_set_marker.is_some();
    let have = reflex && functions.dlssg_set_options.is_some() && functions.dlssg_get_state.is_some();
    let _ = FUNCTIONS.set(functions);
    REFLEX_READY.store(reflex, Release);
    let queue = if have { proxied_queue(sl, device) } else { None };
    FG_READY.store(queue.is_some(), Release);
    if queue.is_none() {
        tracing::warn!("Streamline: DLSS Frame Generation stays off: the device hand-over did not complete");
    }
    queue
}

fn proxied_queue(sl: &Sl, device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let mut raw = device.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the device.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == device.as_raw() {
        tracing::warn!("Streamline: the device was not upgraded: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the proxy's one reference, now ours.
    let proxy_device = unsafe { ID3D12Device::from_raw(raw) };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(error = %e, "Streamline: no queue from the device proxy");
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != 0 || native.is_null() {
        tracing::warn!("Streamline: no native queue behind the proxy: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    tracing::info!("Streamline: the direct queue was made through the device proxy (frame generation)");
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    Some(native)
}

/// Streamline's proxy of `factory` and its proxy of the direct queue, for
/// the swap chain; `None` where frame generation through it is not ready.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    if !FG_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let mut raw = factory.as_raw();
    // SAFETY: as for the device: a new proxy with its own reference.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == factory.as_raw() {
        tracing::warn!("Streamline: the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
        FG_READY.store(false, Release);
        return None;
    }
    // SAFETY: the proxy's reference, now ours.
    Some((unsafe { IDXGIFactory2::from_raw(raw) }, queue))
}

pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    if proxied {
        tracing::info!(buffers = buffers(), "Streamline: our swap chain is Streamline's proxy; DLSS Frame Generation runs on its presents");
    } else {
        FG_READY.store(false, Release);
        tracing::warn!(
            error = error.map(|e| e.to_string()).unwrap_or_default(),
            "Streamline: the swap chain could not be made through the proxy; made as before, frame generation off"
        );
    }
}

fn frame_token(sl: &Sl, index: u32) -> Option<*mut abi::FrameToken> {
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == 0 && !token.is_null()).then_some(token)
}

/// Frame numbers given to Streamline are 32-bit and never 0.
fn index(frame: u64) -> u32 {
    (frame as u32).max(1)
}

// Reflex through Streamline, for `crate::reflex` (same frame numbers, same
// marker kinds: SL's PCL markers are NVAPI's).

/// `slReflexSetOptions`: 0 off, 1 low latency, 2 with boost. The SL result.
pub(crate) fn reflex_set(mode: u32) -> i32 {
    let Some(set) = FUNCTIONS.get().and_then(|f| f.reflex_set_options) else { return -1 };
    let options = abi::ReflexOptions {
        base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
        mode,
        frame_limit_us: 0,
        use_markers_to_optimize: false,
        virtual_key: 0,
        id_thread: 0,
    };
    // SAFETY: filled options.
    unsafe { set(&options) }
}

/// `slReflexSleep` for frame `frame`.
pub(crate) fn reflex_sleep(frame: u64) -> i32 {
    let (Some(sl), Some(sleep)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.reflex_sleep)) else { return -1 };
    let Some(token) = frame_token(sl, index(frame)) else { return -1 };
    // SAFETY: a live frame token.
    unsafe { sleep(token) }
}

/// `slPCLSetMarker` of `kind` (NVAPI's numbering) for frame `frame`.
pub(crate) fn pcl_marker(frame: u64, kind: u32) -> i32 {
    let (Some(sl), Some(marker)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.pcl_set_marker)) else { return -1 };
    let Some(token) = frame_token(sl, index(frame)) else { return -1 };
    // SAFETY: a live frame token.
    unsafe { marker(kind, token) }
}

// Frame generation at the present.

/// Gap between tagged presents above which DLSS-G optical flow history is reset.
const STALL_RESET_GAP: std::time::Duration = std::time::Duration::from_millis(100);
/// Consecutive presents with status 0 and <= 1 frame shown before auto-rearming DLSS-G.
const STUCK_FRAMES: u32 = 90;
/// Cap on auto-rearm attempts (avoids cycling while the window is unfocused).
const MAX_REARM_TRIES: u32 = 3;

/// Whether a `slDLSSGGetState` return code populated valid state (`RESULT_OK`
/// or `RESULT_WARN_OUT_OF_VRAM`, matching `slDLSSGSetOptions`).
fn dlssg_state_ok(code: i32) -> bool {
    code == abi::RESULT_OK || code == abi::RESULT_WARN_OUT_OF_VRAM
}

/// Whether `slSetConstants` should force `reset = TRUE` because FG is resuming
/// from off/untagged frames or following a present gap longer than [`STALL_RESET_GAP`].
fn should_reset_constants(was_on: bool, gap: Option<std::time::Duration>) -> bool {
    !was_on || gap.is_none_or(|d| d > STALL_RESET_GAP)
}

/// Updates the stuck-FG watchdog after `slDLSSGGetState`. Returns `true` when
/// DLSS-G should be cycled off/on to recover from a silent 1x stall.
fn stuck_step(stuck: &mut u32, rearm_tries: &mut u32, status: u32, presented: u32) -> bool {
    if presented > 1 {
        *stuck = 0;
        *rearm_tries = 0;
        return false;
    }
    if status != 0 {
        *stuck = 0;
        return false;
    }
    *stuck = stuck.saturating_add(1);
    if *stuck >= STUCK_FRAMES && *rearm_tries < MAX_REARM_TRIES {
        *stuck = 0;
        *rearm_tries += 1;
        return true;
    }
    false
}

/// Whether a `slDLSSGSetOptions` return code succeeded (`RESULT_OK` or
/// `RESULT_WARN_OUT_OF_VRAM`).
fn dlssg_options_ok(code: i32) -> bool {
    code == abi::RESULT_OK || code == abi::RESULT_WARN_OUT_OF_VRAM
}

#[derive(Default)]
struct State {
    /// Frame generation on, and the frames generated to each it was asked.
    on: bool,
    generated: u32,
    /// The most the card generates natively, as DLSS-G reported (0 not asked yet).
    native_most: u32,
    /// The most the card generates, within DLSS-G and MFG unlocker limits (0 not asked yet).
    most: u32,
    /// True after `slDLSSGSetOptions` stepped down from a rejected higher count.
    stepped_down: bool,
    /// Timestamp of the last tagged present (used to force reset after stalls).
    last_tagged: Option<std::time::Instant>,
    /// Consecutive presents with status 0 and <= 1 frame shown.
    stuck: u32,
    /// Number of auto-rearm cycles attempted since the last >1x present or user toggle.
    rearm_tries: u32,
    /// Set by `after_present` on a silent 1x stall and retained by `transition`
    /// across the OFF Present until ON succeeds or generation is no longer wanted.
    rearm_pending: bool,
    /// The input copies tagged last: kept until a later present.
    kept: Vec<Box<dyn std::any::Any + Send>>,
    /// Render, motion-vector and output sizes of the last usable present.
    previous_sizes: Option<[[u32; 2]; 3]>,
}

impl State {
    /// Updates timestamp tracking for a tagged frame and returns whether
    /// `slSetConstants` must set `reset = TRUE`.
    fn prepare_tagged(&mut self, now: std::time::Instant) -> bool {
        let gap = self.last_tagged.map(|t| now.saturating_duration_since(t));
        let reset = should_reset_constants(self.on && !self.rearm_pending, gap);
        self.last_tagged = Some(now);
        reset
    }

    /// Records a frame with no FG inputs (menu, load, or missing Reflex token).
    fn clear_tagged(&mut self) {
        self.last_tagged = None;
    }

    /// Feeds one `slDLSSGGetState` observation into the stuck-FG watchdog.
    fn observe_present(&mut self, status: u32, presented: u32) -> bool {
        // Do not spend retry budget while an OFF/ON rearm is already pending.
        // Repeated OFF failures must not exhaust the budget before Streamline
        // accepts the resource-release transition.
        if !self.on || self.rearm_pending {
            return false;
        }
        if stuck_step(&mut self.stuck, &mut self.rearm_tries, status, presented) {
            self.rearm_pending = true;
            return true;
        }
        false
    }

    /// Runs the DLSS-G on/off/rearm transition using
    /// `try_set(enable, generated, retain_resources_when_off)`.
    /// Returns `Some(became_on)` if a switch succeeded (with `became_on` true
    /// when transitioning from off to on), or `None` if no switch was needed, a
    /// provider call failed, or rearm OFF was submitted and ON is deferred until
    /// the next transition so the host can execute an OFF Present in between.
    fn transition(
        &mut self,
        tagged: bool,
        wanted: u32,
        mut try_set: impl FnMut(bool, u32, bool) -> i32,
    ) -> Option<bool> {
        let on = tagged && wanted != 0;
        let generated = if on { wanted.min(self.most.max(1)) } else { 0 };
        let rearm = std::mem::take(&mut self.rearm_pending);
        if wanted == 0 {
            // User explicitly disabled FG: reset retry budget so re-enabling
            // later starts with a fresh watchdog instead of stale retries.
            self.stuck = 0;
            self.rearm_tries = 0;
            // Keep a pending rearm long enough to release resources on OFF.
        } else if !on {
            self.stuck = 0;
        }
        if !rearm && on == self.on && generated == self.generated {
            return None;
        }
        if rearm && self.on && on {
            // Re-arm must release DLSS-G resources before enabling it again.
            let off_code = try_set(false, 0, false);
            if !dlssg_options_ok(off_code) {
                once!(
                    warn,
                    off_code,
                    attempt = self.rearm_tries,
                    "Streamline: DLSS Frame Generation rearm OFF failed (said once)"
                );
                self.rearm_pending = true;
                return None;
            }
            tracing::info!(
                off_code,
                result = abi::result_name(off_code),
                attempt = self.rearm_tries,
                "Streamline: DLSS Frame Generation rearm OFF succeeded"
            );
            self.on = false;
            self.generated = 0;
            // Return so the host can execute an OFF Present before a later call submits ON.
            self.rearm_pending = true;
            return None;
        }
        if rearm && !self.on && !on {
            // The OFF Present has happened, but this frame is no longer eligible.
            return None;
        }
        let was_on = self.on;
        let code = try_set(on, generated, on || !rearm);
        tracing::info!(
            on,
            times = if on { generated + 1 } else { 1 },
            code,
            result = abi::result_name(code),
            "Streamline: DLSS Frame Generation switched"
        );
        if dlssg_options_ok(code) {
            self.on = on;
            self.generated = generated;
            return Some(on && !was_on);
        }
        if on && generated > 1 {
            let mut fallbacks = Vec::with_capacity(2);
            let native = self.native_most.clamp(1, 5);
            if generated > native {
                fallbacks.push(native);
            }
            let last = fallbacks.last().copied().unwrap_or(generated);
            if last > 1 {
                fallbacks.push(1);
            }
            for fallback in fallbacks {
                let code = try_set(true, fallback, true);
                tracing::warn!(
                    requested_times = generated + 1,
                    fallback_times = fallback + 1,
                    code,
                    result = abi::result_name(code),
                    "Streamline: slDLSSGSetOptions stepped down generated frames"
                );
                if dlssg_options_ok(code) {
                    self.on = true;
                    self.generated = fallback;
                    self.most = self.most.min(fallback);
                    self.stepped_down = true;
                    return Some(!was_on);
                }
            }
        }
        if rearm && (self.on || on) {
            // Keep rearm pending after an OFF failure or a failed ON retry.
            self.rearm_pending = true;
        }
        None
    }

    /// Reset frame-report state whenever DLSS-G is known to be off. In
    /// particular, a rearm can successfully turn FG off and then fail to turn
    /// it back on; that path must not leave a stale generated-frame multiplier.
    fn reset_metrics_if_off(&self, frame_multiplier: &AtomicU32, quiet: &AtomicU32) {
        if !self.on {
            frame_multiplier.store(1, Relaxed);
            quiet.store(0, Relaxed);
        }
    }

    /// Before `ResizeBuffers`: DLSS-G off through `try_off`. If Streamline
    /// refuses, keep FG marked on with a rearm pending so the next eligible
    /// frame cycles off/on cleanly.
    fn on_resize(&mut self, try_off: impl FnOnce() -> i32) {
        self.last_tagged = None;
        self.stuck = 0;
        self.previous_sizes = None;
        self.rearm_pending = false;
        if !self.on {
            return;
        }
        let code = try_off();
        if dlssg_options_ok(code) {
            self.on = false;
            self.generated = 0;
        } else {
            tracing::warn!(
                code,
                result = abi::result_name(code),
                "Streamline: DLSS Frame Generation not switched off before a resize"
            );
            self.rearm_pending = true;
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static FG_PER: AtomicU32 = AtomicU32::new(1);
static FG_STATUS: AtomicU32 = AtomicU32::new(0);
static TAGGED: AtomicU64 = AtomicU64::new(0);
static UNTAGGED: AtomicU64 = AtomicU64::new(0);
static SHOWN: AtomicU64 = AtomicU64::new(0);
static PRESENTS: AtomicU64 = AtomicU64::new(0);
/// Presents in a row with frame generation on at which DLSS-G said it showed
/// no generated frame ([`quiet_step`]).
static QUIET: AtomicU32 = AtomicU32::new(0);

/// So many presents in a row with frame generation on and no generated frame
/// shown: the generator did not start (about ten seconds of play; DLSS-G
/// shows generated frames from its first presents on).
const QUIET_PRESENTS: u32 = 600;

/// The count of presents in a row without a generated frame after one more
/// at which `shown` frames were shown for the title's one, and whether this
/// present is the one at which it is said ([`QUIET_PRESENTS`], once until a
/// generated frame is shown again).
fn quiet_step(quiet: u32, shown: u32) -> (u32, bool) {
    if shown > 1 {
        return (0, false);
    }
    let quiet = quiet.saturating_add(1);
    (quiet, quiet == QUIET_PRESENTS)
}

/// Frame generation is on through Streamline, yet no generated frame has
/// been shown for [`QUIET_PRESENTS`] presents: whatever answers for DLSS-G
/// accepted the options and generates nothing. That is what MFG Unlocker
/// does on RTX 20/30 when its own start fails ("DLSS frame generation could
/// not start on this GPU", #4478): Streamline says supported, the options
/// are taken, and every present shows the title's frame alone. Never said
/// with OptiScaler beside `larp.exe`: the frames are then its generator's,
/// and DLSS-G's count of them is not its account.
fn refused(quiet: u32, optiscaler: bool) -> bool {
    quiet >= QUIET_PRESENTS && !optiscaler
}

/// What to do about [`refused`], for the log and the menu's status.
const REFUSED_ADVICE: &str = "with MFG Unlocker on an RTX 20/30 card add OptiScaler (FGInput=dlssg, FGOutput=xefg), or set the frame generator to FSR and remove the unlocker: docs/frame-generation.md";

/// Where the picture is in a back buffer of `size`: the part `bars` (the
/// window's aspect viewport) covers, or all of it where there are no bars.
fn picture_in(bars: Option<D3D12_VIEWPORT>, size: [u32; 2]) -> abi::Extent {
    bars.map_or(abi::Extent::sized(size), |v| picture_extent(&v))
}

/// The back buffer's pixels a viewport covers (the pixels whose centres
/// are inside it), as Streamline's extent.
fn picture_extent(v: &D3D12_VIEWPORT) -> abi::Extent {
    let edge = |x: f32| (x - 0.5).ceil().max(0.0) as u32;
    let (left, top) = (edge(v.TopLeftX), edge(v.TopLeftY));
    abi::Extent {
        top,
        left,
        width: edge(v.TopLeftX + v.Width).saturating_sub(left),
        height: edge(v.TopLeftY + v.Height).saturating_sub(top),
    }
}

/// Before the present of frame `frame` (its Reflex number) of a picture of
/// `size` (the back buffer's): the frame's constants and tags, and frame
/// generation switched as the layer's setting asks. Call only on a swap
/// chain that is Streamline's ([`live`]).
pub(crate) fn before_present(frame: u64, size: [u32; 2]) {
    if !live() {
        return;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    PRESENTS.fetch_add(1, Relaxed);
    let wanted = crate::dlssfg::asked_count();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = state.get_or_insert_with(State::default);
    let inputs = crate::dlssfg::for_streamline(wanted != 0 && frame != 0);
    let previous_sizes = state.previous_sizes.take();
    if frame == 0 {
        // Reflex is not active: no frame number, no markers, no generation.
        if wanted != 0 {
            once!(warn, "Streamline: a present without a Reflex frame number (Reflex refused?): frame generation needs Reflex");
        }
        state.clear_tagged();
        switch(functions, state, false, wanted, size);
        return;
    }
    let Some(token) = frame_token(sl, index(frame)) else {
        once!(warn, frame, "Streamline: no frame token");
        state.clear_tagged();
        switch(functions, state, false, wanted, size);
        return;
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let sizes = inputs.as_ref().map(|f| [f.render, f.vectors_size, size]);
    let tagged = inputs.as_ref().is_some_and(|f| {
        let stall_or_rearm = state.prepare_tagged(std::time::Instant::now());
        let constants = f.constants(previous_sizes != sizes || stall_or_rearm);
        // SAFETY: constants for this frame and viewport.
        let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
        if code != 0 {
            once!(warn, "Streamline: slSetConstants: {} ({code})", abi::result_name(code));
            return false;
        }
        let mut depth = abi::Resource::texture(f.depth.as_raw(), INPUT_STATE);
        let mut vectors = abi::Resource::texture(f.vectors.as_raw(), INPUT_STATE);
        // Where the picture is in the back buffer: all of it, or the middle
        // with bars where the window's aspect differs (`planes::aspect_viewport`).
        // Untold, DLSS-G lays the depth and vectors over the whole buffer, the
        // bars included, so they miss the picture and every edge that moves
        // gets a halo in the generated frames (a 2560x1440 swap chain on a
        // 3440x1440 monitor: each vector 1.34x too wide).
        let picture = picture_in(crate::planes::aspect_viewport(size), size);
        let tags = [
            abi::ResourceTag::new(&mut depth, abi::BUFFER_DEPTH, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.render)),
            abi::ResourceTag::new(&mut vectors, abi::BUFFER_MOTION_VECTORS, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.vectors_size)),
            abi::ResourceTag::new(std::ptr::null_mut(), abi::BUFFER_BACKBUFFER, abi::VALID_UNTIL_PRESENT, picture),
        ];
        // SAFETY: tags of live textures of ours in their state of rest;
        // the lists that wrote them were submitted before this present.
        let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        if code != 0 {
            once!(warn, "Streamline: slSetTagForFrame: {} ({code})", abi::result_name(code));
            return false;
        }
        once!(
            info,
            render = ?f.render,
            motion_vectors = ?f.vectors_size,
            back_buffer = ?size,
            camera = f.has_camera(),
            near = constants.camera_near,
            far = constants.camera_far,
            fov = constants.camera_fov,
            depth_inverted = constants.depth_inverted,
            jitter = ?constants.jitter_offset,
            mvec_scale = ?constants.mvec_scale,
            picture = ?picture,
            "Streamline: the first frame with depth and motion vectors tagged"
        );
        true
    });
    if !tagged {
        state.clear_tagged();
    }
    if !tagged && state.on {
        // A menu, load or rejected input invalidates the previous tags.
        let tags = [abi::BUFFER_DEPTH, abi::BUFFER_MOTION_VECTORS, abi::BUFFER_BACKBUFFER]
            .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(size)));
        // SAFETY: null tags.
        unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
    }
    if tagged { &TAGGED } else { &UNTAGGED }.fetch_add(1, Relaxed);
    if let Some(f) = inputs {
        state.kept.push(f.keep);
        let keep_limit = kept_limit(buffers());
        while state.kept.len() > keep_limit {
            let old = state.kept.remove(0);
            crate::host::retire(old);
        }
    }
    switch(functions, state, tagged, wanted, size);
    if tagged && state.on {
        state.previous_sizes = sizes;
    }
}

/// Keeps enough prior tagged input textures alive to cover the proxy
/// swapchain depth plus two frames in flight.
fn kept_limit(swapchain_buffers: u32) -> usize {
    (swapchain_buffers as usize).saturating_add(2)
}

/// Calls Streamline with the resource-retention policy selected by the state transition.
/// Only the automatic recovery OFF passes false; ordinary OFF and ON preserve resources.
fn call_dlssg_set_options(
    set_options: abi::SlDlssgSetOptions,
    viewport: &abi::ViewportHandle,
    enable: bool,
    gen_count: u32,
    retain_resources_when_off: bool,
    size: [u32; 2],
) -> i32 {
    let mut options = abi::DlssgOptions::new(if enable {
        abi::DLSSG_ON
    } else {
        abi::DLSSG_OFF
    });
    options.num_frames_to_generate = gen_count.max(1);
    options.flags = if retain_resources_when_off {
        abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF
    } else {
        0
    };
    options.num_back_buffers = buffers();
    options.color_width = size[0];
    options.color_height = size[1];
    options.on_error_callback = Some(present_error);
    // SAFETY: the viewport and options remain valid for the duration of this provider call.
    unsafe { set_options(viewport, &options) }
}

/// Raises the cached MFG limit only after a provider scan has patched the gate.
/// Provider discovery is transition-gated; this predicate must not trigger a scan per present.
fn should_raise_mfg_gate(state: &State, gate_patched: bool) -> bool {
    state.on && !state.stepped_down && gate_patched
}

/// Avoid scanning loaded modules on steady-state presents. Provider discovery
/// enumerates process modules and inspects their PE images, so it belongs only
/// on an ON transition or a changed generation request.
fn should_probe_mfg_providers(state: &State, on: bool, wanted: u32) -> bool {
    let on = on && wanted != 0;
    let generated = if on { wanted.min(state.most.max(1)) } else { 0 };
    on && (state.rearm_pending || on != state.on || generated != state.generated)
}

fn switch(functions: &Functions, state: &mut State, on: bool, wanted: u32, size: [u32; 2]) {
    let Some(set_options) = functions.dlssg_set_options else { return };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let on = on && wanted != 0;
    if on && state.native_most == 0 {
        crate::mfg::try_unlock_loaded_providers();
        let mut options = abi::DlssgOptions::new(abi::DLSSG_ON);
        options.num_back_buffers = buffers();
        options.color_width = size[0];
        options.color_height = size[1];
        let mut s = abi::DlssgState::default();
        // SAFETY: a structure to fill, options informing the estimate.
        let code = functions.dlssg_get_state.map_or(-1, |get| unsafe { get(&viewport, &mut s, &options) });
        crate::mfg::try_unlock_loaded_providers();
        let native_most = if dlssg_state_ok(code) { s.num_frames_to_generate_max.clamp(1, 5) } else { 1 };
        state.native_most = native_most;
        state.most = crate::mfg::effective_max_generated(native_most).clamp(1, 5);
        tracing::info!(most = state.most, native_most, code, "Streamline: DLSS Frame Generation: most frames generated to each on this card");
    } else if on && state.native_most != 0 && !state.stepped_down {
        let refreshed = crate::mfg::effective_max_generated(state.native_most).clamp(1, 5);
        if refreshed != state.most {
            state.most = refreshed;
        }
    }
    if should_probe_mfg_providers(state, on, wanted) {
        crate::mfg::try_unlock_loaded_providers();
    }
    let try_set = |enable: bool, gen_count: u32, retain_resources_when_off: bool| -> i32 {
        call_dlssg_set_options(
            set_options,
            &viewport,
            enable,
            gen_count,
            retain_resources_when_off,
            size,
        )
    };
    let Some(became_on) = state.transition(on, wanted, try_set) else {
        state.reset_metrics_if_off(&FG_PER, &QUIET);
        return;
    };
    if became_on {
        crate::mfg::try_unlock_loaded_providers();
    }
    // Provider discovery above is transition-gated; consume only the cached patch state here.
    if should_raise_mfg_gate(state, crate::mfg::gate_patched()) {
        let unlocked = crate::mfg::effective_max_generated(state.native_most.max(1)).clamp(1, 5);
        if unlocked > state.most {
            state.most = unlocked;
            tracing::info!(most = state.most, "Streamline: DLSS Frame Generation: Ada MFG gate unlocked after provider load");
        }
    }
    state.reset_metrics_if_off(&FG_PER, &QUIET);
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "Streamline: DLSS Frame Generation: a present failed");
}

fn extra_generated(num_frames_actually_presented: u32) -> u32 {
    num_frames_actually_presented.saturating_sub(1)
}

fn apply_after_present_state(fg_per: &AtomicU32, presented: Option<u32>) -> u32 {
    let value = presented.map_or(1, |n| n.max(1));
    fg_per.store(value, Relaxed);
    extra_generated(value)
}

/// The watchdog measures DLSS-G output only; OptiScaler owns its own frame count.
fn observe_present_if_dlssg(state: &mut State, status: u32, frames: u32, optiscaler: bool) {
    if !optiscaler {
        state.observe_present(status, frames);
    }
}

fn shown_per_frame_from(is_live: bool, fg_per: &AtomicU32) -> u32 {
    if is_live { fg_per.load(Relaxed).max(1) } else { 1 }
}

/// After the present: what DLSS-G says it showed.
pub(crate) fn after_present() {
    if !live() {
        apply_after_present_state(&FG_PER, None);
        return;
    }
    let Some(get_state) = FUNCTIONS.get().and_then(|f| f.dlssg_get_state) else {
        apply_after_present_state(&FG_PER, None);
        return;
    };
    let on = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.on);
    if !on {
        apply_after_present_state(&FG_PER, None);
        return;
    }
    let mut state = abi::DlssgState::default();
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    // SAFETY: a structure to fill, no options.
    let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
    if !dlssg_state_ok(code) {
        apply_after_present_state(&FG_PER, None);
        return;
    }
    let extra = apply_after_present_state(&FG_PER, Some(state.num_frames_actually_presented));
    let optiscaler = crate::mfg::optiscaler().is_some();
    let (quiet, say) = quiet_step(QUIET.load(Relaxed), state.num_frames_actually_presented);
    QUIET.store(quiet, Relaxed);
    if say && refused(quiet, optiscaler) {
        tracing::warn!(
            presents = quiet,
            external_unlocker = crate::mfg::external_loaded(),
            "Streamline: DLSS Frame Generation is on, but no generated frame was shown: the generator did not start; {REFUSED_ADVICE}"
        );
    }
    SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
    crate::overlay::perf::presented_more(u64::from(extra));
    let before = FG_STATUS.swap(state.status, Relaxed);
    if state.status != before {
        tracing::warn!(
            status = format_args!("{:#x}", state.status),
            "Streamline: DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
        );
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_mut() {
        observe_present_if_dlssg(
            s,
            state.status,
            state.num_frames_actually_presented,
            optiscaler,
        );
    }
}

/// Before the swap chain's buffers are made again: frame generation off
/// (asked on again at the next present).
pub(crate) fn resizing() {
    if !live() {
        return;
    }
    let Some(set_options) = FUNCTIONS.get().and_then(|f| f.dlssg_set_options) else { return };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = state.as_mut() {
        QUIET.store(0, Relaxed);
        s.on_resize(|| {
            let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
            let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
            // SAFETY: filled options.
            unsafe { set_options(&viewport, &options) }
        });
        if !s.on {
            FG_PER.store(1, Relaxed);
        }
    }
}

/// Frames shown for each of the title's, as DLSS-G last said (1: none
/// generated).
pub fn shown_per_frame() -> u32 {
    shown_per_frame_from(live(), &FG_PER)
}

/// For the layer's menu: what Streamline does, or why it does not.
pub(crate) fn status() -> Option<String> {
    if !backend_streamline() {
        return None;
    }
    if let Some(why) = WHY_NOT.get() {
        return Some(format!("Streamline: {why}."));
    }
    if !live() {
        return Some("Streamline: not in (see the log).".to_owned());
    }
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut said = match state.as_ref() {
        Some(s) if s.on && refused(QUIET.load(Relaxed), crate::mfg::optiscaler().is_some()) => format!(
            "DLSS-G through Streamline: {}x asked, but no generated frame is shown (the generator did not start: {REFUSED_ADVICE}).",
            s.generated + 1
        ),
        Some(s) if s.on => format!("DLSS-G through Streamline: {}x (shown {}x).", s.generated + 1, FG_PER.load(Relaxed)),
        _ => "DLSS-G through Streamline: off (on at the next frame with the upscaler's inputs).".to_owned(),
    };
    drop(state);
    if let Some(note) = crate::mfg::status_note() {
        said.push(' ');
        said.push_str(&note);
    }
    Some(said)
}

/// A line for the frame-rate report.
#[allow(dead_code)]
pub(crate) fn line(frames: f64) {
    if !live() {
        return;
    }
    let presents = PRESENTS.swap(0, Relaxed);
    if presents == 0 {
        return;
    }
    tracing::debug!(
        "  Streamline frame generation: {presents} presents ({:.2} per title frame), {} tagged, {} without inputs, {} frames shown by DLSS-G, status {:#x}",
        presents as f64 / frames.max(1.0),
        TAGGED.swap(0, Relaxed),
        UNTAGGED.swap(0, Relaxed),
        SHOWN.swap(0, Relaxed),
        FG_STATUS.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_barred_picture_is_its_part_of_the_back_buffer() {
        // 2560x1440 shown on 3440x1440: 1905.1 wide, centred.
        let w = 2560.0 * (2560.0 / 1440.0) / (3440.0 / 1440.0);
        let v = D3D12_VIEWPORT { TopLeftX: (2560.0 - w) / 2.0, TopLeftY: 0.0, Width: w, Height: 1440.0, MinDepth: 0.0, MaxDepth: 1.0 };
        let e = picture_extent(&v);
        assert_eq!((e.top, e.height), (0, 1440));
        assert!(e.width == 1905 || e.width == 1906, "{e:?}");
        assert!(e.left.abs_diff(2560 - e.left - e.width) <= 1, "{e:?}");
        // 2560x1440 shown on 1920x1200: 1296 high, 72 rows of bar above and below.
        let v = D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 72.0, Width: 2560.0, Height: 1296.0, MinDepth: 0.0, MaxDepth: 1.0 };
        assert_eq!(picture_extent(&v), abi::Extent { top: 72, left: 0, width: 2560, height: 1296 });
        // No bars (a matching aspect, or LARP_STRETCH=1): the whole buffer, not an empty extent.
        assert_eq!(picture_in(None, [2560, 1440]), abi::Extent::sized([2560, 1440]));
        assert_eq!(picture_in(Some(v), [2560, 1440]), picture_extent(&v));
        // A viewport over all of it: the whole buffer too.
        let whole = D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: 2560.0, Height: 1440.0, MinDepth: 0.0, MaxDepth: 1.0 };
        assert_eq!(picture_extent(&whole), abi::Extent::sized([2560, 1440]));
    }

    #[test]
    fn backend_variable_asks_streamline_only_by_its_names() {
        let asks = |v: &str| asks_streamline(Some(std::ffi::OsStr::new(v)));
        assert!(asks("streamline"));
        assert!(asks("sl"));
        assert!(asks("SL"));
        assert!(asks(" Streamline\r"));
        assert!(!asks_streamline(None), "unset");
        for v in ["ngx", "NGX", "", "streamlin", "1"] {
            assert!(!asks(v), "{v:?}");
        }
    }

    #[test]
    fn streamline_log_zero_is_off_even_with_cmds_trailing_space() {
        let folder = |v: &str| log_folder(Some(std::ffi::OsStr::new(v)));
        assert_eq!(log_folder(None), None, "unset");
        for value in ["", "0", "0 ", " 0", "0\t", " 0\r\n"] {
            assert_eq!(folder(value), None, "{value:?} should switch the log off");
        }
        assert_eq!(folder(r"C:\logs"), Some(PathBuf::from(r"C:\logs")));
        // Only the sentinel compare trims: a folder value is used as written.
        assert_eq!(folder(r"C:\logs "), Some(PathBuf::from(r"C:\logs ")));
        assert_eq!(folder("0logs"), Some(PathBuf::from("0logs")));
    }

    /// #4478: MFG Unlocker's own start failed on an RTX 3070; Streamline
    /// took the options and every present showed the title's frame alone.
    #[test]
    fn a_generator_that_never_shows_a_frame_is_said_once_and_not_with_optiscaler() {
        let mut quiet = 0;
        let mut said = 0;
        for _ in 0..QUIET_PRESENTS * 3 {
            let (next, say) = quiet_step(quiet, 1);
            quiet = next;
            said += u32::from(say);
        }
        assert_eq!(said, 1, "said once");
        assert!(refused(quiet, false));
        assert!(!refused(quiet, true), "OptiScaler's frames are not in DLSS-G's count");
        assert!(!refused(QUIET_PRESENTS - 1, false));
        // DLSS-G says 0 before its first present: counted like 1.
        assert_eq!(quiet_step(5, 0), (6, false));
        // A generated frame shown starts the count anew, and it is said again later.
        assert_eq!(quiet_step(quiet, 3), (0, false));
        assert_eq!(quiet_step(QUIET_PRESENTS - 1, 1), (QUIET_PRESENTS, true));
        assert_eq!(quiet_step(u32::MAX, 1), (u32::MAX, false));
    }

    #[test]
    fn plugin_search_paths_includes_distinct_dlss_folder_second() {
        let sl = Path::new(r"C:\Larp\bin\streamline");
        let dlss = Path::new(r"C:\Larp\bin\dlss");
        let paths = plugin_search_paths(sl, Some(dlss));
        assert_eq!(paths.len(), 2);
        assert!(same_path(&paths[0], sl));
        assert!(same_path(&paths[1], dlss));
    }

    #[test]
    fn plugin_search_paths_deduplicates_same_folder_and_omits_none() {
        let sl = Path::new(r"C:\Larp\bin\streamline");
        let sl_variant = Path::new(r"c:/larp/bin/streamline/");
        assert_eq!(plugin_search_paths(sl, Some(sl_variant)).len(), 1);
        assert_eq!(plugin_search_paths(sl, None).len(), 1);
    }

    #[test]
    fn extra_generated_counts_only_frames_beyond_title_present() {
        assert_eq!(extra_generated(0), 0);
        assert_eq!(extra_generated(1), 0);
        assert_eq!(extra_generated(2), 1);
        assert_eq!(extra_generated(3), 2);
        assert_eq!(extra_generated(4), 3);
        assert_eq!(shown_per_frame(), 1);
    }

    #[test]
    fn shown_per_frame_resets_after_failed_after_present_query() {
        let fg_per = AtomicU32::new(1);
        assert_eq!(shown_per_frame_from(true, &fg_per), 1);

        assert_eq!(apply_after_present_state(&fg_per, Some(3)), 2);
        assert_eq!(fg_per.load(Relaxed), 3);
        assert_eq!(shown_per_frame_from(true, &fg_per), 3);
        assert_eq!(shown_per_frame_from(false, &fg_per), 1);

        assert_eq!(apply_after_present_state(&fg_per, None), 0);
        assert_eq!(fg_per.load(Relaxed), 1);
        assert_eq!(shown_per_frame_from(true, &fg_per), 1);
    }

    #[test]
    fn kept_limit_scales_with_swapchain_buffers_and_saturates() {
        assert_eq!(kept_limit(0), 2);
        assert_eq!(kept_limit(2), 4);
        assert_eq!(kept_limit(4), 6);
        assert_eq!(kept_limit(u32::MAX), (u32::MAX as usize).saturating_add(2));
    }

    #[test]
    fn suppresses_only_wine_rsync_dynamic_mfg_noise() {
        assert!(is_wine_rsync_mfg_noise(
            "[20-14-47][streamline][error][tid:612][3s:687ms:391us]rsync.cpp:660[setDynamicMFGParams] RSYNC: setDynamicMFGParams failed with status 1"
        ));
        assert!(!is_wine_rsync_mfg_noise(
            "generic.cpp:1408[setReflexSyncFG] NvAPI_D3D_SetReflexSync(...) failed error -3"
        ));
        assert!(!is_wine_rsync_mfg_noise(
            "sl.dlss_g: DLSS Frame Generation present failed"
        ));
    }
    #[test]
    fn dlssg_state_ok_accepts_ok_and_vram_warning_only() {
        assert!(dlssg_state_ok(abi::RESULT_OK));
        assert!(dlssg_state_ok(abi::RESULT_WARN_OUT_OF_VRAM));
        assert!(!dlssg_state_ok(-1));
        assert!(!dlssg_state_ok(1));
    }

    #[test]
    fn should_reset_constants_on_resume_and_stall_gaps() {
        assert!(should_reset_constants(
            false,
            Some(std::time::Duration::from_millis(16))
        ));
        assert!(should_reset_constants(
            true,
            Some(std::time::Duration::from_millis(150))
        ));
        assert!(!should_reset_constants(
            true,
            Some(std::time::Duration::from_millis(16))
        ));
        assert!(should_reset_constants(true, None));
    }

    #[test]
    fn an_untagged_frame_with_failed_disable_forces_reset_on_resume() {
        let now = std::time::Instant::now();
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            last_tagged: Some(now),
            ..Default::default()
        };

        state.clear_tagged();
        assert_eq!(state.transition(false, 1, |_, _, _| -1), None);
        assert!(state.on, "failed OFF must preserve the active state");
        assert!(state.prepare_tagged(now + std::time::Duration::from_millis(16)));
    }

    #[test]
    fn stuck_step_rearms_after_threshold_up_to_cap_and_resets_when_generating() {
        let (mut stuck, mut tries) = (0, 0);
        for attempt in 1..=MAX_REARM_TRIES {
            for _ in 0..(STUCK_FRAMES - 1) {
                assert!(!stuck_step(&mut stuck, &mut tries, 0, 1));
            }
            assert!(stuck_step(&mut stuck, &mut tries, 0, 1));
            assert_eq!(tries, attempt);
        }
        // Further stuck frames are capped until FG actually generates >1 frame.
        for _ in 0..(STUCK_FRAMES * 2) {
            assert!(!stuck_step(&mut stuck, &mut tries, 0, 1));
        }
        assert_eq!(tries, MAX_REARM_TRIES);
        // Non-zero status does not trigger rearm; generating >1 resets both counters.
        assert!(!stuck_step(&mut stuck, &mut tries, 0, 2));
        assert_eq!((stuck, tries), (0, 0));
        assert!(!stuck_step(&mut stuck, &mut tries, 2, 1));
        assert_eq!(stuck, 0);
    }

    static DLSSG_PROVIDER_CALLS: Mutex<Vec<(u32, u32, u32)>> = Mutex::new(Vec::new());

    unsafe extern "C" fn record_dlssg_options(
        _viewport: *const abi::ViewportHandle,
        options: *const abi::DlssgOptions,
    ) -> i32 {
        // SAFETY: call_dlssg_set_options keeps this options value alive for the call.
        let Some(options) = (unsafe { options.as_ref() }) else {
            return -1;
        };
        DLSSG_PROVIDER_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((
                options.mode,
                options.num_frames_to_generate,
                options.flags,
            ));
        abi::RESULT_OK
    }

    #[test]
    fn rearm_off_is_presented_before_on_and_normal_off_retains_resources() {
        DLSSG_PROVIDER_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            rearm_pending: true,
            ..Default::default()
        };
        let mut try_set = |enable, gen_count, retain_resources_when_off| {
            call_dlssg_set_options(
                record_dlssg_options,
                &viewport,
                enable,
                gen_count,
                retain_resources_when_off,
                [1920, 1080],
            )
        };

        // This transition submits only OFF and returns. The host then executes
        // the OFF Present before the next before_present call can submit ON.
        assert_eq!(state.transition(true, 1, &mut try_set), None);
        assert!(!state.on);
        assert!(state.rearm_pending);
        assert_eq!(
            *DLSSG_PROVIDER_CALLS
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            vec![(abi::DLSSG_OFF, 1, 0)]
        );

        assert_eq!(state.transition(true, 1, &mut try_set), Some(true));
        assert!(state.on);
        assert!(!state.rearm_pending);
        state.transition(false, 0, &mut try_set);

        assert_eq!(
            *DLSSG_PROVIDER_CALLS
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            vec![
                (abi::DLSSG_OFF, 1, 0),
                (abi::DLSSG_ON, 1, abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF),
                (abi::DLSSG_OFF, 1, abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF),
            ]
        );
    }

    #[test]
    fn optiscaler_frames_do_not_trigger_the_dlssg_stuck_watchdog() {
        let mut optiscaler = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            ..Default::default()
        };
        for _ in 0..(STUCK_FRAMES * 3) {
            observe_present_if_dlssg(&mut optiscaler, 0, 1, true);
        }
        assert!(!optiscaler.rearm_pending);
        assert_eq!((optiscaler.stuck, optiscaler.rearm_tries), (0, 0));

        let mut native = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            ..Default::default()
        };
        for _ in 0..STUCK_FRAMES {
            observe_present_if_dlssg(&mut native, 0, 1, false);
        }
        assert!(native.rearm_pending);
        assert_eq!(native.rearm_tries, 1);
    }

    #[test]
    fn pending_rearm_does_not_consume_watchdog_retry_budget() {
        let mut state = State {
            on: true,
            rearm_pending: true,
            stuck: STUCK_FRAMES - 1,
            rearm_tries: 2,
            ..Default::default()
        };

        for _ in 0..(STUCK_FRAMES * 2) {
            assert!(!state.observe_present(0, 1));
        }

        assert_eq!((state.stuck, state.rearm_tries), (STUCK_FRAMES - 1, 2));
    }

    #[test]
    fn user_disable_during_pending_rearm_uses_non_retaining_off() {
        let mut state = State {
            on: true,
            generated: 1,
            rearm_pending: true,
            rearm_tries: 2,
            stuck: 5,
            ..Default::default()
        };
        let mut calls = Vec::new();

        state.transition(false, 0, |enable, generated, retain_resources_when_off| {
            calls.push((enable, generated, retain_resources_when_off));
            -1
        });
        assert_eq!(calls, vec![(false, 0, false)]);
        assert!(state.on && state.rearm_pending);
        assert_eq!((state.stuck, state.rearm_tries), (0, 0));

        calls.clear();
        state.transition(false, 0, |enable, generated, retain_resources_when_off| {
            calls.push((enable, generated, retain_resources_when_off));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(false, 0, false)]);
        assert!(!state.on && !state.rearm_pending);

        state.on = true;
        state.generated = 1;
        calls.clear();
        state.transition(false, 0, |enable, generated, retain_resources_when_off| {
            calls.push((enable, generated, retain_resources_when_off));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(false, 0, true)]);
    }

    #[test]
    fn rearm_pending_untagged_off_uses_non_retaining_flags() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            rearm_pending: true,
            ..Default::default()
        };
        let mut calls = Vec::new();

        state.transition(false, 1, |enable, generated, retain_resources_when_off| {
            calls.push((enable, generated, retain_resources_when_off));
            abi::RESULT_OK
        });

        assert_eq!(calls, vec![(false, 0, false)]);
        assert!(!state.on);
        assert!(!state.rearm_pending);
    }

    #[test]
    fn fallback_step_down_does_not_raise_mfg_gate_again() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 4,
            most: 4,
            ..Default::default()
        };

        let result = state.transition(true, 4, |enable, generated, _retain_resources_when_off| {
            assert!(enable);
            if generated == 4 { -1 } else { abi::RESULT_OK }
        });

        assert_eq!(result, Some(false));
        assert!(state.on);
        assert_eq!(state.most, 1);
        assert!(state.stepped_down);
        assert!(!should_raise_mfg_gate(&state, false));
        assert!(!should_raise_mfg_gate(&state, true));
    }

    #[test]
    fn rearm_followed_by_untagged_frame_then_eligible_resets_and_re_enables_cleanly() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        state.last_tagged = Some(t0);

        // Trigger a rearm request after STUCK_FRAMES of silent 1x presents.
        for _ in 0..(STUCK_FRAMES - 1) {
            assert!(!state.observe_present(0, 1));
        }
        assert!(state.observe_present(0, 1));
        assert!(state.rearm_pending);
        assert_eq!(state.rearm_tries, 1);

        // Next frame has no FG inputs (e.g. menu/load): turns FG off cleanly.
        let mut calls = Vec::new();
        state.clear_tagged();
        state.transition(false, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(false, 0)]);
        assert!(!state.on);
        assert!(!state.rearm_pending);
        assert_eq!(state.stuck, 0);

        // Following frame becomes eligible again: must force constants.reset and
        // re-enable without a redundant off-cycle.
        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(16)));
        state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(true, 1)]);
        assert!(state.on);
        assert_eq!(state.generated, 1);

        // If turning off fails on an untagged frame, rearm_pending is retained so
        // the next eligible frame still cycles DLSS-G off/on.
        state.rearm_pending = true;
        calls.clear();
        state.clear_tagged();
        state.transition(false, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            -1
        });
        assert_eq!(calls, vec![(false, 0)]);
        assert!(state.on);
        assert!(state.rearm_pending);

        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(32)));
        state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(false, 0)]);
        assert!(!state.on);
        assert!(state.rearm_pending);

        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(48)));
        state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(calls, vec![(true, 1)]);
        assert!(state.on);
        assert!(!state.rearm_pending);
    }

    #[test]
    fn user_disable_and_reenable_resets_exhausted_rearm_budget() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        state.last_tagged = Some(t0);

        // Exhaust all MAX_REARM_TRIES automatic rearm attempts.
        for attempt in 1..=MAX_REARM_TRIES {
            for _ in 0..(STUCK_FRAMES - 1) {
                assert!(!state.observe_present(0, 1));
            }
            assert!(state.observe_present(0, 1));
            assert_eq!(state.rearm_tries, attempt);
            let mut calls = Vec::new();
            let off_frame = t0 + std::time::Duration::from_millis(32 * u64::from(attempt));
            assert!(state.prepare_tagged(off_frame));
            state.transition(true, 1, |enable, gen_count, _retain_resources| {
                calls.push((enable, gen_count));
                abi::RESULT_OK
            });
            assert_eq!(calls, vec![(false, 0)]);
            assert!(!state.on && state.rearm_pending);

            calls.clear();
            assert!(state.prepare_tagged(off_frame + std::time::Duration::from_millis(16)));
            state.transition(true, 1, |enable, gen_count, _retain_resources| {
                calls.push((enable, gen_count));
                abi::RESULT_OK
            });
            assert_eq!(calls, vec![(true, 1)]);
            assert!(state.on && !state.rearm_pending);
        }

        // Further stalls are capped at MAX_REARM_TRIES.
        for _ in 0..STUCK_FRAMES {
            assert!(!state.observe_present(0, 1));
        }
        assert!(!state.rearm_pending);
        assert_eq!(state.rearm_tries, MAX_REARM_TRIES);

        // User disables FG (wanted == 0): must reset rearm_tries and stuck counters.
        state.clear_tagged();
        state.transition(false, 0, |_, _, _| abi::RESULT_OK);
        assert!(!state.on);
        assert_eq!(state.rearm_tries, 0);
        assert_eq!(state.stuck, 0);
        assert!(!state.rearm_pending);

        // User re-enables FG: constants.reset is forced and recovery budget is fresh again.
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(200)));
        state.transition(true, 1, |_, _, _| abi::RESULT_OK);
        assert!(state.on);

        for _ in 0..(STUCK_FRAMES - 1) {
            assert!(!state.observe_present(0, 1));
        }
        assert!(state.observe_present(0, 1));
        assert!(state.rearm_pending);
        assert_eq!(state.rearm_tries, 1);
    }

    #[test]
    fn tagged_rearm_preserves_state_when_off_or_on_fails_and_retries_cleanly() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        state.last_tagged = Some(t0);

        for _ in 0..(STUCK_FRAMES - 1) {
            assert!(!state.observe_present(0, 1));
        }
        assert!(state.observe_present(0, 1));
        assert!(state.rearm_pending);

        // 1) Eligible rearm where turning off fails: keep prior on/generated state
        // and retain rearm_pending so the next eligible frame retries off/on.
        let mut calls = Vec::new();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(16)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            -1
        });
        assert_eq!(res, None);
        assert_eq!(calls, vec![(false, 0)]);
        assert!(state.on);
        assert_eq!(state.generated, 1);
        assert!(state.rearm_pending);

        // 2) OFF succeeds in its own transition. The caller returns to Present
        // before the next eligible frame is allowed to submit ON.
        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(32)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            if enable { -1 } else { abi::RESULT_OK }
        });
        assert_eq!(res, None);
        assert_eq!(calls, vec![(false, 0)]);
        assert!(!state.on);
        assert_eq!(state.generated, 0);
        assert!(state.rearm_pending);

        // 3) ON fails after the OFF Present. Keep the retry pending without
        // issuing a second OFF; the following eligible frame retries ON.
        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(48)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            if enable { -1 } else { abi::RESULT_OK }
        });
        assert_eq!(res, None);
        assert_eq!(calls, vec![(true, 1)]);
        assert!(!state.on);
        assert_eq!(state.generated, 0);
        assert!(state.rearm_pending);

        // 4) Retry succeeds: turns FG back on without a redundant OFF call.
        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(64)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(res, Some(true));
        assert_eq!(calls, vec![(true, 1)]);
        assert!(state.on);
        assert_eq!(state.generated, 1);
        assert!(!state.rearm_pending);
    }

    #[test]
    fn resize_off_failure_keeps_fg_on_and_cycles_at_next_eligible_frame() {
        let t0 = std::time::Instant::now();
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            stuck: 5,
            rearm_tries: 2,
            last_tagged: Some(t0),
            previous_sizes: Some([[1, 1]; 3]),
            ..Default::default()
        };
        state.on_resize(|| -1);
        assert!(state.on);
        assert_eq!(state.generated, 1);
        assert!(state.rearm_pending);
        assert_eq!((state.stuck, state.rearm_tries), (0, 2));
        assert!(state.last_tagged.is_none() && state.previous_sizes.is_none());

        // Next eligible frame: reset is forced; if OFF fails again, rearm stays pending.
        assert!(state.prepare_tagged(t0));
        let mut calls = Vec::new();
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            -1
        });
        assert_eq!(res, None);
        assert_eq!(calls, vec![(false, 0)]);
        assert!(state.on && state.rearm_pending);

        // Once Streamline accepts OFF, return to Present before retrying ON.
        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(16)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(res, None);
        assert_eq!(calls, vec![(false, 0)]);
        assert!(!state.on && state.rearm_pending);

        calls.clear();
        assert!(state.prepare_tagged(t0 + std::time::Duration::from_millis(32)));
        let res = state.transition(true, 1, |enable, gen_count, _retain_resources| {
            calls.push((enable, gen_count));
            abi::RESULT_OK
        });
        assert_eq!(res, Some(true));
        assert_eq!(calls, vec![(true, 1)]);
        assert!(state.on && !state.rearm_pending);
        assert_eq!(state.generated, 1);
    }

    #[test]
    fn failed_rearm_enable_resets_reported_metrics_after_off_succeeded() {
        let mut state = State {
            on: true,
            generated: 1,
            native_most: 1,
            most: 1,
            rearm_pending: true,
            ..Default::default()
        };
        let frame_multiplier = AtomicU32::new(3);
        let quiet = AtomicU32::new(17);

        // OFF succeeds in one transition and is presented before ON is retried.
        let mut calls = Vec::new();
        let result = state.transition(true, 1, |enable, _, _retain_resources| {
            calls.push(enable);
            if enable { -1 } else { abi::RESULT_OK }
        });
        assert_eq!(result, None);
        assert_eq!(calls, vec![false]);
        assert!(!state.on && state.rearm_pending);
        state.reset_metrics_if_off(&frame_multiplier, &quiet);
        assert_eq!(frame_multiplier.load(Relaxed), 1);
        assert_eq!(quiet.load(Relaxed), 0);

        // The next transition attempts ON only; a failure keeps the rearm pending.
        calls.clear();
        let result = state.transition(true, 1, |enable, _, _retain_resources| {
            calls.push(enable);
            if enable { -1 } else { abi::RESULT_OK }
        });
        assert_eq!(result, None);
        assert_eq!(calls, vec![true]);
        assert!(!state.on && state.rearm_pending);
        state.reset_metrics_if_off(&frame_multiplier, &quiet);
        assert_eq!(frame_multiplier.load(Relaxed), 1);
        assert_eq!(quiet.load(Relaxed), 0);
    }

    #[test]
    fn resize_off_success_clears_state_and_skips_call_when_off() {
        let mut state = State {
            on: true,
            generated: 1,
            ..Default::default()
        };
        state.on_resize(|| abi::RESULT_OK);
        assert!(!state.on && !state.rearm_pending);
        assert_eq!(state.generated, 0);
        state.on_resize(|| panic!("no OFF call when already off"));
    }

    #[test]
    fn mfg_gate_raise_uses_cached_patch_state_and_respects_fallback() {
        let on = State { on: true, ..Default::default() };
        assert!(!should_raise_mfg_gate(&on, false));
        assert!(should_raise_mfg_gate(&on, true));

        let stepped_down = State { on: true, stepped_down: true, ..Default::default() };
        assert!(!should_raise_mfg_gate(&stepped_down, true));

        let off = State { on: false, ..Default::default() };
        assert!(!should_raise_mfg_gate(&off, true));
    }

    #[test]
    fn mfg_provider_probe_skips_steady_state_presents() {
        let mut state = State {
            on: true,
            generated: 2,
            most: 4,
            ..Default::default()
        };

        assert!(!should_probe_mfg_providers(&state, true, 2));
        assert!(should_probe_mfg_providers(&state, true, 3));
        assert!(!should_probe_mfg_providers(&state, false, 0));

        state.rearm_pending = true;
        assert!(should_probe_mfg_providers(&state, true, 2));

        state.rearm_pending = false;
        state.on = false;
        state.generated = 0;
        assert!(should_probe_mfg_providers(&state, true, 2));
    }
}
