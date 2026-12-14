//! Direct 1:1 mouse camera (`LARP_MOUSE_CAMERA=direct`, default on when MnK is
//! active), for build 1.0.2.1 (RVAs from the preferred base `0x140000000`). Set
//! `LARP_MOUSE_CAMERA=stick` (or `0`/`off`) to restore emulated right-stick
//! camera control (`gameinput::mouse`).
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook.rs`, GPL-3.0,
//! TrustNo1, git.gtahub.st/trustno1/Darner): the look hook and the radial
//! wheel check.
//!
//! Hooks `look_pull` (`0x140e4e3d0`), the one consumer that fills the
//! `LookInputBlock` `(dHeading, dPitch)` radian deltas for both of the
//! title's look cameras. When it returns, the raw mouse motion since the last
//! call, times the sensitivity and the title's own zoom scale (`[block +
//! 0x30]`, `[block + 0x34]`), is added to the deltas `[block + 0x00]`
//! (heading) and `[block + 0x04]` (pitch): no stick, no dead zone, no
//! smoothing, no acceleration. While the weapon / radio wheel is open, or
//! the title has not asked for the camera lately (menus, the map), the mouse
//! goes to the right stick as before. Nothing is hooked unless the hook's
//! prologue matches that build's bytes.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use larp_loader::callhook::{self, Regs};

use crate::modules::gameinput::mouse;

const PREFERRED: usize = 0x1_4000_0000;
const LOOK_PULL: usize = 0x00e4_e3d0;
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];

const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

/// The weapon / equipment / radio wheel.
const HUD_QUICK_SELECT: u32 = crate::namehash::joaat("hud_quick_select");
const HUD_PAUSE_MENU: u32 = crate::namehash::joaat("pause_menu");
const HUD_SHOP_MENU: u32 = crate::namehash::joaat("shop_menu");

/// Radians per mouse count at `sensitivity = 1.0` (Darner's default).
const DEFAULT_CAMERA_SENS: f32 = 0.0015;
/// The camera counts as live while the title asked for it this recently.
const LIVE_US: u64 = 100_000;
/// A second look camera that asks within this time gets the same motion.
const BLEND_US: u64 = 1_500;
/// Maximum age of the cached radial-wheel hint before falling back to a live HUD check.
const RADIAL_HINT_MAX_AGE_US: u64 = 50_000;

/// The mapped title image once its build-1.0.2.1 prologue matched (0: not matched).
/// Populated whenever MnK is enabled so HUD/wheel queries work under both
/// `LARP_MOUSE_CAMERA=direct` and `LARP_MOUSE_CAMERA=stick`.
static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
/// The image, once the look hook is in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
static AFTER: AtomicUsize = AtomicUsize::new(0);
/// Cached radial-wheel flag refreshed on the 8 ms poll so `look_returned` avoids
/// walking the HUD table on the camera thread.
static RADIAL_WHEEL_CACHED: AtomicBool = AtomicBool::new(false);
static RADIAL_WHEEL_CACHED_US: AtomicU64 = AtomicU64::new(0);
/// Mouse counts not yet given to the camera (when `LARP_MOUSE_CAMERA_EVEN` is off).
static CAM_DX: AtomicI32 = AtomicI32::new(0);
static CAM_DY: AtomicI32 = AtomicI32::new(0);
/// When the title last asked for the camera (µs since [`START`]; 0: never).
static LAST_LOOK_US: AtomicU64 = AtomicU64::new(0);
/// `(block, when, dx, dy)` of the last hand-out, for the second camera.
///
/// Lock order: acquire before [`EVEN`] in [`take_motion`] and [`reset_motion`]; callers must not
/// take `BLEND_LATCH` while holding `EVEN`.
static BLEND_LATCH: Mutex<(usize, u64, f32, f32)> = Mutex::new((0, 0, 0.0, 0.0));
/// The thread that last dispatched the captured window's raw input ([`thread_key`]; 0: none yet):
/// only its message pump dates the motion.
static INPUT_THREAD: AtomicUsize = AtomicUsize::new(0);

/// A value of this thread's own, not 0.
fn thread_key() -> usize {
    thread_local! {
        static KEY: u8 = const { 0 };
    }
    KEY.with(|key| std::ptr::from_ref(key) as usize)
}

/// The thread that dispatches the captured window's raw input found its message queue empty
/// (`PeekMessageA` returned nothing): the motion its messages brought since the pump before is
/// dated by this moment. The motion and its date change together, under the lock the camera's
/// ask takes, so an ask never sees one without the other.
pub fn pump_done() {
    if !even_on() {
        return;
    }
    if BASE.load(Ordering::Relaxed) != 0 && INPUT_THREAD.load(Ordering::Relaxed) == thread_key() {
        EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(now_us());
    }
}
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn parse_direct_camera(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => true,
        Some(v) if v.is_empty() => true,
        Some(v) => !matches!(v.as_str(), "0" | "off" | "false" | "no" | "stick" | "emulated"),
    }
}

