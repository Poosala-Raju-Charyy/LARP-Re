//! DualSense haptics (`LARP_DS_HAPTICS`, default on when a PlayStation
//! controller is detected; `0` disables): the PS5 build's haptic sounds,
//! played on the controller's actuators. Ported from lobomfz/VIctory-xmem#273
//! (`crates/victory-loader/src/haptics.rs`, f9b5585), Windows only.
//!
//! Sounds meant for the pad's actuators carry effect route 7, which both
//! builds' mixers send to the `PadHaptics` mix group. A mix group is one of
//! the title's software submixes: per channel, a buffer of 256 floats each
//! mixer frame (pointers at group+0x670, channel count at group+0x7d0). The
//! PS5 build hands that stereo submix to its pad's haptics port; the Xbox
//! build makes the same group but gives it no output (no sends, nothing at
//! group+0x7b0), so it reaches no speaker.
//!
//! A hook in front of the mixer's per-group output step (`0x144e59960`, run
//! on the title's mixer thread once per frame for each live group) copies
//! that group's two channels into a ring; a thread of ours plays the ring on
//! channels 3 and 4 (the actuators) of the controller's 4-channel USB audio
//! endpoint, "Speakers (DualSense Wireless Controller)", through WASAPI in
//! shared mode. When the group has nothing to play the title skips it, and
//! the endpoint plays silence.
//!
//! The pad's speaker is a different route. The PS5 build makes a second,
//! mono group named `Pad` right after `PadHaptics` and sends effect route 6
//! to it (its route switch: 6 -> `Pad`, 7 -> `PadHaptics`); that group is
//! what its pad speaker plays: the phone's ring and dial tones and the like.
//! The Xbox build makes no `Pad` group, and its route switch
//! (`0x144de7250`) returns group 0, the main mix, for route 6; before it
//! is even asked, the voice path (`0x144de6730`) rewrites route 6 to 2
//! because the manager says it has no pad speaker. So those sounds play on
//! the TV. To get the PS5's behaviour we make the same mono
//! group (by the title's own group constructor, right after `PadHaptics`,
//! as the PS5 build does), keep route 6 in the voice path instead of the
//! rewrite to 2, let route 6 take the voice path's ordinary send (its own
//! branch there makes none), point route 6 of the switch's jump table at it,
//! and play its frames on channels 1 and 2. Route 6 goes to `Pad` only while
//! the controller's endpoint is playing; otherwise (no USB pad, haptics off,
//! `LARP_DS_SPEAKER=0`) it returns 0 as the Xbox build does, and those sounds
//! stay on the TV. `LARP_DS_SPEAKER_GAIN_DB` sets the speaker's gain (default
//! 0 dB).
//!
//! Gain: the title's audio settings give haptics +14 dB on PC with a PS5
//! controller (`Haptics_PC_With_PS5_Controller_Gain`, our case: Windows
//! audio to the controller) and +20 dB on the PS5 (`Haptics_PS5_Gain`); the
//! Xbox build applies neither. The default is +20 dB: captures of the same
//! menu moves on both consoles give the PS5's haptics port exactly the Xbox
//! group x 10 (+20.0 dB), clamped to full scale; gun shots match at +20 dB
//! too. `LARP_HAPTICS_GAIN_DB` overrides it. `LARP_HAPTICS_LOG=1`
//! logs the groups' state once, the levels and frame counts every few
//! seconds, and the start, level and end of each sound on the pad speaker:
//! 500-ms windows whose peak is at or above `LARP_HAPTICS_LEVEL_DB`
//! (default -60 dBFS) are one event; two quiet windows end it.

#[cfg(windows)]
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// The mixer's per-group output step (title offset) and its first 17 bytes
/// (`push rsi; push rdi; push rbx; sub rsp, 0xa0; mov rsi, [rcx+0x7b0]`, all
/// position independent).
const OUTPUT_STEP: usize = 0x4e5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x48, 0x8b, 0xb1, 0xb0, 0x07, 0x00,
    0x00,
];
/// The mix group manager (a pointer, title offset) and the `PadHaptics`
/// group's index (u16, a field of the audio engine object at 0x14aa31d00).
const MANAGER: usize = 0xa92_4088;
const PAD_HAPTICS_ID: usize = 0xaa3_6944;
/// In the manager: group count (u32) and the groups (pointer).
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
/// In a group: channel buffer pointers, channel count, output object,
/// output (send) count.
const GROUP_BUFFERS: usize = 0x670;
const GROUP_CHANNELS: usize = 0x7d0;
const GROUP_OUTPUT: usize = 0x7b0;
const GROUP_SENDS: usize = 0x7cc;
/// In the manager: how many groups its array has room for (u32, 132).
const GROUP_CAPACITY: usize = 0x10;
/// In the manager: the groups the mixer runs without an output (pointers)
/// and their count (i32), which `register_group` appends to.
const REGISTERED: usize = 0x1240;
const REGISTERED_COUNT: usize = 0x12d0;
const REGISTERED_MAX: i32 = ((REGISTERED_COUNT - REGISTERED) / 8) as i32;

/// The pad speaker's group (see the module header).
///
/// `PadHaptics`'s maker ends in a tail call to `register_group(manager,
/// group)`: `jmp 0x1458fbaa0` at this offset, which we point at our own
/// maker of the `Pad` group.
const PAD_HAPTICS_TAIL: usize = 0x5cb_302b;
const PAD_HAPTICS_TAIL_BYTES: [u8; 5] = [0xe9, 0x70, 0x8a, 0xc4, 0xff];
/// `register_group(manager, group)` and its first instructions.
const REGISTER_GROUP: usize = 0x58f_baa0;
const REGISTER_GROUP_PROLOGUE: [u8; 7] = [0x48, 0x63, 0x81, 0xd0, 0x12, 0x00, 0x00];
/// `create_group(manager, name, channels, u8 1, u8 0, i32 -1) -> group` and
/// its first instructions; `PadHaptics` is made with 2 channels, the PS5's
/// `Pad` with 1.
const CREATE_GROUP: usize = 0x180_e380;
const CREATE_GROUP_PROLOGUE: [u8; 12] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x38,
];
/// The route switch's jump table (i32 offsets from the table, for routes 2
/// to 14) and the two entries we check: route 6's, the switch's `ret` with
/// group 0, and route 7's, `PadHaptics`.
const ROUTE_TABLE: usize = 0x674_f470;
const ROUTE_FIRST: usize = 2;
const ROUTE_SPEAKER: usize = 6;
const ROUTE_HAPTICS: usize = 7;
const ROUTE_NONE_TARGET: usize = 0x4de_7317;
const ROUTE_HAPTICS_TARGET: usize = 0x4de_7344;
/// Before the lookup, the voice path (`0x144de6730`) rewrites route 6 to 2
/// unless the manager's `has pad speaker` (vtable +0x30) says yes, which on
/// the Xbox build it never does: `mov edi, 2` at this offset, then a jump
/// back to the lookup. We point it at a stub that loads the route from
/// [`route_six_slot`]: 6 while the pad speaker plays, else 2 as before.
const ROUTE_REWRITE: usize = 0x4de_69cf;
const ROUTE_REWRITE_BYTES: [u8; 10] = [0xbf, 0x02, 0x00, 0x00, 0x00, 0xe9, 0xdf, 0xfd, 0xff, 0xff];
/// Where the rewrite's jump goes on.
const ROUTE_REWRITE_NEXT: usize = 0x4de_67b8;
/// After the lookup, the voice path sends route 6 to a branch of its own
/// (`cmp ebp, 6; je 0x144de6fbc` here) that makes no send unless the voice
/// has a flag (`+0x5cc` & 0x10), where the PS5 build sends it like any other
/// route. Route 6 only gets this far while the pad speaker plays (otherwise
/// the rewrite above has made it 2), so the `je` becomes a 6-byte `nop`.
const ROUTE6_BRANCH: usize = 0x4de_6bc0;
const ROUTE6_BRANCH_BYTES: [u8; 6] = [0x0f, 0x84, 0xf6, 0x03, 0x00, 0x00];
const NOP6: [u8; 6] = [0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00];
/// The PS5's haptics layers (`LARP_HAPTICS_PS5_LAYERS`, default on). Each
/// frame the category update (`0x14043b7d0`) sets the global audio variable
/// `0x78271aca` (`GlobalVariableList`) to 1.0 when the manager says pad
/// haptics are active (vtable +0x40), else 0: true on PS5, false on the Xbox
/// manager. 22 "if" sounds (type 28: `var >= 1.0 ? a : b`) and 17 variable
/// curves read it, under COLLISIONS (the crash thump), the vehicles' wheel
/// and surface sounds and VEHICLES_BOATS_WATER; with 0 the Xbox plays their
/// `b`, the same layer at -100 dB. While the DualSense's haptics play (the
/// player runs and the haptics setting is on), we make the `jne` after the
/// check a `jmp` to the 1.0 load, so the Xbox build plays the PS5's layers;
/// otherwise the site is the title's own (0, the Xbox's layers), as the PS5
/// sets it only with pad haptics on.
const PS5_LAYERS_GATE: usize = 0x43_b9e0;
const PS5_LAYERS_GATE_BYTES: [u8; 2] = [0x75, 0x06];
const PS5_LAYERS_GATE_PATCH: [u8; 2] = [0xeb, 0x06];
/// The checked gate's address (0: not available or turned off).
static PS5_LAYERS_AT: AtomicUsize = AtomicUsize::new(0);
/// Whether the gate is patched now; the lock orders the writes, the flag
/// lets the player's loop skip the lock when nothing changed.
static PS5_LAYERS_ON: Mutex<bool> = Mutex::new(false);
static PS5_LAYERS_PATCHED: AtomicBool = AtomicBool::new(false);
/// The police radio on the pad speaker (`LARP_DS_POLICE_RADIO`, F10). On
/// PS5 the police radio emitter (Xbox `0xb99f80`; owned by a ped or a
/// vehicle, and heard by the player on foot or in the vehicle) makes its
/// frontend sound (mix group `ScannerFE`) with effect route 6 when the pad
/// speaker is there and the option is on; the Xbox build makes the same
/// sound with the default route. Where the Xbox stores that sound's mix group
/// in its start parameters (`mov word [r12+0x382], ax`, the `ScannerFE` id),
/// a stub of ours does the same and, while the pad speaker plays and the
/// option is on, also puts 6 in their route byte (`+0x394`), as the PS5 does.
/// Route 6 then goes to the `Pad` group, as the phone does. The positional
/// sound (`ScannerPos`) stays in the world, as on PS5.
const RADIO_GROUP_STORE: usize = 0xb9_a3bd;
const RADIO_GROUP_STORE_BYTES: [u8; 9] = [0x66, 0x41, 0x89, 0x84, 0x24, 0x82, 0x03, 0x00, 0x00];
const RADIO_GROUP_STORE_NEXT: usize = RADIO_GROUP_STORE + RADIO_GROUP_STORE_BYTES.len();
/// `mov byte [r12+0x394], 6`: the start parameters' route byte.
const RADIO_ROUTE_STORE: [u8; 9] = [0x41, 0xc6, 0x84, 0x24, 0x94, 0x03, 0x00, 0x00, 0x06];
/// The emitter's update (`fn(emitter, _, owner_is_player: u32, _: u32)`),
/// hooked so that a change of the option restarts a playing radio sound on
/// the new route, as the PS5 does (`0x1910cc` there): the title's own stop
/// (as at `0xb9a142`: the handle at `emitter+0x18`, then `stop(sound, 1,
/// 0x7585d45d)`), after which the update makes the sound again.
const RADIO_UPDATE: usize = 0xb9_9f80;
const RADIO_UPDATE_PROLOGUE: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x08,
    0x04, 0x00, 0x00,
];
const RADIO_SOUND_B: usize = 0x18;
const SOUND_OF_HANDLE: usize = 0x4da_31b0;
const SOUND_OF_HANDLE_PROLOGUE: [u8; 5] = [0x44, 0x0f, 0xb6, 0x41, 0x06];
const SOUND_STOP: usize = 0x95_19a0;
const SOUND_STOP_PROLOGUE: [u8; 6] = [0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const SOUND_STOP_HASH: u32 = 0x7585_d45d;
/// The `Pad` group's channels.
const PAD_CHANNELS: u32 = 2;

/// Samples per channel in a mixer frame.
const FRAME: usize = 256;
/// The mixer's and the controller's rate.
const RATE: u32 = 48_000;
/// Ring capacity in stereo frames (~85 ms); older audio is dropped beyond it.
const RING: usize = 4096;
/// Most frames kept waiting for the player (~43 ms).
const BACKLOG: usize = 2048;
const DEFAULT_GAIN_DB: f32 = 20.0;

/// The rumble played on the actuators (see [`RumbleSynth`]): the heavy
/// motor's wave (left actuator) and the light one's (right), in Hz, and the
/// level of a motor at full speed.
const RUMBLE_LOW_HZ: f32 = 70.0;
const RUMBLE_HIGH_HZ: f32 = 160.0;
const RUMBLE_FULL: f32 = 0.8;
/// How fast a rumble level glides to a new one: a 10 ms time constant.
const RUMBLE_GLIDE_S: f32 = 0.010;

/// The motor speeds the title asks of a wired DualSense whose actuators the
/// player drives (heavy << 16 | light); 0 when it plays none.
static RUMBLE: AtomicU32 = AtomicU32::new(0);

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);
static PLAYER_STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE_DISABLED: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Linear gain, as f32 bits.
static GAIN: AtomicU32 = AtomicU32::new(0);
/// Whether channels 1 and 2 (the pad's speaker) play the `Pad` group.
static SPEAKER: AtomicBool = AtomicBool::new(true);
/// Whether the controller's endpoint is playing: route 6 goes to `Pad` only
/// then.
static PLAYING: AtomicBool = AtomicBool::new(false);
/// The `Pad` group we made (0: none yet), its index, and the manager it
/// belongs to.
static PAD_GROUP: AtomicUsize = AtomicUsize::new(0);
static PAD_ID: AtomicU32 = AtomicU32::new(0);
static PAD_MANAGER: AtomicUsize = AtomicUsize::new(0);
static PAD_DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Route 6 lookups sent to `Pad`, for the log.
static ROUTED: AtomicU32 = AtomicU32::new(0);
/// The u32 in our page the route rewrite's stub loads (0: not hooked).
static ROUTE_SLOT: AtomicUsize = AtomicUsize::new(0);
/// Whether the police radio is asked for, and the u32 in our page the radio
/// stub tests: 1 while it is and the pad speaker plays, else 0.
static RADIO: AtomicBool = AtomicBool::new(true);
static RADIO_SLOT: AtomicUsize = AtomicUsize::new(0);
/// Bumped whenever [`radio_on`] changes; each emitter restarts its radio
/// sound once per value (`RADIO_SEEN`: emitter -> the value it saw).
static RADIO_GEN: AtomicU32 = AtomicU32::new(0);
static RADIO_WAS_ON: AtomicBool = AtomicBool::new(false);
static RADIO_SEEN: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
/// The hooked update's trampoline, and the title's base (0: not hooked).
static RADIO_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RADIO_BASE: AtomicUsize = AtomicUsize::new(0);
/// Speaker gain, as f32 bits (linear; 0x3f80_0000 is 1.0).
static SPK_GAIN: AtomicU32 = AtomicU32::new(0x3f80_0000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HapticsSetting {
    Off,
    Auto,
    ForceOn,
}

fn parse_haptics_setting(raw: Option<&str>) -> HapticsSetting {
    let Some(val) = raw.map(str::trim) else {
        return HapticsSetting::Auto;
    };
    if val.is_empty() {
        return HapticsSetting::Auto;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return HapticsSetting::Off;
    }
    if val == "1"
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
    {
        return HapticsSetting::ForceOn;
    }
    HapticsSetting::Auto
}

/// Stereo frames from the mixer to the player.
struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
    /// For the log: mixer frames seen, frames dropped, peak before gain.
    frames: u64,
    dropped: u64,
    peak: f32,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
            frames: 0,
            dropped: 0,
            peak: 0.0,
        }
    }

    /// Pushes a mixer frame's samples in contiguous runs: one `push` per
    /// mixer frame ran two integer divides per sample on the title's mixer
    /// thread (a hard audio deadline), where a run copy needs two divides
    /// per call whatever the sample count.
    fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        let total = left.len().min(right.len());
        let mut done = 0;
        while done < total {
            // Drop the oldest frames the new ones will not fit beside (when
            // the ring is full, each new frame evicts the oldest one, as it
            // did per sample before).
            let overflow = (total - done).saturating_sub(cap - self.len);
            if overflow > 0 {
                let drop = overflow.min(self.len);
                self.start = (self.start + drop) % cap;
                self.len -= drop;
                self.dropped += drop as u64;
            }
            // Copy as far as the samples, the room, and the wrap allow.
            let head = (self.start + self.len) % cap;
            let take = (total - done).min(cap - self.len).min(cap - head);
            let (chunk_l, chunk_r) = (&left[done..done + take], &right[done..done + take]);
            for (i, (&l, &r)) in chunk_l.iter().zip(chunk_r).enumerate() {
                self.data[head + i] = [l, r];
                self.peak = self.peak.max(l.abs()).max(r.abs());
            }
            done += take;
            self.len += take;
        }
        self.frames += 1;
    }

    /// Takes up to `out.len()` frames; returns how many. At most two
    /// contiguous copies: to the end of the ring, then its wrapped start.
    fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        let first = n.min(cap - self.start);
        out[..first].copy_from_slice(&self.data[self.start..self.start + first]);
        out[first..n].copy_from_slice(&self.data[..n - first]);
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    /// Drops the oldest frames beyond `max`, so latency stays bounded when
    /// the mixer runs a little faster than the controller.
    fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
            self.dropped += extra as u64;
        }
    }

    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

