//! Two opt-in fixes for rain from the title's weather calendar, independent
//! of the `weather_fix` option of the parent module (either, both or none
//! can be on). The sites are in `larp_game::hooks::WeatherRain`; every
//! site's bytes are compared first, and [`super::install`] places these
//! before the parent's hook at the weather update's entry, whose first
//! bytes the rain sky compares.
//!
//! The manager picks the weather from a fixed calendar (cycle set, variant,
//! list of days, slots of hour and type) indexed by the game clock, in the
//! weather update (`+0x2370f50`). The calendar's rain types get a non-zero
//! rain value, but they draw the sky of a type without rain, whose cloud
//! gives the rain map almost no density: the rain effect is never made (or
//! barely), while a mission's rain (type 36) rains.
//!
//! - `LARP_WEATHER_RAIN_SKY=1|N` (`rain/sky.rs`): the season's types
//!   named for rain that draw a sky some type without rain draws get the
//!   sky preset (+0x28 only) of the base type of their name (`1`), or of
//!   type N (2-167). Memory only; nothing is saved; a type shown waits up
//!   to 120 s.
//! - `LARP_WEATHER_RAIN_LINEAR=1` (`rain/linear.rs`,
//!   `LARP_WEATHER_RAIN_LINEAR_EXP` in [0.25, 1), default 0.5): the rain
//!   map's coverage value `K` (+0x82C of the density pass's constant block)
//!   is sent to the card as `K^EXP` inside (0, 1): at the downpour's 0.6
//!   the map's `2K - 1` term goes from 0.2 to 0.55; 0 and 1 unchanged. A
//!   per-thread copy of the block is sent; the title's block is not
//!   written.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use larp_game::hooks::{Code, WeatherRain};
use larp_loader::callhook::{self, Regs};

mod linear;
mod sky;

/// The build's sites (`larp_game::hooks::WeatherRain`), set once a switch
/// is placed.
static TABLE: OnceLock<&'static WeatherRain> = OnceLock::new();

/// # Panics
/// Before a switch was placed; every caller runs after it.
fn table() -> &'static WeatherRain {
    TABLE
        .get()
        .expect("weather rain: the table is set before any hook runs")
}

/// The image's base once the rain sky is placed, 0 before.
static SKY_BASE: AtomicUsize = AtomicUsize::new(0);
/// The rain sky's mode, as placed.
static SKY_MODE: OnceLock<sky::Mode> = OnceLock::new();

/// How a switch stands after [`verdicts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// The switch is off: nothing read.
    NotAsked,
    /// No sites for this build: nothing read.
    OtherBuild,
    /// The code at this offset is not what the table names: nothing placed.
    Differs(usize),
    /// The weather update's entry is already a jump (another hook placed
    /// first): nothing placed.
    AlreadyHooked,
    /// Every site as the table names it.
    Ready,
}

/// Whether `image` has `bytes` at `rva`; false past its end.
fn has(image: &[u8], rva: usize, bytes: &[u8]) -> bool {
    rva.checked_add(bytes.len())
        .and_then(|end| image.get(rva..end))
        == Some(bytes)
}

/// The first of `codes` that `image` does not have.
fn first_mismatch(image: &[u8], codes: &[Code]) -> Option<usize> {
    codes
        .iter()
        .find(|c| !has(image, c.rva, c.bytes))
        .map(|c| c.rva)
}

/// The rain sky's sites: the script lock's two functions, the frame's call
/// of the weather update, and the update's first bytes. An update whose
/// entry is a `jmp` with the rest as named was hooked before this ran.
fn sky_verdict(t: &WeatherRain, image: &[u8]) -> Verdict {
    if let Some(rva) = first_mismatch(image, &[t.script_lock, t.script_unlock]) {
        return Verdict::Differs(rva);
    }
    if !has(image, t.update_call.rva, &t.update_call.bytes) {
        return Verdict::Differs(t.update_call.rva);
    }
    let u = t.update;
    if has(image, u.rva, u.bytes) {
        return Verdict::Ready;
    }
    let jumped = image.get(u.rva) == Some(&0xE9)
        && u.bytes.len() > 5
        && has(image, u.rva + 5, &u.bytes[5..]);
    if jumped {
        Verdict::AlreadyHooked
    } else {
        Verdict::Differs(u.rva)
    }
}

