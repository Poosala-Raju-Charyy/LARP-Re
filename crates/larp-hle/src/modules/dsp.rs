//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution ([`convolution`]) with a 1024-point
//! real-to-complex and complex-to-real FFT ([`fft`]). Unsupported stream kinds,
//! channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};
use std::sync::{LazyLock, Mutex, OnceLock};

mod convolution;
mod fft;

use convolution::ConvolutionState;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;

/// Whether the CPU convolution reverb is enabled. Read once so the audio
/// command path does not query the process environment for every block.
/// On unless an off word turns it off ([`larp_core::switch::asked`]).
fn reverb_enabled_value(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::asked_in("LARP_DSP_REVERB", value).unwrap_or(true)
}

fn reverb_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = reverb_enabled_value(std::env::var_os("LARP_DSP_REVERB").as_deref());
        if !enabled {
            tracing::info!("audio DSP: CPU convolution reverb disabled; passing dry input through");
        }
        enabled
    })
}

/// Dry bypass for a convolution stream, preserving the DSP command's gain ramp.
fn dry_passthrough(input: &[f32], output: &mut [f32], gains: [f32; 2]) {
    let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
    for i in 0..BLOCK_SIZE {
        output[i] = input[i] * (gains[0] + gain_step * i as f32);
    }
}

pub struct Dsp {
    max_streams: u32,
}

/// One registered stream: the connection that owns it, whether it is still live,
/// and the allocation kept so its address can never be reused.
struct Slot {
    owner: usize,
    live: bool,
    /// The allocation is kept rather than freed so the allocator can never hand
    /// this address to a later stream. The heavy contents are dropped on
    /// deactivation, so what is retained is the fixed-size shell only.
    ///
    /// A raw pointer, not a `Box`: the title holds the same address and passes it
    /// back to `XDspSubmitCommand`, so the registry must not claim unique access
    /// to it. The registry owns the allocation and frees it in `XDspDisconnect`.
    retained: *mut Stream,
}

// SAFETY: `Slot` only crosses threads inside `LIVE`'s mutex, which needs `Send`
// (not `Sync`). The registry dereferences `retained` in two places, both with the
// lock held: `retire` drops the stream's convolution state once, on the live to
// retired transition, and `XDspDisconnect` frees the allocation after removing
// its slot. The title owns the stream between activation and deactivation and
// must not submit to it concurrently with its deactivation, as on the console. A
// submit after deactivation lands on the retained shell (`convolution` is `None`,
// `status` is still allocated), so it is not a use-after-free.
unsafe impl Send for Slot {}

/// Live and retired streams by pointer, mapped to their owning connection. This
/// is the ownership record: `XDspDeactivate` receives only the stream pointer,
/// which an earlier call may already have freed, so it cannot be dereferenced to
/// find the connection or to tell whether the stream is still live.
///
/// An address is not an identity on its own: deactivation frees the stream, and
/// the allocator can hand the same address to a later stream, so a replayed
/// pointer would otherwise match that new stream and free it. Retiring a stream
/// keeps its address out of circulation instead, which makes the address a stable
/// identity for as long as the connection lives: a replayed pointer always lands
/// on the dead slot and is rejected, never on the stream that came next.
///
/// The map is used to look streams up by address. A pointer from the title is
/// only dereferenced once its slot is found here (see the `Send` impl on `Slot`).
///
/// Retention cost: every handle ever activated on a connection keeps one
/// retired `Stream` shell (`Box<Stream>` + `Box<Status>`) and one `slots`
/// `HashMap` entry reserved until `XDspDisconnect` frees them. Retention is
/// therefore linear in the number of distinct stream handles activated over a
/// connection's lifetime, not capped by `max_streams` (which caps concurrent
/// live streams only). The heavy convolution buffers (impulse response and FFT
/// working set) are dropped immediately on deactivation.
///
/// Pinned by `churn_keeps_active_limit_and_measures_linear_retention`, which
/// exercises high-churn activate/deactivate cycles, checks that `max_streams`
/// stays exact, measures the linear retained byte footprint (shell + status +
/// HashMap entry capacity), and confirms `XDspDisconnect` reclaims all slots.
#[derive(Default)]
struct Registry {
    slots: HashMap<usize, Slot>,
    /// Live streams per owning connection. Keeping the count here makes
    /// activation O(1) instead of a scan of every slot ever registered.
    active: HashMap<usize, u32>,
}