static RING_STATE: Mutex<Option<Ring>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Ring>> {
    RING_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `Pad` group's frames (its one channel on both sides), for the speaker.
static SPEAKER_RING: Mutex<Option<Ring>> = Mutex::new(None);

fn lock_speaker() -> std::sync::MutexGuard<'static, Option<Ring>> {
    SPEAKER_RING.lock().unwrap_or_else(|e| e.into_inner())
}

fn clear_rings() {
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
    if let Some(ring) = lock_speaker().as_mut() {
        ring.clear();
    }
}

/// Fills `out`, an interleaved buffer of `channels` channels: `haptics`
/// (stereo, before gain) on channels 3 and 4 (the actuators) at `gain`,
/// `speaker` on channels 1 and 2 (the pad's speaker, or a headset plugged
/// into it) at `speaker_gain`. Frames past the end of either are silence, as
/// is every other channel.
fn interleave(
    haptics: &[[f32; 2]],
    speaker: &[[f32; 2]],
    gain: f32,
    speaker_gain: f32,
    channels: usize,
    out: &mut [f32],
) {
    out.fill(0.0);
    if channels < 4 {
        return;
    }
    for (i, o) in out.chunks_exact_mut(channels).enumerate() {
        if let Some(frame) = speaker.get(i) {
            o[0] = (frame[0] * speaker_gain).clamp(-1.0, 1.0);
            o[1] = (frame[1] * speaker_gain).clamp(-1.0, 1.0);
        }
        if let Some(frame) = haptics.get(i) {
            o[2] = (frame[0] * gain).clamp(-1.0, 1.0);
            o[3] = (frame[1] * gain).clamp(-1.0, 1.0);
        }
    }
}

/// The actuator gain's range in dB, for the variable and the F10 row alike.
const GAIN_DB_RANGE: std::ops::RangeInclusive<f32> = -24.0..=24.0;

/// The linear actuator gain for `db`, clamped to [`GAIN_DB_RANGE`]; `None`
/// for NaN or an infinity.
fn linear_gain(db: f32) -> Option<f32> {
    db.is_finite().then(|| 10f32.powf(db.clamp(*GAIN_DB_RANGE.start(), *GAIN_DB_RANGE.end()) / 20.0))
}

/// The start gain from `LARP_HAPTICS_GAIN_DB`'s text: [`DEFAULT_GAIN_DB`]
/// when it is unset or not a number, and clamped like the F10 row, so a
/// value such as `40` cannot turn every effect into a clipped full-strength
/// buzz.
fn gain_from_text(text: Option<&str>) -> f32 {
    let db = text.and_then(|v| v.trim().parse::<f32>().ok()).filter(|db| db.is_finite());
    if let Some(db) = db.filter(|db| !GAIN_DB_RANGE.contains(db)) {
        tracing::warn!(db, "LARP_HAPTICS_GAIN_DB is outside -24..+24 dB; clamped");
    }
    db.and_then(linear_gain).unwrap_or_else(|| 10f32.powf(DEFAULT_GAIN_DB / 20.0))
}

fn gain_from_env() -> f32 {
    gain_from_text(std::env::var("LARP_HAPTICS_GAIN_DB").ok().as_deref())
}

/// The speaker gain's range in dB, the F10 row's.
const SPEAKER_GAIN_DB_RANGE: std::ops::RangeInclusive<f32> = -24.0..=6.0;

/// Linear gain for the pad's speaker channels from `LARP_DS_SPEAKER_GAIN_DB`'s
/// text. Default unity: the submix already peaks near -5 dBFS, so the actuator
/// default (+20 dB) would clip the loudest events on the speaker. Clamped to
/// the F10 row's range, as [`gain_from_text`] does for the actuators.
fn speaker_gain_from_text(text: Option<&str>) -> f32 {
    let db = text.and_then(|v| v.trim().parse::<f32>().ok()).filter(|db| db.is_finite());
    if let Some(db) = db.filter(|db| !SPEAKER_GAIN_DB_RANGE.contains(db)) {
        tracing::warn!(db, "LARP_DS_SPEAKER_GAIN_DB is outside -24..+6 dB; clamped");
    }
    let db = db.unwrap_or(0.0).clamp(*SPEAKER_GAIN_DB_RANGE.start(), *SPEAKER_GAIN_DB_RANGE.end());
    10f32.powf(db / 20.0)
}

fn speaker_gain_from_env() -> f32 {
    speaker_gain_from_text(std::env::var("LARP_DS_SPEAKER_GAIN_DB").ok().as_deref())
}

/// The `PadHaptics` group, once the title has made it.
///
/// # Safety
/// The title's image is mapped at `base`.
unsafe fn pad_haptics_group(base: usize) -> Option<usize> {
    // SAFETY: globals of the mapped image; the manager and its groups are the
    // title's, alive while its mixer runs.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let id = std::ptr::read_volatile((base + PAD_HAPTICS_ID) as *const u16);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (id != 0xffff && u32::from(id) < count && groups != 0)
            .then(|| groups + usize::from(id) * GROUP_SIZE)
    }
}

/// In front of the mixer's per-group output step.
unsafe extern "system" fn output_step(group: usize) -> usize {
    if ACTIVE.load(Ordering::Relaxed) {
        let base = IMAGE.load(Ordering::Relaxed);
        // SAFETY: the title's group, on its mixer thread, after the frame's mix and effects.
        unsafe {
            if pad_haptics_group(base) == Some(group) {
                take(
                    group,
                    &RING_STATE,
                    &DESCRIBED,
                    "haptics: first PadHaptics frame",
                );
            } else if group != 0 && PAD_GROUP.load(Ordering::Relaxed) == group {
                take(
                    group,
                    &SPEAKER_RING,
                    &PAD_DESCRIBED,
                    "haptics: first Pad (speaker) frame",
                );
            }
        }
    }
    let original = TRAMPOLINE.load(Ordering::Relaxed);
    // SAFETY: our trampoline executes the displaced prologue and jumps back.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> usize>(original)(group)
    }
}

/// Copies the group's frame into `ring` (a one-channel group on both sides).
///
/// # Safety
/// `group` is one of the title's groups, during its output step.
unsafe fn take(group: usize, ring: &Mutex<Option<Ring>>, described: &AtomicBool, what: &str) {
    // SAFETY: fields of the title's group; its buffers hold FRAME floats each.
    unsafe {
        let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
        let buffers = (group + GROUP_BUFFERS) as *const *const f32;
        if LOG.load(Ordering::Relaxed) && !described.swap(true, Ordering::Relaxed) {
            tracing::info!(
                group = format_args!("{group:#x}"),
                channels,
                output = format_args!(
                    "{:#x}",
                    std::ptr::read_volatile((group + GROUP_OUTPUT) as *const usize)
                ),
                sends = std::ptr::read_volatile((group + GROUP_SENDS) as *const u32),
                "{what}"
            );
        }
        if channels == 0 {
            return;
        }
        let left = *buffers;
        let right = if channels >= 2 { *buffers.add(1) } else { left };
        if left.is_null() || right.is_null() {
            return;
        }
        let left = std::slice::from_raw_parts(left, FRAME);
        let right = std::slice::from_raw_parts(right, FRAME);
        if let Some(ring) = ring.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            ring.push(left, right);
        }
    }
}

