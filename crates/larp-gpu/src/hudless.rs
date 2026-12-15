//! The colour of a presented frame without the title's interface, for
//! frame generation's UI exclusion (DLSS-G's `DLSSG.HUDLess` and Streamline's
//! `BUFFER_HUDLESS_COLOR`, FSR's `hudless`): where the interface is drawn into
//! the texture the title presents by one triangle of the interface composite,
//! the texture as it is before that draw is copied into one of our textures in
//! front of it, and the present after the list's submission tags the frame with
//! the copy. Mirrors `victory-gpu`'s `streamline.rs` hudless capture.
//!
//! A copy is recorded by [`before_target_draw`], called from
//! `crate::draw` before a draw into a single colour target with no
//! depth, while frame generation is on ([`wanted`]): the target is one
//! the title presents ([`SHOWN`]) and the draw is the title's interface
//! composite ([`INTERFACE_COMPOSITE`]; `triangle`: one triangle, one
//! instance). One copy a list ([`crate::host::HostList::hudless`]); a
//! list that recorded one has it taken at its submission
//! ([`submitted`], from `crate::host`), and the present of its target
//! ([`presented`], from `crate::dlssfg` or `crate::host` for `crate::slfg`)
//! takes the first copy submitted for it since the target's last present.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATES, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

/// The state of rest of our hudless copy textures: readable by NGX, FSR,
/// MVFG and Streamline compute shaders without extra present-time barriers.
pub(crate) const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// The title's interface composite where the interface is no plane of the
/// present: one triangle that blends the interface target over the
/// frame's colour, the frame's last draw into the texture it presents.
/// The hashes are the shaders' content hashes (`pipeline.rs` `Shader::hash`,
/// blake3's first 16 hex digits), as `victory-gpu` names the same draw.
pub(crate) const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

/// Whether draws are looked at for the colour without the interface:
/// frame generation is on (`crate::dlssfg` or `crate::slfg`), and the capture
/// has not been switched off with `LARP_FG_HUDLESS=0` (the escape hatch if the
/// composite detection ever misbehaves on a machine: frame generation then
/// works exactly as it did before this capture existed).
#[inline]
pub(crate) fn wanted() -> bool {
    static OFF: AtomicBool = AtomicBool::new(false);
    static CHECKED: AtomicBool = AtomicBool::new(false);
    if !CHECKED.load(Ordering::Relaxed) {
        let disabled = std::env::var("LARP_FG_HUDLESS").is_ok_and(|v| {
            larp_core::switch::match_word(&v, &["0", "off", "false", "no"]).is_some()
        });
        OFF.store(disabled, Ordering::Relaxed);
        CHECKED.store(true, Ordering::Relaxed);
        if disabled {
            tracing::info!("hudless: LARP_FG_HUDLESS=0, interface capture off");
        }
    }
    capture_wanted(
        OFF.load(Ordering::Relaxed),
        crate::dlssfg::generated_each(),
        crate::slfg::live(),
        crate::dlssfg::asked_count(),
    )
}

#[inline]
fn capture_wanted(off: bool, ngx_generated_each: u32, streamline_live: bool, asked_count: u32) -> bool {
    !off && (ngx_generated_each != 0 || (streamline_live && asked_count != 0))
}

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// A copy whose ring slot remains unavailable while any holder can still
/// submit or consume commands that name it.
#[derive(Clone)]
pub(crate) struct HudlessCopy {
    pub(crate) texture: ID3D12Resource,
    _lease: Arc<()>,
}

/// A copy of a presented texture taken in front of the interface composite.
struct Copied {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    copy: HudlessCopy,
}

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A ring of HUD-less or UI textures of one size, format and creation flags,
/// tracking the present sequence at which each slot was last handed out so a
/// slot is never overwritten while in-flight Streamline presents may still
/// read it.
struct HudlessRing {
    size: [u32; 2],
    format: i32,
    flags: u32,
    textures: Vec<ID3D12Resource>,
    last_presented: Vec<u64>,
    leases: Vec<Weak<()>>,
}

