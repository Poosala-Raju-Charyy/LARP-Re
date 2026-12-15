//! AMD FSR in place of the title's FidelityFX upscaler: the second answer
//! of [`crate::dlss`], whose four entry points pass a context made for FSR
//! here. The title's descriptions are FidelityFX's public API, the same
//! structures AMD's PC runtime takes ([`crate::ffx`]), so FSR is the title's
//! own calls passed on with what names the console replaced by the host's:
//! the backend description, the command list and the resources.
//!
//! The runtime picks the newest upscaler the card has (FSR 4 on the AMD
//! cards that have it, else FSR 3.1); [`version`] says which.
//!
//! The third answer of [`crate::dlss`], DittoSR, is the same path on its
//! own runtime ([`ffx::Library::Ditto`]): a context remembers the runtime
//! that made it, and its queries and dispatches go to that one.
//!
//! AMD's documents ask that every input be readable by a compute shader
//! when the dispatch is recorded, and the output writable
//! (`super-resolution-upscaler.md`, "Input resources"). A title texture's
//! host texture is driven by enhanced barriers alone (`crate::barriers`),
//! and is in the layout the title's barriers leave it in: the state the
//! title states in the description. So each resource is stated as the
//! title states it where that holds the read or unordered access the
//! runtime needs; one stated without (the title's reactive and
//! transparency masks, left as its mask pass wrote them,
//! `gctx_ffx_dispatch_pass_q`) is moved for the
//! dispatch and back by a transition of the title's kind
//! ([`crate::barriers::title_transition`]). Not known, the SDK having no
//! backend source: whether the runtime records barriers of its own on what
//! it is handed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::Interface;

use crate::ffx::{self, Header};
use crate::object::This;

/// `ffxCreateContextDescUpscale`.
#[repr(C)]
#[derive(Clone, Copy)]
struct CreateUpscale {
    header: Header,
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    message: Option<Message>,
}

/// `ffxCreateContextDescUpscaleVersion`: the version of the headers the
/// descriptions' layout is from.
#[repr(C)]
struct UpscaleVersion {
    header: Header,
    version: u32,
}

/// `ffxApiMessage`.
type Message = unsafe extern "C" fn(kind: u32, text: *const u16);

/// `ffxDispatchDescUpscale` (its booleans as bytes, as the title writes
/// them).
#[repr(C)]
#[derive(Clone, Copy)]
struct DispatchUpscale {
    header: Header,
    command_list: *mut c_void,
    /// Colour, depth, motion vectors, exposure, reactive, transparency and
    /// composition, output.
    resources: [ffx::Resource; RESOURCE_COUNT],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    render: [u32; 2],
    upscale: [u32; 2],
    sharpen: u8,
    sharpness: f32,
    frame_ms: f32,
    pre_exposure: f32,
    reset: u8,
    planes: [f32; 2],
    fov: f32,
    meters: f32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<ffx::Resource>() == 0x30);
    assert!(std::mem::size_of::<CreateUpscale>() == 0x30);
    assert!(std::mem::offset_of!(DispatchUpscale, jitter) == 0x168);
    assert!(std::mem::offset_of!(DispatchUpscale, sharpness) == 0x18C);
    assert!(std::mem::offset_of!(DispatchUpscale, reset) == 0x198);
    assert!(std::mem::size_of::<DispatchUpscale>() == 0x1B0);
};

const RESOURCE_COUNT: usize = 7;
const OUTPUT: usize = 6;
/// Colour, depth, motion vectors and output must all have host resources.
const REQUIRED: [usize; 4] = [0, 1, 2, OUTPUT];

fn missing_slots<'a, T>(
    host: &[Option<T>; RESOURCE_COUNT],
    slots: &'a mut [usize; REQUIRED.len()],
) -> &'a [usize] {
    let mut count = 0;
    for i in REQUIRED {
        if host[i].is_none() {
            slots[count] = i;
            count += 1;
        }
    }
    &slots[..count]
}

/// `FFX_UPSCALE_ENABLE_*` create flags the frame generation is told.
const DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const MV_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
/// FSR's optional automatic exposure adjustment (`FFX_UPSCALE_ENABLE_AUTO_EXPOSURE`, 0x20).
const AUTO_EXPOSURE: u32 = 1 << 5;

static WITHOUT_AUTO_EXPOSURE: OnceLock<bool> = OnceLock::new();
static PRE_EXPOSURE: OnceLock<Option<f32>> = OnceLock::new();