/// Where `PadHaptics`'s maker tail-calls `register_group(manager, group)`:
/// does that, then makes the `Pad` group as the PS5 build does (once per
/// manager; only when the manager has room for it).
///
/// # Safety
/// Called by the title's audio set-up in place of `register_group`.
unsafe extern "system" fn after_pad_haptics(manager: usize, group: usize) -> usize {
    let base = IMAGE.load(Ordering::Relaxed);
    // SAFETY: the title's function, with the arguments it was going to get.
    let result = unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize) -> usize>(
            base + REGISTER_GROUP,
        )(manager, group)
    };
    // SAFETY: the title's manager, during its audio set-up.
    unsafe { make_pad_group(base, manager) };
    result
}

/// Makes the `Pad` group and registers it like `PadHaptics`. Stereo, as
/// `PadHaptics` is, though the PS5's is mono: the Xbox build's mixer may not
/// feed a mono group, and the pad speaker is mono either way.
///
/// # Safety
/// `manager` is the title's mix group manager, during its audio set-up.
unsafe fn make_pad_group(base: usize, manager: usize) {
    if manager == 0 || PAD_MANAGER.swap(manager, Ordering::AcqRel) == manager {
        return;
    }
    // SAFETY: fields of the title's manager.
    unsafe {
        let capacity = std::ptr::read_volatile((manager + GROUP_CAPACITY) as *const u32);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let registered = std::ptr::read_volatile((manager + REGISTERED_COUNT) as *const i32);
        if count >= capacity || !(0..REGISTERED_MAX).contains(&registered) {
            tracing::warn!(
                count,
                capacity,
                registered,
                "haptics: no room for the Pad group; the pad speaker's sounds stay on the TV"
            );
            return;
        }
        let create = std::mem::transmute::<
            usize,
            unsafe extern "system" fn(usize, *const u8, u32, u8, u8, i32) -> usize,
        >(base + CREATE_GROUP);
        let group = create(manager, c"Pad".as_ptr().cast(), PAD_CHANNELS, 1, 0, -1);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        if group == 0
            || groups == 0
            || group < groups
            || !(group - groups).is_multiple_of(GROUP_SIZE)
        {
            tracing::warn!("haptics: the title did not make the Pad group");
            return;
        }
        let register = std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize) -> usize>(
            base + REGISTER_GROUP,
        );
        register(manager, group);
        let id = ((group - groups) / GROUP_SIZE) as u32;
        PAD_ID.store(id, Ordering::Relaxed);
        PAD_GROUP.store(group, Ordering::Release);
        refresh_route_six();
        tracing::info!(
            id,
            group = format_args!("{group:#x}"),
            "haptics: made the Pad group (route 6, the pad speaker's sounds)"
        );
    }
}

/// The motor speeds for the HID report of a pad whose title asks for
/// `asked`. On the PS5 the console mixes the title's rumble
/// (`scePadSetVibration`) with the audio haptics on the actuators. A
/// DualSense can't mix them itself: its rumble emulation switches the audio
/// haptics off. So for a wired DualSense (`usb_dualsense`) while the player
/// plays on it, the player plays the rumble too ([`RumbleSynth`]) and the
/// motors over HID stay still; otherwise, and over Bluetooth, the motors get
/// it.
pub(super) fn take_rumble(usb_dualsense: bool, asked: (u16, u16)) -> (u16, u16) {
    let plays = usb_dualsense && plays_rumble();
    if usb_dualsense {
        let packed = if plays { u32::from(asked.0) << 16 | u32::from(asked.1) } else { 0 };
        RUMBLE.store(packed, Ordering::Relaxed);
    }
    if plays { (0, 0) } else { asked }
}

/// Whether the player plays on the pad, and so plays its rumble.
fn plays_rumble() -> bool {
    ACTIVE.load(Ordering::Relaxed) && PLAYING.load(Ordering::Relaxed)
}

/// [`take_rumble`] for a pad's HID reader, which learns what the title asks
/// of its pad with every input report. It hands the player a rumble only
/// when that changes: a pad SDL drives gets the title's rumble through SDL,
/// and its reader's still motors must not stop it.
#[derive(Default)]
pub(super) struct ReaderRumble {
    asked: (u16, u16),
}

impl ReaderRumble {
    /// The motor speeds for the pad's next report.
    pub(super) fn motors(&mut self, usb_dualsense: bool, asked: (u16, u16)) -> (u16, u16) {
        if asked != self.asked {
            self.asked = asked;
            return take_rumble(usb_dualsense, asked);
        }
        if usb_dualsense && plays_rumble() { (0, 0) } else { asked }
    }
}

/// The motor speeds the player plays (heavy, light).
fn wanted_rumble() -> (u16, u16) {
    let packed = RUMBLE.load(Ordering::Relaxed);
    ((packed >> 16) as u16, packed as u16)
}

/// The title's rumble as the actuators play it: per motor a sine, the heavy
/// motor's on the left actuator (channel 3) at [`RUMBLE_LOW_HZ`], the light
/// one's on the right (channel 4) at [`RUMBLE_HIGH_HZ`], as strong as its
/// motor runs. A level glides to a change, and the waves run on from one
/// buffer to the next, so nothing clicks.
#[derive(Default)]
pub(super) struct RumbleSynth {
    /// Where each wave is, in cycles.
    phase: [f32; 2],
    /// Each wave's level now.
    level: [f32; 2],
}

impl RumbleSynth {
    /// Whether the rumble is (or is still dying away) to be heard with
    /// `motors`.
    fn sounding(&self, motors: (u16, u16)) -> bool {
        motors != (0, 0) || self.level.iter().any(|&l| l > 1e-4)
    }

    /// Adds the rumble of `motors` to channels 3 and 4 of `out`, an
    /// interleaved buffer of `channels` channels, within full scale.
    fn add(&mut self, motors: (u16, u16), channels: usize, out: &mut [f32]) {
        if channels < 4 {
            return;
        }
        let target = [motors.0, motors.1].map(|m| RUMBLE_FULL * f32::from(m) / 65535.0);
        let glide = 1.0 - (-1.0 / (RUMBLE_GLIDE_S * RATE as f32)).exp();
        let step = [RUMBLE_LOW_HZ, RUMBLE_HIGH_HZ].map(|hz| hz / RATE as f32);
        for frame in out.chunks_exact_mut(channels) {
            for k in 0..2 {
                self.level[k] += (target[k] - self.level[k]) * glide;
                if self.level[k] > 1e-6 {
                    let wave = (self.phase[k] * std::f32::consts::TAU).sin() * self.level[k];
                    frame[2 + k] = (frame[2 + k] + wave).clamp(-1.0, 1.0);
                }
                self.phase[k] = (self.phase[k] + step[k]).fract();
            }
        }
    }
}

/// Whether the pad speaker plays the `Pad` group now.
pub(super) fn speaker_live() -> bool {
    ACTIVE.load(Ordering::Relaxed)
        && PLAYING.load(Ordering::Relaxed)
        && SPEAKER.load(Ordering::Relaxed)
        && PAD_GROUP.load(Ordering::Acquire) != 0
}

/// The route the voice path keeps for route 6: 6 while the pad speaker
/// plays, else 2, the Xbox build's own rewrite.
fn route_six() -> u32 {
    if speaker_live() { 6 } else { 2 }
}