/// The rain linear's sites: the block's send (which ends with the call
/// redirected), the upload, its copy, `K`'s store and its function.
fn linear_verdict(t: &WeatherRain, image: &[u8]) -> Verdict {
    let c = t.coverage;
    match first_mismatch(image, &[c.send, c.upload, c.copy, c.store, c.owner]) {
        Some(rva) => Verdict::Differs(rva),
        None if !has(image, c.upload_call.rva, &c.upload_call.bytes) => {
            Verdict::Differs(c.upload_call.rva)
        }
        None => Verdict::Ready,
    }
}

/// The verdicts of the rain sky and the rain linear, each on its own: a
/// switch not asked for reads nothing, and no table reads nothing.
fn verdicts(
    sky: bool,
    linear: bool,
    table: Option<&WeatherRain>,
    image: &[u8],
) -> (Verdict, Verdict) {
    let judge = |asked: bool, f: fn(&WeatherRain, &[u8]) -> Verdict| match (asked, table) {
        (false, _) => Verdict::NotAsked,
        (true, None) => Verdict::OtherBuild,
        (true, Some(t)) => f(t, image),
    };
    (judge(sky, sky_verdict), judge(linear, linear_verdict))
}

/// # Safety
/// The checked image at `base`, on the title's thread before the weather update.
unsafe fn with_script_lock(base: usize, f: impl FnOnce()) {
    let t = table();
    // SAFETY: the caller's promise; `place` compared the functions' first bytes.
    unsafe {
        let lock: unsafe extern "system" fn(usize) = std::mem::transmute(base + t.script_lock.rva);
        let unlock: unsafe extern "system" fn(usize) =
            std::mem::transmute(base + t.script_unlock.rva);
        lock(base + t.script_mutex);
        f();
        unlock(base + t.script_mutex);
    }
}

/// # Safety
/// `base` is the mapped, checked image.
unsafe fn read<T: Copy>(base: usize, rva: usize) -> T {
    // SAFETY: an image global of the checked build.
    unsafe { std::ptr::read_volatile((base + rva) as *const T) }
}

/// Before the frame's call of the weather update, on the title's thread.
unsafe extern "C" fn frame(_regs: *mut Regs) {
    let base = SKY_BASE.load(Ordering::Acquire);
    let Some(&mode) = SKY_MODE.get() else { return };
    if base == 0 {
        return;
    }
    // SAFETY: `place` checked the build, the script lock and the update; the title's
    // thread before the weather update.
    unsafe { sky::step(base, mode) };
}

/// Places what `LARP_WEATHER_RAIN_SKY` and `LARP_WEATHER_RAIN_LINEAR` ask
/// for in the image (BLAKE3 `blake3_hex`, `size` bytes at `base`), each
/// where its sites are as the build's table names them. With neither set,
/// or on a build with no table, nothing is read or written.
///
/// # Safety
/// `base` is the mapped title image of that hash and size; no title thread
/// runs yet; no hook is placed yet at the weather update's entry.
pub(super) unsafe fn install(blake3_hex: &str, base: usize, size: usize) {
    let sky = sky::mode(std::env::var("LARP_WEATHER_RAIN_SKY").ok().as_deref());
    let linear = larp_core::switch::on("LARP_WEATHER_RAIN_LINEAR").then(|| {
        let raw = std::env::var("LARP_WEATHER_RAIN_LINEAR_EXP").ok();
        linear::exponent(raw.as_deref()).unwrap_or_else(|v| {
            tracing::warn!(
                "weather rain linear: LARP_WEATHER_RAIN_LINEAR_EXP={v:?} is not a number in [{}, {}): {} instead",
                linear::EXP_MIN,
                linear::EXP_MAX,
                linear::EXP_DEFAULT
            );
            linear::EXP_DEFAULT
        })
    });
    // SAFETY: the caller's promise.
    unsafe { place(sky, linear, blake3_hex, base, size) };
}