/// Direct 1:1 mouse camera is on by default when mouse and keyboard are active,
/// unless opted out via `LARP_MOUSE_CAMERA=stick|0|off|false|emulated`.
static WANTED: LazyLock<bool> = LazyLock::new(|| {
    mouse::mnk_enabled() && parse_direct_camera(std::env::var("LARP_MOUSE_CAMERA").ok().as_deref())
});
/// Radians per count at `sensitivity = 1.0` (`LARP_MOUSE_CAMERA_SENS`).
static CAMERA_SENS: LazyLock<f32> = LazyLock::new(|| {
    std::env::var("LARP_MOUSE_CAMERA_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && (0.00005..=0.05).contains(v))
        .unwrap_or(DEFAULT_CAMERA_SENS)
});

thread_local! {
    /// Calls of `look_pull` under way on this thread: `(real_ret, block)`.
    static LOOK_CALLS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

/// The mapped image's size, from its headers.
fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image keeps its headers: `e_lfanew` at 0x3c, and the
    // 64-bit optional header's `SizeOfImage` at NT headers + 0x50.
    unsafe {
        let nt = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((nt + 0x50) as *const u32).read_unaligned() as usize
    }
}

fn bytes(base: usize, rva: usize, n: usize) -> Vec<u8> {
    if rva.saturating_add(n) > image_size(base) {
        return Vec::new();
    }
    // SAFETY: inside the mapped image, whose headers gave its size.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }.to_vec()
}

/// Whether the direct 1:1 mouse camera hook is installed (`LARP_MOUSE_CAMERA=direct`).
pub fn active() -> bool {
    BASE.load(Ordering::Acquire) != 0
}

/// Whether the experimental even hand-out clock (`LARP_MOUSE_CAMERA_EVEN`) is enabled.
pub(crate) fn even_enabled() -> bool {
    even_on()
}

/// Whether the direct 1:1 mouse camera hook is installed and the even hand-out clock is enabled.
pub(crate) fn active_even() -> bool {
    BASE.load(Ordering::Relaxed) != 0 && even_enabled()
}

/// Refreshes the cached radial-wheel state from the 8 ms input poll thread.
pub fn refresh_radial_wheel_cache() -> bool {
    let open = is_radial_wheel_active();
    RADIAL_WHEEL_CACHED.store(open, Ordering::Relaxed);
    RADIAL_WHEEL_CACHED_US.store(now_us(), Ordering::Release);
    open
}

fn cached_radial_wheel_active() -> bool {
    let last = RADIAL_WHEEL_CACHED_US.load(Ordering::Acquire);
    if last != 0 && now_us().saturating_sub(last) <= RADIAL_HINT_MAX_AGE_US {
        RADIAL_WHEEL_CACHED.load(Ordering::Relaxed)
    } else {
        is_radial_wheel_active()
    }
}

/// Raw mouse motion (counts), from `WM_INPUT` while the mouse is captured.
pub fn add_motion(dx: i32, dy: i32) {
    if BASE.load(Ordering::Relaxed) != 0 {
        if even_on() {
            INPUT_THREAD.store(thread_key(), Ordering::Relaxed);
            EVEN.lock().unwrap_or_else(|e| e.into_inner()).add(dx, dy);
        } else {
            CAM_DX.fetch_add(dx, Ordering::Relaxed);
            CAM_DY.fetch_add(dy, Ordering::Relaxed);
        }
    }
}

/// Drops motion not yet given to the camera (the mouse was let go), invalidating the blend
/// latch so a second look block cannot reuse pre-reset motion. When the even clock is on,
/// clears [`EVEN`] inside [`BLEND_LATCH`] so nothing from before it is left queued or pending.
pub fn clear_motion() {
    reset_motion(None);
}

/// Whether the mouse turns the camera directly now: the hook is in, the
/// title asked for the camera lately, and no weapon / radio wheel is open.
/// Otherwise the mouse goes to the right stick.
pub fn camera_live() -> bool {
    if BASE.load(Ordering::Relaxed) == 0 || mouse::right_stick_mouse_active() {
        return false;
    }
    let last = LAST_LOOK_US.load(Ordering::Relaxed);
    last != 0 && now_us().saturating_sub(last) < LIVE_US && !cached_radial_wheel_active()
}

/// How strongly the even hand-out's clock is pulled to where it should be, per ask.
const EVEN_PULL: f64 = 0.125;
/// How fast the even hand-out's delay shrinks again, in ask intervals per ask.
const EVEN_DELAY_DECAY: f64 = 0.02;
/// An ask interval this many times the smoothed one is a hitch, not the asks' pace.
const EVEN_LONG: f64 = 1.75;
/// Behind its place by this many ask intervals, the hand-out catches up at once.
const EVEN_BEHIND: f64 = 0.75;

/// The mouse motion not yet given to the camera, and its even hand-out
/// (`LARP_MOUSE_CAMERA_EVEN`; off unless enabled).
///
/// Mouse reports reach us when the thread that owns the window pumps its messages: the
/// title's, once a frame, and not the thread that asks for the camera. Handing an ask all the
/// motion since the last ask therefore hands it the mouse time between two pumps, and the
/// pump's place in the frame is not fixed. Measured under vkd3d-proton with a steady hand
/// simulated on the title's real pump and ask times (a 30 ms frame): the mouse time handed to an
/// ask changed by 1 ms from one ask to the next at the median and 3 ms at the 95th percentile;
/// with deferred command-list translation (`LARP_DEFER_LISTS=1`) the pump moved from 19 ms
/// before the ask to 25-29 ms and wandered, the change became 2.5 and 8 ms standing and 28 and
/// 62 ms in play, where the pump fell on either side of the ask: a third of the asks were
/// handed nothing and the next ones two frames' motion, so the camera turned in jerks while
/// the world, which moves by the title's own time step, stayed smooth.
///
/// So the motion is kept with the time it arrived in. What a message brings waits (`pending`)
/// until the pump that dispatched it has emptied the queue ([`Even::pump`]); it is then dated
/// between the pump before and this one, taken as coming evenly in between. An ask is handed the
/// motion up to a moment that runs one smoothed ask interval further each ask and is held behind
/// the ask by as much as a pump has lately been behind its ask at most, so that it is always a
/// moment whose motion is known. The camera then turns by one ask interval of mouse time each
/// ask whatever the pump does, about 3 ms later than before. An ask that falls in the middle
/// of a pump sees neither that pump's date nor its motion.
///
/// Without a pump to date it by the motion is handed out whole, as before: `PeekMessageA` is
/// not how the title pumps, the switch is off, no pump came for [`LIVE_US`], or motion that was
/// already waiting at one ask has still not been dated at the next (`waiting`: messages are
/// dispatched and no pump ends), from then on until a pump ends again. So what a message brought
/// waits one ask interval at most.
///
/// A hitch (an ask much later than the pace) is handed all the motion dated, as before, and one
/// with far more motion known than handed out all up to its place; neither moves the delay: the
/// camera is not left behind the hand after it.
#[derive(Clone, Default)]
struct Even {
    /// Motion that messages brought and no finished pump has dated yet (counts).
    pending: (i32, i32),
    /// Motion by when it arrived: `(from, to, dx, dy)`, microseconds and counts.
    lumps: VecDeque<(f64, f64, f32, f32)>,
    /// When a pump last emptied the queue (0: never seen): the motion up to it is in `lumps`.
    pumped: u64,
    /// The last ask (0: none yet).
    last_ask: u64,
    /// The mouse time handed out so far; never past `pumped`.
    tau: f64,
    /// The asks' interval, smoothed.
    step: f64,
    /// How far behind the ask the hand-out runs.
    delay: f64,
    /// Motion was waiting for its pump at the last ask and no pump has ended since.
    waiting: bool,
}

impl Even {
    /// A message brought motion.
    fn add(&mut self, dx: i32, dy: i32) {
        self.pending = (self.pending.0.saturating_add(dx), self.pending.1.saturating_add(dy));
    }

    /// The pump at `now` emptied the queue: what its messages brought came since the pump before.
    /// Motion gathered while the camera was not asked for (menus, the map) is dropped.
    fn pump(&mut self, now: u64) {
        let now = now.max(self.pumped + 1);
        let (dx, dy) = std::mem::take(&mut self.pending);
        if self.last_ask == 0 || now.saturating_sub(self.last_ask) >= LIVE_US {
            self.lumps.clear();
        } else if (dx, dy) != (0, 0) {
            let to = now as f64;
            // A pump after a silence dates its motion over a few asks at most.
            let from = (self.pumped as f64).max(to - 4.0 * self.step).min(to - 1.0);
            self.lumps.push_back((from, to, dx as f32, dy as f32));
        }
        self.pumped = now;
        self.waiting = false;
    }

    /// Drops the motion not yet handed out.
    fn clear(&mut self) {
        self.pending = (0, 0);
        self.lumps.clear();
    }

    /// An ask at `now` with the mouse let go or redirected: no motion is kept, and the camera
    /// counts as asked for, so the first ask back is handed what came since.
    fn rest(&mut self, now: u64) {
        self.clear();
        self.last_ask = now;
    }

    /// All the motion not yet handed out.
    fn whole(&mut self) -> (f32, f32) {
        let (x, y) = std::mem::take(&mut self.pending);
        let (mut x, mut y) = (x as f32, y as f32);
        for (from, to, dx, dy) in self.lumps.drain(..) {
            let share = ((to - from.max(self.tau)) / (to - from)).clamp(0.0, 1.0) as f32;
            x += dx * share;
            y += dy * share;
        }
        (x, y)
    }

    /// The motion for the ask at `now` (microseconds). Motion gathered while the camera was not
    /// asked for (menus, the map) is dropped, so the view does not jump afterwards.
    fn take(&mut self, now: u64) -> (f32, f32) {
        if self.last_ask == 0 || now.saturating_sub(self.last_ask) >= LIVE_US {
            let tau = self.pumped.min(now) as f64;
            *self = Even { pumped: self.pumped, last_ask: now, tau, step: self.step, ..Default::default() };
            return (0.0, 0.0);
        }
        let interval = now.saturating_sub(self.last_ask) as f64;
        // A frame that took much longer than the ones before it (a hitch) is not the asks' pace.
        let long = self.step != 0.0 && interval > EVEN_LONG * self.step;
        self.step = if self.step == 0.0 {
            interval
        } else {
            self.step + (interval.min(EVEN_LONG * self.step) - self.step) / 8.0
        };
        self.last_ask = now;
        if self.pumped == 0 || now.saturating_sub(self.pumped) >= LIVE_US || self.waiting {
            return self.whole();
        }
        let pumped = self.pumped.min(now);
        // The delay follows how far a pump is behind its ask in the usual run of frames (at most
        // a pump that slipped behind the ask before: under two intervals), not a hitch: that
        // would leave the camera behind the hand for seconds after it.
        let decayed = self.delay - self.step * EVEN_DELAY_DECAY;
        self.delay = if long { decayed.max(0.0) } else { ((now - pumped) as f64).min(2.0 * self.step).max(decayed) };
        let target = now as f64 - self.delay;
        let ahead = self.tau + self.step;
        let mut tau = ahead + (target - ahead) * EVEN_PULL;
        if long {
            // A hitch: all the motion a pump has dated, as a frame that long turns the camera.
            tau = pumped as f64;
        } else if target - ahead > EVEN_BEHIND * self.step || (target - tau).abs() > 4.0 * self.step {
            // Far behind its place (the frame after a hitch, whose pump brings the hitch's
            // motion): up to its place at once.
            tau = target;
        }
        let tau = tau.min(pumped as f64).max(self.tau);
        let (mut x, mut y) = (0.0, 0.0);
        for &(from, to, dx, dy) in &self.lumps {
            let (a, b) = (from.max(self.tau), to.min(tau));
            if b > a {
                let share = ((b - a) / (to - from)) as f32;
                x += dx * share;
                y += dy * share;
            }
        }
        while self.lumps.front().is_some_and(|lump| lump.1 <= tau) {
            self.lumps.pop_front();
        }
        self.tau = tau;
        // What is waiting now may belong to a pump under way (it ends in a moment and dates it);
        // still waiting at the next ask, it is handed out whole there.
        self.waiting = self.pending != (0, 0);
        (x, y)
    }
}

/// Whether the even hand-out is enabled (`LARP_MOUSE_CAMERA_EVEN`, parsed via `larp_core::switch::on`).
///
/// Experimental, off by default: applies only when the title pumps via `PeekMessageA`; unset or off
/// hands each ask all motion since the last ask. Promote or remove once a same-build, same-scene
/// native Windows A/B measures per-read mouse time, pump/read timing, fallback rate, and frame time.
fn even_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        let on = larp_core::switch::on("LARP_MOUSE_CAMERA_EVEN");
        tracing::info!(
            on,
            "mouse camera: motion is handed out on an even clock (LARP_MOUSE_CAMERA_EVEN)"
        );
        on
    });
    *ON
}