/// Puts [`route_six`] where the rewrite's stub reads it. Called whenever
/// what it depends on may have changed.
fn refresh_route_six() {
    let slot = ROUTE_SLOT.load(Ordering::Acquire);
    if slot != 0 {
        // SAFETY: an aligned u32 in our own page, alive for the process; the
        // title's mixer only reads it.
        unsafe { (*(slot as *const AtomicU32)).store(route_six(), Ordering::Relaxed) };
    }
    let slot = RADIO_SLOT.load(Ordering::Acquire);
    if slot != 0 {
        // SAFETY: as above.
        unsafe { (*(slot as *const AtomicU32)).store(u32::from(radio_on()), Ordering::Relaxed) };
    }
    let on = radio_on();
    if RADIO_WAS_ON.swap(on, Ordering::Relaxed) != on {
        RADIO_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether `emitter` has to restart its radio sound for generation `generation`,
/// noting that it has. Keeps at most 64 emitters (the oldest go first).
fn radio_needs_restart(seen: &mut Vec<(usize, u32)>, emitter: usize, generation: u32) -> bool {
    if generation == 0 {
        return false;
    }
    if let Some(entry) = seen.iter_mut().find(|(e, _)| *e == emitter) {
        if entry.1 == generation {
            return false;
        }
        entry.1 = generation;
        return true;
    }
    if seen.len() >= 64 {
        seen.remove(0);
    }
    seen.push((emitter, generation));
    true
}

/// The emitter's update, ours: restarts its radio sound if the option (or
/// the speaker) changed since it last ran, then runs the title's.
extern "system" fn radio_update(emitter: usize, a: usize, b: usize, c: usize) -> usize {
    let generation = RADIO_GEN.load(Ordering::Relaxed);
    let restart = emitter != 0
        && radio_needs_restart(
            &mut RADIO_SEEN.lock().unwrap_or_else(|e| e.into_inner()),
            emitter,
            generation,
        );
    let base = RADIO_BASE.load(Ordering::Acquire);
    if restart && base != 0 {
        // SAFETY: the title's own handle lookup and stop, called as the
        // emitter's update calls them, on the thread running the update.
        unsafe {
            let sound_of: extern "system" fn(usize) -> usize =
                std::mem::transmute(base + SOUND_OF_HANDLE);
            let stop: extern "system" fn(usize, u8, u32) = std::mem::transmute(base + SOUND_STOP);
            let sound = sound_of(emitter + RADIO_SOUND_B);
            if sound != 0 {
                stop(sound, 1, SOUND_STOP_HASH);
                tracing::info!(
                    emitter = format_args!("{emitter:#x}"),
                    "haptics: police radio restarted on its new route"
                );
            }
        }
    }
    // SAFETY: the trampoline to the title's update (set before the hook).
    let original: extern "system" fn(usize, usize, usize, usize) -> usize =
        unsafe { std::mem::transmute(RADIO_ORIGINAL.load(Ordering::Acquire)) };
    original(emitter, a, b, c)
}

/// Whether the police radio's sound is made on route 6 now.
fn radio_on() -> bool {
    RADIO.load(Ordering::Relaxed) && speaker_live()
}

/// `LARP_DS_POLICE_RADIO` / the F10 row: a default-on switch.
fn parse_radio(raw: &str) -> bool {
    larp_core::switch::on_unless_off_in("LARP_DS_POLICE_RADIO", Some(std::ffi::OsStr::new(raw)))
}

/// Turns the police radio on the pad speaker on or off (F10, at once). The
/// radio's sound takes the new route the next time the title makes it.
pub(super) fn set_police_radio(on: &str) {
    RADIO.store(parse_radio(on), Ordering::Relaxed);
    refresh_route_six();
}

/// The radio stub, at `at`: the store it replaces, then the route store if
/// the u32 at `flag` is set, then a jump to `back`.
fn radio_stub(at: usize, flag: usize, back: usize) -> Option<[u8; 44]> {
    let disp = i32::try_from(flag as i64 - (at + 19) as i64).ok()?;
    let mut c = [0u8; 44];
    // 0: mov word [r12+0x382], ax
    c[0..9].copy_from_slice(&RADIO_GROUP_STORE_BYTES);
    // 9: test dword ptr [rip+flag], 1; 19: je 30
    c[9..11].copy_from_slice(&[0xf7, 0x05]);
    c[11..15].copy_from_slice(&disp.to_le_bytes());
    c[15..19].copy_from_slice(&1u32.to_le_bytes());
    c[19..21].copy_from_slice(&[0x74, 30 - 21]);
    // 21: mov byte [r12+0x394], 6
    c[21..30].copy_from_slice(&RADIO_ROUTE_STORE);
    // 30: jmp [rip+0]; dq back
    c[30..32].copy_from_slice(&[0xff, 0x25]);
    c[36..44].copy_from_slice(&(back as u64).to_le_bytes());
    Some(c)
}

/// Route 6 of the title's route switch, in place of its `return 0`: the
/// `Pad` group while the controller plays it, else 0 as before. Reached by
/// the switch's `jmp` with the caller's return address on the stack, so it
/// returns to the caller as the switch would.
extern "system" fn speaker_route(_engine: usize, _route: u32, _flag: u32) -> i32 {
    if speaker_live() {
        ROUTED.fetch_add(1, Ordering::Relaxed);
        PAD_ID.load(Ordering::Relaxed) as i32
    } else {
        0
    }
}

/// Starts the WASAPI player thread and enables ring capture once (at startup
/// when a PlayStation pad is present or `LARP_DS_HAPTICS=1`, or later when a
/// PlayStation pad connects after launch).
#[cfg(windows)]
fn start_player() {
    if STOPPING.load(Ordering::Acquire) || PLAYER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    *lock() = Some(Ring::new(RING));
    *lock_speaker() = Some(Ring::new(RING));
    ACTIVE.store(true, Ordering::Release);
    if let Err(e) = std::thread::Builder::new()
        .name("larp-haptics".into())
        .spawn(player::run)
    {
        ACTIVE.store(false, Ordering::Release);
        PLAYER_STARTED.store(false, Ordering::Release);
        tracing::warn!(error = %e, "haptics: the player thread did not start");
        return;
    }
    tracing::info!(
        gain_db = format_args!(
            "{:.1}",
            20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10()
        ),
        speaker = SPEAKER.load(Ordering::Relaxed),
        police_radio = RADIO.load(Ordering::Relaxed),
        log = LOG.load(Ordering::Relaxed),
        "haptics: PadHaptics goes to the DualSense's actuators, the Pad group (route 6) to its speaker (LARP_DS_HAPTICS, LARP_DS_SPEAKER, LARP_HAPTICS_GAIN_DB, LARP_DS_SPEAKER_GAIN_DB, LARP_HAPTICS_LOG)"
    );
}

#[cfg(windows)]
static WAKE_SEQ: Mutex<u64> = Mutex::new(0);
#[cfg(windows)]
static WAKE: Condvar = Condvar::new();

#[cfg(windows)]
fn wake_seq() -> u64 {
    *WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn wake_player() {
    let mut seq = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *seq = seq.wrapping_add(1);
    WAKE.notify_all();
}

#[cfg(windows)]
fn wait_for_retry(since_seq: u64, timeout: std::time::Duration) {
    let guard = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = WAKE.wait_timeout_while(guard, timeout, |seq| {
        *seq == since_seq && !STOPPING.load(Ordering::Acquire)
    });
}

/// Called by [`super::playstation`] when a PlayStation pad connects after
/// launch so USB PadHaptics starts automatically even if the pad was asleep or
/// unplugged at startup, and wakes an already-running player thread immediately
/// on USB replug instead of waiting out the 3-second retry sleep.
#[cfg(windows)]
pub(super) fn on_playstation_connected() {
    if HOOKED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
    {
        start_player();
        wake_player();
    }
}

/// Updates the USB actuator gain live in dB (clamped to `-24..=24` dB).
pub(super) fn set_gain_db(db: f32) {
    if let Some(linear) = linear_gain(db) {
        GAIN.store(linear.to_bits(), Ordering::Relaxed);
    }
}

/// Turns the pad speaker on or off, live from the F10 menu (`1` or `0`, as
/// `LARP_DS_SPEAKER`). Off: the speaker's sounds (phone, ...) go to the TV
/// at their next route lookup, as on the Xbox build, and the speaker plays
/// nothing; the police radio, which has no sound off the pad, goes quiet.
pub(super) fn set_speaker(mode: &str) {
    SPEAKER.store(
        larp_core::switch::on_unless_off_in("LARP_DS_SPEAKER", Some(std::ffi::OsStr::new(mode))),
        Ordering::Relaxed,
    );
    refresh_route_six();
}

/// Updates the pad speaker's gain live in dB (clamped to `-24..=24` dB):
/// every sound it plays (phone, police radio, ...).
pub(super) fn set_speaker_gain_db(db: f32) {
    if !db.is_finite() {
        return;
    }
    let linear = 10f32.powf(db.clamp(-24.0, 24.0) / 20.0);
    SPK_GAIN.store(linear.to_bits(), Ordering::Relaxed);
}

/// Whether the PadHaptics mixer hook is installed (so live toggling is available).
#[cfg(windows)]
pub(super) fn is_hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Applies a live USB PadHaptics mode (`"0"`, `"1"`, or `"auto"`) from the F10
/// menu. Returns `true` if applied immediately, or `false` if the mixer hook
/// was disabled at startup (requires restart).
#[cfg(windows)]
pub(super) fn set_live_mode(mode: &str) -> bool {
    if !HOOKED.load(Ordering::Acquire) || STOPPING.load(Ordering::Acquire) {
        return false;
    }
    match parse_haptics_setting(Some(mode)) {
        HapticsSetting::Off => {
            LIVE_DISABLED.store(true, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            clear_rings();
        }
        HapticsSetting::ForceOn => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if PLAYER_STARTED.load(Ordering::Acquire) {
                ACTIVE.store(true, Ordering::Release);
            } else {
                start_player();
            }
        }
        HapticsSetting::Auto => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if super::playstation::present() {
                if PLAYER_STARTED.load(Ordering::Acquire) {
                    ACTIVE.store(true, Ordering::Release);
                } else {
                    start_player();
                }
            } else {
                ACTIVE.store(false, Ordering::Release);
                clear_rings();
            }
        }
    }
    refresh_route_six();
    sync_ps5_layers();
    true
}

/// Stops ring capture and signals the WASAPI player thread to stop on exit.
/// Safe and idempotent when called repeatedly or when haptics was never started.
#[cfg(windows)]
pub(super) fn stop() {
    STOPPING.store(true, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    refresh_route_six();
    sync_ps5_layers();
    clear_rings();
    wake_player();
}

#[cfg(all(windows, test))]
pub(super) fn player_started_for_test() -> bool {
    PLAYER_STARTED.load(Ordering::Acquire)
}

/// Returns the start/stop statics to their fresh-process values, so a test
/// that started the player or captured frames leaves no latch behind:
/// `PLAYER_STARTED` is `start_player`'s once-gate, `LOG` is the cached
/// `LARP_HAPTICS_LOG` switch and `DESCRIBED` its one-shot first-frame
/// latch, and the ring is dropped (not merely cleared as in `stop`) so
/// its frame/drop/peak counters reset too. Hook-install state
/// (`HOOKED`/`IMAGE`/`TRAMPOLINE`) is left alone: there is no unhook path.
#[cfg(all(windows, test))]
pub(super) fn reset_for_test() {
    PLAYER_STARTED.store(false, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    LIVE_DISABLED.store(false, Ordering::Release);
    STOPPING.store(false, Ordering::Release);
    LOG.store(false, Ordering::Release);
    DESCRIBED.store(false, Ordering::Release);
    *lock() = None;
}

/// Puts the hook in front of the mixer's output step and starts the player
/// when enabled (on by default when a PlayStation controller is detected or
/// connects later; `LARP_DS_HAPTICS=0` disables it).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
pub(super) unsafe fn apply_asked(base: usize, size: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
    };
    let setting = parse_haptics_setting(std::env::var("LARP_DS_HAPTICS").ok().as_deref());
    match setting {
        HapticsSetting::Off => {
            tracing::debug!("haptics: disabled by LARP_DS_HAPTICS=0");
            return;
        }
        HapticsSetting::Auto if super::playstation::mode() == super::playstation::Mode::Off => {
            tracing::debug!("haptics: skipped because LARP_DUALSENSE=0");
            return;
        }
        HapticsSetting::Auto | HapticsSetting::ForceOn => {}
    }
    LOG.store(
        super::playstation::env_flag("LARP_HAPTICS_LOG"),
        Ordering::Relaxed,
    );
    if OUTPUT_STEP + OUTPUT_PROLOGUE.len() > size {
        return;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if found != OUTPUT_PROLOGUE {
        tracing::warn!(
            "haptics: not hooked, the mixer's output step is not the expected code (another build?)"
        );
        return;
    }
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    // SAFETY: a fresh page of our own for the trampoline.
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        return;
    }
    // SAFETY: our page: the displaced prologue, then a jump back after it.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), trampoline, OUTPUT_PROLOGUE.len());
        let back = jump(at + OUTPUT_PROLOGUE.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            trampoline.add(OUTPUT_PROLOGUE.len()),
            back.len(),
        );
    }
    GAIN.store(gain_from_env().to_bits(), Ordering::Relaxed);
    SPEAKER.store(larp_core::switch::on_unless_off("LARP_DS_SPEAKER"), Ordering::Relaxed);
    SPK_GAIN.store(speaker_gain_from_env().to_bits(), Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);
    IMAGE.store(base, Ordering::Relaxed);
    let mut patch = [0x90u8; OUTPUT_PROLOGUE.len()];
    patch[..14].copy_from_slice(&jump(
        output_step as unsafe extern "system" fn(usize) -> usize as usize,
    ));
    let mut old = 0;
    // SAFETY: the title's function head (checked above), made writable for the write and put back.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            tracing::warn!("haptics: not hooked, the mixer's code would not become writable");
            TRAMPOLINE.store(0, Ordering::Relaxed);
            free_page(trampoline);
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
    }
    // SAFETY: as above: the mapped image, before the title runs.
    if !unsafe { hook_pad_speaker(base, size) } {
        tracing::warn!(
            "haptics: the pad speaker is not hooked (another build?); its sounds stay on the TV"
        );
    }
    if !larp_core::switch::on_unless_off("LARP_HAPTICS_PS5_LAYERS") {
        tracing::info!("haptics: PS5 haptics layers off (LARP_HAPTICS_PS5_LAYERS)");
    } else if PS5_LAYERS_GATE + PS5_LAYERS_GATE_BYTES.len() <= size
        // SAFETY: inside the mapped image (checked first).
        && unsafe {
            std::slice::from_raw_parts(
                (base + PS5_LAYERS_GATE) as *const u8,
                PS5_LAYERS_GATE_BYTES.len(),
            )
        } == PS5_LAYERS_GATE_BYTES
    {
        PS5_LAYERS_AT.store(base + PS5_LAYERS_GATE, Ordering::Release);
        tracing::info!(
            "haptics: PS5 haptics layers follow the DualSense haptics (global audio variable 0x78271aca = 1 while they play, as on PS5)"
        );
    } else {
        tracing::warn!("haptics: the PS5 haptics layers are not enabled (another build?)");
    }
    HOOKED.store(true, Ordering::Release);
    if setting == HapticsSetting::ForceOn || super::playstation::present() {
        start_player();
    } else {
        tracing::info!(
            "haptics: mixer hook ready in standby (will start automatically when a PlayStation pad connects; LARP_DS_HAPTICS=0 disables)"
        );
    }
}

/// A page of ours within a rel32 reach of the image (below it), for code the
/// image jumps to with 32-bit displacements.
///
/// # Safety
/// `base` is the mapped image's base.
#[cfg(windows)]
unsafe fn alloc_near(base: usize) -> *mut u8 {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };
    const GRANULE: usize = 0x1_0000;
    const REACH: usize = 0x6000_0000;
    let mut at = (base & !(GRANULE - 1)).saturating_sub(GRANULE);
    let lowest = base.saturating_sub(REACH).max(GRANULE);
    while at >= lowest {
        // SAFETY: asks for a fresh page at a free address; fails when taken.
        let page = unsafe {
            VirtualAlloc(
                at as *const _,
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if !page.is_null() {
            return page.cast();
        }
        at -= GRANULE;
    }
    std::ptr::null_mut()
}

/// Gives back a page from [`alloc_near`] or `VirtualAlloc` that nothing uses.
///
/// # Safety
/// `page` is such a page and nothing points at it.
#[cfg(windows)]
unsafe fn free_page(page: *mut u8) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    // SAFETY: per the contract.
    unsafe { VirtualFree(page.cast(), 0, MEM_RELEASE) };
}

/// Writes `bytes` over the image's (code or read-only data) at `at`.
///
/// # Safety
/// `at..at + bytes.len()` is inside the mapped image and nothing runs it yet.
#[cfg(windows)]
unsafe fn write_image(at: usize, bytes: &[u8]) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    let mut old = 0;
    // SAFETY: per the contract; protection put back after the write.
    unsafe {
        if VirtualProtect(
            at as *const _,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as *const _, bytes.len(), old, &mut old);
    }
    true
}