static PRESENT_SEQ: AtomicU64 = AtomicU64::new(0);
static HUD_TEXTURES: Mutex<Option<HudlessRing>> = Mutex::new(None);
static PLANE_TEXTURES: Mutex<Option<HudlessRing>> = Mutex::new(None);
static PLANE_NEXT: AtomicU64 = AtomicU64::new(0);
static UI_TEXTURES: Mutex<Option<HudlessRing>> = Mutex::new(None);
static UI_NEXT: AtomicU64 = AtomicU64::new(0);

/// Number of in-flight presents that may still read a tagged texture:
/// Streamline owns up to `slfg::buffers()` swap-chain back buffers in flight;
/// NGX/FSR evaluate synchronously on our own list per present.
#[inline]
fn in_flight_window(streamline_live: bool, sl_buffers: u32) -> usize {
    if streamline_live { (sl_buffers as usize).clamp(2, 8) } else { 1 }
}

/// Ring slot count for present-time allocations (`plane_copy`, `ui_target`).
/// It covers the Streamline lease window (`buffers + 2`) plus the next allocation.
/// The extra slot keeps allocation available until the oldest lease is evicted.
#[inline]
fn ring_len(in_flight: usize) -> usize {
    (in_flight + 3).max(4)
}

/// Ring slot count for draw-time allocations (`before_target_draw`), which run
/// ahead of `Present`: one extra slot beyond [`ring_len`] so a title pipelining
/// an extra command list ahead of the current present never hits `HUD_BUSY`.
#[inline]
fn async_ring_len(in_flight: usize) -> usize {
    (in_flight + 4).max(4)
}

/// Picks the first ring slot starting at `start` that is neither externally
/// busy (pending/submitted copy) nor presented within the last `in_flight`
/// presents.
fn pick_ring_slot(
    last_presented: &[u64],
    start: usize,
    present_seq: u64,
    in_flight: usize,
    is_busy: impl Fn(usize) -> bool,
) -> Option<usize> {
    let len = last_presented.len();
    if len == 0 {
        return None;
    }
    let guard = in_flight as u64;
    for i in 0..len {
        let pick = (start + i) % len;
        if is_busy(pick) {
            continue;
        }
        let last = last_presented[pick];
        if last != 0 && present_seq.saturating_sub(last) < guard {
            continue;
        }
        return Some(pick);
    }
    None
}

/// The three process-lifetime rings of frame generation's textures, in the
/// order of [`RING_REFUSED`] and [`RING_SAID`].
const RING_HUD: usize = 0;
const RING_PLANE: usize = 1;
const RING_UI: usize = 2;
const RING_NAMES: [&str; 3] = ["HUD-less draw-time", "HUD-less plane", "UI"];

/// Ring creations refused because the card's memory budget has no room for
/// them ([`ring_fits`]), per ring ([`RING_NAMES`]).
static RING_REFUSED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Whether a ring's refusal has been said (once per ring).
static RING_SAID: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];

/// Whether a ring of `bytes` may be made: with the card's use (`used`) it
/// stays at or under the layer's target (`crate::cardmem::Figures::target`).
/// With no figures (`None`), it may.
fn ring_fits(figures: Option<(u64, u64)>, bytes: u64) -> bool {
    match figures {
        None => true,
        // A sum past `u64::MAX` is past any target: no room.
        Some((used, target)) => used.checked_add(bytes).is_some_and(|sum| sum <= target),
    }
}

/// Serializes slow-path ring admission across HUD-less, plane and UI rings.
/// The per-ring mutexes are never held while querying or allocating resources.
static RING_CREATE: Mutex<()> = Mutex::new(());

fn with_ring_creation<T>(creation: &Mutex<()>, create: impl FnOnce() -> T) -> T {
    let _creation = lock(creation);
    create()
}

#[derive(Debug)]
enum RingMakeError {
    NoRoom(Option<(u64, u64)>),
    AllocationFailed,
}