/// Lock order: acquire inside [`BLEND_LATCH`] when both are held (see [`take_motion`] and
/// [`reset_motion`]); callers must not acquire [`BLEND_LATCH`] while holding `EVEN`.
static EVEN: LazyLock<Mutex<Even>> = LazyLock::new(|| Mutex::new(Even::default()));

/// The motion for the ask at `now`; repeated for the second camera that asks within [`BLEND_US`].
/// Motion gathered while the camera was not asked for (menus, the map) is dropped, so the view
/// does not jump afterwards.
fn take_motion_at(block: usize, now: u64) -> (f32, f32) {
    let even = even_on();
    let last = if even {
        LAST_LOOK_US.store(now, Ordering::Relaxed);
        0
    } else {
        LAST_LOOK_US.swap(now, Ordering::Relaxed)
    };
    let mut latch = BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block != last_block && last_block != 0 && now.saturating_sub(last_us) < BLEND_US {
        return (last_dx, last_dy);
    }
    let (dx, dy) = if even {
        EVEN.lock().unwrap_or_else(|e| e.into_inner()).take(now)
    } else {
        // AcqRel: drains accumulated atomic counts across input and camera threads.
        let dx = CAM_DX.swap(0, Ordering::AcqRel);
        let dy = CAM_DY.swap(0, Ordering::AcqRel);
        if last == 0 || now.saturating_sub(last) >= LIVE_US {
            (0.0, 0.0)
        } else {
            (dx as f32, dy as f32)
        }
    };
    *latch = (block, now, dx, dy);
    (dx, dy)
}

fn take_motion(block: usize) -> (f32, f32) {
    take_motion_at(block, now_us())
}

/// Drops queued/pending motion and invalidates [`BLEND_LATCH`]; when `rest_at` is `Some(now)`,
/// also keeps `last_ask` / `LAST_LOOK_US` fresh so returning to direct look stays live.
fn reset_motion(rest_at: Option<u64>) {
    // Lock order: acquire `BLEND_LATCH` before `EVEN`, matching `take_motion_at`.
    let mut latch = BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
    *latch = (0, 0, 0.0, 0.0);
    if even_on() {
        let mut even = EVEN.lock().unwrap_or_else(|e| e.into_inner());
        match rest_at {
            Some(now) => even.rest(now),
            None => even.clear(),
        }
    } else {
        CAM_DX.store(0, Ordering::Relaxed);
        CAM_DY.store(0, Ordering::Relaxed);
    }
    if let Some(now) = rest_at {
        LAST_LOOK_US.store(now, Ordering::Relaxed);
    }
}

/// Discards accumulated motion while the camera is active but temporarily not turning (pointer
/// uncaptured, radial wheel, or right-stick redirection), invalidating the blend latch and
/// keeping `last_ask` fresh for return.
fn rest_motion(now: u64) {
    reset_motion(Some(now));
}

unsafe extern "C" fn look_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let block = regs.rcx;
    if !ptr_ok(block) {
        return;
    }
    LOOK_CALLS.with(|c| c.borrow_mut().push((regs.ret, block)));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn look_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, block)) = LOOK_CALLS.with(|c| c.borrow_mut().pop()) else {
        crate::hook_return_lost("the mouse look hook (mousehook)");
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    if !mouse::mouse_captured() {
        rest_motion(now_us());
        return;
    }
    if cached_radial_wheel_active() || mouse::right_stick_mouse_active() {
        // Keep `LAST_LOOK_US` (and `Even::last_ask`) fresh while the title is actively
        // calling `look_pull` so releasing Alt / drag / radial wheel hands back directly
        // to `camera_live()` and the next ask keeps its motion without a 1-poll fallback
        // into `smooth_mouse_stick`.
        rest_motion(now_us());
        return;
    }
    let (dx, dy) = take_motion(block as usize);
    if dx == 0.0 && dy == 0.0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let base = BASE.load(Ordering::Relaxed);
        let sens = *CAMERA_SENS * mouse::camera_look_sensitivity();
        let invert_y = mouse::look_invert_y();
        // SAFETY: `block` is the live `LookInputBlock` whose callee just
        // filled `+0x00..+0x38`; `base + ENGINE_TIME_MS` lies inside mapped `.data`.
        unsafe {
            let zoom_x = (block as *const u8).add(0x30).cast::<f32>().read_unaligned();
            let zoom_y = (block as *const u8).add(0x34).cast::<f32>().read_unaligned();
            let sx = if zoom_x.is_finite() && (0.02..=2.0).contains(&zoom_x) { zoom_x } else { 1.0 };
            let sy = if zoom_y.is_finite() && (0.02..=2.0).contains(&zoom_y) { zoom_y } else { 1.0 };
            // Z up, right handed: the mouse right (+dx) turns clockwise
            // (-heading), the mouse up (-dy) raises the pitch.
            let dh = -dx * sens * sx;
            let dp = if invert_y { dy } else { -dy } * sens * sy;
            let heading_ptr = (block as *mut u8).cast::<f32>();
            let pitch_ptr = (block as *mut u8).add(0x04).cast::<f32>();
            let cur_h = heading_ptr.read_unaligned();
            let cur_p = pitch_ptr.read_unaligned();
            heading_ptr.write_unaligned(if cur_h.is_finite() { cur_h + dh } else { dh });
            pitch_ptr.write_unaligned(if cur_p.is_finite() { cur_p + dp } else { dp });
            // The block's "looked lately" fields, as a stick that moved.
            let now_ms = ((base + ENGINE_TIME_MS) as *const u32).read_unaligned();
            (block as *mut u8).add(0x8c).cast::<f32>().write_unaligned(1.0);
            (block as *mut u8).add(0x90).cast::<u32>().write_unaligned(now_ms);
            (block as *mut u8).add(0x94).write(1);
        }
    });
}