/// Patches the PS5 layers' gate while the DualSense's haptics play, and
/// puts the title's bytes back when they stop (see [`PS5_LAYERS_GATE`]).
/// Writes only on a change; a 2-byte write the title reads as either form.
pub(super) fn sync_ps5_layers() {
    let at = PS5_LAYERS_AT.load(Ordering::Acquire);
    if at == 0 {
        return;
    }
    let want = ACTIVE.load(Ordering::Acquire)
        && PLAYING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire);
    if PS5_LAYERS_PATCHED.load(Ordering::Acquire) == want {
        return;
    }
    let mut on = super::lock(&PS5_LAYERS_ON);
    if *on == want {
        return;
    }
    let bytes = if want {
        &PS5_LAYERS_GATE_PATCH
    } else {
        &PS5_LAYERS_GATE_BYTES
    };
    // SAFETY: the gate checked at install, in the mapped image.
    if unsafe { write_image(at, bytes) } {
        *on = want;
        PS5_LAYERS_PATCHED.store(want, Ordering::Release);
        tracing::info!(
            on = want,
            "haptics: PS5 haptics layers {}",
            if want {
                "on (DualSense haptics playing)"
            } else {
                "off (no DualSense haptics)"
            }
        );
    }
}

/// Sends route 6 to the `Pad` group (see the module header): points
/// `PadHaptics`'s tail call at [`after_pad_haptics`] and route 6's jump table
/// entry at [`speaker_route`], through jumps in a page near the image. Every
/// site is checked first; nothing is written unless all match.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
unsafe fn hook_pad_speaker(base: usize, size: usize) -> bool {
    let entry = |route: usize| ROUTE_TABLE + (route - ROUTE_FIRST) * 4;
    let in_image = |at: usize, len: usize| at + len <= size;
    if !in_image(PAD_HAPTICS_TAIL, 5)
        || !in_image(ROUTE_REWRITE, ROUTE_REWRITE_BYTES.len())
        || !in_image(ROUTE6_BRANCH, ROUTE6_BRANCH_BYTES.len())
        || !in_image(RADIO_GROUP_STORE, RADIO_GROUP_STORE_BYTES.len())
        || !in_image(RADIO_UPDATE, RADIO_UPDATE_PROLOGUE.len())
        || !in_image(SOUND_OF_HANDLE, SOUND_OF_HANDLE_PROLOGUE.len())
        || !in_image(SOUND_STOP, SOUND_STOP_PROLOGUE.len())
        || !in_image(REGISTER_GROUP, REGISTER_GROUP_PROLOGUE.len())
        || !in_image(CREATE_GROUP, CREATE_GROUP_PROLOGUE.len())
        || !in_image(entry(ROUTE_HAPTICS), 4)
    {
        return false;
    }
    // SAFETY: inside the mapped image (checked above).
    let bytes = |at: usize, len: usize| unsafe {
        std::slice::from_raw_parts((base + at) as *const u8, len)
    };
    // SAFETY: as above.
    let table =
        |route: usize| unsafe { std::ptr::read_unaligned((base + entry(route)) as *const i32) };
    let points_at = |route: usize, target: usize| {
        (ROUTE_TABLE as i64 + i64::from(table(route))) == target as i64
    };
    if bytes(PAD_HAPTICS_TAIL, 5) != PAD_HAPTICS_TAIL_BYTES
        || bytes(ROUTE_REWRITE, ROUTE_REWRITE_BYTES.len()) != ROUTE_REWRITE_BYTES
        || bytes(ROUTE6_BRANCH, ROUTE6_BRANCH_BYTES.len()) != ROUTE6_BRANCH_BYTES
        || bytes(RADIO_GROUP_STORE, RADIO_GROUP_STORE_BYTES.len()) != RADIO_GROUP_STORE_BYTES
        || bytes(RADIO_UPDATE, RADIO_UPDATE_PROLOGUE.len()) != RADIO_UPDATE_PROLOGUE
        || bytes(SOUND_OF_HANDLE, SOUND_OF_HANDLE_PROLOGUE.len()) != SOUND_OF_HANDLE_PROLOGUE
        || bytes(SOUND_STOP, SOUND_STOP_PROLOGUE.len()) != SOUND_STOP_PROLOGUE
        || bytes(REGISTER_GROUP, REGISTER_GROUP_PROLOGUE.len()) != REGISTER_GROUP_PROLOGUE
        || bytes(CREATE_GROUP, CREATE_GROUP_PROLOGUE.len()) != CREATE_GROUP_PROLOGUE
        || !points_at(ROUTE_SPEAKER, ROUTE_NONE_TARGET)
        || !points_at(ROUTE_HAPTICS, ROUTE_HAPTICS_TARGET)
    {
        return false;
    }
    // SAFETY: the image's base.
    let page = unsafe { alloc_near(base) };
    if page.is_null() {
        return false;
    }
    let page = page as usize;
    // Two absolute jumps (`jmp [rip+0]; dq target`), 16 bytes apart; then
    // the rewrite's stub (`mov edi, [rip+disp]; jmp [rip+0]; dq next`) and
    // the u32 it loads; then the radio stub's u32 and the stub.
    let tail_stub = page;
    let route_stub = page + 16;
    let rewrite_stub = page + 32;
    let slot = page + 64;
    let radio_flag = page + 72;
    let radio_at = page + 96;
    // Then the update's trampoline (its prologue, then a jump back) and the
    // jump to ours.
    let update_trampoline = page + 160;
    let update_stub = page + 208;
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    let rel = |from: usize, to: usize| i32::try_from(to as i64 - from as i64).ok();
    // Nothing of the image points at the page yet: give it back.
    let give_up = || {
        // SAFETY: our page, unused.
        unsafe { free_page(page as *mut u8) };
        false
    };
    let (Some(tail_rel), Some(route_rel), Some(rewrite_rel), Some(slot_rel)) = (
        rel(base + PAD_HAPTICS_TAIL + 5, tail_stub),
        rel(base + ROUTE_TABLE, route_stub),
        rel(base + ROUTE_REWRITE + 5, rewrite_stub),
        rel(rewrite_stub + 6, slot),
    ) else {
        return give_up();
    };
    let Some(update_rel) = rel(base + RADIO_UPDATE + 5, update_stub) else {
        return give_up();
    };
    let (Some(radio), Some(radio_rel)) = (
        radio_stub(radio_at, radio_flag, base + RADIO_GROUP_STORE_NEXT),
        rel(base + RADIO_GROUP_STORE + 5, radio_at),
    ) else {
        return give_up();
    };
    // SAFETY: our page, sized for both jumps.
    unsafe {
        let after =
            jump(after_pad_haptics as unsafe extern "system" fn(usize, usize) -> usize as usize);
        std::ptr::copy_nonoverlapping(after.as_ptr(), tail_stub as *mut u8, after.len());
        let route = jump(speaker_route as extern "system" fn(usize, u32, u32) -> i32 as usize);
        std::ptr::copy_nonoverlapping(route.as_ptr(), route_stub as *mut u8, route.len());
        let mut load = [0x8b, 0x3d, 0, 0, 0, 0];
        load[2..].copy_from_slice(&slot_rel.to_le_bytes());
        std::ptr::copy_nonoverlapping(load.as_ptr(), rewrite_stub as *mut u8, load.len());
        let on = jump(base + ROUTE_REWRITE_NEXT);
        std::ptr::copy_nonoverlapping(on.as_ptr(), (rewrite_stub + 6) as *mut u8, on.len());
        (*(slot as *const AtomicU32)).store(2, Ordering::Relaxed);
        std::ptr::copy_nonoverlapping(radio.as_ptr(), radio_at as *mut u8, radio.len());
        (*(radio_flag as *const AtomicU32)).store(0, Ordering::Relaxed);
        let prologue = RADIO_UPDATE_PROLOGUE;
        std::ptr::copy_nonoverlapping(
            prologue.as_ptr(),
            update_trampoline as *mut u8,
            prologue.len(),
        );
        let back = jump(base + RADIO_UPDATE + prologue.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            (update_trampoline + prologue.len()) as *mut u8,
            back.len(),
        );
        let ours =
            jump(radio_update as extern "system" fn(usize, usize, usize, usize) -> usize as usize);
        std::ptr::copy_nonoverlapping(ours.as_ptr(), update_stub as *mut u8, ours.len());
    }
    ROUTE_SLOT.store(slot, Ordering::Release);
    RADIO_SLOT.store(radio_flag, Ordering::Release);
    RADIO_ORIGINAL.store(update_trampoline, Ordering::Release);
    RADIO_BASE.store(base, Ordering::Release);
    let mut update_jump = [0xe9, 0, 0, 0, 0];
    update_jump[1..].copy_from_slice(&update_rel.to_le_bytes());
    RADIO.store(
        larp_core::switch::on_unless_off("LARP_DS_POLICE_RADIO"),
        Ordering::Relaxed,
    );
    // `jmp stub` and a 4-byte `nop` over the 9-byte store.
    let mut radio_jump = [0xe9, 0, 0, 0, 0, 0x0f, 0x1f, 0x40, 0x00];
    radio_jump[1..5].copy_from_slice(&radio_rel.to_le_bytes());
    let mut tail = [0xe9, 0, 0, 0, 0];
    tail[1..].copy_from_slice(&tail_rel.to_le_bytes());
    // SAFETY: sites checked above, in the mapped image, before the title runs.
    let mut rewrite = [0xe9, 0, 0, 0, 0];
    rewrite[1..].copy_from_slice(&rewrite_rel.to_le_bytes());
    // SAFETY: as above.
    unsafe {
        write_image(base + PAD_HAPTICS_TAIL, &tail)
            && write_image(base + entry(ROUTE_SPEAKER), &route_rel.to_le_bytes())
            && write_image(base + ROUTE6_BRANCH, &NOP6)
            && write_image(base + ROUTE_REWRITE, &rewrite)
            && write_image(base + RADIO_GROUP_STORE, &radio_jump)
            && write_image(base + RADIO_UPDATE, &update_jump)
    }
}