fn parse_without_auto_exposure(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn without_auto_exposure() -> bool {
    *WITHOUT_AUTO_EXPOSURE.get_or_init(|| {
        parse_without_auto_exposure(std::env::var("LARP_FSR_AUTO_EXPOSURE").ok().as_deref())
    })
}

fn parse_pre_exposure(value: Option<&str>) -> Option<f32> {
    value?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn pre_exposure_override() -> Option<f32> {
    *PRE_EXPOSURE
        .get_or_init(|| parse_pre_exposure(std::env::var("LARP_FSR_PRE_EXPOSURE").ok().as_deref()))
}

/// Each runtime's answer ([`ffx::Library`]), at the first ask.
static PREPARED: [OnceLock<Result<String, String>>; 2] = [const { OnceLock::new() }; 2];

/// Makes a runtime ready ([`crate::ffx::prepare`]) and checks that it
/// offers an upscaler on the host device. Ok: the line to print; Err: why
/// it is not used.
pub fn prepare(library: ffx::Library) -> Result<String, String> {
    PREPARED[library as usize]
        .get_or_init(|| {
            let line = ffx::prepare(library)?;
            if ffx::versions(library, ffx::CREATE_UPSCALE).is_empty() {
                return Err(format!("the FidelityFX runtime offers no upscaler on this device ({line})"));
            }
            Ok(line)
        })
        .clone()
}

/// The runtime can answer: [`prepare`] found it and an upscaler.
pub fn ready(library: ffx::Library) -> bool {
    PREPARED[library as usize].get().is_some_and(Result::is_ok)
}

/// The version the last context made runs, as the runtime names it.
static RUNNING: [Mutex<Option<String>>; 2] = [const { Mutex::new(None) }; 2];

/// The version that answers: the one the last context made runs, else the
/// newest the runtime offers (the one it picks).
pub fn version(library: ffx::Library) -> Option<String> {
    let running = RUNNING[library as usize].lock().unwrap_or_else(|e| e.into_inner()).clone();
    running.or_else(|| {
        if ready(library) { ffx::versions(library, ffx::CREATE_UPSCALE).into_iter().next().map(|v| v.1) } else { None }
    })
}

/// The runtime's context. Destroyed when the last share goes: the title's
/// context's, and each host list's that recorded a dispatch of it
/// ([`crate::host::HostList::hold`]), let go once it has run: the runtime
/// releases its resources at once.
struct Runtime {
    /// The runtime that made it.
    library: ffx::Library,
    /// One caller at a time (`crate::ffx::Api`).
    context: Mutex<ffx::Context>,
}

// SAFETY: the runtime's handle, used under its lock.
unsafe impl Send for Runtime {}
// SAFETY: as above.
unsafe impl Sync for Runtime {}

impl Drop for Runtime {
    fn drop(&mut self) {
        let Some(api) = ffx::api(self.library) else { return };
        let context = self.context.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: a context the runtime made, used by nothing still to run.
        let result = unsafe { (api.destroy)(context, std::ptr::null()) };
        if result != ffx::OK {
            tracing::warn!(result, upscaler = self.library.name(), "upscaler: a FidelityFX context could not be destroyed");
        }
        DESTROYED.fetch_add(1, Relaxed);
    }
}

/// The FSR side of a context the title made: the runtime's, if it made one.
pub(crate) struct Context {
    runtime: Option<Arc<Runtime>>,
}

/// Since the start: contexts made and destroyed, and refused.
static CREATED: AtomicU64 = AtomicU64::new(0);
static DESTROYED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
/// Since the last report: dispatches recorded, failed, and with nothing
/// recorded (no host list, resource or context).
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// The runtime's messages, the first 50.
unsafe extern "C" fn message(kind: u32, text: *const u16) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if text.is_null() || SAID.fetch_add(1, Relaxed) >= 50 {
        return;
    }
    let mut len = 0;
    // SAFETY: the runtime passes a terminated string, valid for the call.
    while unsafe { text.add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: `len` characters, read above.
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    let kind = if kind == 0 { "error" } else { "warning" };
    tracing::warn!(kind, "upscaler: the FidelityFX runtime says: {}", text.trim_end());
}

/// The version description in the chain of the title's creation, if it has
/// one.
fn title_version(desc: *const u8) -> Option<u32> {
    // SAFETY: the title's description, its header first.
    let mut next = unsafe { desc.cast::<Header>().read_unaligned() }.next;
    // (The title chains two: its console backend's and the version.)
    for _ in 0..8 {
        if next.is_null() {
            return None;
        }
        // SAFETY: a description of the title's chain.
        let header = unsafe { next.read_unaligned() };
        if header.kind == ffx::CREATE_UPSCALE_VERSION {
            // SAFETY: `ffxCreateContextDescUpscaleVersion`.
            return Some(unsafe { next.cast::<UpscaleVersion>().read_unaligned() }.version);
        }
        next = header.next;
    }
    None
}

/// The title's `ffxCreateContextDescUpscale` made on the PC runtime: its
/// flags and sizes, its version description, the host device's backend in
/// place of its console's, and a message callback of ours (the title gives
/// none). Returns the context and the runtime's result; a refused context
/// has no runtime, and its dispatches record nothing.
pub(crate) fn create(library: ffx::Library, desc: *const u8) -> (Context, u32) {
    let _zone = larp_tracy::zone!("upscaler: FidelityFX context");
    let name = library.name();
    // SAFETY: the title's description of this type.
    let title = unsafe { desc.cast::<CreateUpscale>().read_unaligned() };
    let refused = |why: &str, result: u32| {
        REFUSED.fetch_add(1, Relaxed);
        tracing::error!(
            result,
            "{name}: the title's upscaler context was not made: {why}; its dispatches record nothing and the output \
             keeps what it had"
        );
        (Context { runtime: None }, if result == ffx::OK { ffx::ERROR } else { result })
    };
    let Some(api) = ffx::api(library) else { return refused("no FidelityFX runtime", ffx::ERROR) };
    let Some(mut backend) = ffx::backend() else { return refused("no host device", ffx::ERROR) };
    let version = title_version(desc);
    let mut version_desc = UpscaleVersion { header: Header::new(ffx::CREATE_UPSCALE_VERSION), version: version.unwrap_or(0) };
    let env_version = (library == ffx::Library::Amd)
        .then(|| std::env::var("LARP_FSR_VERSION").ok())
        .flatten();
    let requested = env_version.as_deref().map(str::trim).unwrap_or("");
    let mut override_desc = if !requested.is_empty() {
        let offered = ffx::versions(library, ffx::CREATE_UPSCALE);
        match resolve_version_override(library, Some(requested), &offered) {
            VersionOverride::Matched { id, selected } => {
                tracing::info!(
                    requested,
                    selected = %selected,
                    id = format_args!("{id:#x}"),
                    "FSR: overriding upscaler version (LARP_FSR_VERSION)"
                );
                Some(ffx::OverrideVersion {
                    header: Header::new(ffx::OVERRIDE_VERSION),
                    version: id,
                })
            }
            VersionOverride::Unmatched { requested } => {
                static SAID: std::sync::Once = std::sync::Once::new();
                let names: Vec<&str> = offered.iter().map(|(_, name)| name.as_str()).collect();
                SAID.call_once(|| {
                    tracing::warn!(
                        requested,
                        ?names,
                        "FSR: LARP_FSR_VERSION names no version the runtime offers; its own pick is made (said once)"
                    );
                });
                None
            }
            VersionOverride::None => None,
        }
    } else {
        None
    };
    let mut create = CreateUpscale {
        header: Header::new(ffx::CREATE_UPSCALE),
        flags: if library == ffx::Library::Amd && without_auto_exposure() {
            title.flags & !AUTO_EXPOSURE
        } else {
            title.flags
        },
        max_render: title.max_render,
        max_upscale: title.max_upscale,
        message: Some(message as Message),
    };
    // (What the context takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the upscaler's FidelityFX context is made");
    let (mut context, result) = create_context_with_fallback(
        &mut create.header,
        &mut backend.header,
        version.is_some().then_some(&mut version_desc.header),
        override_desc.as_mut().map(|ov| &mut ov.header),
        requested,
        |ctx, header| {
            // SAFETY: the runtime's call with a chain of our descriptions, alive
            // for the call.
            unsafe { (api.create)(ctx, header, std::ptr::null()) }
        },
        |ctx| {
            // SAFETY: a non-null context handle written by `api.create` on a failed call.
            unsafe { (api.destroy)(ctx, std::ptr::null()) }
        },
    );
    memory("right after the upscaler's FidelityFX context is made");
    if result != ffx::OK || context.is_null() {
        return refused("the runtime refused it", result);
    }
    CREATED.fetch_add(1, Relaxed);
    let running = ffx::provider(library, &mut context);
    tracing::info!(
        flags = format_args!("{:#x}", create.flags),
        title_flags = format_args!("{:#x}", title.flags),
        auto_exposure = create.flags & AUTO_EXPOSURE != 0,
        pre_exposure = if library == ffx::Library::Amd {
            pre_exposure_override()
        } else {
            None
        },
        max_render = format_args!("{}x{}", title.max_render[0], title.max_render[1]),
        max_upscale = format_args!("{}x{}", title.max_upscale[0], title.max_upscale[1]),
        headers = version.map_or("none".to_owned(), |v| format!("{}.{}.{}", v >> 22, (v >> 12) & 0x3FF, v & 0xFFF)),
        runs = running.as_deref().unwrap_or("?"),
        "{name}: the title's upscaler context made"
    );
    *RUNNING[library as usize].lock().unwrap_or_else(|e| e.into_inner()) = running;
    (Context { runtime: Some(Arc::new(Runtime { library, context: Mutex::new(context) })) }, ffx::OK)
}

/// `ffxQuery` on an FSR context: the jitter phase count, jitter offset and
/// memory queries passed to the runtime on its context, with no chain (each
/// is a header, plain values and out pointers into the title's memory).
/// None: not passed (no runtime context, or another query), for
/// [`crate::dlss::query`] to answer.
pub(crate) fn query(ctx: &Context, desc: *mut u8) -> Option<u32> {
    let runtime = ctx.runtime.as_ref()?;
    let api = ffx::api(runtime.library)?;
    // SAFETY: the title's description, its header first.
    let kind = unsafe { desc.cast::<Header>().read_unaligned() }.kind;
    let size = match kind {
        ffx::QUERY_UPSCALE_JITTER_PHASE_COUNT => 0x20,
        ffx::QUERY_UPSCALE_JITTER_OFFSET => 0x28,
        ffx::QUERY_UPSCALE_GPU_MEMORY => 0x18,
        _ => return None,
    };
    let mut copy = [0u64; 5];
    // SAFETY: the title's description of `size` bytes, into ours of 40.
    unsafe { std::ptr::copy_nonoverlapping(desc.cast_const(), copy.as_mut_ptr().cast::<u8>(), size) };
    copy[1] = 0;
    let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the runtime's context and a description of the type it names.
    Some(unsafe { (api.query)(&mut *context, copy.as_mut_ptr().cast()) })
}

/// `FfxApiResourceState` bits as the legacy D3D12 states the runtime's
/// barriers give them (`ffxGetDX12StateFromResourceState`).
fn legacy_state(state: u32) -> u32 {
    const MAP: [(u32, u32); 9] = [
        (ffx::STATE_UNORDERED_ACCESS, 0x8),
        (ffx::STATE_COMPUTE_READ, 0x40),
        (1 << 3, 0x80),   // pixel read
        (1 << 4, 0x800),  // copy source
        (1 << 5, 0x400),  // copy destination
        (1 << 6, 0x200),  // indirect argument
        (1 << 8, 0x4),    // render target
        (1 << 9, 0x10),   // depth attachment
        (1 << 0, 0),      // common
    ];
    MAP.iter().filter(|(bit, _)| state & bit != 0).fold(0, |s, (_, legacy)| s | legacy)
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result,
            "upscaler (FidelityFX): a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

/// What the card's time in a dispatch of `library`'s upscaler goes under
/// (`crate::cardzones`).
pub(crate) fn card_name(library: ffx::Library) -> &'static str {
    match library {
        ffx::Library::Amd => "layer: FSR upscaling",
        ffx::Library::Ditto => "layer: DittoSR upscaling",
    }
}

/// `ffxDispatch` on an FSR context: the title's description recorded by the
/// runtime into the title's host list where the dispatch stands, with the
/// host list and host resources in place of the title's (each described as
/// the host texture is, the runtime's views being made of it), and the
/// layer's sharpening ([`crate::sharpen`]; the title asks none).
pub(crate) fn dispatch(ctx: &Context, ctx_flags: u32, desc: *const u8, title_list: This) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: FSR dispatch");
    // SAFETY: the title's description of this type.
    let title = unsafe { desc.cast::<DispatchUpscale>().read_unaligned() };
    let Some(runtime) = ctx.runtime.clone() else {
        SKIPPED.fetch_add(1, Relaxed);
        return ffx::ERROR;
    };
    let Some(api) = ffx::api(runtime.library) else { return ffx::ERROR };
    let mut code = ffx::ERROR;
    let mut ran = false;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        // Time the dispatch as its own zone in the `LARP_CARD_TIMES` sums.
        crate::cardzones::own(list, "layer: upscaler (FSR)");
        let named = title.resources.map(|r| r.resource as This);
        // Each resource stated as the title states it, where that holds
        // the runtime's use; else moved for the dispatch (module comment).
        let needs = |i: usize| if i == OUTPUT { ffx::STATE_UNORDERED_ACCESS } else { ffx::STATE_COMPUTE_READ };
        let mut transitions = [(0, 0, 0); RESOURCE_COUNT];
        let mut count = 0;
        for (i, &resource) in named.iter().enumerate() {
            if !resource.is_null()
                && crate::resource::host_side(resource).is_some()
                && title.resources[i].state & needs(i) == 0
            {
                transitions[count] = (i, legacy_state(title.resources[i].state), legacy_state(needs(i)));
                count += 1;
            }
        }
        let moved = &transitions[..count];
        for &(i, from, to) in moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
        }
        let host = std::array::from_fn(|i| match i {
            OUTPUT => crate::dlss::output_resource(list, named[i]),
            _ => crate::dlss::input_resource(list, named[i]),
        });
        let mut slots = [0; REQUIRED.len()];
        let missing = missing_slots(&host, &mut slots);
        let mut result = None;
        if missing.is_empty() {
            let mut d = title;
            d.header.next = std::ptr::null_mut();
            d.command_list = list.list.as_raw();
            for (i, resource) in d.resources.iter_mut().enumerate() {
                let stated = if moved.iter().any(|m| m.0 == i) { needs(i) } else { title.resources[i].state };
                *resource = match host[i] {
                    Some(h) => ffx::resource(h, stated),
                    None => ffx::Resource::NONE,
                };
            }
            crate::cardzones::own(list, card_name(runtime.library));
            let sharpness = crate::sharpen::strength();
            d.sharpen = u8::from(sharpness > 0.0);
            d.sharpness = sharpness;
            if runtime.library == ffx::Library::Amd {
                if let Some(pre_exposure) = pre_exposure_override() {
                    d.pre_exposure = pre_exposure;
                }
            }
            let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: the runtime's context, an open host list and live
            // host resources.
            result = Some(unsafe { (api.dispatch)(&mut *context, &d.header) });
        } else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    missing = ?missing,
                    "upscaler (FidelityFX): a dispatch recorded nothing; a resource the title named (by its place: colour 0, depth 1, \
                     motion vectors 2, output 6) has no host copy, and the output keeps what it had (said once; counted)"
                );
            }
        }
        for &(i, from, to) in moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
        }
        let Some(result) = result else { return };
        // The runtime left the list in a state of its own.
        state.after_foreign(list);
        // The list's run needs the context: destroyed only after it.
        list.hold(Box::new(runtime.clone()));
        if result != ffx::OK {
            once_failed("dispatching", result);
            crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
            return;
        }
        EVALUATED.fetch_add(1, Relaxed);
        code = ffx::OK;
        // The frame's depth, motion vectors and camera, for the frame
        // generated at its present.
        crate::dlssfg::dispatched(
            list,
            title_list,
            &crate::dlssfg::Dispatched {
                depth: named[1],
                vectors: named[2],
                render: title.render,
                upscale: title.upscale,
                vectors_scale: title.vectors_scale,
                jitter: title.jitter,
                reset: title.reset != 0,
                planes: title.planes,
                fov: title.fov,
                depth_inverted: ctx_flags & DEPTH_INVERTED != 0,
                vectors_jittered: ctx_flags & MV_JITTERED != 0,
                vectors_at_output: ctx_flags & DISPLAY_RESOLUTION_MV != 0,
            },
        );
        crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
    }
    code
}