/// [`install`] with the switches given; the verdicts.
///
/// # Safety
/// As [`install`].
unsafe fn place(
    sky: sky::Mode,
    linear: Option<f32>,
    blake3_hex: &str,
    base: usize,
    size: usize,
) -> (Verdict, Verdict) {
    let want_sky = sky != sky::Mode::Off;
    if !want_sky && linear.is_none() {
        return (Verdict::NotAsked, Verdict::NotAsked);
    }
    let found = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.weather_rain.as_ref());
    let image: &[u8] = match found {
        // SAFETY: the caller's promise: `size` mapped bytes at `base`.
        Some(_) => unsafe { std::slice::from_raw_parts(base as *const u8, size) },
        None => &[],
    };
    let (mut sky_v, mut linear_v) = verdicts(want_sky, linear.is_some(), found, image);
    if let Some(t) = found
        && (sky_v == Verdict::Ready || linear_v == Verdict::Ready)
    {
        let _ = TABLE.set(t);
    }
    if let (Verdict::Ready, Some(exp)) = (linear_v, linear) {
        // SAFETY: the caller's promise; the sites were just compared.
        if !unsafe { linear::place(base, exp) } {
            linear_v = Verdict::Differs(table().coverage.upload_call.rva);
        }
    }
    if sky_v == Verdict::Ready {
        let t = table();
        let _ = SKY_MODE.set(sky);
        SKY_BASE.store(base, Ordering::Release);
        // SAFETY: the caller's promise; the call was just compared, and `redirect_call` checks
        // its target again.
        match unsafe {
            callhook::redirect_call(base + t.update_call.rva, base + t.update.rva, frame)
        } {
            Ok(()) => tracing::info!("weather rain sky: {sky:?}, once the type table is loaded"),
            Err(e) => {
                SKY_BASE.store(0, Ordering::Release);
                sky_v = Verdict::Differs(t.update_call.rva);
                tracing::warn!(error = %e, "weather rain sky: the frame's hook not placed: off");
            }
        }
    }
    for (name, v) in [("sky", sky_v), ("linear", linear_v)] {
        match v {
            Verdict::NotAsked | Verdict::Ready => {}
            Verdict::OtherBuild => {
                tracing::warn!("weather rain {name}: no sites for this game build: off")
            }
            Verdict::Differs(rva) => {
                tracing::warn!(
                    "weather rain {name}: title+{rva:#x} is not the code the table names: off"
                )
            }
            Verdict::AlreadyHooked => tracing::warn!(
                "weather rain {name}: the weather update is already hooked (install order): off"
            ),
        }
    }
    (sky_v, linear_v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    fn retail() -> &'static WeatherRain {
        larp_game::hooks::hooks(RETAIL)
            .and_then(|h| h.weather_rain.as_ref())
            .expect("build 1.0.2.1 has the rain sites")
    }

    fn sky_codes(t: &WeatherRain) -> Vec<(usize, &'static [u8])> {
        let call: &'static [u8] = Box::leak(Box::new(t.update_call.bytes));
        vec![
            (t.script_lock.rva, t.script_lock.bytes),
            (t.script_unlock.rva, t.script_unlock.bytes),
            (t.update_call.rva, call),
            (t.update.rva, t.update.bytes),
        ]
    }

    fn linear_codes(t: &WeatherRain) -> Vec<(usize, &'static [u8])> {
        let c = t.coverage;
        vec![
            (c.send.rva, c.send.bytes),
            (c.upload.rva, c.upload.bytes),
            (c.copy.rva, c.copy.bytes),
            (c.store.rva, c.store.bytes),
            (c.owner.rva, c.owner.bytes),
        ]
    }

    /// A zeroed image with every site's bytes where the table names them.
    fn image(t: &WeatherRain) -> Vec<u8> {
        let codes: Vec<_> = sky_codes(t).into_iter().chain(linear_codes(t)).collect();
        let end = codes.iter().map(|(rva, b)| rva + b.len()).max().unwrap();
        let mut img = vec![0u8; end];
        for (rva, b) in codes {
            img[rva..rva + b.len()].copy_from_slice(b);
        }
        img
    }

    #[test]
    fn nothing_asked_reads_nothing() {
        // SAFETY: with both switches off nothing is read (a base of 0 would fault).
        let v = unsafe { place(sky::Mode::Off, None, RETAIL, 0, 0) };
        assert_eq!(v, (Verdict::NotAsked, Verdict::NotAsked));
        assert_eq!(SKY_BASE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_unknown_build_places_nothing() {
        // SAFETY: another build's hash has no table, so nothing is read (a base of 0 would fault).
        let v = unsafe { place(sky::Mode::Base, Some(0.5), "00", 0, 0) };
        assert_eq!(v, (Verdict::OtherBuild, Verdict::OtherBuild));
        assert_eq!(SKY_BASE.load(Ordering::Relaxed), 0);
        assert!(TABLE.get().is_none());
    }

    #[test]
    fn the_retail_sites_are_ready() {
        let t = retail();
        let img = image(t);
        assert_eq!(
            verdicts(true, true, Some(t), &img),
            (Verdict::Ready, Verdict::Ready)
        );
    }

    #[test]
    fn a_sky_site_that_differs_places_nothing() {
        let t = retail();
        let good = image(t);
        for (rva, bytes) in sky_codes(t) {
            for i in 0..bytes.len() {
                let mut img = good.clone();
                img[rva + i] ^= 0x5A;
                let (s, l) = verdicts(true, true, Some(t), &img);
                assert_eq!(s, Verdict::Differs(rva), "byte {i} of title+{rva:#x}");
                assert_eq!(l, Verdict::Ready);
            }
        }
    }

    #[test]
    fn a_linear_site_that_differs_places_nothing() {
        let t = retail();
        let good = image(t);
        for (rva, bytes) in linear_codes(t) {
            for i in [0, bytes.len() / 2, bytes.len() - 1] {
                let mut img = good.clone();
                img[rva + i] ^= 0x5A;
                let (s, l) = verdicts(true, true, Some(t), &img);
                assert!(
                    matches!(l, Verdict::Differs(_)),
                    "byte {i} of title+{rva:#x}: {l:?}"
                );
                assert_eq!(s, Verdict::Ready);
            }
        }
    }

    #[test]
    fn a_short_image_is_not_read_past_its_end() {
        let t = retail();
        let (s, l) = verdicts(true, true, Some(t), &[0u8; 16]);
        assert!(matches!(s, Verdict::Differs(_)));
        assert!(matches!(l, Verdict::Differs(_)));
    }

    #[test]
    fn an_update_already_hooked_is_refused() {
        let t = retail();
        let mut img = image(t);
        // What `callhook::hook_entry` leaves over a five-byte prologue: `jmp rel32`.
        img[t.update.rva..t.update.rva + 5].copy_from_slice(&[0xE9, 0x11, 0x22, 0x33, 0x44]);
        let (s, l) = verdicts(true, true, Some(t), &img);
        assert_eq!(s, Verdict::AlreadyHooked);
        assert_eq!(l, Verdict::Ready);
    }

    #[test]
    fn the_switches_are_judged_apart() {
        let t = retail();
        let img = image(t);
        assert_eq!(
            verdicts(true, false, Some(t), &img),
            (Verdict::Ready, Verdict::NotAsked)
        );
        assert_eq!(
            verdicts(false, true, Some(t), &img),
            (Verdict::NotAsked, Verdict::Ready)
        );
    }

    /// The rain sky and the weather fix name the same functions and globals of the
    /// title where they meet; the two locks are different objects.
    #[test]
    fn rain_and_the_fix_name_the_same_title() {
        let t = retail();
        assert_eq!(t.script_lock.rva, super::super::LOCK);
        assert_eq!(t.script_unlock.rva, super::super::UNLOCK);
        assert_eq!(t.update.rva, super::super::WEATHER_UPDATE);
        assert_eq!(&t.update.bytes[..5], &super::super::WEATHER_UPDATE_PROLOGUE);
        assert_eq!(t.manager.transition_target, super::super::OVER_TYPE);
        assert_eq!(t.manager.pinned, super::super::FORCED_TYPE);
        assert_eq!(t.manager.script_from, super::super::TRANSITION_FROM);
        assert_ne!(t.script_mutex, super::super::WEATHER_LOCK);
    }
}