/// Plays the ring on the controller's audio endpoint.
#[cfg(windows)]
mod player {
    use super::{
        BACKLOG, GAIN, LOG, PLAYING, RATE, ROUTED, SPEAKER, SPK_GAIN, STOPPING, clear_rings,
        interleave, lock, lock_speaker,
    };
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    /// `PKEY_Device_FriendlyName`.
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    /// Buffer asked of WASAPI and how full we keep it (100 ns units / frames).
    const BUFFER_HNS: i64 = 400_000;
    const TARGET_FRAMES: u32 = RATE / 1000 * 25;
    /// `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM on this thread of ours.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: no COM; not played");
            return;
        }
        let mut announced = false;
        while !STOPPING.load(Ordering::Acquire) {
            let before_probe = super::wake_seq();
            // SAFETY: COM calls with parameters built here.
            match unsafe { find() } {
                Ok(Some((device, name))) => {
                    announced = false;
                    // SAFETY: as above.
                    if let Err(e) = unsafe { play(&device, &name) } {
                        if !STOPPING.load(Ordering::Acquire) {
                            tracing::warn!(error = %e, "haptics: playback stopped; looking for the controller again");
                        }
                    }
                }
                Ok(None) if !announced => {
                    tracing::warn!(
                        "haptics: no 4-channel DualSense audio endpoint (connect it by USB); looking again every few seconds"
                    );
                    announced = true;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "haptics: could not list audio endpoints"),
            }
            clear_rings();
            if STOPPING.load(Ordering::Acquire) {
                break;
            }
            super::wait_for_retry(before_probe, Duration::from_secs(3));
        }
    }

    /// Whether an endpoint name is the controller's.
    pub(super) fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    /// Picks the first matching DualSense candidate whose probed channel count
    /// is 4, skipping non-DualSense endpoints and any candidate whose probe
    /// fails (e.g. a stale or asleep Bluetooth "Wireless Controller" endpoint).
    pub(super) fn select_endpoint<D, E, I, F>(
        candidates: I,
        mut probe_channels: F,
    ) -> Option<(D, String)>
    where
        I: IntoIterator<Item = (D, String)>,
        F: FnMut(&D, &str) -> Result<u16, E>,
        E: std::fmt::Display,
    {
        for (device, name) in candidates {
            if !is_dualsense(&name) {
                continue;
            }
            match probe_channels(&device, &name) {
                Ok(4) => return Some((device, name)),
                Ok(channels) => {
                    tracing::debug!(
                        name,
                        channels,
                        "haptics: skipping non-4-channel controller endpoint"
                    );
                }
                Err(error) => {
                    tracing::debug!(name, %error, "haptics: skipping unavailable controller endpoint");
                }
            }
        }
        None
    }

    /// The controller's endpoint: a render endpoint by its name, with 4 channels.
    unsafe fn find() -> windows::core::Result<Option<(IMMDevice, String)>> {
        // SAFETY: COM calls with parameters built here; the property and the
        // mix format are read, then freed.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = list.GetCount()?;
            let mut candidates = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(device) = list.Item(i) else {
                    continue;
                };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                    continue;
                };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else {
                    continue;
                };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                candidates.push((device, name));
            }
            Ok(select_endpoint(candidates, |device, _| {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = client.GetMixFormat()?;
                if format.is_null() {
                    return Ok(0);
                }
                let channels = (*format).nChannels;
                CoTaskMemFree(Some(format as *const _));
                Ok::<u16, windows::core::Error>(channels)
            }))
        }
    }

    unsafe fn play(device: &IMMDevice, name: &str) -> windows::core::Result<()> {
        // SAFETY: COM calls with parameters built here; the render buffer is
        // written only between `GetBuffer` and `ReleaseBuffer`.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            if format.is_null() {
                tracing::warn!(
                    name,
                    "haptics: controller returned null mix format; retrying"
                );
                return Ok(());
            }
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    // WAVEFORMATEXTENSIBLE: SubFormat after the 18-byte header and 6 more bytes.
                    let sub = (format as *const u8)
                        .add(24)
                        .cast::<GUID>()
                        .read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let result =
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            result?;
            if !(float && bits == 32 || !float && bits == 16) {
                tracing::warn!(
                    bits,
                    float,
                    "haptics: the controller's mix format is not 32-bit float or 16-bit; not played"
                );
                return Ok(());
            }
            if rate != RATE {
                tracing::warn!(
                    rate,
                    "haptics: the controller's rate is not 48 kHz; haptics will play off pitch"
                );
            }
            let size = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            /// Route 6 goes back to the TV when playback ends, however it ends.
            struct Playing;
            impl Drop for Playing {
                fn drop(&mut self) {
                    PLAYING.store(false, Ordering::Release);
                    super::refresh_route_six();
                    super::sync_ps5_layers();
                }
            }
            PLAYING.store(true, Ordering::Release);
            super::refresh_route_six();
            let _playing = Playing;
            tracing::info!(
                name,
                channels,
                rate,
                bits,
                buffer = size,
                speaker = SPEAKER.load(Ordering::Relaxed),
                "haptics: playing on the controller: PadHaptics on channels 3 and 4, the Pad group (speaker) on 1 and 2"
            );
            let target = TARGET_FRAMES.min(size);
            let mut frames = vec![[0f32; 2]; size as usize];
            let mut spoken = vec![[0f32; 2]; size as usize];
            let mut mixed = vec![0f32; size as usize * channels];
            let mut logged = Instant::now();
            let mut rumble = super::RumbleSynth::default();
            let (mut played, mut starved) = (0u64, 0u64);
            // Event edges for LARP_HAPTICS_LOG: the submix split into events,
            // so the log says which in-game moments drive the pad speaker.
            let level_db = std::env::var("LARP_HAPTICS_LEVEL_DB")
                .ok()
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(-60.0);
            let level_thresh = 10f32.powf(level_db / 20.0);
            let mut edge_logged = Instant::now();
            let mut win_peak = 0f32;
            let mut event = false;
            let mut event_since = Instant::now();
            let mut quiet = 0u32;
            while !STOPPING.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(3));
                // Live toggles (F10) change who gets route 6, and whether
                // the PS5's haptics layers play.
                super::refresh_route_six();
                super::sync_ps5_layers();
                if STOPPING.load(Ordering::Acquire) {
                    break;
                }
                let padding = client.GetCurrentPadding()?;
                if padding >= target {
                    continue;
                }
                let want = (target - padding) as usize;
                let reset =
                    LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5);
                // Each ring on its own: a group the title skips (nothing to
                // play) leaves its ring empty, and its channels play silence.
                let take = |ring: &mut Option<super::Ring>, out: &mut [[f32; 2]]| {
                    let ring = ring.as_mut()?;
                    ring.trim(BACKLOG);
                    let got = ring.pop_into(out);
                    let stats = (ring.frames, ring.dropped, ring.peak);
                    if reset {
                        ring.frames = 0;
                        ring.dropped = 0;
                        ring.peak = 0.0;
                    }
                    Some((got, stats))
                };
                let Some((got_haptics, stats)) = take(&mut lock(), &mut frames[..want]) else {
                    return Ok(());
                };
                let (got_speaker, speaker_stats) =
                    take(&mut lock_speaker(), &mut spoken[..want]).unwrap_or((0, (0, 0, 0.0)));
                // The title's rumble plays on as long as it runs, haptics or not.
                let motors = super::wanted_rumble();
                let got = if rumble.sounding(motors) { want } else { got_haptics.max(got_speaker) };
                if LOG.load(Ordering::Relaxed) {
                    if got_speaker > 0 {
                        let mut peak = 0f32;
                        for &[l, r] in &spoken[..got_speaker] {
                            peak = peak.max(l.abs()).max(r.abs());
                        }
                        win_peak = win_peak.max(peak);
                    }
                    if edge_logged.elapsed() >= Duration::from_millis(500) {
                        let secs = edge_logged.elapsed().as_secs_f32();
                        let peak = std::mem::replace(&mut win_peak, 0f32);
                        edge_logged = Instant::now();
                        if peak >= level_thresh {
                            let peak_db = 20.0 * peak.log10();
                            if !event {
                                event = true;
                                event_since = Instant::now();
                                tracing::info!(peak_db, "haptics: pad speaker sound started");
                            }
                            quiet = 0;
                            tracing::info!(peak_db, window_s = secs, "haptics: pad speaker level");
                        } else if event {
                            quiet += 1;
                            if quiet >= 2 {
                                tracing::info!(
                                    duration_s = event_since.elapsed().as_secs_f32(),
                                    "haptics: pad speaker sound ended"
                                );
                                event = false;
                                quiet = 0;
                            }
                        }
                    }
                }
                // Nothing to play: let the endpoint run dry (it plays silence)
                // rather than add latency ahead of the next haptic sound.
                if got > 0 {
                    let data = render.GetBuffer(got as u32)?;
                    let gain = f32::from_bits(GAIN.load(Ordering::Relaxed));
                    let speaker = if SPEAKER.load(Ordering::Relaxed) {
                        f32::from_bits(SPK_GAIN.load(Ordering::Relaxed))
                    } else {
                        0.0
                    };
                    let out = &mut mixed[..got * channels];
                    interleave(
                        &frames[..got_haptics],
                        &spoken[..got_speaker],
                        gain,
                        speaker,
                        channels,
                        out,
                    );
                    rumble.add(motors, channels, out);
                    if float {
                        std::ptr::copy_nonoverlapping(out.as_ptr(), data.cast::<f32>(), out.len());
                    } else {
                        let data = std::slice::from_raw_parts_mut(data.cast::<i16>(), out.len());
                        for (d, &s) in data.iter_mut().zip(out.iter()) {
                            *d = (s * 32767.0) as i16;
                        }
                    }
                    render.ReleaseBuffer(got as u32, 0)?;
                    played += got as u64;
                } else if padding == 0 {
                    starved += 1;
                }
                if LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5) {
                    let secs = logged.elapsed().as_secs_f32();
                    tracing::info!(
                        mixer_frames_per_s = stats.0 as f32 / secs,
                        dropped = stats.1,
                        peak_db = 20.0 * stats.2.max(1e-9).log10(),
                        gain_db = 20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10(),
                        peak_after_gain_db = 20.0 * stats.2.max(1e-9).log10()
                            + 20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10(),
                        speaker_frames_per_s = speaker_stats.0 as f32 / secs,
                        speaker_peak_db = 20.0 * speaker_stats.2.max(1e-9).log10(),
                        route6_lookups = ROUTED.swap(0, Ordering::Relaxed),
                        rumble_heavy = motors.0,
                        rumble_light = motors.1,
                        played_per_s = played as f32 / secs,
                        starved,
                        "haptics: levels"
                    );
                    logged = Instant::now();
                    played = 0;
                    starved = 0;
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }
}