/// The FSR part of the upscaler's report line (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) -> String {
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    format!(
        "FidelityFX (FSR, DittoSR) {:.2} dispatched, {:.2} failed, {:.2} with nothing recorded (no host list, resource or context); since \
         the start {} contexts made, {} destroyed, {} refused",
        per(&EVALUATED),
        per(&FAILED),
        per(&SKIPPED),
        CREATED.load(Relaxed),
        DESTROYED.load(Relaxed),
        REFUSED.load(Relaxed),
    )
}


/// Links `backend` -> optional `version_desc` -> optional `override_header` for `api.create`,
/// clearing trailing `next` pointers so unlinking on fallback retry leaves no dangling link.
fn link_create_chain(
    backend: &mut Header,
    version_desc: Option<&mut Header>,
    override_header: Option<&mut Header>,
) {
    backend.next = std::ptr::null_mut();
    let ov_ptr = match override_header {
        Some(ov) => {
            ov.next = std::ptr::null_mut();
            ov as *mut Header
        }
        None => std::ptr::null_mut(),
    };
    if let Some(ver) = version_desc {
        ver.next = ov_ptr;
        backend.next = ver as *mut Header;
    } else {
        backend.next = ov_ptr;
    }
}

/// `ffxReturnCode_t` values from `ffxCreateContext` that mean the pinned
/// `OVERRIDE_VERSION` provider is unavailable, unsupported on the device, or
/// incompatible with the create chain, so retrying unpinned is appropriate.
/// Unrelated runtime, allocation, parameter, and generic errors
/// (`RUNTIME_ERROR`, `MEMORY`, `PARAMETER`, `ERROR`) are returned directly
/// instead of being masked by an unpinned retry.
fn is_override_refusal(result: u32) -> bool {
    matches!(
        result,
        ffx::NO_PROVIDER | ffx::UNKNOWN_DESCTYPE | ffx::PROVIDER_NO_SUPPORT_NEW_DESCTYPE
    )
}