/// The caller holds `RING_CREATE` through admission, creation and publication.
/// That gate is the shared reservation: another ring cannot sample the budget
/// until this allocation is either accounted or has failed.
fn make_ring_with<T>(
    figures: impl FnOnce() -> Option<(u64, u64)>,
    bytes: u64,
    create: impl FnOnce() -> Option<T>,
    made: impl FnOnce(u64),
) -> Result<T, RingMakeError> {
    let figures = figures();
    if !ring_fits(figures, bytes) {
        return Err(RingMakeError::NoRoom(figures));
    }
    let ring = create().ok_or(RingMakeError::AllocationFailed)?;
    made(bytes);
    Ok(ring)
}
fn ring_matches(
    slot: &Option<HudlessRing>,
    size: [u32; 2],
    format: DXGI_FORMAT,
    flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAGS,
    count: usize,
) -> bool {
    slot.as_ref().is_some_and(|ring| {
        ring.size == size
            && ring.format == format.0
            && ring.flags == flags.0 as u32
            && ring.textures.len() >= count
    })
}

fn ensure_ring<'a>(
    slot: &'a Mutex<Option<HudlessRing>>,
    kind: usize,
    size: [u32; 2],
    format: DXGI_FORMAT,
    flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAGS,
    count: usize,
) -> Option<MutexGuard<'a, Option<HudlessRing>>> {
    let current = lock(slot);
    if ring_matches(&current, size, format, flags, count) {
        return Some(current);
    }
    drop(current);

    with_ring_creation(&RING_CREATE, || {
        // Another creator may have completed while this caller waited.
        let current = lock(slot);
        if ring_matches(&current, size, format, flags, count) {
            return Some(current);
        }
        drop(current);

        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size[0]),
            Height: size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: flags,
            ..Default::default()
        };
        // Admission is only on this slow path; a matching ring has no per-frame
        // budget-query cost. All ring kinds share the same gate, from the
        // snapshot through successful creation, so plane/UI/HUD rings cannot
        // each spend the same remaining bytes. The slot lock stays free during
        // the device query and allocation. This is conservative admission,
        // not a dynamic VRAM-pressure controller: rings stay resident until
        // replacement or exit. The count includes rings made earlier this
        // frame and a ring being replaced, so tight cards retry after the old
        // ring is released and the next memory look arrives.
        let bytes = crate::host::host()
            .map_or(0, |host| {
                // SAFETY: a plain query on a live device.
                unsafe {
                    host.device
                        .GetResourceAllocationInfo(0, &[desc])
                        .SizeInBytes
                }
            })
            .saturating_mul(count as u64);
        let textures = match make_ring_with(
            crate::cardmem::ring_figures,
            bytes,
            || {
                (0..count)
                    .map(|_| crate::dlssfg::texture(&desc, REST))
                    .collect::<Option<Vec<_>>>()
            },
            crate::cardmem::ring_made,
        ) {
            Ok(textures) => textures,
            Err(RingMakeError::NoRoom(figures)) => {
                let old = lock(slot).take();
                drop(old);
                RING_REFUSED[kind].fetch_add(1, Ordering::Relaxed);
                if !RING_SAID[kind].swap(true, Ordering::Relaxed) {
                    let (used, target) = figures.unwrap_or((0, 0));
                    tracing::warn!(
                        ring = RING_NAMES[kind],
                        slots = count,
                        needed_mb = bytes >> 20,
                        used_mb = used >> 20,
                        target_mb = target >> 20,
                        "frame generation: no room within the card's memory budget for this ring; \
                         frame generation runs without it until there is (said once)"
                    );
                }
                return None;
            }
            Err(RingMakeError::AllocationFailed) => return None,
        };
        let replaced = lock(slot).as_ref().map_or(0, |ring| ring.textures.len());
        let new_ring = HudlessRing {
            size,
            format: format.0,
            flags: flags.0 as u32,
            last_presented: vec![0; textures.len()],
            leases: vec![Weak::new(); textures.len()],
            textures,
        };
        // RING_CREATE remains held, so no other creator can change the slot
        // generation between the recheck and publication.
        let old = lock(slot).replace(new_ring);
        drop(old);
        tracing::info!(
            ring = RING_NAMES[kind],
            slots = count,
            width = size[0],
            height = size[1],
            format = format.0,
            mb = bytes >> 20,
            replaced,
            "frame generation: ring made"
        );
        Some(lock(slot))
    })
}
/// Format of Streamline's `BUFFER_UI_COLOR_AND_ALPHA` target for a swap chain
/// of `swap_format`: Streamline requires full alpha precision (never 2-bit
/// `R10G10B10A2_UNORM`) and does not support FP16 in DLSS-G, so HDR10 uses
/// `R8G8B8A8_UNORM`.
pub(crate) fn supports_streamline_format(swap_format: DXGI_FORMAT) -> bool {
    swap_format != DXGI_FORMAT_R16G16B16A16_FLOAT
}