static LIVE: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

/// What became of a freshly allocated stream at registration time.
enum Registered {
    /// Registered as live; the address is now reserved for as long as the
    /// connection lives.
    Ok,
    /// The connection is at its `max_streams` limit. The new allocation was
    /// freed; nothing retained was touched.
    NoSlot,
    /// The address was already reserved by an earlier stream, which the
    /// reservation invariant says cannot happen. The new allocation was freed;
    /// the retained one was left alone so the connection can still free it.
    AddressReserved,
}

/// Registers the stream at `raw` on `dsp`. Takes ownership of the allocation and
/// keeps it, so the address stays reserved.
fn register(dsp: &Dsp, raw: *mut Stream) -> Registered {
    let (address, dsp_key) = (raw as usize, dsp as *const Dsp as usize);
    let mut registry = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    // The registry is the accounting: a stream holds a slot for as long as it is
    // live, so the limit is the number of live streams on this connection. A
    // retired stream has given its slot back, and the count is kept per owner so
    // this check does not scan the slots of every other connection.
    if registry.active.get(&dsp_key).copied().unwrap_or(0) >= dsp.max_streams {
        drop(registry);
        // SAFETY: the stream was just made and is registered nowhere.
        drop(unsafe { Box::from_raw(raw) });
        return Registered::NoSlot;
    }
    // A retained allocation keeps its address out of the allocator's reach, so a
    // new stream can never land on an address the registry already holds. If one
    // does, the invariant is broken: replacing the slot would lose the retained
    // pointer and leak that allocation at disconnect. Report it instead.
    if registry.slots.contains_key(&address) {
        drop(registry);
        // SAFETY: the stream was just made and is registered nowhere; the slot at
        // this address belongs to an earlier allocation, which is not touched.
        drop(unsafe { Box::from_raw(raw) });
        return Registered::AddressReserved;
    }
    *registry.active.entry(dsp_key).or_default() += 1;
    registry.slots.insert(
        address,
        Slot {
            owner: dsp_key,
            live: true,
            retained: raw,
        },
    );
    Registered::Ok
}