/// Whether the HUD component `hash` is shown, from the HUD manager's sorted
/// table (`count` entries at `entries`).
unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> bool {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        // SAFETY: the caller checked `entries` points at a table of `count` entries.
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                // SAFETY: each pointer is checked before it is read through.
                unsafe {
                    let comp = ((entry + 8) as *const u64).read_unaligned();
                    if !ptr_ok(comp) {
                        return false;
                    }
                    let vtbl = (comp as *const u64).read_unaligned();
                    if !ptr_ok(vtbl)
                        || ((vtbl + 0x28) as *const u64).read_unaligned()
                            != (base + HUD_STD_STATE_VFN) as u64
                    {
                        return false;
                    }
                    if ((comp + 0x3a) as *const u8).read() != 2
                        || ((comp + 0x38) as *const u16).read_unaligned() != 0
                    {
                        return false;
                    }
                    let vis = ((comp + 0x34) as *const u32).read_unaligned();
                    return (vis & 2) != 0 || (vis & 1) == 0;
                }
            }
        }
    }
    false
}

/// The HUD table, when it is there: `(entries, count)`.
unsafe fn hud_table(base: usize) -> Option<(u64, usize)> {
    // SAFETY: `base + UI_HUD_MGR` lies in the known build's `.data`; the
    // manager is checked before it is read through.
    unsafe {
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if !ptr_ok(mgr) {
            return None;
        }
        let entries = ((mgr + 0x20) as *const u64).read_unaligned();
        let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
        ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
    }
}

/// Returns the verified build-1.0.2.1 title image base for read-only HUD queries,
/// independent of whether the direct look hook (`BASE`) is installed.
fn hud_query_base() -> usize {
    IMAGE_BASE.load(Ordering::Acquire)
}

/// Whether the title shows its weapon / equipment / radio wheel
/// (`hud_quick_select`), and no pause or shop menu.
pub fn is_radial_wheel_active() -> bool {
    let base = hud_query_base();
    if base == 0 {
        return false;
    }
    // SAFETY: `IMAGE_BASE` is set only for the known build; the RVAs lie in its `.data`.
    unsafe {
        if *((base + UI_FRONTEND_ACTIVE) as *const u8) != 0
            || *((base + USER_PAUSE) as *const u8) != 0
            || *((base + MENU_PAUSE) as *const u8) != 0
            || *((base + SYS_PAUSE) as *const u8) != 0
            || ((base + LOCAL_PLAYER) as *const u64).read_unaligned() == 0
        {
            return false;
        }
        if let Some((entries, count)) = hud_table(base) {
            if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU)
                || hud_comp_visible(base, entries, count, HUD_SHOP_MENU)
            {
                return false;
            }
            return hud_comp_visible(base, entries, count, HUD_QUICK_SELECT);
        }
    }
    false
}

/// Places the look hook when `LARP_MOUSE_CAMERA=direct` and the image is
/// build 1.0.2.1 (its hook's prologue matches).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(base: usize) {
    if !mouse::mnk_enabled() {
        return;
    }
    let found = bytes(base, LOOK_PULL, LOOK_PULL_PROLOGUE.len());
    if found != LOOK_PULL_PROLOGUE {
        if *WANTED {
            tracing::warn!(
                ?found,
                "mouse camera: the title's look function differs (another build?): the mouse stays on the right stick"
            );
        }
        return;
    }
    IMAGE_BASE.store(base, Ordering::Release);
    if !*WANTED {
        return;
    }
    let stub = match callhook::after_stub(look_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "mouse camera: no direct camera (after_stub failed)");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the 8-byte prologue again.
    match unsafe { callhook::hook_entry(base + LOOK_PULL, &LOOK_PULL_PROLOGUE, look_entered) } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", PREFERRED + LOOK_PULL),
            radians_per_count = *CAMERA_SENS,
            "mouse camera: direct 1:1 camera hook installed (LARP_MOUSE_CAMERA=direct)"
        ),
        Err(e) => {
            BASE.store(0, Ordering::Release);
            tracing::warn!(error = %e, "mouse camera: hook not placed; the mouse stays on the right stick");
        }
    }
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    tests::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn swap_base_for_test(base: usize) -> usize {
    // AcqRel: publishes test hook base changes to concurrent worker threads.
    BASE.swap(base, Ordering::AcqRel)
}