pub(crate) fn ui_format(swap_format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    if !supports_streamline_format(swap_format) {
        return None;
    }
    if swap_format == DXGI_FORMAT_R10G10B10A2_UNORM {
        Some(DXGI_FORMAT_R8G8B8A8_UNORM)
    } else {
        Some(swap_format)
    }
}

/// One of a ring of `size` and `format` textures in [`REST`] state (created
/// with `ALLOW_RENDER_TARGET` so it can receive either a direct `CopyResource`
/// or a scaled `planes::record` blit) for Streamline's `BUFFER_HUDLESS_COLOR`.
pub(crate) fn plane_copy(size: [u32; 2], format: DXGI_FORMAT) -> Option<HudlessCopy> {
    if !supports_streamline_format(format) {
        return None;
    }
    let in_flight = in_flight_window(crate::slfg::live(), crate::slfg::buffers());
    let count = ring_len(in_flight);
    let seq = PRESENT_SEQ.load(Ordering::Relaxed);
    let mut ring = ensure_ring(&PLANE_TEXTURES, RING_PLANE, size, format, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, count)?;
    let ring = ring.as_mut()?;
    let start = PLANE_NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    let pick = pick_ring_slot(&ring.last_presented, start, seq, in_flight, |i| ring.leases[i].strong_count() != 0)?;
    ring.last_presented[pick] = seq;
    let lease = Arc::new(());
    ring.leases[pick] = Arc::downgrade(&lease);
    Some(HudlessCopy { texture: ring.textures[pick].clone(), _lease: lease })
}

/// One of a render-target ring of `size` and [`ui_format`] in [`REST`] state,
/// for rendering the premultiplied `over` interface planes into
/// `BUFFER_UI_COLOR_AND_ALPHA` at the swap chain's exact resolution.
pub(crate) fn ui_target(size: [u32; 2], swap_format: DXGI_FORMAT) -> Option<(HudlessCopy, DXGI_FORMAT)> {
    let format = ui_format(swap_format)?;
    let in_flight = in_flight_window(crate::slfg::live(), crate::slfg::buffers());
    let count = ring_len(in_flight);
    let seq = PRESENT_SEQ.load(Ordering::Relaxed);
    let mut ring = ensure_ring(&UI_TEXTURES, RING_UI, size, format, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, count)?;
    let ring = ring.as_mut()?;
    let start = UI_NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    let pick = pick_ring_slot(&ring.last_presented, start, seq, in_flight, |i| ring.leases[i].strong_count() != 0)?;
    ring.last_presented[pick] = seq;
    let lease = Arc::new(());
    ring.leases[pick] = Arc::downgrade(&lease);
    Some((HudlessCopy { texture: ring.textures[pick].clone(), _lease: lease }, format))
}