/// Invokes `call_create` with the linked description chain; if an override node was attached
/// and the runtime refuses the pinned provider ([`is_override_refusal`]), destroys any non-null
/// partial context returned on failure, unlinks the override node, and retries once with the
/// runtime's default. Any failed `call_create` that returns a non-null context handle is
/// destroyed via `call_destroy` so failed partial contexts are never discarded.
fn create_context_with_fallback(
    create_header: &mut Header,
    backend: &mut Header,
    mut version_desc: Option<&mut Header>,
    override_header: Option<&mut Header>,
    requested: &str,
    mut call_create: impl FnMut(&mut ffx::Context, &mut Header) -> u32,
    mut call_destroy: impl FnMut(&mut ffx::Context) -> u32,
) -> (ffx::Context, u32) {
    let mut cleanup_failed = |ctx: &mut ffx::Context| {
        if !ctx.is_null() {
            let destroy_result = call_destroy(ctx);
            if destroy_result != ffx::OK {
                tracing::warn!(
                    destroy_result,
                    "FSR: failed to destroy partial FidelityFX context after failed create"
                );
            }
            *ctx = std::ptr::null_mut();
        }
    };

    let has_override = override_header.is_some();
    link_create_chain(backend, version_desc.as_deref_mut(), override_header);
    create_header.next = backend as *mut Header;
    let mut context: ffx::Context = std::ptr::null_mut();
    let mut result = call_create(&mut context, create_header);
    if result != ffx::OK {
        cleanup_failed(&mut context);
        if has_override && is_override_refusal(result) {
            tracing::warn!(
                result,
                requested,
                "FSR: pinned upscaler version (LARP_FSR_VERSION) was refused; retrying with the runtime's default"
            );
            link_create_chain(backend, version_desc, None);
            create_header.next = backend as *mut Header;
            result = call_create(&mut context, create_header);
            if result != ffx::OK {
                cleanup_failed(&mut context);
            }
        }
    }
    (context, result)
}