#[cfg(test)]
pub(crate) fn lock_even_for_test() -> impl Drop {
    EVEN.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn even_pending_and_pumped_for_test() -> ((i32, i32), u64) {
    let even = EVEN.lock().unwrap_or_else(|e| e.into_inner());
    (even.pending, even.pumped)
}

#[cfg(test)]
pub(crate) fn swap_input_thread_for_test(key: usize) -> usize {
    INPUT_THREAD.swap(key, Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn reset_even_for_test() {
    *EVEN.lock().unwrap_or_else(|e| e.into_inner()) = Even::default();
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use super::{BASE, Even, IMAGE_BASE, LIVE_US, active, camera_live, hud_query_base, parse_direct_camera};

    pub(super) static TEST_STATE_LOCK: Mutex<()> = Mutex::new(());

    /// The HUD names hash to the values the title's HUD manager keys by.
    #[test]
    fn hud_names_hash_to_the_titles_keys() {
        assert_eq!(super::HUD_QUICK_SELECT, 0x2c79_0e9c);
        assert_eq!(super::HUD_PAUSE_MENU, 0x01c4_6ad2);
        assert_eq!(super::HUD_SHOP_MENU, 0x4ce0_2008);
    }

    #[test]
    fn direct_camera_defaults_on_with_stick_opt_out() {
        assert!(parse_direct_camera(None));
        assert!(parse_direct_camera(Some("")));
        assert!(parse_direct_camera(Some("direct")));
        assert!(parse_direct_camera(Some("1")));
        assert!(parse_direct_camera(Some("native")));
        assert!(!parse_direct_camera(Some("stick")));
        assert!(!parse_direct_camera(Some("emulated")));
        assert!(!parse_direct_camera(Some("0")));
        assert!(!parse_direct_camera(Some("off")));
        assert!(!parse_direct_camera(Some("false")));
        assert!(!parse_direct_camera(Some(" OFF ")));
    }

    #[test]
    fn camera_live_is_true_immediately_after_fresh_last_look() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_base = super::BASE.swap(0x1000, std::sync::atomic::Ordering::SeqCst);
        let prev_last = super::LAST_LOOK_US.swap(super::now_us(), std::sync::atomic::Ordering::SeqCst);
        let prev_wheel = super::RADIAL_WHEEL_CACHED.swap(false, std::sync::atomic::Ordering::SeqCst);
        let prev_wheel_us = super::RADIAL_WHEEL_CACHED_US.swap(super::now_us(), std::sync::atomic::Ordering::SeqCst);
        let live = super::camera_live();
        super::BASE.store(prev_base, std::sync::atomic::Ordering::SeqCst);
        super::LAST_LOOK_US.store(prev_last, std::sync::atomic::Ordering::SeqCst);
        super::RADIAL_WHEEL_CACHED.store(prev_wheel, std::sync::atomic::Ordering::SeqCst);
        super::RADIAL_WHEEL_CACHED_US.store(prev_wheel_us, std::sync::atomic::Ordering::SeqCst);
        assert!(live);
    }

    #[test]
    fn radial_wheel_hud_query_base_is_independent_of_direct_hook() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_base = BASE.swap(0, Ordering::AcqRel);
        let prev_img = IMAGE_BASE.swap(0x14000_0000, Ordering::AcqRel);
        assert_eq!(hud_query_base(), 0x14000_0000);
        assert!(!active(), "direct look hook must still report inactive when BASE == 0");
        assert!(!camera_live(), "direct camera must remain inactive when BASE == 0");
        IMAGE_BASE.store(prev_img, Ordering::Release);
        BASE.store(prev_base, Ordering::Release);
    }

    /// A steady hand (`RATE` counts a millisecond) through pumps and asks at the given times
    /// (microseconds): what each ask is handed by the even hand-out, and by handing out all
    /// the motion since the last ask.
    const RATE: f64 = 2.0;
    fn run(asks: &[u64], pumps: &[u64]) -> (Vec<f32>, Vec<f32>) {
        let mut even = Even::default();
        let (mut out, mut plain) = (Vec::new(), Vec::new());
        let (mut next, mut brought, mut fed) = (0, 0i32, 0u64);
        for &ask in asks {
            while next < pumps.len() && pumps[next] <= ask {
                // The reports that arrived up to this pump.
                let upto = (pumps[next] as f64 * RATE / 1000.0) as u64;
                even.add((upto - fed) as i32, 0);
                even.pump(pumps[next]);
                brought += (upto - fed) as i32;
                fed = upto;
                next += 1;
            }
            out.push(even.take(ask).0);
            plain.push(brought as f32);
            brought = 0;
        }
        (out, plain)
    }

    #[test]
    fn a_steady_hand_turns_the_camera_evenly_when_the_pump_wanders() {
        // Asks every 30 ms; the pump 20 to 28 ms before its ask, wandering.
        let wander = [20_000u64, 27_000, 22_000, 28_000, 21_000, 25_000, 28_000, 20_000];
        let asks: Vec<u64> = (1..=200u64).map(|i| 1_000_000 + i * 30_000).collect();
        let pumps: Vec<u64> = asks.iter().enumerate().map(|(i, a)| a - wander[i % wander.len()]).collect();
        let (even, plain) = run(&asks, &pumps);
        let settled = &even[40..];
        let mean = settled.iter().sum::<f32>() / settled.len() as f32;
        assert!((mean - 60.0).abs() < 1.0, "an ask's interval of motion each ask: {mean}");
        for v in settled {
            assert!((v - mean).abs() < 0.05 * mean, "even hand-out: {v} of {mean}");
        }
        // Handing out all the motion since the last ask follows the pump.
        let rough = plain[40..].iter().filter(|v| (**v - 60.0).abs() > 6.0).count();
        assert!(rough > 80, "the plain hand-out is uneven here: {rough}");
    }

    #[test]
    fn a_pump_that_slips_behind_its_ask_does_not_stop_the_camera() {
        // Every tenth pump comes 1 ms after its ask instead of 26 ms before the next.
        let asks: Vec<u64> = (1..=200u64).map(|i| 1_000_000 + i * 30_000).collect();
        let pumps: Vec<u64> =
            asks.iter().enumerate().map(|(i, a)| if i % 10 == 5 { a + 1_000 } else { a - 26_000 }).collect();
        let (even, plain) = run(&asks, &pumps);
        assert!(plain[40..].iter().any(|v| *v == 0.0), "the plain hand-out hands such an ask nothing");
        assert!(plain[40..].iter().any(|v| *v > 100.0), "and the next one twice as much");
        for v in &even[40..] {
            assert!((v - 60.0).abs() < 9.0, "even hand-out: {v}");
        }
    }

    /// The camera asks while a pump is under way: some of its messages are dispatched, the rest
    /// and the pump's end come after the ask. That ask sees neither the pump's date nor its
    /// motion, so the packet is not handed out whole later: it is dated with its pump.
    #[test]
    fn an_ask_in_the_middle_of_a_pump_sees_neither_its_date_nor_its_motion() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        let mut handed = Vec::new();
        // A steady hand: what a pump brings is `RATE` counts a millisecond since the pump before.
        let mut fed = (at as f64 * RATE / 1000.0) as i64;
        let mut brings = |pump: u64| {
            let upto = (pump as f64 * RATE / 1000.0) as i64;
            let counts = (upto - fed) as i32;
            fed = upto;
            counts
        };
        for i in 0..200u64 {
            at += 30_000;
            if i % 4 == 3 {
                // This frame's pump is under way at the ask and ends 0.3 ms after it: two fifths
                // of its messages are dispatched before the ask, the rest after.
                let counts = brings(at + 300);
                even.add(counts * 2 / 5, 0);
                let before = even.clone();
                let mut without = before.clone();
                without.pending = (0, 0);
                let got = even.take(at);
                // What the pump has dispatched so far changes nothing for this ask.
                assert_eq!(got, without.take(at), "ask {i}");
                assert_eq!(even.pumped, before.pumped, "ask {i}: the pump is not dated before it ends");
                assert_eq!(even.pending, before.pending, "ask {i}: its motion waits for the pump's end");
                handed.push(got.0);
                even.add(counts - counts * 2 / 5, 0);
                even.pump(at + 300);
            } else {
                // The usual place: the pump ends 26 ms before the ask.
                even.add(brings(at - 26_000), 0);
                even.pump(at - 26_000);
                handed.push(even.take(at).0);
            }
        }
        for (i, v) in handed.iter().enumerate().skip(60) {
            assert!((v - 60.0).abs() < 9.0, "ask {i}: {v}; no ask is handed nothing or a whole packet on top");
        }
    }

    #[test]
    fn a_hitch_turns_the_camera_by_its_whole_time_and_leaves_no_lag() {
        // Asks every 30 ms, the pump 26 ms before its ask; one ask comes 80 ms after the last
        // (its pump at the usual place, early in that long frame; from 100 ms on the camera
        // counts as not asked for and the motion is dropped, as before).
        let mut asks = Vec::new();
        let mut at = 1_000_000u64;
        for i in 0..160 {
            at += if i == 100 { 80_000 } else { 30_000 };
            asks.push(at);
        }
        let pumps: Vec<u64> =
            asks.iter().enumerate().map(|(i, a)| if i == 100 { a - 76_000 } else { a - 26_000 }).collect();
        let (even, plain) = run(&asks, &pumps);
        // The plain hand-out: the hitch's motion comes with the next frame's pump, at once.
        assert!((plain[101] - 160.0).abs() < 2.0, "plain, the frame after the hitch: {}", plain[101]);
        // The even one hands the hitch what is known and the next frame the rest, as the plain
        // one does, not spread over the frames that follow.
        let around: f32 = even[100..102].iter().sum();
        assert!((around - 220.0).abs() < 12.0, "the hitch and the frame after it: {:?}", &even[100..102]);
        for v in &even[102..] {
            assert!((v - 60.0).abs() < 6.0, "after the hitch: {v}");
        }
    }

    /// A hitch whose pump keeps its usual place, 26 ms before the ask: all of the long frame's
    /// motion is known at the ask, and the ask is handed all of it, as the plain hand-out does.
    #[test]
    fn a_hitch_whose_pump_keeps_its_place_is_handed_all_that_is_known() {
        let mut asks = Vec::new();
        let mut at = 1_000_000u64;
        for i in 0..160 {
            at += if i == 100 { 54_000 } else { 30_000 };
            asks.push(at);
        }
        let pumps: Vec<u64> = asks.iter().map(|a| a - 26_000).collect();
        let (even, plain) = run(&asks, &pumps);
        assert!((plain[100] - 108.0).abs() < 1.0, "plain, the hitch: {}", plain[100]);
        assert!((even[100] - 108.0).abs() < 3.0, "the hitch's 54 ms at once: {:?}", &even[98..104]);
        for v in &even[101..] {
            assert!((v - 60.0).abs() < 3.0, "after the hitch: {v}");
        }
    }

    /// A hitch whose pump ends later in the frame than usual, 4 ms before the ask and not 26:
    /// the ask is handed all that pump dated, as the plain hand-out does, not only the motion
    /// up to its usual place behind the ask.
    #[test]
    fn a_hitch_whose_pump_comes_late_is_handed_all_that_its_pump_dated() {
        let mut asks = Vec::new();
        let mut at = 1_000_000u64;
        for i in 0..160 {
            at += if i == 100 { 54_000 } else { 30_000 };
            asks.push(at);
        }
        let pumps: Vec<u64> = asks.iter().enumerate().map(|(i, a)| if i == 100 { a - 4_000 } else { a - 26_000 }).collect();
        let (even, plain) = run(&asks, &pumps);
        // 76 ms of motion between the pump before and the hitch's, then 8 ms to the next pump.
        assert_eq!(&plain[100..102], &[152.0, 16.0], "plain");
        assert!((even[100] - 152.0).abs() < 1.0, "the hitch: {:?}", &even[98..104]);
        assert!((even[101] - 16.0).abs() < 1.0, "the ask after it, its pump 8 ms later: {:?}", &even[98..104]);
        for v in &even[102..] {
            assert!((v - 60.0).abs() < 3.0, "after the hitch: {v}");
        }
    }

    #[test]
    fn a_hitch_does_not_leave_the_camera_further_behind_the_hand() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        let mut before = 0.0;
        for i in 0..200u64 {
            // The ask of frame 100 comes 50 ms late, after its pump.
            let late = if i == 100 { 50_000 } else { 0 };
            at += 30_000 + late;
            even.add(60, 0);
            even.pump(at - 26_000 - late);
            let _ = even.take(at);
            if i == 99 {
                before = at as f64 - even.tau;
            }
            if i > 102 {
                let behind = at as f64 - even.tau;
                assert!(behind < before + 3_000.0, "ask {i}: {behind} us behind, {before} before the hitch");
            }
        }
    }

    #[test]
    fn no_motion_is_lost_or_made() {
        let wander = [20_000u64, 27_000, 22_000, 28_000, 21_000, 25_000, 28_000, 20_000];
        let asks: Vec<u64> = (1..=120u64).map(|i| 1_000_000 + i * 30_000).collect();
        let pumps: Vec<u64> = asks.iter().take(100).enumerate().map(|(i, a)| a - wander[i % wander.len()]).collect();
        // The hand stops after the hundredth pump; the asks go on and drain what is kept.
        let mut even = Even::default();
        let (mut handed, mut given) = (0.0f64, 0i64);
        let mut next = 0;
        for (i, &ask) in asks.iter().enumerate() {
            let mut brought = 0;
            while next < pumps.len() && pumps[next] <= ask {
                even.add(50, 0);
                even.pump(pumps[next]);
                brought += 50;
                next += 1;
            }
            if next == pumps.len() && i >= 100 {
                // Pumps go on with no motion.
                even.pump(ask - 25_000);
            }
            let (x, _) = even.take(ask);
            // The first ask starts the clock: what came before it is dropped.
            if i > 0 {
                given += i64::from(brought);
                handed += f64::from(x);
            }
        }
        assert!((handed - given as f64).abs() < 0.5, "handed {handed} of {given}");
    }

    #[test]
    fn motion_gathered_while_the_camera_was_not_asked_for_is_dropped() {
        let mut even = Even::default();
        even.add(500, 500);
        even.pump(990_000);
        assert_eq!(even.take(1_000_000), (0.0, 0.0));
        for ask in [1_030_000, 1_060_000] {
            even.add(60, 0);
            even.pump(ask - 10_000);
            let _ = even.take(ask);
        }
        // A menu: no ask for longer than the camera counts as live, the mouse moving all along.
        let later = 1_060_000 + LIVE_US + 1;
        even.add(5_000, 5_000);
        even.pump(later - 40_000);
        even.add(5_000, 5_000);
        even.pump(later - 5_000);
        even.add(77, 77);
        assert_eq!(even.take(later), (0.0, 0.0));
        even.add(60, 0);
        even.pump(later + 25_000);
        let (x, y) = even.take(later + 30_000);
        assert!(x <= 60.0 && y == 0.0, "nothing of the menu's motion comes back: {x} {y}");
    }

    /// The mouse is let go or goes to a stick ([`super::clear_motion`]) with motion in both
    /// places it can be: just brought by a message, and dated and queued. None of it reaches a
    /// later ask; what comes after the reset does.
    #[test]
    fn a_reset_leaves_nothing_from_before_it_for_later_asks() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        for _ in 0..40 {
            at += 30_000;
            even.add(60, -60);
            even.pump(at - 26_000);
            let _ = even.take(at);
        }
        // A pump brought motion the asks have not reached yet, and a message more since.
        even.add(60, -60);
        even.pump(at + 4_000);
        even.add(31, -31);
        assert!(!even.lumps.is_empty() && even.pending != (0, 0));
        even.clear();
        // The pump that was dispatching ends after the reset, and the asks go on.
        even.pump(at + 4_300);
        let mut handed = (0.0, 0.0);
        for i in 0..40 {
            at += 30_000;
            if i >= 10 {
                even.add(60, -60);
            }
            even.pump(at - 26_000);
            let (x, y) = even.take(at);
            assert!(i >= 10 || (x, y) == (0.0, 0.0), "ask {i} after the reset: {x} {y}");
            handed = (handed.0 + x, handed.1 + y);
        }
        // Thirty pumps of new motion; the last one's is not all handed out yet.
        assert!(handed.0 <= 1_800.0 && handed.0 > 1_700.0, "only the new motion: {handed:?}");
        assert_eq!(handed.0, -handed.1);
    }

    /// With the mouse let go the camera's asks go on ([`Even::rest`]); the first ask after it is
    /// captured again is handed what came since, as before the even hand-out.
    #[test]
    fn the_first_ask_with_the_mouse_captured_again_is_handed_its_motion() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        for _ in 0..40 {
            at += 30_000;
            even.add(60, 0);
            even.pump(at - 26_000);
            let _ = even.take(at);
        }
        // Let go for a second: no pump is noted, no motion arrives, the asks rest.
        even.add(60, 0);
        for _ in 0..33 {
            at += 30_000;
            even.rest(at);
        }
        // Captured again: a message brings motion before the next ask, its pump still under way.
        at += 30_000;
        even.add(12, 3);
        assert_eq!(even.take(at), (12.0, 3.0));
        // From its first pump on the hand-out is even again.
        let mut handed = Vec::new();
        for _ in 0..60 {
            at += 30_000;
            even.add(60, 0);
            even.pump(at - 26_000);
            handed.push(even.take(at).0);
        }
        for v in &handed[20..] {
            assert!((v - 60.0).abs() < 3.0, "even again: {v}");
        }
    }

    /// Holding a radial wheel or stick redirect for longer than [`LIVE_US`] without pumps keeps
    /// `last_ask` current via [`Even::rest`], so releasing still hands out the next ask's motion.
    #[test]
    fn the_first_ask_after_resting_without_pumps_hands_motion_at_once() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        assert_eq!(even.take(at), (0.0, 0.0));
        for _ in 0..10 {
            at += 30_000;
            even.add(50, -50);
            even.rest(at);
        }
        at += 30_000;
        even.add(14, -6);
        assert_eq!(even.take(at), (14.0, -6.0));
    }

    #[test]
    fn even_clock_switch_tracks_shared_switch_policy() {
        const PROBE: &str = "TEST_LARP_MOUSE_CAMERA_EVEN_PROBE";
        if std::env::var_os(PROBE).is_some() {
            let want = std::env::var("TEST_LARP_MOUSE_CAMERA_EVEN_WANT")
                .expect("probe child sets expected result")
                == "1";
            assert_eq!(super::even_on(), want);
            return;
        }
        let exe = std::env::current_exe().expect("current test executable");
        let name = concat!(
            module_path!(),
            "::even_clock_switch_tracks_shared_switch_policy"
        );
        // Strip leading crate name so `--exact` matches Cargo's test filter inside the binary.
        let filter = name.split_once("::").map_or(name, |(_, rest)| rest);
        for (value, want) in [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("off"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("1"), true),
            (Some("on"), true),
            (Some("true"), true),
            (Some(" 1 "), true),
        ] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["--exact", filter, "--nocapture"])
                .env(PROBE, "1")
                .env("TEST_LARP_MOUSE_CAMERA_EVEN_WANT", if want { "1" } else { "0" });
            match value {
                Some(v) => {
                    cmd.env("LARP_MOUSE_CAMERA_EVEN", v);
                }
                None => {
                    cmd.env_remove("LARP_MOUSE_CAMERA_EVEN");
                }
            }
            let out = cmd.output().expect("spawn switch probe child");
            assert!(
                out.status.success(),
                "LARP_MOUSE_CAMERA_EVEN={value:?} failed (want {want}): stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn without_a_pump_to_date_it_motion_is_handed_out_whole() {
        // The title's pump was never seen (or the even hand-out was not asked for): as before
        // it, an ask is handed all the motion since the last one.
        let mut even = Even::default();
        even.add(7, 7);
        assert_eq!(even.take(1_000_000), (0.0, 0.0), "the first ask starts the clock");
        even.add(40, -8);
        assert_eq!(even.take(1_030_000), (40.0, -8.0));
        assert_eq!(even.take(1_060_000), (0.0, 0.0));
        even.add(-3, 2);
        even.add(-3, 2);
        assert_eq!(even.take(1_090_000), (-6.0, 4.0));
    }

    /// Messages go on bringing motion and no pump ends any more (no `PeekMessageA` finds the
    /// queue empty). What was waiting at one ask is handed out at the next, and from then on
    /// every ask is handed all that came since the last, as with no pump: nothing waits longer
    /// than one ask interval.
    #[test]
    fn motion_no_pump_dates_waits_one_ask_at_most() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        let mut handed = Vec::new();
        for i in 0..50 {
            at += 30_000;
            even.add(60, 0);
            if i < 40 {
                even.pump(at - 26_000);
            }
            handed.push(even.take(at).0);
        }
        assert_eq!(&handed[36..40], &[60.0; 4], "settled, a pump 26 ms before each ask");
        // The first ask without its pump (56 ms after the last one) cannot tell its 60 counts
        // from a pump under way; the next (86 ms) hands out both, the third (116 ms) its own.
        assert_eq!(&handed[40..46], &[0.0, 120.0, 60.0, 60.0, 60.0, 60.0]);
        // A pump ends again: its motion is dated and the hand-out is even again.
        let mut again = Vec::new();
        for _ in 0..40 {
            at += 30_000;
            even.add(60, 0);
            even.pump(at - 26_000);
            again.push(even.take(at).0);
        }
        // All of it but the first ask's (which starts the clock) is handed out or still kept.
        let kept = even.whole().0;
        let total: f32 = handed.iter().chain(&again).skip(1).sum();
        assert!((total + kept - 89.0 * 60.0).abs() < 0.5, "nothing lost or made: {total} handed, {kept} kept");
        for v in &again[20..] {
            assert!((v - 60.0).abs() < 3.0, "even again: {v}");
        }
    }

    /// The mouse rests and pumps stop being noted for longer than [`LIVE_US`] (the mouse let go
    /// of and taken again without the camera's asks stopping is the same): motion that then
    /// comes with no pump is handed out whole at once.
    #[test]
    fn after_a_silence_of_pumps_motion_is_handed_out_whole_at_once() {
        let mut even = Even::default();
        let mut at = 1_000_000u64;
        for _ in 0..40 {
            at += 30_000;
            even.add(60, 0);
            even.pump(at - 26_000);
            let _ = even.take(at);
        }
        for _ in 0..5 {
            at += 30_000;
            assert_eq!(even.take(at), (0.0, 0.0));
        }
        at += 30_000;
        even.add(42, -7);
        assert_eq!(even.take(at), (42.0, -7.0));
    }

    #[test]
    fn pumps_on_either_side_of_the_ask_in_turn_still_turn_the_camera_evenly() {
        // As measured in play with deferred list translation: the pump comes at the ask, a little
        // before it or a little after, so every third ask or so is handed nothing.
        let slip = [-1_500i64, 1_200, -800, 2_000, 900, -2_500, 1_500, -600, -1_000, 700];
        let asks: Vec<u64> = (1..=300u64).map(|i| 1_000_000 + i * 30_000).collect();
        let pumps: Vec<u64> =
            asks.iter().enumerate().map(|(i, a)| (*a as i64 + slip[i % slip.len()]) as u64).collect();
        let (even, plain) = run(&asks, &pumps);
        let none = plain[60..].iter().filter(|v| **v == 0.0).count();
        assert!(none > 40, "the plain hand-out hands many asks nothing: {none}");
        for v in &even[60..] {
            assert!((v - 60.0).abs() < 9.0, "even hand-out: {v}");
        }
    }

    #[test]
    fn default_off_camera_path_is_lock_free_and_matches_atomic_handout() {
        const PROBE: &str = "TEST_LARP_MOUSE_CAMERA_DEFAULT_OFF_PROBE";
        if std::env::var_os("LARP_MOUSE_CAMERA_EVEN").is_some()
            && std::env::var_os(PROBE).is_none()
        {
            let exe = std::env::current_exe().expect("current test executable");
            let name = concat!(
                module_path!(),
                "::default_off_camera_path_is_lock_free_and_matches_atomic_handout"
            );
            let filter = name.split_once("::").map_or(name, |(_, rest)| rest);
            let out = std::process::Command::new(&exe)
                .args(["--exact", filter, "--nocapture"])
                .env(PROBE, "1")
                .env_remove("LARP_MOUSE_CAMERA_EVEN")
                .output()
                .expect("spawn default-off probe child");
            assert!(
                out.status.success(),
                "default-off probe failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }

        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct ResetGlobals {
            base: usize,
            dx: i32,
            dy: i32,
            last_look_us: u64,
            input_thread: usize,
            latch: (usize, u64, f32, f32),
        }
        impl Drop for ResetGlobals {
            fn drop(&mut self) {
                super::BASE.store(self.base, Ordering::Release);
                super::CAM_DX.store(self.dx, Ordering::Relaxed);
                super::CAM_DY.store(self.dy, Ordering::Relaxed);
                super::LAST_LOOK_US.store(self.last_look_us, Ordering::Relaxed);
                super::INPUT_THREAD.store(self.input_thread, Ordering::Relaxed);
                *super::BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner()) = self.latch;
            }
        }
        let prev_latch = {
            let mut latch = super::BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *latch, (0, 0, 0.0, 0.0))
        };
        let _reset = ResetGlobals {
            base: super::BASE.swap(0x1000, Ordering::AcqRel),
            dx: super::CAM_DX.swap(0, Ordering::Relaxed),
            dy: super::CAM_DY.swap(0, Ordering::Relaxed),
            last_look_us: super::LAST_LOOK_US.swap(0, Ordering::Relaxed),
            input_thread: super::INPUT_THREAD.swap(0, Ordering::Relaxed),
            latch: prev_latch,
        };

        assert!(!super::even_enabled());
        assert!(!super::active_even());

        // Hold `EVEN` across the entire default-OFF sequence so any unexpected lock fails the
        // bounded channel wait instead of succeeding silently. Declared after `_reset` so
        // `even_guard` drops before `_reset` touches `BLEND_LATCH`.
        let even_guard = super::EVEN.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // Accumulates lock-free and never updates `INPUT_THREAD` or TLS `thread_key`.
            super::add_motion(12, -8);
            super::add_motion(3, 5);
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 15);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), -3);
            assert_eq!(super::INPUT_THREAD.load(Ordering::Relaxed), 0);
            super::pump_done();

            // First ask (`LAST_LOOK_US == 0`) drops stale motion while arming the live window.
            assert_eq!(super::take_motion(0x100), (0.0, 0.0));
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);
            assert_ne!(super::LAST_LOOK_US.load(Ordering::Relaxed), 0);

            // Seed deterministic timestamp, accumulate, read, and blend to second look block.
            super::LAST_LOOK_US.store(0, Ordering::Relaxed);
            assert_eq!(super::take_motion_at(0x100, 1_000_000), (0.0, 0.0));
            super::add_motion(10, -4);
            super::add_motion(-3, 9);
            assert_eq!(super::take_motion_at(0x100, 1_016_000), (7.0, 5.0));
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);
            assert_eq!(super::take_motion_at(0x200, 1_016_500), (7.0, 5.0));
            assert_eq!(super::take_motion_at(0x100, 1_032_000), (0.0, 0.0));

            // `clear_motion` discards queued counts and clears `BLEND_LATCH` without touching `EVEN`.
            super::add_motion(25, -15);
            super::clear_motion();
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);
            assert_eq!(super::take_motion_at(0x100, 1_048_000), (0.0, 0.0));

            // `rest_motion` discards counts and clears `BLEND_LATCH` while refreshing `LAST_LOOK_US`, without touching `EVEN`.
            super::add_motion(9, -6);
            super::rest_motion(1_064_000);
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);
            assert_eq!(super::LAST_LOOK_US.load(Ordering::Relaxed), 1_064_000);
            super::add_motion(4, 2);
            assert_eq!(super::take_motion_at(0x100, 1_080_000), (4.0, 2.0));

            // Stale gap (`>= LIVE_US`) drops motion accumulated in menus/map.
            super::add_motion(50, 60);
            assert_eq!(super::take_motion_at(0x100, 1_080_000 + LIVE_US), (0.0, 0.0));
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);
            super::add_motion(6, -3);
            assert_eq!(
                super::take_motion_at(0x100, 1_080_000 + LIVE_US + 16_000),
                (6.0, -3.0)
            );

            // Unhooked (`BASE == 0`) ignores motion updates completely.
            super::BASE.store(0, Ordering::Release);
            super::add_motion(99, 99);
            assert_eq!(super::CAM_DX.load(Ordering::Relaxed), 0);
            assert_eq!(super::CAM_DY.load(Ordering::Relaxed), 0);

            let _ = tx.send(());
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(even_guard);
        worker.join().expect("default-OFF worker thread panicked");
        assert!(
            done.is_ok(),
            "default-OFF camera path must not block on EVEN mutex"
        );
    }

    fn respawn_even_probe(test_path: &str, probe_env: &str, even_value: Option<&str>) -> bool {
        if std::env::var_os(probe_env).is_some() {
            return false;
        }
        if even_value.is_none() && std::env::var_os("LARP_MOUSE_CAMERA_EVEN").is_none() {
            return false;
        }
        let exe = std::env::current_exe().expect("current test executable");
        let filter = test_path.split_once("::").map_or(test_path, |(_, rest)| rest);
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(["--exact", filter, "--nocapture"]).env(probe_env, "1");
        match even_value {
            Some(v) => {
                cmd.env("LARP_MOUSE_CAMERA_EVEN", v);
            }
            None => {
                cmd.env_remove("LARP_MOUSE_CAMERA_EVEN");
            }
        }
        let out = cmd.output().expect("spawn mousehook probe child");
        assert!(
            out.status.success(),
            "mousehook probe {filter} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        true
    }

    struct ResetTwoBlockGlobals {
        base: usize,
        dx: i32,
        dy: i32,
        last_look_us: u64,
        input_thread: usize,
        latch: (usize, u64, f32, f32),
        even: Option<Even>,
    }

    impl ResetTwoBlockGlobals {
        fn new(reset_even: bool) -> Self {
            let latch = {
                let mut guard = super::BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut *guard, (0, 0, 0.0, 0.0))
            };
            let even = reset_even.then(|| {
                let mut guard = super::EVEN.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *guard)
            });
            Self {
                base: super::BASE.swap(0x1000, Ordering::AcqRel),
                dx: super::CAM_DX.swap(0, Ordering::Relaxed),
                dy: super::CAM_DY.swap(0, Ordering::Relaxed),
                last_look_us: super::LAST_LOOK_US.swap(0, Ordering::Relaxed),
                input_thread: super::INPUT_THREAD.swap(0, Ordering::Relaxed),
                latch,
                even,
            }
        }
    }

    impl Drop for ResetTwoBlockGlobals {
        fn drop(&mut self) {
            super::BASE.store(self.base, Ordering::Release);
            super::CAM_DX.store(self.dx, Ordering::Relaxed);
            super::CAM_DY.store(self.dy, Ordering::Relaxed);
            super::LAST_LOOK_US.store(self.last_look_us, Ordering::Relaxed);
            super::INPUT_THREAD.store(self.input_thread, Ordering::Relaxed);
            *super::BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner()) = self.latch;
            if let Some(even) = self.even.take() {
                *super::EVEN.lock().unwrap_or_else(|e| e.into_inner()) = even;
            }
        }
    }

    #[test]
    fn two_block_reset_clears_blend_latch_before_second_camera_in_default_off() {
        if respawn_even_probe(
            concat!(
                module_path!(),
                "::two_block_reset_clears_blend_latch_before_second_camera_in_default_off"
            ),
            "TEST_LARP_TWO_BLOCK_RESET_DEFAULT_OFF_PROBE",
            None,
        ) {
            return;
        }

        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = ResetTwoBlockGlobals::new(false);

        assert!(!super::even_enabled());
        // Seed live window.
        assert_eq!(super::take_motion_at(0x100, 1_000_000), (0.0, 0.0));

        // Positive control: without reset, block B 500 us later blends block A's delta.
        super::add_motion(18, -12);
        assert_eq!(super::take_motion_at(0x100, 1_016_000), (18.0, -12.0));
        assert_eq!(super::take_motion_at(0x200, 1_016_500), (18.0, -12.0));

        // Capture reset (`clear_motion`) between block A and block B (500 us later) must drop stale delta.
        super::add_motion(14, -6);
        assert_eq!(super::take_motion_at(0x100, 1_032_000), (14.0, -6.0));
        super::clear_motion();
        assert_eq!(super::take_motion_at(0x200, 1_032_500), (0.0, 0.0));

        // Rest (`rest_motion`) between block A and block B (500 us later) must drop stale delta.
        super::add_motion(-9, 15);
        assert_eq!(super::take_motion_at(0x100, 1_048_000), (-9.0, 15.0));
        super::rest_motion(1_048_200);
        assert_eq!(super::take_motion_at(0x200, 1_048_500), (0.0, 0.0));

        // Post-rest motion is delivered without leaking the pre-rest block A delta.
        super::add_motion(5, -3);
        assert_eq!(super::take_motion_at(0x100, 1_064_000), (5.0, -3.0));
        super::rest_motion(1_064_200);
        super::add_motion(2, 1);
        assert_eq!(super::take_motion_at(0x200, 1_064_500), (2.0, 1.0));
    }

    #[test]
    fn two_block_reset_clears_blend_latch_before_second_camera_in_even_mode() {
        if respawn_even_probe(
            concat!(
                module_path!(),
                "::two_block_reset_clears_blend_latch_before_second_camera_in_even_mode"
            ),
            "TEST_LARP_TWO_BLOCK_RESET_EVEN_PROBE",
            Some("1"),
        ) {
            return;
        }

        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = ResetTwoBlockGlobals::new(true);

        assert!(super::active_even());
        // Seed live clock and warm up pumped motion.
        assert_eq!(super::take_motion_at(0x100, 1_000_000), (0.0, 0.0));
        let mut at = 1_000_000u64;
        for _ in 0..4 {
            at += 30_000;
            super::add_motion(60, -20);
            super::EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(at - 10_000);
            let _ = super::take_motion_at(0x100, at);
        }

        // Positive control: without reset, block B 500 us later gets block A's hand-out.
        at += 30_000;
        super::add_motion(60, -20);
        super::EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(at - 10_000);
        let blended_a = super::take_motion_at(0x100, at);
        assert!(blended_a.0 > 0.0 && blended_a.1 < 0.0, "expected nonzero delta, got {blended_a:?}");
        assert_eq!(super::take_motion_at(0x200, at + 500), blended_a);

        // `clear_motion` between block A and block B (500 us later) must invalidate the latch and queue.
        at += 30_000;
        super::add_motion(60, -20);
        super::EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(at - 10_000);
        let pre_clear = super::take_motion_at(0x100, at);
        assert!(pre_clear.0 > 0.0 && pre_clear.1 < 0.0, "expected nonzero pre-clear delta, got {pre_clear:?}");
        super::add_motion(25, -9);
        super::EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(at + 100);
        super::add_motion(7, -3);
        super::clear_motion();
        assert_eq!(super::take_motion_at(0x200, at + 500), (0.0, 0.0));

        // `rest_motion` between block A and block B (500 us later) must invalidate the latch and queue.
        at += 30_000;
        super::add_motion(-40, 30);
        super::EVEN.lock().unwrap_or_else(|e| e.into_inner()).pump(at - 10_000);
        let pre_rest = super::take_motion_at(0x100, at);
        assert!(pre_rest.0 < 0.0 && pre_rest.1 > 0.0, "expected nonzero pre-rest delta, got {pre_rest:?}");
        super::add_motion(-15, 11);
        super::rest_motion(at + 200);
        assert_eq!(super::take_motion_at(0x200, at + 500), (0.0, 0.0));
    }
}