// Since the last line about it (every ten seconds): copies recorded,
// presents tagged with one, presents with frame generation on that had
// none, composite draws, those after a copy in their list, draws of other
// pipelines into a presented texture, copies with no free texture.
static HUD_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;
const HUD_BUSY: usize = 6;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the card's time in the copy [`before_target_draw`] records goes
/// under (`crate::cardzones`): the draw behind it takes a mark of its own.
pub(crate) const CARD_COPY: &str =
    "layer: frame generation's copy of the colour without the interface";

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents and the draw is
/// the title's interface composite ([`INTERFACE_COMPOSITE`]; `triangle`:
/// one triangle, one instance), the target as it is now, the frame
/// without the interface, is copied into a texture of ours, recorded into
/// `list` in front of the draw; the present after the list's submission
/// takes it as the colour without the interface. One copy a list. Other
/// pipelines that draw into a presented texture are named in the log once
/// each with their shader hashes: the interface is in the copy if one of
/// them draws it before the composite, and the hashes say whether the
/// composite's are [`INTERFACE_COMPOSITE`]'s.
pub(crate) fn before_target_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) {
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) {
        return;
    }
    let composite =
        triangle && INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
    if !composite {
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Ordering::Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        if !seen.contains(&key) && seen.len() < 24 {
            seen.push(key);
            let hashes: Vec<&str> = pipeline.stages.iter().map(|s| s.shader.hash.as_str()).collect();
            tracing::info!(
                pipeline = %pipeline.name,
                state = %pipeline.state,
                triangle,
                hashes = ?hashes,
                after_the_copy_in_its_list = list.hudless() != 0,
                "frame generation: this pipeline draws into the texture the title presents (the scene's \
                 composite does; an interface drawn here before the interface composite would be in the \
                 colour without the interface)"
            );
        }
        return;
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    // The target's host copy and the layout it is in at this point of the
    // list's recording: the copy's barriers bracket from and back to it.
    let Some(host_texture) = crate::resource::host_copy(target) else { return };
    let Some(layout) = list.layout_now(&host_texture) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "frame generation: the presented texture has more than one subresource; no colour without \
                 the interface is copied for it (said once)"
            );
        }
        return;
    };
    let Some(copy) = hudless_texture(texture, id) else { return };
    crate::cardzones::own(list, CARD_COPY);
    // To a layout that holds the copy's read, the copy, back to the layout
    // the draw uses (`before_shown_target` runs inside `if ran` after `prepare`
    // and before the draw call; `targets_used` emits no barriers for
    // title-owned presented textures, so `layout_now` is unchanged). Our copy
    // texture rests in `REST`.
    let [to, back] = crate::barriers::around(texture, crate::barriers::WHOLE, layout, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    // SAFETY: an open list; the source is in a copy-source layout in it,
    // ours is transitioned from its state of rest to a copy's destination
    // and back; same size, one level, formats of one family.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&copy.texture, REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
        list.list.CopyResource(&copy.texture, texture);
        list.list.ResourceBarrier(&[crate::host::transition(&copy.texture, D3D12_RESOURCE_STATE_COPY_DEST, REST)]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&copy.texture);
    // Hold the lease through GPU execution as well as through the matching
    // present; otherwise a later recording thread could overwrite this slot.
    list.hold(Box::new(copy.clone()));
    // The host copy outlives the title's release of its resource until the
    // list has run.
    list.hold(Box::new(host_texture));
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, copy });
    drop(pending);
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            pipeline = %pipeline.name,
            state = %pipeline.state,
            "frame generation: the colour without the interface is copied in front of the title's \
             interface composite (first time)"
        );
    }
}