#[derive(Debug, PartialEq, Eq)]
enum VersionOverride<'a> {
    None,
    Matched { id: u64, selected: &'a str },
    Unmatched { requested: &'a str },
}

fn resolve_version_override<'a>(
    library: ffx::Library,
    raw: Option<&'a str>,
    available: &'a [(u64, String)],
) -> VersionOverride<'a> {
    if library != ffx::Library::Amd {
        return VersionOverride::None;
    }
    let Some(want) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return VersionOverride::None;
    };
    let best = available
        .iter()
        .filter(|(_, name)| crate::fsrfg::version_matches(want, name))
        .max_by(|(id_a, name_a), (id_b, name_b)| {
            crate::fsrfg::parse_version_tuple(name_a)
                .cmp(&crate::fsrfg::parse_version_tuple(name_b))
                .then_with(|| id_a.cmp(id_b))
        });
    match best {
        Some((id, name)) => VersionOverride::Matched { id: *id, selected: name.as_str() },
        None => VersionOverride::Unmatched { requested: want },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Header, REQUIRED, RESOURCE_COUNT, VersionOverride, create_context_with_fallback, ffx,
        link_create_chain, missing_slots, parse_pre_exposure, parse_without_auto_exposure,
        resolve_version_override,
    };

    fn walk_kinds(head: *const Header) -> Vec<u64> {
        let mut kinds = Vec::new();
        let mut cur = head;
        while !cur.is_null() {
            // SAFETY: test-local chain of valid Header structs.
            let h = unsafe { &*cur };
            kinds.push(h.kind);
            cur = h.next;
        }
        kinds
    }

    #[test]
    fn create_context_retries_unpinned_after_override_refusal() {
        for refusal in [
            ffx::NO_PROVIDER,
            ffx::UNKNOWN_DESCTYPE,
            ffx::PROVIDER_NO_SUPPORT_NEW_DESCTYPE,
        ] {
            for has_version in [true, false] {
                let mut create = Header::new(ffx::CREATE_UPSCALE);
                let mut backend = Header::new(ffx::CREATE_BACKEND_DX12);
                let mut version = Header::new(ffx::CREATE_UPSCALE_VERSION);
                let mut ov = Header::new(ffx::OVERRIDE_VERSION);
                let mut calls: Vec<Vec<u64>> = Vec::new();
                let mut destroyed = Vec::new();
                let fake_ctx = 0x1234usize as ffx::Context;

                let (ctx, res) = create_context_with_fallback(
                    &mut create,
                    &mut backend,
                    has_version.then_some(&mut version),
                    Some(&mut ov),
                    "4",
                    |out, head| {
                        let kinds = walk_kinds(head);
                        let had_override = kinds.contains(&ffx::OVERRIDE_VERSION);
                        calls.push(kinds);
                        if had_override {
                            refusal
                        } else {
                            *out = fake_ctx;
                            ffx::OK
                        }
                    },
                    |ctx| {
                        destroyed.push(*ctx);
                        ffx::OK
                    },
                );
                assert_eq!(res, ffx::OK, "refusal code {refusal} should recover unpinned");
                assert_eq!(ctx, fake_ctx);
                assert!(destroyed.is_empty());
                assert_eq!(calls.len(), 2);
                let mut expected_first = vec![ffx::CREATE_UPSCALE, ffx::CREATE_BACKEND_DX12];
                if has_version {
                    expected_first.push(ffx::CREATE_UPSCALE_VERSION);
                }
                expected_first.push(ffx::OVERRIDE_VERSION);
                let mut expected_second = vec![ffx::CREATE_UPSCALE, ffx::CREATE_BACKEND_DX12];
                if has_version {
                    expected_second.push(ffx::CREATE_UPSCALE_VERSION);
                }
                assert_eq!(calls[0], expected_first);
                assert_eq!(calls[1], expected_second);
            }
        }

        // Without an override, an override-refusal code does not retry.
        let mut create = Header::new(ffx::CREATE_UPSCALE);
        let mut backend = Header::new(ffx::CREATE_BACKEND_DX12);
        let mut version = Header::new(ffx::CREATE_UPSCALE_VERSION);
        let mut count = 0;
        let (ctx, res) = create_context_with_fallback(
            &mut create,
            &mut backend,
            Some(&mut version),
            None,
            "",
            |_, _| {
                count += 1;
                ffx::NO_PROVIDER
            },
            |_| unreachable!("null failed context must not be destroyed"),
        );
        assert_eq!(res, ffx::NO_PROVIDER);
        assert!(ctx.is_null());
        assert_eq!(count, 1);
    }

    #[test]
    fn create_context_does_not_retry_non_version_failures() {
        for code in [ffx::ERROR, ffx::RUNTIME_ERROR, ffx::MEMORY, ffx::PARAMETER] {
            let mut create = Header::new(ffx::CREATE_UPSCALE);
            let mut backend = Header::new(ffx::CREATE_BACKEND_DX12);
            let mut version = Header::new(ffx::CREATE_UPSCALE_VERSION);
            let mut ov = Header::new(ffx::OVERRIDE_VERSION);
            let mut calls = 0;
            let (ctx, res) = create_context_with_fallback(
                &mut create,
                &mut backend,
                Some(&mut version),
                Some(&mut ov),
                "4",
                |out, head| {
                    calls += 1;
                    let kinds = walk_kinds(head);
                    if kinds.contains(&ffx::OVERRIDE_VERSION) {
                        code
                    } else {
                        *out = 0x1234usize as ffx::Context;
                        ffx::OK
                    }
                },
                |_| unreachable!("null failed context must not be destroyed"),
            );
            assert_eq!(calls, 1, "code {code} must not retry unpinned");
            assert_eq!(res, code);
            assert!(ctx.is_null());
        }
    }

    #[test]
    fn create_context_destroys_non_null_partial_context_on_failure() {
        // Override refusal with non-null partial handle: destroyed before the unpinned retry runs.
        let partial_1 = 0xDEAD_0001usize as ffx::Context;
        let fake_ctx = 0x1234usize as ffx::Context;
        let mut create = Header::new(ffx::CREATE_UPSCALE);
        let mut backend = Header::new(ffx::CREATE_BACKEND_DX12);
        let mut version = Header::new(ffx::CREATE_UPSCALE_VERSION);
        let mut ov = Header::new(ffx::OVERRIDE_VERSION);
        let events = std::cell::RefCell::new(Vec::<(&str, usize)>::new());
        let (ctx, res) = create_context_with_fallback(
            &mut create,
            &mut backend,
            Some(&mut version),
            Some(&mut ov),
            "4",
            |out, head| {
                assert!(out.is_null(), "retry must start with a null context pointer");
                if walk_kinds(head).contains(&ffx::OVERRIDE_VERSION) {
                    events.borrow_mut().push(("create_pinned", partial_1 as usize));
                    *out = partial_1;
                    ffx::NO_PROVIDER
                } else {
                    events.borrow_mut().push(("create_unpinned", fake_ctx as usize));
                    *out = fake_ctx;
                    ffx::OK
                }
            },
            |ctx| {
                events.borrow_mut().push(("destroy", *ctx as usize));
                ffx::OK
            },
        );
        assert_eq!(res, ffx::OK);
        assert_eq!(ctx, fake_ctx);
        assert_eq!(
            events.into_inner(),
            vec![
                ("create_pinned", partial_1 as usize),
                ("destroy", partial_1 as usize),
                ("create_unpinned", fake_ctx as usize),
            ]
        );

        // Non-version failure with non-null partial handle: no retry, handle destroyed, returns null + error.
        let partial_2 = 0xDEAD_0002usize as ffx::Context;
        let mut destroyed = Vec::new();
        let mut calls = 0;
        let (ctx, res) = create_context_with_fallback(
            &mut create,
            &mut backend,
            Some(&mut version),
            Some(&mut ov),
            "4",
            |out, _| {
                calls += 1;
                *out = partial_2;
                ffx::RUNTIME_ERROR
            },
            |ctx| {
                destroyed.push(*ctx);
                ffx::OK
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(res, ffx::RUNTIME_ERROR);
        assert!(ctx.is_null());
        assert_eq!(destroyed, vec![partial_2]);

        // Both attempts fail with non-null partial handles: both are destroyed and null is returned.
        let partial_3 = 0xDEAD_0003usize as ffx::Context;
        let mut destroyed_both = Vec::new();
        let (ctx, res) = create_context_with_fallback(
            &mut create,
            &mut backend,
            Some(&mut version),
            Some(&mut ov),
            "4",
            |out, head| {
                if walk_kinds(head).contains(&ffx::OVERRIDE_VERSION) {
                    *out = partial_1;
                    ffx::PROVIDER_NO_SUPPORT_NEW_DESCTYPE
                } else {
                    *out = partial_3;
                    ffx::MEMORY
                }
            },
            |ctx| {
                destroyed_both.push(*ctx);
                ffx::ERROR
            },
        );
        assert_eq!(res, ffx::MEMORY);
        assert!(ctx.is_null());
        assert_eq!(destroyed_both, vec![partial_1, partial_3]);
    }

    #[test]
    fn create_chain_links_and_unlinks_override_cleanly() {
        let mut backend = Header::new(ffx::CREATE_BACKEND_DX12);
        let mut version = Header::new(ffx::CREATE_UPSCALE_VERSION);
        let mut ov = Header::new(ffx::OVERRIDE_VERSION);

        // With title version + override: backend -> version -> ov -> null
        link_create_chain(&mut backend, Some(&mut version), Some(&mut ov));
        assert_eq!(backend.next, &mut version as *mut Header);
        assert_eq!(version.next, &mut ov as *mut Header);
        assert!(ov.next.is_null());

        // Retry unpinned with title version: backend -> version -> null
        link_create_chain(&mut backend, Some(&mut version), None);
        assert_eq!(backend.next, &mut version as *mut Header);
        assert!(version.next.is_null());

        // Without title version + override: backend -> ov -> null
        link_create_chain(&mut backend, None, Some(&mut ov));
        assert_eq!(backend.next, &mut ov as *mut Header);
        assert!(ov.next.is_null());

        // Retry unpinned without title version: backend -> null
        link_create_chain(&mut backend, None, None);
        assert!(backend.next.is_null());
    }

    #[test]
    fn fsr_version_override_picks_highest_matching_amd_provider_and_gates_non_amd() {
        // Deliberately unsorted so prefix matching must pick the newest provider (4.1.2 over 4.0.1).
        let versions = vec![
            (0x401, "4.0.1".to_string()),
            (0x412, "4.1.2".to_string()),
            (0x316, "3.1.6".to_string()),
            (0x234, "2.3.4".to_string()),
        ];
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("4"), &versions),
            VersionOverride::Matched { id: 0x412, selected: "4.1.2" }
        );
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some(" 4 "), &versions),
            VersionOverride::Matched { id: 0x412, selected: "4.1.2" }
        );
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some(" 3.1 "), &versions),
            VersionOverride::Matched { id: 0x316, selected: "3.1.6" }
        );
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("4.0.1"), &versions),
            VersionOverride::Matched { id: 0x401, selected: "4.0.1" }
        );
        // Marked versions such as "4.0.2 *" retain their numeric prefix and outrank "4.0.1"
        // regardless of provider enumeration order.
        let marked_last = vec![
            (0x401, "4.0.1".to_string()),
            (0x402, "4.0.2 *".to_string()),
        ];
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("4"), &marked_last),
            VersionOverride::Matched { id: 0x402, selected: "4.0.2 *" }
        );
        let marked_first = vec![
            (0x402, "4.0.2 *".to_string()),
            (0x401, "4.0.1".to_string()),
        ];
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("4"), &marked_first),
            VersionOverride::Matched { id: 0x402, selected: "4.0.2 *" }
        );
        // Padded offered provider names trim before matching, matching fsrfg::version_matches.
        let padded = vec![
            (0x401, "4.0.1".to_string()),
            (0x402, " 4.0.2 *".to_string()),
        ];
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("4"), &padded),
            VersionOverride::Matched { id: 0x402, selected: " 4.0.2 *" }
        );
        // Dot-boundary check: "3.1" must not match "3.10.0".
        let boundary = vec![
            (0x3100, "3.10.0".to_string()),
            (0x316, "3.1.6".to_string()),
        ];
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("3.1"), &boundary),
            VersionOverride::Matched { id: 0x316, selected: "3.1.6" }
        );
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("3.1"), &[(0x3100, "3.10.0".to_string())]),
            VersionOverride::Unmatched { requested: "3.1" }
        );
        // Empty / unset returns None without warning.
        assert_eq!(resolve_version_override(ffx::Library::Amd, None, &versions), VersionOverride::None);
        assert_eq!(resolve_version_override(ffx::Library::Amd, Some("   "), &versions), VersionOverride::None);
        // Non-AMD library (DittoSR) is always ignored.
        assert_eq!(
            resolve_version_override(ffx::Library::Ditto, Some("4"), &versions),
            VersionOverride::None
        );
        // Unmatched / malformed values report Unmatched so create() logs a warning.
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("31"), &versions),
            VersionOverride::Unmatched { requested: "31" }
        );
        assert_eq!(
            resolve_version_override(ffx::Library::Amd, Some("5"), &versions),
            VersionOverride::Unmatched { requested: "5" }
        );
    }

    #[test]
    fn missing_slots_report_only_absent_required_resources_in_dispatch_order() {
        let mut slots = [0; REQUIRED.len()];
        for mask in 0u8..128 {
            let host: [_; RESOURCE_COUNT] = std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(()));
            let expected: Vec<_> = [0, 1, 2, 6].into_iter().filter(|&i| host[i].is_none()).collect();
            assert_eq!(missing_slots(&host, &mut slots), expected, "presence mask {mask:#09b}");
        }
    }

    #[test]
    fn auto_exposure_override_only_disables_explicitly() {
        assert!(!parse_without_auto_exposure(None));
        assert!(!parse_without_auto_exposure(Some("1")));
        assert!(!parse_without_auto_exposure(Some("on")));
        assert!(!parse_without_auto_exposure(Some(" true ")));
        assert!(parse_without_auto_exposure(Some("0")));
        assert!(parse_without_auto_exposure(Some(" off ")));
        assert!(parse_without_auto_exposure(Some("FALSE")));
        assert!(parse_without_auto_exposure(Some("no")));
    }

    #[test]
    fn pre_exposure_override_accepts_only_positive_finite_floats() {
        assert_eq!(parse_pre_exposure(None), None);
        assert_eq!(parse_pre_exposure(Some("0.25")), Some(0.25));
        assert_eq!(parse_pre_exposure(Some(" 1.0 ")), Some(1.0));
        assert_eq!(parse_pre_exposure(Some("0")), None);
        assert_eq!(parse_pre_exposure(Some("-0.25")), None);
        assert_eq!(parse_pre_exposure(Some("NaN")), None);
        assert_eq!(parse_pre_exposure(Some("inf")), None);
        assert_eq!(parse_pre_exposure(Some("invalid")), None);
    }
}