/// Marks the stream at `raw` dead and releases what it held, returning whether
/// this call performed the transition.
///
/// The live check and the `live = false` transition happen in one critical
/// section, so two concurrent deactivations of the same stream cannot both see it
/// live: exactly one caller gets `true` and reports success.
///
/// The allocation is kept rather than freed, so the allocator can never hand this
/// address to a later stream and a replayed pointer cannot match one. The pointer
/// value is only used as a registry key; unknown and stale addresses are rejected
/// without dereferencing them.
fn retire(raw: *mut Stream) -> bool {
    let address = raw as usize;
    let mut registry = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = registry.slots.get_mut(&address) else {
        return false;
    };
    if !slot.live {
        // Already retired by an earlier call. The slot is not taken over and the
        // owner's live count is not decremented a second time.
        return false;
    }
    slot.live = false;
    let owner = slot.owner;
    let retained = slot.retained;
    if let Some(active) = registry.active.get_mut(&owner) {
        *active -= 1;
    }
    // Release the impulse response and FFT working set, which dominate the
    // stream's footprint; only the fixed-size shell is retained.
    //
    // SAFETY: the allocation was made by `XDspActivate` and is still registered,
    // so `XDspDisconnect` has not freed it. `LIVE` is held, so no other registry
    // call can reach it, and the `live` flip above means this runs once per
    // stream. The title must not submit to a stream while deactivating it.
    if let Some(stream) = unsafe { retained.as_mut() } {
        stream.convolution = None;
    }
    true
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    frames: u32,
    channels: u32,
    status: Box<Status>,
    convolution: Option<ConvolutionState>,
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp { max_streams });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // Release every address this connection reserved, live or retired, so the
    // registry does not outlive the connection that filled it. The retained
    // allocations are freed here, which is what finally returns their addresses
    // to the allocator.
    {
        let dsp_key = dsp as usize;
        let mut registry = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        let owned: Vec<*mut Stream> = registry
            .slots
            .iter()
            .filter(|(_, slot)| slot.owner == dsp_key)
            .map(|(_, slot)| slot.retained)
            .collect();
        registry.slots.retain(|_, slot| slot.owner != dsp_key);
        registry.active.remove(&dsp_key);
        drop(registry);
        for stream in owned {
            // SAFETY: each allocation was made by `XDspActivate` on this
            // connection and is owned by the registry, which just released it.
            drop(unsafe { Box::from_raw(stream) });
        }
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    let new = Box::new(Stream {
        frames: desc.frames,
        channels: desc.channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        convolution: None,
    });
    let raw = Box::into_raw(new);
    // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
    match register(unsafe { &*dsp }, raw) {
        Registered::Ok => {}
        Registered::NoSlot => return E_OUTOFMEMORY,
        Registered::AddressReserved => {
            tracing::error!("audio DSP stream: address already reserved");
            return E_OUTOFMEMORY;
        }
    }
    // The registry enforces max_streams before allocating the IR partitions and FFT buffers.
    // SAFETY: registration succeeded and the title has not received this pointer yet.
    unsafe { (*raw).convolution = ConvolutionState::from_desc(desc); }
    // SAFETY: checked non-null; the stream is live and registered above, and the
    // registry holds the allocation.
    unsafe {
        status.write(&*(*raw).status);
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // Validate ownership before any dereference: the pointer may already have been
    // freed by an earlier deactivation of the same stream. `retire` performs the
    // live check and the transition to retired in one critical section, so a
    // concurrent second caller is rejected rather than also reporting success. A
    // replayed pointer lands on the dead slot its address was retired under, or on
    // nothing at all, and is rejected rather than matched against whatever stream
    // the allocator put at that address next.
    if retire(stream) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs on the CPU; unsupported modes write silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        if let Some(conv) = stream.convolution.as_mut()
            && !command.input.is_null()
        {
            // SAFETY: mono 1024-sample convolution stream; title provides one
            // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
            let (input, output) = unsafe {
                (
                    std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                    std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                )
            };
            if reverb_enabled() {
                conv.process(input, output, command.gains);
            } else {
                dry_passthrough(input, output, command.gains);
            }
        } else {
            let samples = (stream.frames * stream.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads; the
    // release fence ensures output samples are visible before `completed`.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        fence(Ordering::Release);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
pub(super) fn test_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
    StreamDesc {
        kind,
        options: 0,
        frames,
        channels,
        ir_floats: ir.len() as u32,
        ir: if ir.is_empty() {
            std::ptr::null()
        } else {
            ir.as_ptr()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::fft::{FFT_SIZE, IFFT_SCALE};
    use super::*;

    #[test]
    fn reverb_switch_defaults_on_and_accepts_off_values() {
        let enabled = |value: Option<&str>| reverb_enabled_value(value.map(std::ffi::OsStr::new));
        assert!(enabled(None));
        assert!(enabled(Some("1")));
        assert!(enabled(Some("true")));
        assert!(!enabled(Some("0")));
        assert!(!enabled(Some("off")));
        assert!(!enabled(Some(" false ")));
        assert!(!enabled(Some("NO")));
        // `set LARP_DSP_REVERB="0"` in cmd stores the quotes.
        assert!(!enabled(Some("\"0\"")));
        // A default-on switch keeps its default for an empty value or a
        // value that is no switch word.
        assert!(enabled(Some("")));
        assert!(enabled(Some("disabled")));
    }

    #[test]
    fn dry_bypass_preserves_input_and_gain_ramp() {
        let input = vec![1.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];
        dry_passthrough(&input, &mut output, [0.25, 0.75]);
        assert!((output[0] - 0.25).abs() < 1e-6);
        assert!((output[BLOCK_SIZE - 1] - (0.25 + 0.5 * 1023.0 / 1024.0)).abs() < 1e-6);
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        let dummy_ir = vec![1.0f32; FFT_SIZE];
        for (kind, frames, channels, ir) in [
            (CONVOLUTION, BLOCK_SIZE as u32, 2, &[][..]),
            (CONVOLUTION, 0x200, 1, dummy_ir.as_slice()),
            (2, BLOCK_SIZE as u32, 1, &[][..]),
        ] {
            let desc = test_desc(kind, frames, channels, ir);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = (frames * channels) as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples + 16];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output[..samples].iter().all(|&s| s == 0.0));
            assert!(output[samples..].iter().all(|&s| s == 1.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn active_mono_convolution_runs_through_submit_command() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                4,
                2,
                &mut dsp,
            ),
            S_OK
        );

        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];
        let cmd = Command {
            gains: [0.25, 0.75],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0u32;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);

        // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
        let status = unsafe { &*status_ptr };
        assert_eq!(
            (status.submitted, status.completed, status.result),
            (1, 1, S_OK)
        );

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected = 2.0
                * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                * IFFT_SCALE
                * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: {sample} vs {expected}"
            );
        }

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// Connects one DSP with `max_streams` slots and activates that many
    /// convolution streams on it, returning the connection and the streams.
    fn connect_and_activate(max_streams: u32) -> (*mut Dsp, Vec<*mut Stream>) {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                max_streams,
                2,
                &mut dsp,
            ),
            S_OK
        );
        let ir = vec![0.0f32; FFT_SIZE];
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut streams = Vec::new();
        for _ in 0..max_streams {
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
            streams.push(stream);
        }
        (dsp, streams)
    }

    /// Activates one more stream on a connection, asserting it is accepted.
    fn activate_one(dsp: *mut Dsp) -> *mut Stream {
        let ir = vec![0.0f32; FFT_SIZE];
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
        stream
    }

    #[test]
    fn single_deactivate_returns_slot_to_pool() {
        let (dsp, streams) = connect_and_activate(1);
        let stream = streams[0];
        assert_eq!(XDspDeactivate(stream), S_OK);

        // The slot is back in the pool: a later activation on the same DSP
        // still succeeds.
        let second = activate_one(dsp);
        assert_eq!(XDspDeactivate(second), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// A repeated deactivation must be rejected by stream identity, not by an
    /// aggregate count: with two slots, a duplicate deactivation of A must not
    /// take B's slot, and must not free A a second time.
    #[test]
    fn second_deactivate_of_same_stream_is_rejected_and_leaves_other_stream_live() {
        let (dsp, streams) = connect_and_activate(2);
        let (a, b) = (streams[0], streams[1]);

        assert_eq!(XDspDeactivate(a), S_OK);
        // A is no longer live. The pointer is stale here, so this call must be
        // answered from the registry without dereferencing it.
        assert_eq!(XDspDeactivate(a), E_INVALIDARG);

        // B's slot survived the rejected call, so B still deactivates cleanly.
        assert_eq!(XDspDeactivate(b), S_OK);

        // Both slots are free again: two fresh activations succeed.
        let fresh = [activate_one(dsp), activate_one(dsp)];
        for stream in fresh {
            assert_eq!(XDspDeactivate(stream), S_OK);
        }
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// Pairs the two-stream duplicate-deactivation check with live command
    /// playback: deactivating A twice must leave B playing cleanly and free
    /// only A's single slot so a replacement C starts and plays alongside B
    /// while a third stream is rejected.
    #[test]
    fn duplicate_deactivate_keeps_other_stream_playing_and_frees_one_slot_for_replacement() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                2,
                2,
                &mut dsp,
            ),
            S_OK
        );

        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);

        let activate = |dsp: *mut Dsp| -> (*mut Stream, *const Status) {
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
            (stream, status_ptr)
        };

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let submit_and_verify =
            |stream: *mut Stream, status_ptr: *const Status, expected_ticket: u32| {
                let mut output = vec![0.0f32; BLOCK_SIZE];
                let cmd = Command {
                    gains: [0.25, 0.75],
                    input: input.as_ptr(),
                    output: output.as_mut_ptr(),
                    reserved: 0,
                };
                let mut ticket = 0u32;
                assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
                assert_eq!(ticket, expected_ticket);
                // SAFETY: `status_ptr` belongs to the live stream until deactivation.
                let status = unsafe { &*status_ptr };
                assert_eq!(
                    (status.submitted, status.completed, status.result),
                    (expected_ticket, expected_ticket, S_OK)
                );
                for (i, &sample) in output.iter().enumerate() {
                    let n = (BLOCK_SIZE + i) as f32;
                    let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
                    let expected = 2.0
                        * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                        * IFFT_SCALE
                        * gain;
                    assert!(
                        (sample - expected).abs() < 1e-5,
                        "sample {i}: {sample} vs {expected}"
                    );
                }
            };

        let (a, status_a) = activate(dsp);
        let (b, status_b) = activate(dsp);
        submit_and_verify(a, status_a, 1);
        submit_and_verify(b, status_b, 1);

        // Deactivate A twice: the second call must fail without affecting B.
        assert_eq!(XDspDeactivate(a), S_OK);
        assert_eq!(XDspDeactivate(a), E_INVALIDARG);

        // B keeps playing through the duplicate deactivation of A.
        submit_and_verify(b, status_b, 2);

        // Start replacement C in A's freed slot; both slots are now occupied,
        // so a third simultaneous stream must be rejected.
        let (c, status_c) = activate(dsp);
        assert_ne!(c as usize, a as usize, "replacement reused retired stream address");
        let mut extra_status = std::ptr::null();
        let mut extra_stream = std::ptr::null_mut();
        assert_eq!(
            XDspActivate(dsp, &desc, &mut extra_status, &mut extra_stream),
            E_OUTOFMEMORY
        );

        // Both the replacement C and the original survivor B play cleanly.
        submit_and_verify(c, status_c, 1);
        submit_and_verify(b, status_b, 3);

        assert_eq!(XDspDeactivate(c), S_OK);
        assert_eq!(XDspDeactivate(b), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// A pointer address is not a stream identity: once A is freed the allocator
    /// can hand A's address to a later stream, so a replayed A must be rejected
    /// rather than matched against, and freeing, the stream that reused it.
    #[test]
    fn replayed_handle_after_address_recycling_does_not_free_the_new_stream() {
        let (dsp, streams) = connect_and_activate(2);
        let (a, b) = (streams[0], streams[1]);

        assert_eq!(XDspDeactivate(a), S_OK);
        // A new stream on the freed slot. The registry keeps A's address out of
        // circulation, so C must land somewhere else; if it did not, the replay
        // below would be answered against a live stream.
        let c = activate_one(dsp);
        assert_ne!(c as usize, a as usize, "a deactivated stream's address was reused");

        // Replaying A's handle must be rejected, and must never free C.
        assert_eq!(XDspDeactivate(a), E_INVALIDARG);
        // A replay after C is live must still be rejected.
        assert_eq!(XDspDeactivate(a), E_INVALIDARG);

        // C survived the replays, so it still deactivates cleanly.
        assert_eq!(XDspDeactivate(c), S_OK);
        // B was never touched by any of the above.
        assert_eq!(XDspDeactivate(b), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// The address of a deactivated stream is never handed to a later stream on
    /// the same connection, which is what makes the registry key stable.
    #[test]
    fn deactivated_stream_addresses_are_never_reused() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                2,
                2,
                &mut dsp,
            ),
            S_OK
        );
        let mut seen: Vec<usize> = Vec::new();
        for _ in 0..32 {
            let stream = activate_one(dsp);
            let address = stream as usize;
            assert!(!seen.contains(&address), "address {address:#x} was reused");
            seen.push(address);
            assert_eq!(XDspDeactivate(stream), S_OK);
        }
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// Two concurrent deactivations of one stream must retire it exactly once:
    /// the live check and the transition to retired are one operation, so the
    /// loser of the race is rejected rather than also reporting success. The
    /// barrier holds both callers until both are about to enter, so the race
    /// window is crossed on every run.
    #[test]
    fn concurrent_deactivate_of_one_stream_retires_it_exactly_once() {
        const CALLERS: usize = 2;
        let (dsp, streams) = connect_and_activate(1);
        let stream = streams[0];

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(CALLERS));
        let handles: Vec<_> = (0..CALLERS)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                // The handle crosses threads as an address: `XDspDeactivate`
                // never dereferences it, it only looks the address up.
                let address = stream as usize;
                std::thread::spawn(move || {
                    barrier.wait();
                    XDspDeactivate(address as *mut Stream)
                })
            })
            .collect();
        let results: Vec<HRESULT> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let ok = results.iter().filter(|&&hr| hr == S_OK).count();
        let invalid = results.iter().filter(|&&hr| hr == E_INVALIDARG).count();
        assert_eq!(
            (ok, invalid),
            (1, CALLERS - 1),
            "exactly one caller may retire the stream, got {results:?}"
        );

        // The stream is retired and its slot returned: the connection still
        // accepts a fresh activation.
        let fresh = activate_one(dsp);
        assert_eq!(XDspDeactivate(fresh), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// Stream churn on one connection: 2,000 convolution activate/deactivate
    /// cycles plus a 100,000-cycle churn run keep the live `max_streams` limit
    /// exact, make the linear per-connection retained-byte cost explicit
    /// (`Stream` + `Status` + `HashMap` entry capacity), and confirm
    /// `XDspDisconnect` reclaims every retained slot.
    #[test]
    fn churn_keeps_active_limit_and_measures_linear_retention() {
        const CONV_CYCLES: u32 = 2_000;
        const HIGH_CHURN_CYCLES: u32 = 100_000;
        const MAX_STREAMS: u32 = 4;
        let (dsp, streams) = connect_and_activate(MAX_STREAMS);
        let dsp_key = dsp as usize;
        // The connection is at its limit, so churn starts from the state a busy
        // title is in.
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        let ir = vec![0.0f32; FFT_SIZE];
        let conv_desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        assert_eq!(
            XDspActivate(dsp, &conv_desc, &mut status_ptr, &mut stream),
            E_OUTOFMEMORY
        );
        for retired in streams {
            assert_eq!(XDspDeactivate(retired), S_OK);
        }

        for _ in 0..CONV_CYCLES {
            assert_eq!(
                XDspActivate(dsp, &conv_desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        // High-churn run (100k additional distinct stream handles) exercising
        // the exact same Stream/Status/HashMap retention path without paying
        // 100k redundant FFT initializations.
        let non_conv_desc = test_desc(NOT_FOR_CONVOLUTION, BLOCK_SIZE as u32, 1, &[]);
        for _ in 0..HIGH_CHURN_CYCLES {
            assert_eq!(
                XDspActivate(dsp, &non_conv_desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        let expected_handles = (CONV_CYCLES + HIGH_CHURN_CYCLES + MAX_STREAMS) as usize;
        let (reserved, live_for_owner, table_cap) = {
            let registry = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            let reserved = registry
                .slots
                .values()
                .filter(|slot| slot.owner == dsp_key)
                .count();
            let live_for_owner = registry.active.get(&dsp_key).copied().unwrap_or(0);
            (reserved, live_for_owner, registry.slots.capacity())
        };
        assert_eq!(
            live_for_owner, 0,
            "no stream may still be counted live after churn"
        );
        assert_eq!(reserved, expected_handles);

        // Retained-byte estimate, checked against a fixed upper budget.
        // Measured on 64-bit: Stream 88 + Status 16 = 104 B per shell, and a
        // map bucket is key 8 + Slot 24 + 1 control byte = 33 B. The budget
        // constants are checked in (not derived from size_of), so growing the
        // shell or the slot fails here instead of moving the budget with it.
        // The shell is retained once per handle for the connection's life, so
        // its budget is the measured size: any field added to `Stream` fails.
        const SHELL_BUDGET: usize = 104;
        const BUCKET_BUDGET: usize = 40;
        // hashbrown doubles its table when full, so after growth it is never
        // less than 7/16 full: at most 16/7 (< 3) buckets per item.
        const BUCKETS_PER_HANDLE: usize = 3;
        let per_shell_bytes = std::mem::size_of::<Stream>() + std::mem::size_of::<Status>();
        let per_bucket_bytes = std::mem::size_of::<usize>() + std::mem::size_of::<Slot>() + 1;
        assert!(per_shell_bytes <= SHELL_BUDGET, "shell grew: {per_shell_bytes} B");
        assert!(per_bucket_bytes <= BUCKET_BUDGET, "slot grew: {per_bucket_bytes} B");
        // Buckets from the reported capacity (capacity = 7/8 of buckets), not
        // from allocator behaviour.
        let buckets = (table_cap * 8).div_ceil(7);
        let retained_bytes = reserved * per_shell_bytes + buckets * per_bucket_bytes;
        let budget = reserved * (SHELL_BUDGET + BUCKETS_PER_HANDLE * BUCKET_BUDGET);
        eprintln!("dsp churn: {reserved} handles retain ~{retained_bytes} B (budget {budget} B)");
        assert!(
            retained_bytes <= budget,
            "retained footprint {retained_bytes} B exceeds budget {budget} B for {reserved} handles"
        );

        // The limit still holds after all that churn: `max_streams` concurrent
        // streams are accepted and the next one is rejected.
        let mut held = Vec::new();
        for _ in 0..MAX_STREAMS {
            let mut held_status = std::ptr::null();
            let mut held_stream = std::ptr::null_mut();
            assert_eq!(
                XDspActivate(dsp, &conv_desc, &mut held_status, &mut held_stream),
                S_OK
            );
            held.push(held_stream);
        }
        assert_eq!(
            XDspActivate(dsp, &conv_desc, &mut status_ptr, &mut stream),
            E_OUTOFMEMORY
        );
        for held_stream in held {
            assert_eq!(XDspDeactivate(held_stream), S_OK);
        }
        assert_eq!(XDspDisconnect(dsp), S_OK);

        // Disconnect must reclaim every slot belonging to this connection.
        let remaining = LIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .values()
            .filter(|slot| slot.owner == dsp_key)
            .count();
        assert_eq!(remaining, 0, "XDspDisconnect must release all retained slots");
    }
}

/// Sizes and offsets matching GDK `xdspaudio.h`.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(StreamDesc, 28, {
            kind: 0,
            options: 4,
            frames: 8,
            channels: 12,
            ir_floats: 16,
            ir: 20,
        });
        assert_layout!(Status, 16, {
            submitted: 0,
            completed: 4,
            reserved: 8,
            result: 12,
        });
        assert_layout!(Command, 32, {
            gains: 0,
            input: 8,
            output: 16,
            reserved: 24,
        });
    }
}