/// One of the ring of textures (`async_ring_len(in_flight)` slots, at least 4)
/// the colour without the interface is copied to (the first of them, from `id`
/// on, that no pending or submitted copy still names and that has aged past
/// in-flight Streamline presents), made like `target` in the swap chain's
/// format; `None` if `target` is no plain 2D texture of a format that is shown,
/// or every slot is in use.
fn hudless_texture(target: &ID3D12Resource, id: u64) -> Option<HudlessCopy> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain);
    let Some(format) = format else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                format = desc.Format.0,
                levels = desc.MipLevels,
                samples = desc.SampleDesc.Count,
                "frame generation: the presented texture cannot be copied for the colour without the \
                 interface; none is tagged (said once)"
            );
        }
        return None;
    };
    let size = [desc.Width as u32, desc.Height];
    let in_flight = in_flight_window(crate::slfg::live(), crate::slfg::buffers());
    let count = async_ring_len(in_flight);
    let seq = PRESENT_SEQ.load(Ordering::Relaxed);
    let mut ring = ensure_ring(&HUD_TEXTURES, RING_HUD, size, format, D3D12_RESOURCE_FLAG_NONE, count)?;
    let ring = ring.as_mut()?;
    // A texture a copy still to be presented names, or one tagged in an
    // in-flight Streamline present, is not written over.
    let pending = lock(&HUD_PENDING);
    let submitted = lock(&HUD_SUBMITTED);
    let is_busy = |idx: usize| {
        let at = ring.textures[idx].as_raw() as usize;
        ring.leases[idx].strong_count() != 0
            || pending.iter().chain(submitted.iter()).any(|c| c.copy.texture.as_raw() as usize == at)
    };
    if let Some(pick) = pick_ring_slot(&ring.last_presented, id as usize, seq, in_flight, is_busy) {
        let lease = Arc::new(());
        ring.leases[pick] = Arc::downgrade(&lease);
        return Some(HudlessCopy { texture: ring.textures[pick].clone(), _lease: lease });
    }
    drop((pending, submitted));
    HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed);
    None
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if id == 0 {
        return;
    }
    let copied = {
        let mut pending = lock(&HUD_PENDING);
        let at = pending.iter().position(|c| c.id == id);
        at.map(|i| pending.swap_remove(i))
    };
    if let Some(copied) = copied {
        let mut submitted = lock(&HUD_SUBMITTED);
        if submitted.len() >= 8 {
            submitted.remove(0);
        }
        submitted.push(copied);
    }
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface. Called for every
/// present, frame generation or not: a copy is never left for a later
/// frame's present to take.
pub(crate) fn presented(shown: &ID3D12Resource) -> Option<HudlessCopy> {
    let seq = PRESENT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let shown_addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown_addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Ordering::Relaxed) as usize % SHOWN.len()].store(shown_addr, Ordering::Relaxed);
    }
    // Lock `HUD_TEXTURES` before `HUD_SUBMITTED` (same order as `hudless_texture`)
    // so removing the copy from `HUD_SUBMITTED` and stamping `last_presented`
    // happen atomically without a reuse race window.
    let mut slot = lock(&HUD_TEXTURES);
    let mut submitted = lock(&HUD_SUBMITTED);
    let first = submitted.iter().position(|c| c.target == shown_addr).map(|i| submitted.remove(i));
    submitted.retain(|c| c.target != shown_addr);
    if let Some(copied) = &first {
        let at = copied.copy.texture.as_raw() as usize;
        if let Some(ring) = slot.as_mut()
            && let Some(idx) = ring.textures.iter().position(|t| t.as_raw() as usize == at)
        {
            ring.last_presented[idx] = seq;
        }
    }
    drop((submitted, slot));
    if first.is_some() {
        HUD_COUNTS[HUD_TAGGED].fetch_add(1, Ordering::Relaxed);
    } else if wanted() {
        HUD_COUNTS[HUD_MISSING].fetch_add(1, Ordering::Relaxed);
    }
    // Every ten seconds: where the copies stand.
    static REPORT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut report = lock(&REPORT);
    let now = std::time::Instant::now();
    if report.is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(10)) {
        *report = Some(now);
        drop(report);
        let take = |n: usize| HUD_COUNTS[n].swap(0, Ordering::Relaxed);
        tracing::debug!(
            copies = take(HUD_COPIES),
            tagged = take(HUD_TAGGED),
            missing = take(HUD_MISSING),
            composites = take(HUD_COMPOSITES),
            again = take(HUD_AGAIN),
            others = take(HUD_OTHERS),
            busy = take(HUD_BUSY),
            ring_refused_hud = RING_REFUSED[RING_HUD].swap(0, Ordering::Relaxed),
            ring_refused_plane = RING_REFUSED[RING_PLANE].swap(0, Ordering::Relaxed),
            ring_refused_ui = RING_REFUSED[RING_UI].swap(0, Ordering::Relaxed),
            "frame generation: hudless copies, last ten seconds"
        );
    }
    first.map(|c| c.copy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_wanted_tracks_ngx_streamline_and_escape_hatch() {
        assert!(!capture_wanted(false, 0, false, 0));
        assert!(!capture_wanted(false, 0, false, 1));
        assert!(!capture_wanted(false, 0, true, 0));
        assert!(capture_wanted(false, 1, false, 0));
        assert!(capture_wanted(false, 0, true, 1));
        assert!(capture_wanted(false, 0, true, 3));
        assert!(!capture_wanted(true, 1, false, 1));
        assert!(!capture_wanted(true, 0, true, 1));
    }

    #[test]
    fn ui_format_avoids_two_bit_alpha_for_streamline() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        assert_eq!(ui_format(DXGI_FORMAT_R8G8B8A8_UNORM), Some(DXGI_FORMAT_R8G8B8A8_UNORM));
        assert_eq!(ui_format(DXGI_FORMAT_B8G8R8A8_UNORM), Some(DXGI_FORMAT_B8G8R8A8_UNORM));
        assert_eq!(ui_format(DXGI_FORMAT_R10G10B10A2_UNORM), Some(DXGI_FORMAT_R8G8B8A8_UNORM));
        assert_eq!(ui_format(DXGI_FORMAT_R16G16B16A16_FLOAT), None);
        assert!(!supports_streamline_format(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert!(supports_streamline_format(DXGI_FORMAT_R8G8B8A8_UNORM));
    }

    #[test]
    fn ring_never_reuses_a_slot_within_streamline_in_flight_window() {
        for buffers in [4u32, 8u32] {
            let in_flight = in_flight_window(true, buffers);
            let len = ring_len(in_flight);
            assert_eq!(len, buffers as usize + 3);
            let mut last_presented = vec![0u64; len];
            // Simulate 16 consecutive presents where frame N+1 records while
            // PRESENT_SEQ is still N (before present N+1 stamps its slot).
            for seq in 1..=16u64 {
                let record_seq = seq - 1;
                let pick = pick_ring_slot(&last_presented, seq as usize, record_seq, in_flight, |_| false)
                    .expect("a free slot past the in-flight window");
                let prev = last_presented[pick];
                if prev != 0 {
                    assert!(
                        record_seq - prev >= in_flight as u64,
                        "buffers={buffers}: slot {pick} reused at seq={record_seq} after prev={prev}"
                    );
                }
                last_presented[pick] = seq;
            }
        }
    }

    #[test]
    fn present_rings_cover_retained_leases_before_the_oldest_is_evicted() {
        for buffers in 2u32..=8 {
            let in_flight = in_flight_window(true, buffers);
            let retained = buffers as usize + 2; // slfg::kept_limit(buffers)
            assert!(ring_len(in_flight) >= retained + 1, "buffers={buffers}");
            assert_eq!(async_ring_len(in_flight), ring_len(in_flight) + 1);
        }
    }

    #[test]
    fn ring_skips_busy_slots_and_resets_cleanly_on_replacement() {
        let mut last_presented = vec![0u64; 5];
        last_presented[0] = 10;
        last_presented[1] = 11;
        // Slot 2 is externally busy (pending/submitted); slot 3 is free.
        assert_eq!(pick_ring_slot(&last_presented, 0, 12, 4, |idx| idx == 2), Some(3));
        // Ring replacement starts with zeroed `last_presented`: slot 0 is immediately usable.
        let replaced = vec![0u64; 5];
        assert_eq!(pick_ring_slot(&replaced, 0, 12, 4, |_| false), Some(0));
    }

    #[test]
    fn async_ring_handles_cpu_pipelined_recording_ahead_of_present() {
        for buffers in [4u32, 8u32] {
            let in_flight = in_flight_window(true, buffers);
            let len = async_ring_len(in_flight);
            assert_eq!(len, buffers as usize + 4);
            let mut last_presented = vec![0u64; len];
            // Fill `in_flight` most recent presents (seq 1..=in_flight).
            for s in 1..=in_flight {
                last_presented[s - 1] = s as u64;
            }
            // Frame N+1 is recorded into slot `in_flight` (still pending/submitted),
            // and frame N+2 records before frame N+1 presents (`PRESENT_SEQ` still `in_flight`).
            let pending_slot = in_flight;
            let pick = pick_ring_slot(
                &last_presented,
                pending_slot + 1,
                in_flight as u64,
                in_flight,
                |idx| idx == pending_slot,
            );
            assert_eq!(pick, Some(in_flight + 1));
        }
    }

    #[test]
    fn ring_leases_block_slot_reuse_until_the_last_copy_drops() {
        let last_presented = [0, 0];
        let lease = Arc::new(());
        let weak = Arc::downgrade(&lease);
        let pick = pick_ring_slot(&last_presented, 0, 10, 2, |i| i == 0 && weak.strong_count() != 0);
        assert_eq!(pick, Some(1));
        drop(lease);
        let pick = pick_ring_slot(&last_presented, 0, 10, 2, |i| i == 0 && weak.strong_count() != 0);
        assert_eq!(pick, Some(0));
    }

    #[test]
    fn ring_fits_without_figures() {
        assert!(ring_fits(None, u64::MAX));
    }

    #[test]
    fn ring_fits_up_to_target() {
        let used: u64 = 6 << 30;
        let target: u64 = 7 << 30;
        let bytes: u64 = target - used;
        assert!(ring_fits(Some((used, target)), bytes));
        assert!(!ring_fits(Some((used, target)), bytes + 1));
    }

    #[test]
    fn ring_fits_saturates() {
        // A use that overflows with the ring is past any target: no room, no panic.
        assert!(!ring_fits(Some((u64::MAX - 1, u64::MAX)), 10));
    }

    #[test]
    fn ring_fits_eight_gb_card_example() {
        // An 8 GiB budget less its sixteenth: the layer's target.
        let target: u64 = (8 << 30) - (512 << 20);
        // Five 3440x1440 RGBA8 textures, about 94.5 MiB.
        let ring: u64 = 5 * 3440 * 1440 * 4;
        assert!(ring_fits(Some((7 << 30, target)), ring));
        assert!(!ring_fits(Some(((7 << 30) + (460 << 20), target)), ring));
    }
    #[test]
    fn ring_creation_serializes_shared_budget_admission() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let creation = Arc::new(Mutex::new(()));
        let used = Arc::new(AtomicU64::new(0));
        let start = Arc::new(Barrier::new(3));
        let workers = (0..2)
            .map(|_| {
                let creation = Arc::clone(&creation);
                let used = Arc::clone(&used);
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    with_ring_creation(&creation, || {
                        make_ring_with(
                            || Some((used.load(Ordering::Relaxed), 64)),
                            64,
                            || Some(()),
                            |bytes| {
                                used.fetch_add(bytes, Ordering::Relaxed);
                            },
                        )
                        .is_ok()
                    })
                })
            })
            .collect::<Vec<_>>();
        start.wait();
        let admitted = workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .filter(|made| *made)
            .count();
        assert_eq!(admitted, 1);
        assert_eq!(used.load(Ordering::Relaxed), 64);
    }

    #[test]
    fn failed_second_texture_allocation_does_not_consume_shared_budget() {
        let creation = Mutex::new(());
        let used = AtomicU64::new(0);
        let failed = with_ring_creation(&creation, || {
            make_ring_with(
                || Some((used.load(Ordering::Relaxed), 64)),
                64,
                || {
                    let first = Some(());
                    let second: Option<()> = None;
                    [first, second].into_iter().collect::<Option<Vec<_>>>()
                },
                |bytes| {
                    used.fetch_add(bytes, Ordering::Relaxed);
                },
            )
        });
        assert!(matches!(failed, Err(RingMakeError::AllocationFailed)));
        assert_eq!(used.load(Ordering::Relaxed), 0);

        let retry = with_ring_creation(&creation, || {
            make_ring_with(
                || Some((used.load(Ordering::Relaxed), 64)),
                64,
                || Some(vec![(), ()]),
                |bytes| {
                    used.fetch_add(bytes, Ordering::Relaxed);
                },
            )
        });
        assert!(retry.is_ok());
        assert_eq!(used.load(Ordering::Relaxed), 64);
    }
}