/// Hooks the mixer when `LARP_DS_HAPTICS` is on (default on when a PlayStation
/// controller is detected; `0` disables), once, in the main image.
#[cfg(windows)]
pub(super) fn install() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(base) = crate::runtime::main_image() else {
        return;
    };
    // SAFETY: called while the HLE modules are set up, before the title runs.
    unsafe { apply_asked(base, crate::runtime::image_size(base)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over USB, while the player plays on the pad, the title's rumble is
    /// played by it (the motors over HID stay still); otherwise, or over
    /// Bluetooth, the motors get it as before.
    #[test]
    fn rumble_goes_to_the_player_while_it_plays_on_the_pad() {
        let _route = ROUTE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACTIVE.store(true, Ordering::Relaxed);
        PLAYING.store(true, Ordering::Relaxed);
        assert_eq!(take_rumble(true, (0x8000, 0x4000)), (0, 0));
        assert_eq!(wanted_rumble(), (0x8000, 0x4000));
        assert_eq!(take_rumble(false, (0x1000, 0)), (0x1000, 0), "Bluetooth keeps the motors");
        assert_eq!(wanted_rumble(), (0x8000, 0x4000), "a Bluetooth pad's rumble isn't played");
        PLAYING.store(false, Ordering::Relaxed);
        assert_eq!(take_rumble(true, (0x2000, 0)), (0x2000, 0), "no player: the motors");
        assert_eq!(wanted_rumble(), (0, 0), "and the player plays none");
        ACTIVE.store(false, Ordering::Relaxed);
    }

    fn zero_crossings(samples: impl Iterator<Item = f32>) -> usize {
        let mut last = 0f32;
        let mut n = 0;
        for s in samples {
            if (last < 0.0 && s >= 0.0) || (last > 0.0 && s <= 0.0) {
                n += 1;
            }
            if s != 0.0 {
                last = s;
            }
        }
        n
    }

    /// The heavy motor shakes the left actuator at a low frequency, the
    /// light one the right actuator at a higher one, each as strong as its
    /// motor; the level glides to a change rather than click.
    #[test]
    fn the_rumble_is_played_as_a_wave_per_motor() {
        let mut synth = RumbleSynth::default();
        let channels = 4;
        let mut out = vec![0f32; RATE as usize * channels];
        synth.add(LEVELS_FULL_LOW, channels, &mut out);
        let left = || out.chunks_exact(channels).map(|f| f[2]);
        let right = out.chunks_exact(channels).map(|f| f[3]);
        assert!(right.clone().all(|s| s == 0.0), "the light motor is still");
        assert!(out[2].abs() < 0.05, "the level glides in");
        let crossings = zero_crossings(left());
        let want = 2 * RUMBLE_LOW_HZ as usize;
        assert!(crossings.abs_diff(want) <= 2, "{crossings} crossings, want {want}");
        let peak = left().skip(RATE as usize / 2).fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - RUMBLE_FULL).abs() < 0.01, "peak {peak}");
        assert!(!out.chunks_exact(channels).any(|f| f[0] != 0.0 || f[1] != 0.0), "speaker untouched");
        // The light motor at half: the right actuator, faster, half as strong.
        let mut synth = RumbleSynth::default();
        let mut out = vec![0f32; RATE as usize * channels];
        synth.add((0, 0x8000), channels, &mut out);
        let right: Vec<f32> = out.chunks_exact(channels).map(|f| f[3]).collect();
        let crossings = zero_crossings(right.iter().copied());
        assert!(crossings.abs_diff(2 * RUMBLE_HIGH_HZ as usize) <= 2, "{crossings}");
        let peak = right[RATE as usize / 2..].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - RUMBLE_FULL * 0.5).abs() < 0.01, "peak {peak}");
    }

    /// A wave in two calls is the wave in one: no click between buffers.
    #[test]
    fn the_rumble_wave_runs_on_between_buffers() {
        let (mut one, mut two) = (RumbleSynth::default(), RumbleSynth::default());
        let mut whole = vec![0f32; 2000 * 4];
        one.add(LEVELS_FULL_LOW, 4, &mut whole);
        let mut parts = vec![0f32; 2000 * 4];
        let (a, b) = parts.split_at_mut(777 * 4);
        two.add(LEVELS_FULL_LOW, 4, a);
        two.add(LEVELS_FULL_LOW, 4, b);
        for (x, y) in whole.iter().zip(&parts) {
            assert!((x - y).abs() < 1e-4);
        }
    }

    /// The rumble adds to the haptics sound already there, within full scale,
    /// and dies away when the motors stop.
    #[test]
    fn the_rumble_mixes_with_the_haptics_and_stops() {
        let mut synth = RumbleSynth::default();
        let mut out = vec![0.9f32; RATE as usize * 4];
        synth.add(LEVELS_FULL_LOW, 4, &mut out);
        assert!(out.iter().all(|s| (-1.0..=1.0).contains(s)));
        assert!(out.chunks_exact(4).any(|f| f[2] == 1.0), "clipped, not wrapped");
        assert!(synth.sounding(LEVELS_FULL_LOW));
        let mut out = vec![0f32; RATE as usize / 10 * 4];
        synth.add((0, 0), 4, &mut out);
        assert!(out[out.len() - 4 + 2].abs() < 1e-3, "faded out");
        assert!(!synth.sounding((0, 0)));
    }

    const LEVELS_FULL_LOW: (u16, u16) = (0xFFFF, 0);

    /// The HID reader of a pad SDL drives keeps seeing still motors (SDL
    /// gets the title's rumble): it hands the player a rumble only when what
    /// the title asks of it changes, so the rumble SDL handed over stays.
    #[test]
    fn a_reader_with_still_motors_leaves_the_rumble_sdl_handed_over() {
        let _route = ROUTE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACTIVE.store(true, Ordering::Relaxed);
        PLAYING.store(true, Ordering::Relaxed);
        let mut reader = ReaderRumble::default();
        assert_eq!(take_rumble(true, (0x9000, 0)), (0, 0), "SDL's rumble");
        for _ in 0..3 {
            assert_eq!(reader.motors(true, (0, 0)), (0, 0));
        }
        assert_eq!(wanted_rumble(), (0x9000, 0), "still there");
        // The title asks the reader's own pad: it takes over.
        assert_eq!(reader.motors(true, (0x1000, 0x2000)), (0, 0));
        assert_eq!(wanted_rumble(), (0x1000, 0x2000));
        // The player stops: the reader's motors get the rumble back.
        PLAYING.store(false, Ordering::Relaxed);
        assert_eq!(reader.motors(true, (0x1000, 0x2000)), (0x1000, 0x2000));
        ACTIVE.store(false, Ordering::Relaxed);
        RUMBLE.store(0, Ordering::Relaxed);
    }

    /// The route tests set the same globals: one at a time.
    static ROUTE_STATE: Mutex<()> = Mutex::new(());

    #[test]
    fn ring_keeps_order_and_drops_oldest() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        r.push(&[4.0, 5.0], &[-4.0, -5.0]);
        assert_eq!(r.dropped, 1);
        assert_eq!(r.frames, 2);
        assert_eq!(r.peak, 5.0);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(
            out[..4],
            [[2.0, -2.0], [3.0, -3.0], [4.0, -4.0], [5.0, -5.0]]
        );
        assert_eq!(r.pop_into(&mut out), 0);
        r.push(&[1.0, 2.0, 3.0], &[0.0; 3]);
        r.trim(1);
        assert_eq!(r.pop_into(&mut out), 1);
        assert_eq!(out[0], [3.0, 0.0]);
    }

    #[test]
    fn ring_push_crosses_the_wrap_in_runs_without_losing_order() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[1.0, 2.0, 3.0]);
        // Six samples into four slots: the oldest two are evicted, in runs,
        // and the rest keeps its order across the wrap.
        r.push(&[4.0, 5.0, 6.0], &[4.0, 5.0, 6.0]);
        assert_eq!(r.dropped, 2);
        assert_eq!(r.peak, 6.0);
        let mut out = [[0.0; 2]; 4];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(out, [[3.0, 3.0], [4.0, 4.0], [5.0, 5.0], [6.0, 6.0]]);
    }

    #[test]
    fn ring_pop_spans_the_wrap_in_two_copies() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0, 4.0], &[0.0; 4]);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(r.pop_into(&mut out[..3]), 3);
        // The write position now sits one slot before the ring's end: the
        // next pop reads the last slot, then wraps to the start.
        r.push(&[5.0, 6.0], &[0.0; 2]);
        assert_eq!(r.pop_into(&mut out), 3);
        assert_eq!(out[..3], [[4.0, 0.0], [5.0, 0.0], [6.0, 0.0]]);
    }

    #[test]
    fn ring_push_takes_the_shorter_side_and_counts_one_frame() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[1.0, 2.0]);
        assert_eq!(r.frames, 1);
        let mut out = [[0.0; 2]; 4];
        assert_eq!(r.pop_into(&mut out), 2);
        assert_eq!(out[..2], [[1.0, 1.0], [2.0, 2.0]]);
    }

    #[test]
    fn ring_push_and_pop_match_the_per_sample_model_across_wraps() {
        // The per-sample push and pop this replaced, kept here as the model
        // the run-based copies must agree with.
        struct Model {
            data: Vec<[f32; 2]>,
            start: usize,
            len: usize,
            dropped: u64,
            peak: f32,
        }
        impl Model {
            fn push(&mut self, left: &[f32], right: &[f32]) {
                let cap = self.data.len();
                for (&l, &r) in left.iter().zip(right) {
                    if self.len == cap {
                        self.start = (self.start + 1) % cap;
                        self.len -= 1;
                        self.dropped += 1;
                    }
                    self.data[(self.start + self.len) % cap] = [l, r];
                    self.len += 1;
                    self.peak = self.peak.max(l.abs()).max(r.abs());
                }
            }
            fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
                let n = out.len().min(self.len);
                let cap = self.data.len();
                for (i, o) in out[..n].iter_mut().enumerate() {
                    *o = self.data[(self.start + i) % cap];
                }
                self.start = (self.start + n) % cap;
                self.len -= n;
                n
            }
        }

        let cap = 7;
        let mut ring = Ring::new(cap);
        let mut model = Model { data: vec![[0.0; 2]; cap], start: 0, len: 0, dropped: 0, peak: 0.0 };
        let mut state = 0x1234_5678u32;
        let next = |state: &mut u32| {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (*state >> 16) as usize
        };

        let mut sample = 0.0f32;
        for _ in 0..300 {
            match next(&mut state) % 3 {
                0 => {
                    let n = next(&mut state) % 10;
                    let (left, right): (Vec<f32>, Vec<f32>) = (0..n)
                        .map(|_| {
                            sample += 1.0;
                            (sample, -sample)
                        })
                        .unzip();
                    ring.push(&left, &right);
                    model.push(&left, &right);
                }
                1 => {
                    let mut a = [[0.0; 2]; 8];
                    let mut b = [[0.0; 2]; 8];
                    let n = next(&mut state) % 8;
                    let got_ring = ring.pop_into(&mut a[..n]);
                    let got_model = model.pop_into(&mut b[..n]);
                    assert_eq!(got_ring, got_model);
                    assert_eq!(a[..got_ring], b[..got_model]);
                    // Put what was popped back, so the contents stay
                    // comparable through the run.
                    ring.push(
                        &a[..got_ring].iter().map(|f| f[0]).collect::<Vec<_>>(),
                        &a[..got_ring].iter().map(|f| f[1]).collect::<Vec<_>>(),
                    );
                    model.push(
                        &b[..got_model].iter().map(|f| f[0]).collect::<Vec<_>>(),
                        &b[..got_model].iter().map(|f| f[1]).collect::<Vec<_>>(),
                    );
                }
                _ => {
                    let max = next(&mut state) % cap;
                    ring.trim(max);
                    if model.len > max {
                        let extra = model.len - max;
                        model.start = (model.start + extra) % cap;
                        model.len = max;
                        model.dropped += extra as u64;
                    }
                }
            }
            assert_eq!(ring.len, model.len, "len after step {}", ring.frames);
            assert_eq!(ring.start, model.start, "start after step {}", ring.frames);
            assert_eq!(ring.dropped, model.dropped, "dropped after step {}", ring.frames);
            assert_eq!(ring.peak, model.peak, "peak after step {}", ring.frames);
        }
    }

    #[test]
    fn interleaves_on_channels_3_and_4() {
        let mut out = [9.0f32; 8];
        interleave(&[[0.1, -0.2], [0.5, 0.9]], &[], 2.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.2, -0.4, 0.0, 0.0, 1.0, 1.0]);
        // Fewer than 4 channels: nothing is played.
        let mut out = [9.0f32; 4];
        interleave(
            &[[0.1, 0.2], [0.3, 0.4]],
            &[[0.1, 0.2]],
            1.0,
            1.0,
            2,
            &mut out,
        );
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn speaker_plays_its_own_group_on_channels_1_and_2() {
        // The speaker's frames, not the haptics', go to channels 1 and 2.
        let mut out = [9.0f32; 8];
        interleave(
            &[[0.1, -0.2], [0.5, 0.9]],
            &[[0.25, 0.25]],
            1.0,
            2.0,
            4,
            &mut out,
        );
        assert_eq!(out, [0.5, 0.5, 0.1, -0.2, 0.0, 0.0, 0.5, 0.9]);
        // Speaker only: the actuators stay still.
        let mut out = [9.0f32; 8];
        interleave(&[], &[[0.3, 0.3], [-0.6, -0.6]], 8.0, 1.0, 4, &mut out);
        assert_eq!(out, [0.3, 0.3, 0.0, 0.0, -0.6, -0.6, 0.0, 0.0]);
        // A zero speaker gain keeps the speaker silent.
        let mut out = [9.0f32; 4];
        interleave(&[], &[[0.3, 0.3]], 1.0, 0.0, 4, &mut out);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn route_table_entries_are_the_build_s() {
        // Route 6's entry is the fifth (the table starts at route 2), route
        // 7's the sixth; the register list holds 18 groups.
        assert_eq!(ROUTE_TABLE + (ROUTE_SPEAKER - ROUTE_FIRST) * 4, 0x674_f480);
        assert_eq!(ROUTE_TABLE + (ROUTE_HAPTICS - ROUTE_FIRST) * 4, 0x674_f484);
        assert_eq!(REGISTERED_MAX, 18);
        // The tail call's rel32 lands on register_group.
        let rel = i32::from_le_bytes(PAD_HAPTICS_TAIL_BYTES[1..].try_into().unwrap());
        assert_eq!(
            (PAD_HAPTICS_TAIL as i64 + 5 + i64::from(rel)) as usize,
            REGISTER_GROUP
        );
        // The rewrite's jump (after `mov edi, 2`) goes on to the lookup.
        let rel = i32::from_le_bytes(ROUTE_REWRITE_BYTES[6..].try_into().unwrap());
        assert_eq!(
            (ROUTE_REWRITE as i64 + 10 + i64::from(rel)) as usize,
            ROUTE_REWRITE_NEXT
        );
        // The route 6 branch is a `je` (rel32) to its own block, 0x144de6fbc.
        let rel = i32::from_le_bytes(ROUTE6_BRANCH_BYTES[2..].try_into().unwrap());
        assert_eq!(
            (ROUTE6_BRANCH as i64 + 6 + i64::from(rel)) as usize,
            0x4de_6fbc
        );
        assert_eq!(NOP6.len(), ROUTE6_BRANCH_BYTES.len());
    }

    #[test]
    fn police_radio_setting_parses() {
        assert!(parse_radio(""));
        assert!(parse_radio("1"));
        assert!(parse_radio(" on "));
        assert!(!parse_radio("0"));
        assert!(!parse_radio(" Off"));
        assert!(!parse_radio("false"));
    }

    #[test]
    fn radio_stub_is_laid_out_as_written() {
        let (at, flag, back) = (0x1_0000_0060usize, 0x1_0000_0048usize, 0x1_40b9_a3c6usize);
        let c = radio_stub(at, flag, back).unwrap();
        // The store it replaces, first.
        assert_eq!(c[..9], RADIO_GROUP_STORE_BYTES);
        // The test reads the flag.
        let disp = i32::from_le_bytes(c[11..15].try_into().unwrap()) as i64;
        assert_eq!(at as i64 + 19 + disp, flag as i64);
        // `je` skips exactly the route store, to the jump back.
        assert_eq!((c[19], 21 + c[20] as usize), (0x74, 30));
        assert_eq!(
            c[21..30],
            [0x41, 0xc6, 0x84, 0x24, 0x94, 0x03, 0x00, 0x00, 6]
        );
        assert_eq!(c[30..36], [0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(
            u64::from_le_bytes(c[36..44].try_into().unwrap()),
            back as u64
        );
        // The title goes on at `mov rax, [rsi+0x20]`, right after the store.
        assert_eq!(RADIO_GROUP_STORE_NEXT, 0xb9_a3c6);
        assert!(radio_stub(0x1_0000_0000, 0x4_0000_0000, back).is_none());
    }

    #[test]
    fn speaker_gain_from_the_environment_is_clamped_like_the_f10_row() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(speaker_gain_from_text(None), 1.0), "unset: unity");
        assert!(close(speaker_gain_from_text(Some("junk")), 1.0));
        assert!(close(speaker_gain_from_text(Some(" -6 ")), 10f32.powf(-6.0 / 20.0)));
        assert!(close(speaker_gain_from_text(Some("40")), 10f32.powf(6.0 / 20.0)), "clamped to +6");
        assert!(close(speaker_gain_from_text(Some("-90")), 10f32.powf(-24.0 / 20.0)), "clamped to -24");
        assert!(close(speaker_gain_from_text(Some("inf")), 1.0), "not finite: unity");
    }

    #[test]
    fn live_speaker_gain_is_linear_and_clamped() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let gain = || f32::from_bits(SPK_GAIN.load(Ordering::Relaxed));
        set_speaker_gain_db(-6.0);
        assert!((gain() - 0.501).abs() < 0.001);
        set_speaker_gain_db(f32::NAN);
        assert!((gain() - 0.501).abs() < 0.001, "ignored");
        set_speaker_gain_db(100.0);
        assert!((gain() - 15.85).abs() < 0.01, "clamped to +24 dB");
        set_speaker_gain_db(0.0);
        assert_eq!(gain(), 1.0);
    }

    #[test]
    fn pulling_the_pad_out_sends_its_sounds_back_and_plugging_it_in_brings_them() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        RADIO.store(true, Ordering::Relaxed);
        SPEAKER.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Release);
        // Playing on the pad (the player's guard sets this and refreshes).
        PLAYING.store(true, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        // Pulled out: the endpoint fails, the player's guard drops.
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        PLAYING.store(false, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (2, 0, false)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "a playing radio stops"
        );
        // Plugged in again: the player finds the endpoint and plays.
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        PLAYING.store(true, Ordering::Release);
        refresh_route_six();
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "the radio comes back"
        );
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        refresh_route_six();
    }

    #[test]
    fn turning_the_speaker_off_sends_route_six_to_the_tv() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        RADIO.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Release);
        PLAYING.store(true, Ordering::Release);
        set_speaker("1");
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (6, 23, true)
        );
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        set_speaker("0");
        assert_eq!(
            (route_six(), speaker_route(0, 6, 0), radio_on()),
            (2, 0, false)
        );
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "the radio restarts, silent"
        );
        set_speaker("1");
        assert_eq!(route_six(), 6);
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
        refresh_route_six();
    }

    #[test]
    fn each_emitter_restarts_once_per_change() {
        let mut seen = Vec::new();
        assert!(
            !radio_needs_restart(&mut seen, 0x10, 0),
            "nothing changed yet"
        );
        assert!(radio_needs_restart(&mut seen, 0x10, 1));
        assert!(!radio_needs_restart(&mut seen, 0x10, 1));
        assert!(radio_needs_restart(&mut seen, 0x20, 1));
        assert!(radio_needs_restart(&mut seen, 0x10, 2));
        assert!(!radio_needs_restart(&mut seen, 0x10, 2));
        for e in 0..100 {
            radio_needs_restart(&mut seen, 0x1000 + e, 2);
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn police_radio_only_while_the_speaker_plays() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        RADIO.store(true, Ordering::Relaxed);
        PAD_GROUP.store(0x1000, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        SPEAKER.store(true, Ordering::Relaxed);
        PLAYING.store(false, Ordering::Release);
        assert!(!radio_on());
        PLAYING.store(true, Ordering::Release);
        assert!(radio_on());
        refresh_route_six();
        let generation = RADIO_GEN.load(Ordering::Relaxed);
        set_police_radio("0");
        assert!(!radio_on());
        assert_ne!(
            RADIO_GEN.load(Ordering::Relaxed),
            generation,
            "a change restarts the radio"
        );
        set_police_radio("1");
        assert!(radio_on());
        PLAYING.store(false, Ordering::Release);
        PAD_GROUP.store(0, Ordering::Release);
        ACTIVE.store(false, Ordering::Release);
    }

    #[test]
    fn route_six_stays_on_the_tv_unless_the_speaker_plays() {
        let _one = ROUTE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        PAD_GROUP.store(0, Ordering::Release);
        PLAYING.store(true, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "no Pad group yet");
        PAD_GROUP.store(0x1000, Ordering::Release);
        PAD_ID.store(23, Ordering::Relaxed);
        assert_eq!(speaker_route(0, 6, 0), 23);
        assert_eq!(route_six(), 6, "the voice path keeps route 6");
        PLAYING.store(false, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "no endpoint playing");
        assert_eq!(route_six(), 2, "the Xbox build's own rewrite");
        PLAYING.store(true, Ordering::Release);
        SPEAKER.store(false, Ordering::Relaxed);
        assert_eq!(speaker_route(0, 6, 0), 0, "LARP_DS_SPEAKER=0");
        SPEAKER.store(true, Ordering::Relaxed);
        ACTIVE.store(false, Ordering::Release);
        assert_eq!(speaker_route(0, 6, 0), 0, "haptics off");
        PAD_GROUP.store(0, Ordering::Release);
        PLAYING.store(false, Ordering::Release);
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_names() {
        assert!(player::is_dualsense(
            "Speakers (DualSense Wireless Controller)"
        ));
        assert!(player::is_dualsense("Speakers (Wireless Controller)"));
        assert!(!player::is_dualsense("Speakers (Realtek(R) Audio)"));
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_selection_skips_failing_and_stereo_endpoints_to_reach_usb_4ch() {
        let candidates = vec![
            (0u32, "Speakers (Realtek(R) Audio)".to_owned()),
            (1u32, "Speakers (Wireless Controller)".to_owned()),
            (2u32, "Headset (Wireless Controller)".to_owned()),
            (3u32, "Speakers (DualSense Wireless Controller)".to_owned()),
        ];
        let picked = player::select_endpoint(candidates, |&id, _| match id {
            1 => Err("AUDCLNT_E_DEVICE_INVALIDATED"),
            2 => Ok(2),
            3 => Ok(4),
            other => panic!("non-DualSense endpoint {other} should not be probed"),
        });
        assert_eq!(
            picked,
            Some((3u32, "Speakers (DualSense Wireless Controller)".to_owned()))
        );

        // When every matching candidate fails or is non-4-channel, returns None cleanly.
        let none = player::select_endpoint(
            vec![
                (10u32, "Speakers (Wireless Controller)".to_owned()),
                (11u32, "Headset (DualSense Wireless Controller)".to_owned()),
            ],
            |&id, _| if id == 10 { Err("unavailable") } else { Ok(2) },
        );
        assert_eq!(none, None);
    }

    #[cfg(windows)]
    #[test]
    fn wake_player_interrupts_reconnect_wait_promptly() {
        use std::time::{Duration, Instant};

        let seq = wake_seq();
        let waker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            wake_player();
        });
        // Long enough that a busy machine can't be taken for a wait that ran out.
        let timeout = Duration::from_secs(60);
        let started = Instant::now();
        wait_for_retry(seq, timeout);
        assert!(
            started.elapsed() < timeout,
            "retry wait should wake promptly on USB reconnect or shutdown"
        );
        waker.join().unwrap();
    }

    #[test]
    fn haptics_env_parser_trims_whitespace() {
        assert_eq!(parse_haptics_setting(None), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("   ")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("0")), HapticsSetting::Off);
        // Windows cmd `set LARP_DS_HAPTICS=0 && ...` leaves a trailing space.
        assert_eq!(parse_haptics_setting(Some("0 ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some(" off ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("FALSE")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("1")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some("1 ")), HapticsSetting::ForceOn);
        assert_eq!(
            parse_haptics_setting(Some(" true ")),
            HapticsSetting::ForceOn
        );
    }

    #[test]
    fn live_gain_updates_linear_scale_and_clamps() {
        set_gain_db(0.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.0).abs() < 1e-5);
        set_gain_db(6.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.995_262).abs() < 1e-4);
        set_gain_db(100.0);
        let max_scale = 10f32.powf(24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - max_scale).abs() < 1e-4);
        set_gain_db(-100.0);
        let min_scale = 10f32.powf(-24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
        set_gain_db(f32::NAN);
        set_gain_db(f32::INFINITY);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
    }

    #[test]
    fn the_start_gain_is_clamped_like_the_live_one() {
        let db = |db: f32| 10f32.powf(db / 20.0);
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(gain_from_text(Some("40")), db(24.0)));
        assert!(close(gain_from_text(Some("-100")), db(-24.0)));
        assert!(close(gain_from_text(Some(" 8 ")), db(8.0)));
        assert!(close(gain_from_text(Some("0")), 1.0));
        for junk in [None, Some(""), Some("x"), Some("NaN"), Some("inf")] {
            assert!(close(gain_from_text(junk), db(DEFAULT_GAIN_DB)), "{junk:?}");
        }
    }

    // No seam runs start_player without spawning the real WASAPI player
    // thread (which enumerates audio endpoints and retries until STOPPING),
    // so this drives the statics its start/stop/capture paths mutate
    // directly, like live_gain_updates_linear_scale_and_clamps drives GAIN.
    #[cfg(windows)]
    #[test]
    fn reset_for_test_clears_the_player_latch_log_latches_and_ring() {
        PLAYER_STARTED.store(true, Ordering::Release);
        ACTIVE.store(true, Ordering::Release);
        LIVE_DISABLED.store(true, Ordering::Release);
        STOPPING.store(true, Ordering::Release);
        LOG.store(true, Ordering::Release);
        DESCRIBED.store(true, Ordering::Release);
        *lock() = Some(Ring::new(4));
        lock().as_mut().unwrap().push(&[1.0], &[2.0]);

        reset_for_test();

        assert!(!player_started_for_test());
        assert!(!ACTIVE.load(Ordering::Acquire));
        assert!(!LIVE_DISABLED.load(Ordering::Acquire));
        assert!(!STOPPING.load(Ordering::Acquire));
        assert!(!LOG.load(Ordering::Acquire));
        assert!(!DESCRIBED.load(Ordering::Acquire));
        assert!(lock().is_none(), "the ring must return to its fresh None");
        // start_player's once-gate swaps PLAYER_STARTED and early-returns
        // when it was already true; after a reset it must admit a start.
        assert!(!PLAYER_STARTED.swap(true, Ordering::AcqRel));
        reset_for_test();
    }
}
