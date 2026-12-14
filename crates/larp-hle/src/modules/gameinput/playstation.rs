//! PlayStation pads read straight from HID: the PS4's DualShock 4 (both
//! revisions and Sony's wireless adapter) and the PS5's DualSense and
//! DualSense Edge. They are not XInput devices, so without a remapper (Steam
//! Input, DS4Windows) XInput never lists them. Reports can be USB or
//! Bluetooth. A scan thread looks for new pads every [`SCAN`]; each pad has a
//! reader thread that keeps its latest state until the pad goes away, and
//! sends the pad the motor speeds the title last asked for. By default XInput
//! has priority over HID, since a remapper can present the same pad twice.
//!
//! Unset, `LARP_DS_TRIGGERS` defaults to on when a PlayStation controller is
//! detected (forwarding the title's PS5 adaptive-trigger effects, light bar, R2
//! vehicle notch and PS5 rumble curve); set `0` to turn them off.
//!
//! The DualShock 4 reading and the rumble reports (both pads, with the CRC
//! that Bluetooth output reports carry) are ported from
//! FrancescoGelosoEterea/VIscosity, commit d8db7a0 (`gameinput/hid.rs`, by
//! marquezini), GPL-3.0 like this crate. Its report layouts are the ones
//! Linux's `hid-playstation` and `hid-sony` drivers read and write. This
//! reader opens Sony's pads only; other HID pads are [`super::generic`]'s.

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

const SONY: u16 = 0x054C;
/// The DualShock 4 wireless adapter: a USB device that sends the USB
/// reports of the pad paired with it, and reports while no pad is.
const DONGLE: u16 = 0x0BA0;

/// The pads we read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sony {
    DualShock4,
    DualSense,
}

impl Sony {
    /// The pad with this vendor and product id, `None` for anything else.
    pub(super) fn of(vendor: u16, product: u16) -> Option<Sony> {
        match (vendor, product) {
            // Both revisions, and the wireless adapter.
            (SONY, 0x05C4 | 0x09CC | DONGLE) => Some(Sony::DualShock4),
            // DualSense and DualSense Edge.
            (SONY, 0x0CE6 | 0x0DF2) => Some(Sony::DualSense),
            _ => None,
        }
    }

    /// The calibration feature report: asking for it switches a pad on
    /// Bluetooth from its short reports to the full ones.
    #[cfg(windows)]
    fn full_reports_feature(self) -> u8 {
        match self {
            Sony::DualShock4 => 0x02,
            Sony::DualSense => 0x05,
        }
    }

    /// The feature report with the pad's Bluetooth address at 1..7: the
    /// DualSense's on both transports, the DualShock 4's over USB only.
    #[cfg(windows)]
    fn pairing_feature(self) -> u8 {
        match self {
            Sony::DualShock4 => 0x12,
            Sony::DualSense => 0x09,
        }
    }

    #[cfg(windows)]
    fn name(self) -> &'static str {
        match self {
            Sony::DualShock4 => "DualShock 4",
            Sony::DualSense => "DualSense",
        }
    }
}

/// One DualSense adaptive-trigger effect: the eleven bytes Sony's output
/// report carries (mode, then ten parameters).
pub(super) type Trigger = [u8; 11];

/// The latest effect on each trigger. Zero mode means no active effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Triggers {
    pub left: Trigger,
    pub right: Trigger,
}

/// Real adaptive-trigger & lightbar presets as the title's PlayStation version sets them
/// (its control settings), for the 1.0.2.1 build.
pub(super) mod title_presets {
    use super::{Trigger, encode_multi_position};

    /// 10-zone `Strength` curves (`0` = disabled, `1..=8` = resistance level).
    pub const RIFLE_SHOTGUN_SNIPER: [u8; 10] = [1, 1, 1, 1, 1, 1, 1, 2, 2, 1];
    pub const VEH_BRAKE_HEAVY: [u8; 10] = [0, 0, 0, 2, 3, 5, 5, 3, 2, 2];

    /// Lightbar RGB colors from `<Category>lightEffects</Category>`.
    pub const LIGHTBAR_MAGENTA: [u8; 3] = [0xF3, 0x30, 0xD9];
    pub const LIGHTBAR_RED: [u8; 3] = [0xFF, 0x00, 0x00];
    pub const LIGHTBAR_AMBER: [u8; 3] = [0x94, 0x4F, 0x00];
    pub const LIGHTBAR_WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

    pub fn resistance(strengths: [u8; 10]) -> Trigger {
        encode_multi_position(0x21, strengths, 0)
    }
}

/// `LARP_DS_TRIGGERS` parsed setting (whitespace-trimmed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TriggerSetting {
    Off,
    Auto,
    ForceOn,
    Test,
    Demo,
}

fn parse_trigger_setting(raw: Option<&str>) -> TriggerSetting {
    let Some(val) = raw.map(str::trim) else {
        return TriggerSetting::Auto;
    };
    if val.is_empty() {
        return TriggerSetting::Auto;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return TriggerSetting::Off;
    }
    match val {
        "1" => TriggerSetting::ForceOn,
        "2" => TriggerSetting::Test,
        "3" => TriggerSetting::Demo,
        _ if val.eq_ignore_ascii_case("on")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("yes") =>
        {
            TriggerSetting::ForceOn
        }
        _ => TriggerSetting::Auto,
    }
}

fn trigger_setting() -> TriggerSetting {
    static SETTING: std::sync::LazyLock<TriggerSetting> = std::sync::LazyLock::new(|| {
        parse_trigger_setting(std::env::var("LARP_DS_TRIGGERS").ok().as_deref())
    });
    *SETTING
}

/// Trimmed boolean flag parser (`1`/`on`/`true`/`yes`).
pub(super) fn parse_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("on")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
    })
}

pub(super) fn env_flag(name: &str) -> bool {
    parse_flag(std::env::var(name).ok().as_deref())
}

/// Whether a PlayStation pad is currently connected (initialized from
/// [`present`] at startup and updated dynamically by the HID scan/reader
/// threads when pads connect or disconnect after launch).
static CONNECTED_NOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set when the process is exiting so every open pad sends a trigger release
/// (`0x05`) and motor stop `(0, 0)` before termination.
static RELEASING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the startup trigger/notch/rumble hooks should be placed (active
/// immediately if a pad is present or forced on, otherwise in standby until a
/// PlayStation pad connects). `false` when `LARP_DS_TRIGGERS=0`, or in auto
/// mode when `LARP_DUALSENSE=0`.
pub(super) fn hooks_enabled() -> bool {
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => {
            #[cfg(windows)]
            {
                mode() != Mode::Off
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

/// `LARP_DS_TRIGGERS=0`: disable adaptive triggers, title light bar, R2 notch and PS5 rumble curve.
/// `LARP_DS_TRIGGERS=1`: forward the title's DualSense effects & trigger rumble (default when a PlayStation controller is connected, including pads connected after launch).
/// `LARP_DS_TRIGGERS=2`: fixed strong feedback test on both triggers.
/// `LARP_DS_TRIGGERS=3`: the title's PlayStation preset demo (left = brake curve, right = rifle break).
pub(super) fn enabled() -> bool {
    use std::sync::atomic::Ordering;
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => {
            #[cfg(windows)]
            {
                mode() != Mode::Off && CONNECTED_NOW.load(Ordering::Acquire)
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

#[cfg(windows)]
fn sync_active_hooks() {
    let active = enabled();
    larp_loader::vehicle_notch::set_active(active);
    larp_loader::ps5_rumble::set_active(active);
}

fn clear_effects() {
    *HOOKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers::default();
    *LEVELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers::default();
    *TITLE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Optional DualSense lightbar override via `LARP_DS_LIGHTBAR`
/// (`#RRGGBB`, `RRGGBB`, `red`, `amber`, `magenta`, `white`).
pub(super) fn configured_lightbar() -> Option<[u8; 3]> {
    static LIGHTBAR: std::sync::LazyLock<Option<[u8; 3]>> = std::sync::LazyLock::new(|| {
        let raw = std::env::var("LARP_DS_LIGHTBAR").ok()?;
        parse_lightbar_color(&raw)
    });
    *LIGHTBAR
}

fn parse_lightbar_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("off") {
        return Some([0, 0, 0]);
    }
    if s.eq_ignore_ascii_case("blue") {
        return Some(LIGHTBAR_DEFAULT);
    }
    if s.eq_ignore_ascii_case("red") {
        return Some(title_presets::LIGHTBAR_RED);
    }
    if s.eq_ignore_ascii_case("amber") || s.eq_ignore_ascii_case("orange") {
        return Some(title_presets::LIGHTBAR_AMBER);
    }
    if s.eq_ignore_ascii_case("magenta") || s.eq_ignore_ascii_case("pink") {
        return Some(title_presets::LIGHTBAR_MAGENTA);
    }
    if s.eq_ignore_ascii_case("white") {
        return Some(title_presets::LIGHTBAR_WHITE);
    }
    let hex = s.strip_prefix('#').unwrap_or(s);
    // Six hex digits and nothing else: so each pair below is cut between
    // characters, and `from_str_radix` is given no sign to take.
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// A strong vibration on both triggers: full force on every zone. It stays
/// until the process ends, so a pad that takes it is easy to tell from one
/// that does not.
fn test_effect() -> Triggers {
    Triggers {
        left: zone_effect(0x21, 7, 0),
        right: zone_effect(0x21, 7, 0),
    }
}

/// Sends real the title's own PlayStation presets (left = heavy brake curve, right = rifle break).
fn title_demo_effect() -> Triggers {
    Triggers {
        left: title_presets::resistance(title_presets::VEH_BRAKE_HEAVY),
        right: title_presets::resistance(title_presets::RIFLE_SHOTGUN_SNIPER),
    }
}

/// Cleanly disables an adaptive trigger motor (DualSense mode `0x05`).
pub(super) const fn effect_off() -> Trigger {
    [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// Encodes a 10-zone `Strength` array (`0` = zone inactive, `1..=8` = force)
/// into DualSense's 11-byte multi-position payload (`0x21` Feedback,
/// `0x25` Weapon, or `0x26` Vibration with `frequency_hz` at byte 9).
pub(super) fn encode_multi_position(mode: u8, strengths: [u8; 10], frequency_hz: u8) -> Trigger {
    let mut effect = [0u8; 11];
    let mut mask = 0u16;
    let mut packed = 0u32;
    for (zone, &strength) in strengths.iter().enumerate() {
        if strength == 0 {
            continue;
        }
        mask |= 1u16 << zone;
        let force = u32::from(strength.min(8) - 1);
        packed |= force << (3 * zone);
    }
    if mask == 0 {
        return effect_off();
    }
    effect[0] = mode;
    effect[1] = (mask & 0xFF) as u8;
    effect[2] = ((mask >> 8) & 0x03) as u8;
    effect[3..7].copy_from_slice(&packed.to_le_bytes());
    effect[9] = frequency_hz;
    effect
}

/// Sony's uniform zone-bitmask form across all 10 zones (`force` in `0..=7`).
fn zone_effect(mode: u8, force: u8, frequency: u8) -> Trigger {
    let mut effect = [0u8; 11];
    effect[0] = mode;
    effect[1] = 0xFF; // zones 0..7
    effect[2] = 0x03; // zones 8..9
    let force = u32::from(force.min(7));
    let mut bits = 0u32;
    for zone in 0..10 {
        bits |= force << (3 * zone);
    }
    effect[3..7].copy_from_slice(&bits.to_le_bytes());
    effect[9] = frequency;
    effect
}

static HOOKED: std::sync::Mutex<Triggers> = std::sync::Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});
static LEVELS: std::sync::Mutex<Triggers> = std::sync::Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});

fn lock_triggers(slot: &'static std::sync::Mutex<Triggers>) -> Triggers {
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Live PS5-style trigger effect intensity (`0xFF` = not overridden live; falls
/// back to `LARP_DS_TRIGGER_STRENGTH` env var, defaulting to `Strong`).
static LIVE_TRIGGER_INTENSITY: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0xFF);

fn configured_trigger_intensity() -> super::ps5_trigger::Intensity {
    static INTENSITY: std::sync::LazyLock<super::ps5_trigger::Intensity> =
        std::sync::LazyLock::new(|| {
            let word = larp_core::switch::word(
                "LARP_DS_TRIGGER_STRENGTH",
                &["strong", "medium", "weak", "off"],
            );
            super::ps5_trigger::Intensity::parse(word)
        });
    *INTENSITY
}

pub(super) fn trigger_intensity() -> super::ps5_trigger::Intensity {
    let raw = LIVE_TRIGGER_INTENSITY.load(std::sync::atomic::Ordering::Acquire);
    if raw == 0xFF {
        configured_trigger_intensity()
    } else {
        super::ps5_trigger::Intensity::from_raw(raw)
    }
}

/// Updates the DualSense trigger effect intensity live from the F10 menu.
pub(super) fn set_live_trigger_intensity(spec: &str) {
    let intensity = super::ps5_trigger::Intensity::parse(Some(spec));
    LIVE_TRIGGER_INTENSITY.store(intensity as u8, std::sync::atomic::Ordering::Release);
}

/// The effects to send: the title's own effects (from the hook) when it
/// built any this frame, otherwise the trigger levels GameInput's
/// `SetRumble` carries, scaled by the active [`trigger_intensity`].
pub(super) fn triggers() -> Triggers {
    if RELEASING.load(std::sync::atomic::Ordering::Acquire) || !enabled() {
        return Triggers::default();
    }
    // Debug sanity modes (`LARP_DS_TRIGGERS=2` test, `3` demo) bypass intensity
    // scaling so hardware checks stay deterministic even when strength is Off.
    match trigger_setting() {
        TriggerSetting::Test => return test_effect(),
        TriggerSetting::Demo => return title_demo_effect(),
        _ => {}
    }
    let intensity = trigger_intensity();
    if intensity == super::ps5_trigger::Intensity::Off {
        return Triggers::default();
    }
    let raw = per_trigger(lock_triggers(&HOOKED), lock_triggers(&LEVELS));
    Triggers {
        left: super::ps5_trigger::scale_encoded(raw.left, intensity),
        right: super::ps5_trigger::scale_encoded(raw.right, intensity),
    }
}

/// Each trigger's effect: the title's own (from the hook) when it has one on
/// that trigger, else the level `SetRumble` carries for it. The title keeps
/// an effect until it changes or releases it, so an effect on one trigger
/// must not hide the other trigger's level.
fn per_trigger(built: Triggers, levels: Triggers) -> Triggers {
    let pick = |own: Trigger, level: Trigger| if own[0] != 0 { own } else { level };
    Triggers {
        left: pick(built.left, levels.left),
        right: pick(built.right, levels.right),
    }
}

/// The least time a pad that did not take an output report is left alone
/// before the report is tried again: a write waits up to 100 ms, and a pad
/// that takes none must not hold its reader's input up at every report.
/// The reader checks what is owed whenever an input report arrives and,
/// when a pad stays silent, wakes at the next retry deadline instead of
/// leaving rumble or triggers stuck until the next input packet arrives.
#[cfg(any(windows, test))]
const RESEND_MS: u64 = 250;

/// The longest pause between tries of the same report: each time in a row
/// it does not go out doubles the pause, from [`RESEND_MS`] up to this, so
/// a pad that reads but takes no output report costs its reader one
/// write's wait every few seconds and not twice a second. One that goes
/// out ends it, and so does the title wanting something else, which waits
/// [`RESEND_MS`] only.
#[cfg(any(windows, test))]
const RESEND_MOST_MS: u64 = 4000;

/// A pad in full-report mode sends reports all the time (hundreds a
/// second); this long without one and we ask it whether it is still
/// there. Over Bluetooth Windows can keep the device after the pad is
/// switched off or out of range, and a read then waits for ever.
#[cfg(any(windows, test))]
const QUIET_MS: u32 = 500;

/// What a pad is asked to hold: motor speeds, trigger effects, lightbar.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    motors: (u16, u16),
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
}

/// A report that did not go out: when, what it asked for, and how many
/// reports asking for the same in a row have failed, it among them. The
/// growing pause is for that same report tried again; once the title
/// wants something else, the short pause is all that is waited.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Failed {
    at: std::time::Instant,
    target: Target,
    failures: u32,
}

/// What a pad was last sent, as far as it is known to hold it: the motor
/// speeds, the trigger effects and the lightbar colour. A report that did
/// not go out (a Bluetooth write that timed out) changes none of it, so
/// what the title wants is still owed and sent again after a pause
/// ([`RESEND_MS`], longer while reports keep failing): else motors the title
/// stopped ran on, and a trigger it released stayed stiff, until the title
/// next changed them.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    motors: (u16, u16),
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
    /// The last report, if it did not go out.
    failed: Option<Failed>,
}

#[cfg(any(windows, test))]
impl Held {
    /// A new connection: its motors are still. A pad keeps the last trigger
    /// effect it was sent (a run that ended, or crashed, with one set
    /// leaves it stiff); as if one were set, so the first report releases
    /// both triggers.
    fn new() -> Self {
        Self {
            motors: (0, 0),
            triggers: Triggers {
                left: [0xFF; 11],
                right: [0xFF; 11],
            },
            lightbar: None,
            failed: None,
        }
    }

    /// The pause after the `failures`th report in a row that did not go
    /// out: [`RESEND_MS`], doubled by each one, at most [`RESEND_MOST_MS`].
    fn pause(failures: u32) -> std::time::Duration {
        let ms = RESEND_MS << failures.saturating_sub(1).min(16);
        std::time::Duration::from_millis(ms.min(RESEND_MOST_MS))
    }

    /// Whether `target` differs from what the pad is known to hold.
    fn differs(&self, target: Target) -> bool {
        target.motors != self.motors
            || target.triggers != self.triggers
            || (target.lightbar.is_some() && target.lightbar != self.lightbar)
    }

    /// Backoff pause for `target` given the previous failure record.
    fn retry_pause(failed: Failed, target: Target) -> std::time::Duration {
        Self::pause(if failed.target == target {
            failed.failures
        } else {
            1
        })
    }

    /// Whether the pad is owed a report now: what is wanted is not what it
    /// holds, and the pause after a report that did not go out is over.
    /// That pause grows only for the report that failed: something else
    /// wanted since waits the short one, counted from the same failure, so
    /// it is not held behind a pause earned by a report nobody wants now.
    fn owes(&self, target: Target, now: std::time::Instant) -> bool {
        self.differs(target)
            && self.failed.is_none_or(|failed| {
                now.saturating_duration_since(failed.at) >= Self::retry_pause(failed, target)
            })
    }

    /// Remaining milliseconds until [`Self::owes`] becomes true for `target`
    /// at `now`: `None` when nothing is owed, `Some(0)` when already due, or
    /// the remaining backoff rounded up to at least 1 ms so a silent wait
    /// wakes promptly once the backoff expires.
    fn next_retry_wait_ms(&self, target: Target, now: std::time::Instant) -> Option<u32> {
        if !self.differs(target) {
            return None;
        }
        let Some(failed) = self.failed else {
            return Some(0);
        };
        let pause = Self::retry_pause(failed, target);
        let elapsed = now.saturating_duration_since(failed.at);
        let Some(remaining) = pause.checked_sub(elapsed) else {
            return Some(0);
        };
        if remaining.is_zero() {
            return Some(0);
        }
        let ms = remaining.as_nanos().div_ceil(1_000_000);
        Some(u32::try_from(ms).unwrap_or(u32::MAX).max(1))
    }

    /// Writes a report for `target` through `write` (true if it went out)
    /// and notes how it went. The time is read from `clock` once `write` is
    /// back, not before: a write that does not go out can take its whole
    /// wait (100 ms), and the pause counts from the end of the failed write,
    /// so it is not that much shorter.
    fn send(
        &mut self,
        target: Target,
        write: impl FnOnce() -> bool,
        clock: impl FnOnce() -> std::time::Instant,
    ) -> bool {
        let ok = write();
        self.wrote(ok, target, clock());
        ok
    }

    /// A report with these was written: `ok` if it went out; `now` is when
    /// the write came back.
    fn wrote(&mut self, ok: bool, target: Target, now: std::time::Instant) {
        if ok {
            *self = Self {
                motors: target.motors,
                triggers: target.triggers,
                // `None` leaves the LED untouched, so keep any prior colour for exit reset.
                lightbar: target.lightbar.or(self.lightbar),
                failed: None,
            };
        } else {
            // Counted on from the last failure only if it asked the same.
            let before = self.failed.filter(|failed| failed.target == target);
            self.failed = Some(Failed {
                at: now,
                target,
                failures: before.map_or(1, |failed| failed.failures.saturating_add(1)),
            });
        }
    }

    /// Builds and sends the output report for `target` when it is owed now,
    /// returning `None` when nothing is owed or `output_len == 0`, otherwise
    /// whether the write went out.
    fn send_if_owed(
        &mut self,
        pad: Sony,
        bluetooth: bool,
        output_len: usize,
        target: Target,
        write: impl FnOnce(&[u8]) -> bool,
        mut clock: impl FnMut() -> std::time::Instant,
    ) -> Option<bool> {
        if output_len == 0 || !self.owes(target, clock()) {
            return None;
        }
        let outgoing_triggers = resolve_trigger_transition(self.triggers, target.triggers);
        let report = rumble_report_with_lightbar(
            pad,
            bluetooth,
            output_len,
            target.motors.0,
            target.motors.1,
            outgoing_triggers,
            target.lightbar,
        );
        Some(self.send(target, || write(&report), &mut clock))
    }
}

/// Output-report retry state for an open pad reader, keeping one failure
/// log per consecutive write-failure streak.
#[cfg(any(windows, test))]
struct OutputRetry {
    held: Held,
    write_failed: bool,
    pad: Sony,
    bluetooth: bool,
    output_len: usize,
}

#[cfg(any(windows, test))]
impl OutputRetry {
    fn new(pad: Sony, bluetooth: bool, output_len: usize) -> Self {
        Self {
            held: Held::new(),
            write_failed: false,
            pad,
            bluetooth,
            output_len,
        }
    }

    fn can_write(&self) -> bool {
        self.output_len > 0
    }

    /// Sends `target` when owed, updating `write_failed` and logging once when
    /// reports stop going out.
    fn send_if_owed(
        &mut self,
        target: Target,
        write: impl FnOnce(&[u8]) -> bool,
        clock: impl FnMut() -> std::time::Instant,
        releasing: impl FnOnce() -> bool,
    ) -> Option<bool> {
        let outcome = self.held.send_if_owed(
            self.pad,
            self.bluetooth,
            self.output_len,
            target,
            write,
            clock,
        );
        if let Some(ok) = outcome {
            if ok {
                // Said again the next time reports stop going out.
                self.write_failed = false;
            } else if !self.write_failed && !releasing() {
                self.write_failed = true;
                tracing::info!(
                    pad = self.pad.name(),
                    bluetooth = self.bluetooth,
                    "a PlayStation pad rumble report did not go out"
                );
            }
        }
        outcome
    }
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeoutOutcome {
    Continue,
    Exit(&'static str),
}

/// Coordinates the [`QUIET_MS`] silence probe and [`Held::next_retry_wait_ms`]
/// output-report retries while waiting on a pending HID read.
#[cfg(any(windows, test))]
struct QuietWait {
    quiet_start: std::time::Instant,
}

#[cfg(any(windows, test))]
impl QuietWait {
    fn new(now: std::time::Instant) -> Self {
        Self { quiet_start: now }
    }

    /// Returns the next overlapped wait timeout in milliseconds, clamped to
    /// at least 1 ms and never exceeding the remaining [`QUIET_MS`] budget.
    fn wait_ms(&self, output: &OutputRetry, target: Target, now: std::time::Instant) -> u32 {
        let quiet_elapsed = now.saturating_duration_since(self.quiet_start);
        let quiet_elapsed_ms = u64::try_from(quiet_elapsed.as_millis()).unwrap_or(u64::MAX);
        let quiet_left_ms = u64::from(QUIET_MS).saturating_sub(quiet_elapsed_ms);
        let retry_ms = output
            .can_write()
            .then(|| output.held.next_retry_wait_ms(target, now))
            .flatten();
        let wait_ms = retry_ms
            .map_or(quiet_left_ms, |r| quiet_left_ms.min(u64::from(r)))
            .max(1);
        u32::try_from(wait_ms).unwrap_or(u32::MAX)
    }

    /// Handles a wait timeout by checking shutdown, retrying any owed output
    /// report, and running `on_quiet` only once [`QUIET_MS`] has elapsed.
    fn on_timeout(
        &mut self,
        output: &mut OutputRetry,
        target: Target,
        write: impl FnOnce(&[u8]) -> bool,
        mut clock: impl FnMut() -> std::time::Instant,
        mut releasing: impl FnMut() -> bool,
        on_quiet: impl FnOnce() -> bool,
    ) -> TimeoutOutcome {
        if releasing() {
            return TimeoutOutcome::Exit("exiting");
        }
        if output.can_write() {
            output.send_if_owed(target, write, &mut clock, &mut releasing);
            if releasing() {
                return TimeoutOutcome::Exit("exiting");
            }
        }
        let quiet_elapsed = clock().saturating_duration_since(self.quiet_start);
        if quiet_elapsed >= std::time::Duration::from_millis(u64::from(QUIET_MS)) {
            if !on_quiet() {
                return TimeoutOutcome::Exit("not answering");
            }
            self.quiet_start = clock();
        }
        TimeoutOutcome::Continue
    }
}

/// Executes an overlapped output-report write lifecycle:
/// - `start`: begins the write, returning `false` on immediate non-pending failure.
/// - `wait`: waits up to `WRITE_MS`, returning `true` when completed within the timeout.
/// - `drain`: cancels and drains any still-pending write, returning `(completed, bytes_written)`.
///
/// Confirmed full transfers (`completed && bytes_written == report_len`) return `true`
/// even when the timeout races with normal write completion, so `Held` records what
/// reached the pad and a subsequent return to idle sends the corrective stop.
#[cfg(any(windows, test))]
fn write_report_with<S>(
    report_len: usize,
    state: &mut S,
    start: impl FnOnce(&mut S) -> bool,
    wait: impl FnOnce(&S) -> bool,
    drain: impl FnOnce(&S) -> (bool, u32),
) -> bool {
    if report_len == 0 || !start(state) {
        return false;
    }
    if wait(state) {
        return true;
    }
    let (completed, put) = drain(state);
    completed && usize::try_from(put) == Ok(report_len)
}

/// Resolves the hardware report triggers from the previous sent state and the
/// newly desired state: if a previously active trigger (`mode != 0 && mode != 0x05`)
/// drops to zero, emit `effect_off()` (`0x05`) so the hardware releases it.
pub(super) fn resolve_trigger_transition(sent: Triggers, wanted: Triggers) -> Triggers {
    let transition = |prev: Trigger, next: Trigger| -> Trigger {
        if next[0] != 0 {
            next
        } else if prev[0] != 0 && prev[0] != 0x05 {
            effect_off()
        } else {
            [0u8; 11]
        }
    };
    Triggers {
        left: transition(sent.left, wanted.left),
        right: transition(sent.right, wanted.right),
    }
}

/// The title's trigger levels from `SetRumble` (`params[2]`, `params[3]`).
pub(super) fn set_levels(left: f32, right: f32) {
    if RELEASING.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let mut levels = LEVELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *levels = Triggers {
        left: vibration(left),
        right: vibration(right),
    };
}

/// `LARP_DS_TRIGGER_RUMBLE=wall`, as [`larp_core::switch::word`] reads it.
fn parse_wall_mode(raw: Option<&str>) -> bool {
    let raw = raw.map(std::ffi::OsStr::new);
    larp_core::switch::word_in("LARP_DS_TRIGGER_RUMBLE", raw, &["wall"]).is_some()
}

fn trigger_rumble_wall() -> bool {
    static WALL: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        parse_wall_mode(std::env::var("LARP_DS_TRIGGER_RUMBLE").ok().as_deref())
    });
    *WALL
}

/// Maps a scalar trigger rumble level (`0.0..=1.0`) to DualSense adaptive-trigger
/// vibration (`0x26`) with dynamic frequency (`28..=80` Hz), or `0x21` rigid wall
/// when `LARP_DS_TRIGGER_RUMBLE=wall`.
fn vibration(level: f32) -> Trigger {
    vibration_for_mode(level, trigger_rumble_wall())
}

fn vibration_for_mode(level: f32, wall: bool) -> Trigger {
    if level <= 0.0 {
        return [0u8; 11];
    }
    let clamped = level.clamp(0.0, 1.0);
    let force = (clamped * 7.0).round() as u8;
    // Preserve #875: never emit all-zones-enabled mode 0x26/0x21 with packed
    // force=0, which DualSense latches as resistance level 1.
    if force == 0 {
        return [0u8; 11];
    }
    if wall {
        zone_effect(0x21, force, 0)
    } else {
        let freq = (28.0 + clamped * 52.0).round() as u8;
        zone_effect(0x26, force, freq)
    }
}

/// Where the title's `pad` class apply lives in the 1.0.2.1 image, and the
/// vtable slot that holds it (also the base vtable's slot 22).
#[cfg(windows)]
const APPLY_RVA: usize = 0xc16250;
#[cfg(windows)]
const APPLY_SLOT_RVA: usize = 0x65f1cf0;
/// Upper bound on the mapped image, for validating pointers the title passes.
#[cfg(windows)]
const IMAGE_MAX: usize = 0xb06c200;

/// The light bar colour the title's own effects asked for last (target 4 of
/// its effect objects: type 1 sets the colour from the bytes at +0x10, type 2
/// puts the default back), as the PS5 build shows it (police lights and the
/// like). From lobomfz/VIctory-xmem#273 (`pad_effects.rs`). `None`: the pad's
/// own colour, or `LARP_DS_LIGHTBAR`'s.
static TITLE_LIGHTBAR: std::sync::Mutex<Option<[u8; 3]>> = std::sync::Mutex::new(None);

/// Optional live override set from the F10 settings menu:
/// - `None`: no menu override yet (follow `LARP_DS_LIGHTBAR` env, else title)
/// - `Some(None)`: menu explicitly picked `dynamic` (follow title)
/// - `Some(Some(rgb))`: menu picked a fixed color (or `off`)
static LIVE_LIGHTBAR: std::sync::Mutex<Option<Option<[u8; 3]>>> = std::sync::Mutex::new(None);

/// Updates the DualSense light bar live from the F10 settings menu (`None` or
/// `"dynamic"` returns control to the title's live PS5 light bar effects).
pub(super) fn set_live_lightbar(spec: Option<&str>) {
    let parsed = spec.and_then(|s| {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("dynamic") {
            None
        } else {
            parse_lightbar_color(s)
        }
    });
    if parsed.is_none() {
        let mut title = TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if title.is_none() {
            *title = Some(LIGHTBAR_DEFAULT);
        }
    }
    *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(parsed);
}

/// The light bar to show: live F10 override when chosen, else `LARP_DS_LIGHTBAR`,
/// else the title's live PS5 light bar colour.
pub(super) fn lightbar() -> Option<[u8; 3]> {
    let live = *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match live {
        Some(Some(rgb)) => Some(rgb),
        Some(None) => *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        None => configured_lightbar().or_else(|| {
            *TITLE_LIGHTBAR
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }),
    }
}

/// The colour the PS5 build puts back with a type 2 effect on the light bar.
const LIGHTBAR_DEFAULT: [u8; 3] = [0, 0, 0x40];

/// Points the title's pad apply at [`apply_hook`], which forwards the effects
/// it builds and then runs the original, and installs the PS5 R2 vehicle notch
/// and rumble curve. Placed unless `LARP_DS_TRIGGERS=0` (or `LARP_DUALSENSE=0`
/// in auto mode), and only when the slot still holds the expected function.
/// Hooks activate automatically when a PlayStation pad is present at startup or
/// connects later, leaving Xbox controllers untouched while none is connected.
#[cfg(windows)]
pub(super) fn install_hook() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    CONNECTED_NOW.store(present(), Ordering::Release);
    if !hooks_enabled() {
        tracing::debug!("adaptive triggers: disabled (LARP_DS_TRIGGERS=0 or LARP_DUALSENSE=0)");
        return;
    }
    let active = enabled();
    let Some(base) = crate::runtime::main_image() else {
        return;
    };
    let size = crate::runtime::image_size(base);
    if APPLY_SLOT_RVA + std::mem::size_of::<usize>() > size {
        return;
    }
    let slot = (base + APPLY_SLOT_RVA) as *mut usize;
    let original = base + APPLY_RVA;
    // SAFETY: the slot is in the mapped image's read-only data.
    if unsafe { std::ptr::read_volatile(slot) } != original {
        tracing::debug!("adaptive triggers: the pad apply slot is not this build's");
        return;
    }
    let mut old = 0;
    // SAFETY: the slot is inside the mapped image.
    if unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        )
    } == 0
    {
        tracing::warn!("adaptive triggers: could not make the pad apply slot writable");
        return;
    }
    // SAFETY: writable now, and the original is called before it is replaced.
    unsafe { std::ptr::write_volatile(slot, apply_hook as *const () as usize) };
    // SAFETY: restore the page's protection.
    unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            old,
            &mut old,
        )
    };
    ORIGINAL.store(original, Ordering::Release);
    if active {
        tracing::info!("adaptive triggers: forwarding the title's DualSense effects");
    } else {
        tracing::info!(
            "adaptive triggers: hooks ready in standby (will activate automatically when a PlayStation pad connects; LARP_DS_TRIGGERS=0 disables)"
        );
    }
    let log = env_flag("LARP_PAD_EFFECTS_LOG");
    // SAFETY: `base` is the mapped title image (`size` bytes) and title
    // code is not running yet.
    unsafe {
        larp_loader::vehicle_notch::install(base, size, log, active);
        larp_loader::ps5_rumble::install(base, size, active);
    }
}

#[cfg(windows)]
static ORIGINAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn apply_hook(
    pad: *mut std::ffi::c_void,
    list: *const std::ffi::c_void,
) -> u8 {
    use std::sync::atomic::Ordering;
    larp_loader::vehicle_notch::set_pad(pad as usize);
    let original = ORIGINAL.load(Ordering::Acquire);
    if original == 0 {
        return 0;
    }
    // SAFETY: the slot held this function until [`install_hook`] replaced it.
    let original: unsafe extern "system" fn(*mut std::ffi::c_void, *const std::ffi::c_void) -> u8 =
        unsafe { std::mem::transmute(original) };
    // SAFETY: forwarded from the title's call.
    let result = unsafe { original(pad, list) };
    if enabled()
        && !RELEASING.load(Ordering::Acquire)
        && let Some(base) = crate::runtime::main_image()
    {
        // SAFETY: the list is the title's, and `capture` checks every pointer.
        unsafe { capture(base, list) };
    }
    result
}

/// Logs each effect kind and target the first time the title sends it.
#[cfg(windows)]
fn note_target(ty: i32, target: u32) {
    static SEEN: std::sync::Mutex<Vec<(i32, u32)>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() < 64 && !seen.contains(&(ty, target)) {
        seen.push((ty, target));
        tracing::info!(kind = ty, target, "adaptive triggers: first effect of this kind for this target (0/1 motors, 2 L2, 3 R2, 4 light bar)");
    }
}

/// Reads the effect objects the title built and keeps the last one of each
/// trigger. The list is `{ pointer, count }` at `list`.
#[cfg(windows)]
unsafe fn capture(base: usize, list: *const std::ffi::c_void) {
    // The title sends an effect when it changes, not every frame: a trigger
    // keeps its effect until the title sends another or releases it.
    if list.is_null() {
        return;
    }
    // SAFETY: the title passes this layout.
    let objects =
        unsafe { std::ptr::read_unaligned(list.cast::<*const *const std::ffi::c_void>()) };
    let count = unsafe { std::ptr::read_unaligned((list as *const u8).add(8).cast::<u32>()) };
    if objects.is_null() || count == 0 || count > 64 {
        return;
    }
    let in_image = |address: usize, size: usize| {
        address >= base && address.saturating_add(size) <= base.saturating_add(IMAGE_MAX)
    };
    let mut found = lock_triggers(&HOOKED);
    for index in 0..count as usize {
        // SAFETY: checked pointer array.
        let object = unsafe { std::ptr::read_unaligned(objects.add(index)) };
        // The objects are heap allocations; only their vtable and getter
        // have to be in the title image.
        if object.is_null() {
            continue;
        }
        // SAFETY: the object starts with its vtable.
        let vtable = unsafe { std::ptr::read_unaligned(object.cast::<usize>()) };
        if !in_image(vtable, 16) {
            continue;
        }
        // SAFETY: the type getter is the object's second vtable method.
        let getter = unsafe { std::ptr::read_unaligned((vtable as *const usize).add(1)) };
        if !in_image(getter, 1) {
            continue;
        }
        let getter: unsafe extern "system" fn(*const std::ffi::c_void) -> i32 =
            unsafe { std::mem::transmute(getter) };
        // SAFETY: a method of this object's vtable.
        let ty = unsafe { getter(object) };
        // SAFETY: the object has its target at +8 and its values from +0x10.
        let target = unsafe { std::ptr::read_unaligned((object as *const u8).add(8).cast::<u32>()) };
        let values = unsafe { std::ptr::read_unaligned((object as *const u8).add(0x10).cast::<[u8; 16]>()) };
        note_target(ty, target);
        // Targets: 0 and 1 the rumble motors (they reach the pad as rumble
        // already), 2 L2, 3 R2, 4 the light bar (lobomfz/VIctory-xmem#273).
        if target == 4 {
            let colour = match ty {
                1 => Some([values[0], values[1], values[2]]),
                2 => Some(LIGHTBAR_DEFAULT),
                _ => None,
            };
            if let Some(colour) = colour {
                *TITLE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(colour);
            }
            continue;
        }
        let slot = match target {
            2 => &mut found.left,
            3 => &mut found.right,
            _ => continue,
        };
        let Some(effect) = super::ps5_trigger::decode(ty, &values) else {
            continue;
        };
        // A release is no effect: the pad loop sends the pad its release.
        let bytes = super::ps5_trigger::encode(effect);
        *slot = if bytes[0] == 0x05 { [0; 11] } else { bytes };
    }
    *HOOKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = found;
}

/// The D-pad hat (low nibble of the first button byte): 0 up, clockwise in
/// eighths, 8 and above centred.
fn hat(value: u8) -> u32 {
    match value & 0xF {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => RIGHT | DOWN,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => LEFT | UP,
        _ => 0,
    }
}

/// Face buttons in the first button byte, the rest in the second and third
/// (the PS button and the mute button have no console pad button). Both pads
/// lay the three bytes out alike; the DualShock 4's Share is the
/// DualSense's Create.
const BUTTONS: [(usize, u8, u32); 11] = [
    (0, 0x10, X), // square
    (0, 0x20, A), // cross
    (0, 0x40, B), // circle
    (0, 0x80, Y), // triangle
    (1, 0x01, LEFT_SHOULDER),
    (1, 0x02, RIGHT_SHOULDER),
    (1, 0x10, VIEW), // create
    (1, 0x20, MENU), // options
    (1, 0x40, LEFT_STICK),
    (1, 0x80, RIGHT_STICK),
    (2, 0x02, VIEW), // touchpad click
];
/// Offsets of `(sticks, triggers, buttons)` inside a Sony HID input report.
fn report_offsets(pad: Sony, report_id: u8, bluetooth: bool) -> Option<(usize, usize, usize)> {
    match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => Some((1, 5, 8)),
        (Sony::DualSense, 0x31, true) => Some((2, 6, 9)),
        (Sony::DualSense, 0x01, true) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x01, _) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x11, _) => Some((3, 10, 7)),
        _ => None,
    }
}

/// Raw `(create_or_share_held, touchpad_click_held)` bits for a Sony HID report.
#[cfg(any(windows, test))]
fn raw_clicks(pad: Sony, report: &[u8], bluetooth: bool) -> (bool, bool) {
    let Some(&report_id) = report.first() else {
        return (false, false);
    };
    let Some((_, _, buttons)) = report_offsets(pad, report_id, bluetooth) else {
        return (false, false);
    };
    if report.len() < buttons + 3 {
        return (false, false);
    }
    let bytes = &report[buttons..buttons + 3];
    (bytes[1] & 0x10 != 0, bytes[2] & 0x02 != 0)
}

/// Applies a split-click right-half override (`VIEW` -> `MENU`) while keeping
/// `VIEW` set if Create/Share is held simultaneously.
#[cfg(any(windows, test))]
fn apply_split_click(state: &mut PadState, create_held: bool) {
    if !create_held {
        state.buttons &= !VIEW;
    }
    state.buttons |= MENU;
}

/// The pad in one input report, `None` for a report of another kind.
/// `bluetooth`: the pad is connected over Bluetooth, where the DualSense's
/// full report is 0x31 (one byte further in) and 0x01 is the short report
/// the pad sends before it was asked for the full one. The DualShock 4's
/// 0x01 is the same report over USB and Bluetooth (buttons before the
/// triggers, as in the DualSense's short one), and its full Bluetooth report
/// 0x11 is that two bytes further in; 0x11 is never a USB report, so it
/// needs no transport.
pub(super) fn parse(pad: Sony, report: &[u8], bluetooth: bool) -> Option<PadState> {
    // Offsets of the sticks (LX LY RX RY), the triggers (L2 R2) and the
    // three button bytes.
    let (sticks, triggers, buttons) = report_offsets(pad, *report.first()?, bluetooth)?;
    if report.len() < sticks + 4 || report.len() < triggers + 2 || report.len() < buttons + 3 {
        return None;
    }
    let bytes = &report[buttons..buttons + 3];
    // 0 to 255 with 128 centred; down is positive on the pad, up here.
    let axis = |v: u8| ((f32::from(v) - 127.5) / 127.5).clamp(-1.0, 1.0);
    Some(PadState {
        buttons: BUTTONS
            .iter()
            .filter(|&&(byte, mask, _)| bytes[byte] & mask != 0)
            .fold(hat(bytes[0]), |all, &(_, _, bit)| all | bit),
        left_trigger: f32::from(report[triggers]) / 255.0,
        right_trigger: f32::from(report[triggers + 1]) / 255.0,
        left_x: axis(report[sticks]),
        left_y: -axis(report[sticks + 1]),
        right_x: axis(report[sticks + 2]),
        right_y: -axis(report[sticks + 3]),
    })
}

/// How far a DualSense trigger has to travel to read as fully pressed: 95%.
///
/// The Xbox build's input checks ask for a press of very nearly 1.0 in
/// places, and a DualSense trigger often stops a few percent short of its
/// end: from wear or unit to unit, and further under the PS5 build's
/// resistance, which larp adds. One player's L2 read 0.97-0.98 on a normal
/// full press in any program (1.0 only when forced), peaked at 243-249 of
/// 255 under a title's resistance, and neither the title's hold-both prompt
/// nor its workout reps (no resistance) counted.
#[cfg(any(windows, test))]
const FULL_PRESS: f32 = 0.95;

/// Rescales both triggers so that [`FULL_PRESS`] of their travel reads as
/// 1.0, keeping the pull proportional below it.
#[cfg(any(windows, test))]
fn full_press_short_of_end(state: &mut PadState) {
    let stretch = |value: f32| (value / FULL_PRESS).min(1.0);
    state.left_trigger = stretch(state.left_trigger);
    state.right_trigger = stretch(state.right_trigger);
}

/// The Bluetooth address in a pairing feature report (0x09, the address at
/// 1..7 on both transports), `None` when it is too short or all zeros.
fn mac(pairing: &[u8]) -> Option<[u8; 6]> {
    let mac: [u8; 6] = pairing.get(1..7)?.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

/// The Bluetooth address in the serial number Windows gives a Bluetooth HID
/// device (twelve hex digits, the first byte first as the address is
/// written; separators allowed), in the pairing report's order (last byte
/// first), `None` for anything else. A DualShock 4 on Bluetooth has no
/// pairing report to ask, and without the address its USB twin is not
/// recognised: only that is lost when this reads nothing.
fn serial_mac(serial: &str) -> Option<[u8; 6]> {
    let digits: Vec<u8> = serial
        .bytes()
        .filter(|c| !matches!(c, b':' | b'-'))
        .map(|c| char::from(c).to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    if digits.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    // Last byte first.
    for (byte, pair) in mac.iter_mut().rev().zip(digits.chunks(2)) {
        *byte = pair[0] << 4 | pair[1];
    }
    (mac != [0; 6]).then_some(mac)
}

/// The DualShock 4 adapter's report while no pad is paired with it: bit 2
/// of byte 31 of its 64-byte USB report, which a pad (wired or through the
/// adapter) leaves clear (as Linux's `hid-sony` reads it).
fn dongle_empty(report: &[u8]) -> bool {
    report.len() >= 64 && report[0] == 0x01 && report[31] & 0x04 != 0
}

/// CRC-32 (IEEE) as Sony's Bluetooth output reports carry it.
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for byte in parts.iter().flat_map(|p| p.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// The output report that sets the motors (`low` the left, heavy one;
/// `high` the right, light one) and, on a DualSense, the adaptive-trigger
/// effects in `triggers`. Over Bluetooth the report is 78 bytes ending in
/// its CRC (seeded with 0xA2, the HID output header). Windows takes a write
/// as long as the device's longest output report (`length`, 547 bytes for
/// these pads over Bluetooth), so the report is padded with zeros to that
/// after the CRC, which stays at 74.
#[cfg(test)]
pub(super) fn rumble_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
) -> Vec<u8> {
    rumble_report_with_lightbar(pad, bluetooth, length, low, high, triggers, None)
}

pub(super) fn rumble_report_with_lightbar(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
) -> Vec<u8> {
    let (low, high) = ((low >> 8) as u8, (high >> 8) as u8);
    let min_usb = if pad == Sony::DualSense && lightbar.is_some() {
        48
    } else {
        32
    };
    let mut r = vec![0u8; if bluetooth { 78 } else { length.max(min_usb) }];
    // Where the part both transports share (flags, then the motors) starts.
    let common = match (pad, bluetooth) {
        (Sony::DualSense, false) => {
            r[0] = 0x02;
            1
        }
        (Sony::DualSense, true) => {
            r[0] = 0x31;
            r[1] = 0x00; // sequence 0
            r[2] = 0x10; // the tag Sony's driver sends
            3
        }
        (Sony::DualShock4, false) => {
            r[0] = 0x05;
            1
        }
        (Sony::DualShock4, true) => {
            r[0] = 0x11;
            r[1] = 0xC0; // a HID report, with a CRC
            3
        }
    };
    // DualSense: compatible vibration and haptics select, plus the triggers
    // that carry an effect. DualShock 4: motors, plus RGB light bar when set.
    r[common] = match pad {
        Sony::DualSense => 0x03,
        Sony::DualShock4 => 0x01,
    };
    let motors = match pad {
        Sony::DualSense => common + 2,
        Sony::DualShock4 => common + 3,
    };
    r[motors] = high;
    r[motors + 1] = low;
    match pad {
        Sony::DualSense => {
            if triggers.right[0] != 0 {
                r[common] |= 0x04;
                r[common + 10..common + 21].copy_from_slice(&triggers.right);
            }
            if triggers.left[0] != 0 {
                r[common] |= 0x08;
                r[common + 21..common + 32].copy_from_slice(&triggers.left);
            }
            if let Some([red, green, blue]) = lightbar
                && r.len() > common + 46
            {
                // DS_OUTPUT_VALID_FLAG1_LIGHTBAR_CONTROL_ENABLE (0x04)
                r[common + 1] |= 0x04;
                r[common + 38] |= 0x02; // lightbar setup enable
                r[common + 41] = 0x02; // enable LEDs immediately
                r[common + 44] = red;
                r[common + 45] = green;
                r[common + 46] = blue;
            }
        }
        Sony::DualShock4 => {
            if let Some([red, green, blue]) = lightbar
                && r.len() > common + 7
            {
                // DS4_OUTPUT_VALID_FLAG0_LED (0x02): RGB at common+5..=common+7
                // (USB bytes 6..=8, Bluetooth bytes 8..=10).
                r[common] |= 0x02;
                r[common + 5] = red;
                r[common + 6] = green;
                r[common + 7] = blue;
            }
        }
    }
    if bluetooth {
        let crc = crc32(&[&[0xA2], &r[..74]]);
        r[74..].copy_from_slice(&crc.to_le_bytes());
        r.resize(length.max(78), 0);
    }
    r
}

/// Builds the shutdown output report sent when the game exits: stops both
/// rumble motors, explicitly releases both DualSense adaptive triggers (`0x05`),
/// and optionally restores the default light bar colour if the title changed it.
pub(super) fn release_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    reset_lightbar: bool,
) -> Vec<u8> {
    rumble_report_with_lightbar(
        pad,
        bluetooth,
        length,
        0,
        0,
        Triggers {
            left: effect_off(),
            right: effect_off(),
        },
        reset_lightbar.then_some(LIGHTBAR_DEFAULT),
    )
}

#[cfg(windows)]
pub(super) use host::{hid_paths, pads_into, rumble, stop_rumble};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Auto,
    Both,
}

fn parse_dualsense_mode(raw: Option<&str>) -> Mode {
    let Some(val) = raw.map(str::trim) else {
        return Mode::Auto;
    };
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return Mode::Off;
    }
    if val == "1" {
        return Mode::Both;
    }
    Mode::Auto
}

/// `LARP_DUALSENSE`, named before the DualShock 4 was read and kept for
/// both: 0 reads no PlayStation pad, 1 reads them beside XInput's pads, and
/// anything else only while XInput lists none.
#[cfg(windows)]
pub(super) fn mode() -> Mode {
    static MODE: std::sync::LazyLock<Mode> = std::sync::LazyLock::new(|| {
        parse_dualsense_mode(std::env::var("LARP_DUALSENSE").ok().as_deref())
    });
    *MODE
}

/// Whether PlayStation capacitive touchpad world-map navigation should keep
/// the `mapmouse` map camera hooks installed even under `LARP_CONTROLS=pad`.
pub(crate) fn touchpad_map_enabled() -> bool {
    #[cfg(windows)]
    {
        mode() != Mode::Off && super::touchpad::mode().map_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether a PlayStation pad (DualSense, DualSense Edge or DualShock 4) is
/// connected, read from the HID device paths alone, without opening one:
/// the runner draws PlayStation prompts at the start when it is (unless
/// `LARP_PROMPTS=xbox`).
/// None with `LARP_DUALSENSE=0`, which reads no PlayStation pad.
#[cfg(windows)]
pub(super) fn present() -> bool {
    mode() != Mode::Off && hid_paths().iter().any(|path| in_path(&String::from_utf16_lossy(path)).is_some())
}

/// The PlayStation pad a HID device path names by its vendor and product
/// id: `vid_054c&pid_0ce6` on USB, `vid&0002054c_pid&0ce6` on Bluetooth.
pub(super) fn in_path(path: &str) -> Option<Sony> {
    let path = path.to_ascii_lowercase();
    let hex = |key: &str| -> Option<u16> {
        let at = path.find(key)? + key.len();
        u16::from_str_radix(path.get(at..at + 4)?, 16).ok()
    };
    let vendor = hex("vid_").or_else(|| hex("vid&0002"))?;
    let product = hex("pid_").or_else(|| hex("pid&"))?;
    Sony::of(vendor, product)
}

/// Read every XInput slot first: a takeover must release its HID owner before
/// even the lowest vacant slot tries to claim that device in this poll.
#[cfg(any(windows, test))]
pub(super) fn read_xinput_slots<T>(
    mut read: impl FnMut(usize) -> Option<T>,
    mut release_hid: impl FnMut(usize),
) -> [Option<T>; super::PADS] {
    std::array::from_fn(|slot| {
        let state = read(slot);
        if state.is_some() {
            release_hid(slot);
        }
        state
    })
}

/// Keep the device already routed to this slot, or take an unclaimed HID pad.
#[cfg(any(windows, test))]
pub(super) fn hid_for_slot(
    slot: usize,
    pads: &[(u64, PadState)],
    owner: impl Fn(usize) -> u64,
) -> Option<(u64, PadState)> {
    if pads.is_empty() {
        return None;
    }
    let current = owner(slot);
    pads.iter()
        .find(|(id, _)| *id == current)
        .or_else(|| pads.iter().find(|(id, _)| !(0..super::PADS).any(|i| owner(i) == *id)))
        .copied()
}

/// XInput does not identify the corresponding physical HID device. Prefer
/// it in automatic mode. If both sources are requested, retain the slot of
/// every connected HID pad unless that slot has been claimed by XInput.
#[cfg(test)]
pub(super) fn slots(
    mode: Mode,
    mut xinput: [Option<PadState>; super::PADS],
    assigned: &mut [Option<u64>; super::PADS],
    hid: impl FnOnce() -> Vec<(u64, PadState)>,
) -> [Option<PadState>; super::PADS] {
    if mode == Mode::Off || mode == Mode::Auto && xinput.iter().any(Option::is_some) {
        assigned.fill(None);
        return xinput;
    }
    let pads = hid();
    for (slot, owner) in xinput.iter_mut().zip(assigned.iter_mut()) {
        if slot.is_none()
            && let Some((_, state)) = pads.iter().find(|(id, _)| Some(*id) == *owner)
        {
            *slot = Some(*state);
        } else {
            *owner = None;
        }
    }
    for (id, state) in pads {
        if assigned.contains(&Some(id)) {
            continue;
        }
        let Some(slot) = xinput.iter().position(Option::is_none) else {
            break;
        };
        xinput[slot] = Some(state);
        assigned[slot] = Some(id);
    }
    xinput
}

#[cfg(windows)]
mod host {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
        HidD_GetSerialNumberString, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;

    use super::{
        CONNECTED_NOW, DONGLE, PadState, RELEASING, SONY, Sony, Triggers, apply_split_click,
        clear_effects, dongle_empty, effect_off, enabled, full_press_short_of_end, lightbar, mac,
        parse, raw_clicks, release_report, rumble_report_with_lightbar, serial_mac,
        sync_active_hooks, triggers,
    };

    /// How often to look for newly connected pads.
    const SCAN: Duration = Duration::from_secs(2);

    /// The longest a reader waits for a rumble report to go out before it
    /// gives up on it and reads on.
    const WRITE_MS: u32 = 100;

    struct Pad {
        /// This connection's: a pad that reconnects gets a new one.
        id: u64,
        /// The open HID handle (`HANDLE` as `usize`); valid while listed in [`PADS`].
        handle: usize,
        path: Vec<u16>,
        /// The pad's Bluetooth address, the same over USB and Bluetooth:
        /// one pad seen through both is opened once.
        mac: Option<[u8; 6]>,
        /// `None` until the first report, and while the pad is silent.
        state: Option<PadState>,
        /// Active virtual D-pad button pulse emitted by a touchpad swipe, merged
        /// on poll until its expiration so it never sticks if HID reports pause.
        touch_pulse: Option<(u32, Instant)>,
        /// The motor speeds (low, high) the title asked for last; the
        /// reader sends them when they change.
        rumble: (u16, u16),
        /// Set by the reader once it leaves the read loop to send its final
        /// exit release report, so a retry cancel cannot abort that write.
        releasing: bool,
    }

    /// The open pads, in the order they were found.
    static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());
    /// Notified whenever a pad reader finishes releasing and leaves [`PADS`].
    static RELEASED: Condvar = Condvar::new();

    fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
        PADS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Paths found to be a pad already open over its other transport, with
    /// its address: not opened again on every scan (two feature reports
    /// and a log line each time) while that pad stays open.
    static TWINS: Mutex<Vec<(Vec<u16>, [u8; 6])>> = Mutex::new(Vec::new());

    fn fill_states_at(pads: &[Pad], now: Instant, out: &mut Vec<(u64, PadState)>) {
        out.clear();
        out.extend(pads.iter().filter_map(|pad| {
            let mut state = pad.state?;
            if let Some((buttons, expires)) = pad.touch_pulse
                && now < expires
            {
                state.buttons |= buttons;
            }
            Some((pad.id, state))
        }));
    }

    fn fill_states(pads: &[Pad], out: &mut Vec<(u64, PadState)>) {
        fill_states_at(pads, Instant::now(), out);
    }

    /// Fills `out` with the open pads' latest states and connection ids, oldest
    /// connection first, without the pads that are silent or yet to report;
    /// the first call starts looking for them.
    pub(in super::super) fn pads_into(out: &mut Vec<(u64, PadState)>) {
        static STARTED: LazyLock<()> = LazyLock::new(|| {
            std::thread::spawn(|| {
                while !RELEASING.load(Ordering::Acquire) {
                    scan();
                    std::thread::sleep(SCAN);
                }
            });
        });
        LazyLock::force(&STARTED);
        let pads = lock();
        fill_states(&pads, out)
    }

    /// Asks pad `id` (a connection id from [`pads_into`]) to run its motors at
    /// these speeds; its reader sends them with the next report. A pad that
    /// went away is ignored.
    pub(in super::super) fn rumble(id: u64, low: u16, high: u16) {
        if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
            pad.rumble = (low, high);
        }
    }

    /// Stops rumble motors and releases DualSense adaptive triggers (`0x05`) on
    /// every open PlayStation pad before the process exits (#718, #875). Safe
    /// and idempotent when called repeatedly or before the PlayStation HID
    /// backend was ever initialized (does not start the scan thread). Cancels
    /// pending HID reads so each reader writes its release report immediately,
    /// and waits up to 250 ms for the writes to finish.
    pub(in super::super) fn stop_rumble() -> bool {
        stop_rumble_within(Duration::from_millis(250))
    }

    /// [`stop_rumble`], waiting at most `limit` for the pads to be released.
    pub(super) fn stop_rumble_within(limit: Duration) -> bool {
        RELEASING.store(true, Ordering::Release);
        CONNECTED_NOW.store(false, Ordering::Release);
        sync_active_hooks();
        clear_effects();
        let deadline = Instant::now() + limit;
        let mut pads = lock();
        if pads.is_empty() {
            return false;
        }
        let cancel_waiting = |pads: &mut Vec<Pad>| {
            for pad in pads.iter_mut() {
                pad.rumble = (0, 0);
                if !pad.releasing {
                    // SAFETY: `pad.handle` stays open until `read` removes it from `PADS`.
                    unsafe { CancelIoEx(pad.handle as HANDLE, std::ptr::null()) };
                }
            }
        };
        cancel_waiting(&mut pads);
        while !pads.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let step = left.min(Duration::from_millis(50));
            let (guard, wait_result) = RELEASED
                .wait_timeout(pads, step)
                .unwrap_or_else(PoisonError::into_inner);
            pads = guard;
            if wait_result.timed_out() && !pads.is_empty() {
                // Covers a reader that entered `ReadFile` just after the first cancel.
                cancel_waiting(&mut pads);
            }
        }
        true
    }

    /// Removes pad `id` from [`PADS`], updates [`CONNECTED_NOW`], wakes any
    /// waiting [`stop_rumble`] call, and deactivates PS5-only hooks when no
    /// PlayStation pad remains connected.
    pub(super) fn on_pad_disconnected(id: u64) {
        let any_open = {
            let mut pads = lock();
            pads.retain(|pad| pad.id != id);
            let any = !pads.is_empty();
            CONNECTED_NOW.store(any, Ordering::Release);
            RELEASED.notify_all();
            any
        };
        if !any_open {
            sync_active_hooks();
            if !enabled() {
                clear_effects();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn insert_test_pad(id: u64, releasing: bool) {
        lock().push(Pad {
            id,
            handle: 0,
            path: Vec::new(),
            mac: None,
            state: None,
            touch_pulse: None,
            rumble: (0x8000, 0x4000),
            releasing,
        });
        CONNECTED_NOW.store(true, Ordering::Release);
        sync_active_hooks();
    }

    /// Whether [`stop_rumble`] has stopped pad `id` and is waiting for it.
    #[cfg(test)]
    pub(super) fn test_pad_stopped(id: u64) -> bool {
        lock().iter().any(|pad| pad.id == id && pad.rumble == (0, 0))
    }

    #[cfg(test)]
    pub(super) fn test_pad_lock_free() -> bool {
        PADS.try_lock().is_ok()
    }

    #[cfg(test)]
    pub(super) fn test_pad_has_state(id: u64) -> bool {
        lock().iter().any(|pad| pad.id == id && pad.state.is_some())
    }

    #[cfg(test)]
    #[test]
    fn fill_states_reuses_capacity_and_skips_silent_pads() {
        let state = PadState {
            buttons: 0x4,
            ..Default::default()
        };
        let pad = |id, state, touch_pulse| Pad {
            id,
            handle: 0,
            path: Vec::new(),
            mac: None,
            state,
            touch_pulse,
            rumble: (0, 0),
            releasing: false,
        };
        let t0 = Instant::now();
        let pads = [
            pad(1, Some(state), Some((super::UP, t0 + Duration::from_millis(80)))),
            pad(2, None, Some((super::DOWN, t0 + Duration::from_millis(80)))),
        ];
        let mut out = Vec::with_capacity(2);
        out.push((99, PadState::default()));
        let pointer = out.as_ptr();
        let capacity = out.capacity();

        fill_states_at(&pads, t0 + Duration::from_millis(20), &mut out);
        assert_eq!(
            out,
            [(
                1,
                PadState {
                    buttons: 0x4 | super::UP,
                    ..Default::default()
                }
            )]
        );
        assert_eq!(out.capacity(), capacity);
        assert_eq!(out.as_ptr(), pointer);

        // Once expired, the swipe pulse stops merging automatically even without new HID reports.
        fill_states_at(&pads, t0 + Duration::from_millis(80), &mut out);
        assert_eq!(out, [(1, state)]);
    }

    #[cfg(test)]
    #[test]
    fn split_click_override_keeps_create_view_bit_when_both_held() {
        let mut only_touchpad = PadState {
            buttons: super::VIEW,
            ..Default::default()
        };
        apply_split_click(&mut only_touchpad, false);
        assert_eq!(only_touchpad.buttons, super::MENU);

        let mut with_create = PadState {
            buttons: super::VIEW,
            ..Default::default()
        };
        apply_split_click(&mut with_create, true);
        assert_eq!(with_create.buttons, super::VIEW | super::MENU);
    }

    /// Windows sizes each report buffer for its top-level HID collection.
    /// The calibration and pairing reports use the same feature buffer; an
    /// output report is written as long as `output`, 0 when the pad
    /// declares none (then it does not rumble).
    struct Reports {
        input: Vec<u8>,
        feature: Vec<u8>,
        output: usize,
    }

    impl Reports {
        fn for_device(handle: HANDLE) -> Option<Self> {
            let mut data = 0;
            // SAFETY: the device is open and the output is writable.
            if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
                return None;
            }
            let mut caps = HIDP_CAPS::default();
            // SAFETY: `data` was obtained above and is released after its last use.
            let status = unsafe { HidP_GetCaps(data, &mut caps) };
            unsafe { HidD_FreePreparsedData(data) };
            if status != HIDP_STATUS_SUCCESS
                || caps.InputReportByteLength == 0
                || caps.FeatureReportByteLength == 0
            {
                return None;
            }
            Some(Self {
                input: vec![0; usize::from(caps.InputReportByteLength)],
                feature: vec![0; usize::from(caps.FeatureReportByteLength)],
                output: usize::from(caps.OutputReportByteLength),
            })
        }
    }

    /// Feature report `id` into `buffer` (its first byte), `false` when the
    /// pad did not answer. A round trip to the pad, so over Bluetooth it also
    /// tells whether the pad is still there.
    fn feature(handle: HANDLE, id: u8, buffer: &mut [u8]) -> bool {
        buffer.fill(0);
        buffer[0] = id;
        // SAFETY: the buffer is as long as we say.
        unsafe { HidD_GetFeature(handle, buffer.as_mut_ptr().cast(), buffer.len() as u32) }
    }

    /// Asks for the calibration report: it switches a pad on Bluetooth to
    /// full reports (DualSense 0x31, DualShock 4 0x11), again after it
    /// reconnected; over USB it changes nothing. `false` when the pad did
    /// not answer.
    fn full_reports(handle: HANDLE, pad: Sony, buffer: &mut [u8]) -> bool {
        feature(handle, pad.full_reports_feature(), buffer)
    }

    /// The pad's Bluetooth address, `None` when it does not tell: from its
    /// pairing report, or for a DualShock 4 on Bluetooth (no pairing report
    /// there) from the serial number Windows gives the device.
    fn address(handle: HANDLE, pad: Sony, bluetooth: bool, buffer: &mut [u8]) -> Option<[u8; 6]> {
        if pad == Sony::DualShock4 && bluetooth {
            let mut serial = [0u16; 128];
            // SAFETY: the buffer is as long as we say, in bytes.
            let ok = unsafe {
                HidD_GetSerialNumberString(
                    handle,
                    serial.as_mut_ptr().cast(),
                    size_of_val(&serial) as u32,
                )
            };
            let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
            return ok
                .then(|| serial_mac(&String::from_utf16_lossy(&serial[..end])))
                .flatten();
        }
        feature(handle, pad.pairing_feature(), buffer)
            .then(|| mac(buffer))
            .flatten()
    }

    /// Writes one output report, waiting at most [`WRITE_MS`] for it;
    /// `false` when it did not go out (the reader then notices a pad that
    /// went away on its own).
    fn write(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
        let Ok(len) = u32::try_from(report.len()) else {
            return false;
        };
        // SAFETY: plain data; only the event is set.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        super::write_report_with(
            report.len(),
            &mut overlapped,
            |overlapped| {
                // SAFETY: the report and `overlapped` outlive the write:
                // `write_report_with` waits or drains to completion before returning once started.
                let started = unsafe {
                    WriteFile(
                        handle,
                        report.as_ptr(),
                        len,
                        std::ptr::null_mut(),
                        overlapped,
                    )
                };
                // SAFETY: plain query.
                started != 0 || unsafe { GetLastError() } == ERROR_IO_PENDING
            },
            |overlapped| {
                let mut put = 0;
                // SAFETY: the write started above.
                unsafe { GetOverlappedResultEx(handle, overlapped, &mut put, WRITE_MS, 0) != 0 }
            },
            |overlapped| {
                let mut put = 0;
                // SAFETY: cancel the write and wait for it to end, so nothing reads
                // the report once we return.
                unsafe {
                    CancelIoEx(handle, overlapped);
                    let completed = GetOverlappedResult(handle, overlapped, &mut put, 1) != 0;
                    (completed, put)
                }
            },
        )
    }

    /// Opens the pads not open yet, each with a reader thread.
    fn scan() {
        if RELEASING.load(Ordering::Acquire) {
            return;
        }
        let paths = hid_paths();
        {
            let pads = lock();
            // A twin whose pad went away is opened again: over USB, say,
            // after the Bluetooth link dropped with the cable still in.
            TWINS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(path, mac)| {
                    paths.contains(path) && pads.iter().any(|pad| pad.mac == Some(*mac))
                });
        }
        for path in paths {
            if RELEASING.load(Ordering::Acquire) {
                return;
            }
            // Cheap filter before opening anything: Sony's vendor id is in
            // the path, as `vid_054c` (USB) or `vid&0002054c` (Bluetooth).
            let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
            if !lower.contains("054c") {
                continue;
            }
            if lock().iter().any(|pad| pad.path == path)
                || TWINS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|(twin, _)| *twin == path)
            {
                continue;
            }
            let Some((handle, mut reports, pad, dongle)) = open(&path) else {
                continue;
            };
            // The Bluetooth HID service in the path; reports longer than USB's
            // 64 bytes are Bluetooth's too.
            let bluetooth = lower.contains("{00001124-") || reports.input.len() > 64;
            let link = Link {
                pad,
                dongle,
                bluetooth,
            };
            let name = pad.name();
            // A paired pad that is switched off can still be listed over
            // Bluetooth, and the DualShock 4 adapter without a pad: it does
            // not answer.
            if !full_reports(handle, pad, &mut reports.feature) {
                tracing::debug!(path = %lower, pad = name, "PlayStation pad listed but not answering");
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            }
            let mac = address(handle, pad, bluetooth, &mut reports.feature);
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let raw = handle as usize;
            let id = {
                let mut pads = lock();
                if RELEASING.load(Ordering::Acquire) {
                    None
                } else {
                    let twin = mac.is_some() && pads.iter().any(|pad| pad.mac == mac);
                    (!twin).then(|| {
                        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                        pads.push(Pad {
                            id,
                            handle: raw,
                            path: path.clone(),
                            mac,
                            state: None,
                            touch_pulse: None,
                            rumble: (0, 0),
                            releasing: false,
                        });
                        id
                    })
                }
            };
            let Some(id) = id else {
                if !RELEASING.load(Ordering::Acquire) {
                    tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad already open over the other transport");
                    if let Some(mac) = mac {
                        TWINS
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((path, mac));
                    }
                }
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            };
            tracing::info!(path = %lower, pad = name, bluetooth, "PlayStation pad connected");
            let was_connected = CONNECTED_NOW.swap(true, Ordering::AcqRel);
            sync_active_hooks();
            super::super::haptics::on_playstation_connected();
            if !was_connected && enabled() {
                tracing::info!(
                    "PlayStation pad active: DualSense adaptive triggers, light bar, R2 notch, and PS5 rumble curve enabled"
                );
            }
            if let Err(error) = std::thread::Builder::new()
                .name("PlayStation pad reader".into())
                .spawn(move || read(raw as HANDLE, id, link, reports))
            {
                on_pad_disconnected(id);
                // SAFETY: just opened, and no reader has it.
                unsafe { CloseHandle(handle) };
                tracing::warn!(%error, "could not start a PlayStation pad reader");
            }
        }
        // If a paired-but-asleep Bluetooth pad was listed at startup without
        // answering, keep `CONNECTED_NOW` synced to actually open pads so Xbox
        // controllers keep their stock rumble curve while no PS pad is awake.
        let any_open = !lock().is_empty();
        if CONNECTED_NOW.swap(any_open, Ordering::AcqRel) != any_open {
            sync_active_hooks();
        }
    }

    /// What a reader needs to know about its pad.
    #[derive(Clone, Copy)]
    struct Link {
        pad: Sony,
        /// The DualShock 4 adapter, which reports while no pad is paired.
        dongle: bool,
        bluetooth: bool,
    }

    /// Coordinates one open pad reader's [`super::OutputRetry`] and
    /// [`super::QuietWait`] with [`PADS`], refreshing `pad.rumble` alongside
    /// triggers and lightbar without holding any lock across HID I/O.
    pub(super) struct ReaderFeedback {
        id: u64,
        pub(super) wanted: (u16, u16),
        pub(super) output: super::OutputRetry,
    }

    impl ReaderFeedback {
        pub(super) fn new(id: u64, output: super::OutputRetry) -> Self {
            Self {
                id,
                wanted: (0, 0),
                output,
            }
        }

        fn set_pad_state(
            id: u64,
            wanted: &mut (u16, u16),
            state: Option<PadState>,
            pulse: Option<Option<(u32, Instant)>>,
        ) {
            let asked = lock().iter_mut().find(|pad| pad.id == id).map(|pad| {
                pad.state = state;
                if let Some(pulse) = pulse {
                    pad.touch_pulse = pulse;
                }
                pad.rumble
            });
            if let Some(asked) = asked {
                *wanted = asked;
            }
        }

        fn snapshot_target(id: u64, wanted: &mut (u16, u16)) -> super::Target {
            // Release `PADS` before reading triggers/lightbar or running HID I/O.
            let asked = lock().iter().find(|pad| pad.id == id).map(|pad| pad.rumble);
            if let Some(asked) = asked {
                *wanted = asked;
            }
            super::Target {
                motors: *wanted,
                triggers: triggers(),
                lightbar: lightbar(),
            }
        }

        pub(super) fn set_state(
            &mut self,
            state: Option<PadState>,
            pulse: Option<Option<(u32, Instant)>>,
        ) {
            Self::set_pad_state(self.id, &mut self.wanted, state, pulse);
        }

        pub(super) fn send_if_owed(
            &mut self,
            write: impl FnOnce(&[u8]) -> bool,
            clock: impl FnMut() -> Instant,
        ) -> Option<bool> {
            if !self.output.can_write() {
                return None;
            }
            let target = Self::snapshot_target(self.id, &mut self.wanted);
            self.output.send_if_owed(
                target,
                write,
                clock,
                || RELEASING.load(Ordering::Acquire),
            )
        }

        pub(super) fn wait_ms(&mut self, quiet_wait: &super::QuietWait, now: Instant) -> u32 {
            let target = Self::snapshot_target(self.id, &mut self.wanted);
            quiet_wait.wait_ms(&self.output, target, now)
        }

        pub(super) fn on_timeout(
            &mut self,
            quiet_wait: &mut super::QuietWait,
            write: impl FnOnce(&[u8]) -> bool,
            clock: impl FnMut() -> Instant,
            mut reset_touchpad: impl FnMut(),
            probe: impl FnOnce() -> bool,
        ) -> super::TimeoutOutcome {
            let target = Self::snapshot_target(self.id, &mut self.wanted);
            let id = self.id;
            let wanted = &mut self.wanted;
            quiet_wait.on_timeout(
                &mut self.output,
                target,
                write,
                clock,
                || RELEASING.load(Ordering::Acquire),
                || {
                    reset_touchpad();
                    Self::set_pad_state(id, wanted, None, Some(None));
                    probe()
                },
            )
        }
    }

    /// Reads reports until the pad goes away, then forgets it. Between
    /// reports it sends the pad the motor speeds the title asked for, when
    /// they changed: here rather than on the title's thread, which a write
    /// to a pad that went quiet would hold up.
    fn read(handle: HANDLE, id: u64, link: Link, mut reports: Reports) {
        let Link {
            pad: kind,
            dongle,
            bluetooth,
        } = link;
        let touchpad_mode = super::super::touchpad::mode();
        let mut touchpad = super::super::touchpad::TouchpadTracker::new();
        // SAFETY: unnamed manual-reset events; no security attributes.
        let (event, wrote) = unsafe {
            (
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            )
        };
        // What the pad holds of what it was sent, and the speeds the title
        // wants.
        let mut feedback = ReaderFeedback::new(
            id,
            super::OutputRetry::new(
                kind,
                bluetooth,
                if wrote.is_null() { 0 } else { reports.output },
            ),
        );
        // Clear any leftover adaptive-trigger resistance from a previous
        // session before the title sets new effects (#1285).
        release_adaptive_triggers(handle, wrote, kind, bluetooth, reports.output);
        let why = 'pad: loop {
            if RELEASING.load(Ordering::Acquire) {
                break 'pad "exiting";
            }
            if event.is_null() {
                break 'pad "no event";
            }
            // One that did not go out is still owed, and sent again,
            // a pause after the write came back.
            feedback.send_if_owed(|report| write(handle, wrote, report), Instant::now);
            if RELEASING.load(Ordering::Acquire) {
                break 'pad "exiting";
            }
            // SAFETY: plain data; only the event is set.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut got = 0;
            // SAFETY: the buffer and `overlapped` outlive the read: every way
            // out below waits for it to end first.
            let started = unsafe {
                ReadFile(
                    handle,
                    reports.input.as_mut_ptr(),
                    reports.input.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                break 'pad if RELEASING.load(Ordering::Acquire) {
                    "exiting"
                } else {
                    "read failed"
                };
            }
            let mut quiet_wait = super::QuietWait::new(Instant::now());
            loop {
                let wait_ms = feedback.wait_ms(&quiet_wait, Instant::now());
                // SAFETY: the read started above.
                let done =
                    unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, wait_ms, 0) };
                if done != 0 {
                    if got == 0 {
                        break 'pad "read nothing";
                    }
                    break;
                }
                // SAFETY: plain query.
                if unsafe { GetLastError() } != WAIT_TIMEOUT {
                    break 'pad if RELEASING.load(Ordering::Acquire) {
                        "exiting"
                    } else {
                        "read failed"
                    };
                }
                match feedback.on_timeout(
                    &mut quiet_wait,
                    |report| write(handle, wrote, report),
                    Instant::now,
                    || touchpad.reset(),
                    || full_reports(handle, kind, &mut reports.feature),
                ) {
                    super::TimeoutOutcome::Continue => {}
                    super::TimeoutOutcome::Exit(reason) => {
                        // SAFETY: cancel the read and wait for it to end, so
                        // nothing writes into the input buffer once we return.
                        unsafe {
                            CancelIoEx(handle, &overlapped);
                            GetOverlappedResult(handle, &overlapped, &mut got, 1);
                        }
                        break 'pad reason;
                    }
                }
            }
            let report = &reports.input[..got as usize];
            // The adapter without a pad: nothing held, and no pad listed.
            let mut pulse_update: Option<Option<(u32, Instant)>> = None;
            let state = if dongle && dongle_empty(report) {
                touchpad.reset();
                pulse_update = Some(None);
                Some(None)
            } else {
                parse(kind, report, bluetooth).map(|mut state| {
                    if kind == Sony::DualSense {
                        full_press_short_of_end(&mut state);
                    }
                    if touchpad_mode != super::super::touchpad::TouchpadMode::Off {
                        let packets =
                            super::super::touchpad::parse_report(kind, report, bluetooth);
                        let (create_held, click_held) = raw_clicks(kind, report, bluetooth);
                        let now = Instant::now();
                        let out = touchpad.update(
                            touchpad_mode,
                            &packets,
                            click_held,
                            crate::mapmouse::is_map_active(),
                            crate::settings::is_open(),
                            now,
                        );
                        if out.click_as_menu {
                            apply_split_click(&mut state, create_held);
                        }
                        if out.map_pan != [0.0, 0.0] {
                            crate::mapmouse::on_touchpad_drag(out.map_pan[0], out.map_pan[1]);
                        }
                        if out.map_zoom != 0 {
                            crate::mapmouse::on_touchpad_zoom(out.map_zoom);
                        }
                        if out.clear_pulse {
                            pulse_update = Some(None);
                        }
                        if out.pulse_buttons != 0 {
                            pulse_update = Some(Some((
                                out.pulse_buttons,
                                now + super::super::touchpad::PULSE_DURATION,
                            )));
                        }
                    }
                    Some(state)
                })
            };
            if let Some(state) = state {
                feedback.set_state(state, pulse_update);
            }
        };
        if RELEASING.load(Ordering::Acquire) {
            if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
                pad.releasing = true;
            }
            if reports.output > 0 && !wrote.is_null() {
                let report = release_report(
                    kind,
                    bluetooth,
                    reports.output,
                    feedback.output.held.lightbar.is_some(),
                );
                let _ = write(handle, wrote, &report);
            }
        }
        tracing::info!(
            why,
            pad = kind.name(),
            bluetooth,
            "PlayStation pad disconnected"
        );
        // Release adaptive triggers before closing the HID handle so resistance
        // does not stick until the pad is power-cycled (#1285).
        release_adaptive_triggers(handle, wrote, kind, bluetooth, reports.output);
        on_pad_disconnected(id);
        // SAFETY: ours, and nothing uses them any more.
        unsafe {
            for event in [event, wrote] {
                if !event.is_null() {
                    CloseHandle(event);
                }
            }
            CloseHandle(handle);
        }
    }

    /// Writes DualSense `effect_off` (mode `0x05`) on both triggers. No-op for
    /// DualShock 4 or when output reports / write event are unavailable.
    fn release_adaptive_triggers(
        handle: HANDLE,
        wrote: HANDLE,
        kind: Sony,
        bluetooth: bool,
        output_len: usize,
    ) {
        if kind != Sony::DualSense || output_len == 0 || wrote.is_null() {
            return;
        }
        let off = Triggers {
            left: effect_off(),
            right: effect_off(),
        };
        let report = rumble_report_with_lightbar(kind, bluetooth, output_len, 0, 0, off, None);
        if !write(handle, wrote, &report) {
            tracing::debug!(
                pad = kind.name(),
                bluetooth,
                "DualSense adaptive-trigger release report did not go out"
            );
        }
    }

    /// The pad at `path` opened for reading and writing, which pad it is and
    /// whether it is the DualShock 4 adapter; `None` when it is something
    /// else or cannot be opened.
    fn open(path: &[u16]) -> Option<(HANDLE, Reports, Sony, bool)> {
        let mut name = path.to_vec();
        name.push(0);
        // SAFETY: a terminated path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: an open device and room for its attributes.
        let ours = unsafe { HidD_GetAttributes(handle, &mut attributes) }
            .then(|| Sony::of(attributes.VendorID, attributes.ProductID))
            .flatten();
        if let Some(pad) = ours
            && let Some(reports) = Reports::for_device(handle)
        {
            let dongle = attributes.VendorID == SONY && attributes.ProductID == DONGLE;
            return Some((handle, reports, pad, dongle));
        }
        // SAFETY: just opened.
        unsafe { CloseHandle(handle) };
        None
    }

    /// The device paths of the HID devices present, without terminators
    /// (also [`super::super::generic`]'s scan).
    pub(in super::super) fn hid_paths() -> Vec<Vec<u16>> {
        let mut paths = Vec::new();
        // SAFETY: plain queries into buffers we own; the list is destroyed
        // before returning.
        unsafe {
            let mut guid = std::mem::zeroed();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(
                &guid,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if set == INVALID_HANDLE_VALUE as isize {
                return paths;
            }
            for index in 0.. {
                let mut interface = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..std::mem::zeroed()
                };
                if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut interface)
                    == 0
                {
                    break;
                }
                let mut size = 0;
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    std::ptr::null_mut(),
                    0,
                    &mut size,
                    std::ptr::null_mut(),
                );
                if size == 0 {
                    continue;
                }
                // u64s keep the detail's alignment.
                let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
                let detail = buffer
                    .as_mut_ptr()
                    .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    detail,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
                let room = (size as usize
                    - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                    / 2;
                let wide = std::slice::from_raw_parts(start, room);
                let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
                paths.push(wide[..end].to_vec());
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    /// A trigger that stops a few percent short of its end reads as fully
    /// pressed, and the pull stays proportional below that.
    #[test]
    fn a_trigger_reads_full_a_little_before_its_end() {
        use super::super::PadState;
        use super::full_press_short_of_end;
        let read = |left: u8, right: u8| {
            let mut state = PadState {
                left_trigger: f32::from(left) / 255.0,
                right_trigger: f32::from(right) / 255.0,
                ..PadState::default()
            };
            full_press_short_of_end(&mut state);
            (state.left_trigger, state.right_trigger)
        };

        // The L2 that stalled the title's prompts (243-249 of 255), and the
        // trigger's own end.
        assert_eq!(read(243, 255), (1.0, 1.0));
        assert_eq!(read(249, 243), (1.0, 1.0));
        // Proportional below the full point, and at rest stays at rest.
        let (short, rest) = read(242, 0);
        assert!(
            short < 1.0 && (short - 242.0 / 255.0 / 0.95).abs() < 1e-6,
            "{short}"
        );
        assert_eq!(rest, 0.0);
        let (half, _) = read(121, 0);
        assert!((half - 121.0 / 255.0 / 0.95).abs() < 1e-6, "{half}");
    }

    /// A report the pad did not take (a Bluetooth write that timed out) is
    /// still owed: the motors the title stopped are stopped by a later
    /// report, not left running until the title next changes them.
    #[test]
    fn a_report_that_did_not_go_out_is_sent_again() {
        use super::{Held, RESEND_MS, Target, Triggers};
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let released = Triggers::default();
        let target = |motors| Target {
            motors,
            triggers: released,
            lightbar: None,
        };
        let mut held = Held::new();
        // The title starts the motors and the report goes out.
        assert!(held.owes(target((0x8000, 0x8000)), start));
        held.wrote(true, target((0x8000, 0x8000)), start);
        assert!(
            !held.owes(target((0x8000, 0x8000)), start),
            "held: nothing owed"
        );
        // The title stops them; that report does not go out.
        assert!(held.owes(target((0, 0)), start));
        held.wrote(false, target((0, 0)), start);
        assert_eq!(
            held.motors,
            (0x8000, 0x8000),
            "the pad still runs its motors"
        );
        // Not at every input report (a write waits up to 100 ms)...
        assert!(!held.owes(target((0, 0)), start + Duration::from_millis(RESEND_MS - 1)));
        // ...but again once the pause is over, until one goes out.
        let later = start + Duration::from_millis(RESEND_MS);
        assert!(held.owes(target((0, 0)), later), "the stop is still owed");
        held.wrote(true, target((0, 0)), later);
        assert!(!held.owes(target((0, 0)), later));
        assert_eq!(held.motors, (0, 0));
    }

    /// A pad that keeps refusing its output report is tried less and less
    /// often, up to a longest pause; one report that goes out starts over.
    #[test]
    fn reports_that_keep_failing_are_tried_less_often() {
        use super::{Held, RESEND_MOST_MS, RESEND_MS, Target, Triggers};
        use std::time::{Duration, Instant};
        let ms = Duration::from_millis;
        assert_eq!(Held::pause(0), ms(RESEND_MS));
        let pauses: Vec<u64> = (1..=7).map(|n| Held::pause(n).as_millis() as u64).collect();
        assert_eq!(pauses, [250, 500, 1000, 2000, 4000, 4000, 4000]);
        assert_eq!(Held::pause(u32::MAX), ms(RESEND_MOST_MS));
        let released = Triggers::default();
        let target = |motors| Target {
            motors,
            triggers: released,
            lightbar: None,
        };
        let mut now = Instant::now();
        let mut held = Held::new();
        for pause in [RESEND_MS, 2 * RESEND_MS, 4 * RESEND_MS] {
            assert!(held.owes(target((1, 1)), now));
            held.wrote(false, target((1, 1)), now);
            assert!(!held.owes(target((1, 1)), now + ms(pause - 1)));
            now += ms(pause);
        }
        // One goes out: the next failure waits the short pause again.
        held.wrote(true, target((1, 1)), now);
        held.wrote(false, target((0, 0)), now);
        assert!(held.owes(target((0, 0)), now + ms(RESEND_MS)));
    }

    /// A write that does not go out takes its wait (100 ms) before it is
    /// back: the pause counts from then, not from when the write started.
    #[test]
    fn the_pause_counts_from_the_end_of_a_failed_write() {
        use super::{Held, RESEND_MS, Target, Triggers};
        use std::cell::Cell;
        use std::time::{Duration, Instant};
        let ms = Duration::from_millis;
        let target = Target {
            motors: (1, 1),
            triggers: Triggers::default(),
            lightbar: None,
        };
        let started = Instant::now();
        // The clock the reader reads: the failed write moves it on 100 ms.
        let clock = Cell::new(started);
        let mut held = Held::new();
        assert!(held.owes(target, clock.get()));
        let ok = held.send(
            target,
            || {
                clock.set(clock.get() + ms(100));
                false
            },
            || clock.get(),
        );
        assert!(!ok);
        let back = started + ms(100);
        // A whole pause after the write started is too early by its wait.
        assert!(!held.owes(target, started + ms(RESEND_MS)));
        assert!(!held.owes(target, back + ms(RESEND_MS - 1)));
        assert!(held.owes(target, back + ms(RESEND_MS)));
        // One that goes out is held, whenever the clock is read.
        assert!(held.send(target, || true, || back + ms(RESEND_MS)));
        assert!(!held.owes(target, back + ms(RESEND_MS)));
    }

    /// What the title wants next is not held behind the long pause earned
    /// by a report it no longer wants: it waits the short pause at most.
    #[test]
    fn a_new_target_does_not_wait_out_the_pause_of_the_one_that_failed() {
        use super::{Held, RESEND_MS, Target, Triggers};
        use std::time::{Duration, Instant};
        let ms = Duration::from_millis;
        let released = Triggers::default();
        let target = |motors| Target {
            motors,
            triggers: released,
            lightbar: None,
        };
        let (a, b) = (target((0x8000, 0x8000)), target((0x1000, 0)));
        let mut now = Instant::now();
        let mut held = Held::new();
        held.wrote(true, target((0, 0)), now);
        // A fails four times in a row: its next try is 2 s away.
        for pause in [RESEND_MS, 2 * RESEND_MS, 4 * RESEND_MS] {
            held.wrote(false, a, now);
            now += ms(pause);
        }
        held.wrote(false, a, now);
        assert!(
            !held.owes(a, now + ms(8 * RESEND_MS - 1)),
            "A: the long pause"
        );
        // The title now wants B: owed after the short pause, not A's.
        assert!(!held.owes(b, now + ms(RESEND_MS - 1)));
        assert!(held.owes(b, now + ms(RESEND_MS)), "B is not behind A's pause");
        // B failing starts its own count, and A's is gone with it.
        now += ms(RESEND_MS);
        held.wrote(false, b, now);
        assert!(held.owes(b, now + ms(RESEND_MS)));
        assert!(held.owes(a, now + ms(RESEND_MS)));
        // Wanting what the pad already holds owes nothing, whatever failed.
        assert!(!held.owes(target((0, 0)), now + ms(RESEND_MS)));
    }

    /// A new connection is owed the release of both triggers, and keeps
    /// being owed it while that report does not go out.
    #[test]
    fn a_new_pad_is_owed_the_release_of_its_triggers_until_it_takes_it() {
        use super::{Held, RESEND_MS, Target, Triggers};
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut held = Held::new();
        let idle = Target {
            motors: (0, 0),
            triggers: Triggers::default(),
            lightbar: None,
        };
        assert!(held.owes(idle, start));
        held.wrote(false, idle, start);
        let later = start + Duration::from_millis(RESEND_MS);
        assert!(held.owes(idle, later));
        held.wrote(true, idle, later);
        assert!(!held.owes(idle, later));
        // A lightbar colour is owed only once there is one to show.
        let lit = Target {
            lightbar: Some([1, 2, 3]),
            ..idle
        };
        assert!(held.owes(lit, later));
        held.wrote(true, lit, later);
        assert_eq!(held.lightbar, Some([1, 2, 3]));
        assert!(!held.owes(lit, later));
        // A later write without a lightbar keeps the prior colour tracked for exit reset.
        held.wrote(
            true,
            Target {
                motors: (0x1000, 0),
                ..idle
            },
            later,
        );
        assert_eq!(held.lightbar, Some([1, 2, 3]));
    }

    /// Repeated failed output reports when releasing active triggers keep
    /// `effect_off` (`0x05`) wire bytes intact in the DualSense report until a
    /// write succeeds, then stop retrying.
    #[test]
    fn a_failed_trigger_release_keeps_effect_off_bytes_until_accepted() {
        use super::{
            Held, RESEND_MS, Sony, Target, Triggers, crc32, effect_off, title_presets,
            vibration_for_mode,
        };
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let ms = Duration::from_millis;
        let active_triggers = Triggers {
            left: vibration_for_mode(1.0, false),
            right: title_presets::resistance(title_presets::RIFLE_SHOTGUN_SNIPER),
        };
        let active = Target {
            motors: (0x8000, 0x4000),
            triggers: active_triggers,
            lightbar: None,
        };
        let release = Target {
            motors: (0, 0),
            triggers: Triggers::default(),
            lightbar: None,
        };

        for bluetooth in [false, true] {
            let output_len = if bluetooth { 547 } else { 48 };
            let common = if bluetooth { 3 } else { 1 };
            let clock = Cell::new(Instant::now());
            let mut held = Held::new();
            let mut sent_reports: Vec<Vec<u8>> = Vec::new();

            // Active rumble and trigger effects go out onto the wire first.
            assert_eq!(
                held.send_if_owed(
                    Sony::DualSense,
                    bluetooth,
                    output_len,
                    active,
                    |r| {
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                ),
                Some(true)
            );
            assert_eq!(held.triggers, active_triggers);
            assert_eq!(held.motors, (0x8000, 0x4000));
            assert_eq!(
                (sent_reports[0][common + 2], sent_reports[0][common + 3]),
                (0x40, 0x80)
            );
            assert_eq!(
                &sent_reports[0][common + 10..common + 21],
                &active_triggers.right
            );
            assert_eq!(
                &sent_reports[0][common + 21..common + 32],
                &active_triggers.left
            );

            let assert_release_wire = |report: &[u8]| {
                assert_eq!(report.len(), output_len);
                assert_eq!(report[0], if bluetooth { 0x31 } else { 0x02 });
                assert_eq!(report[common], 0x03 | 0x04 | 0x08);
                assert_eq!((report[common + 2], report[common + 3]), (0, 0));
                assert_eq!(&report[common + 10..common + 21], &effect_off());
                assert_eq!(&report[common + 21..common + 32], &effect_off());
                if bluetooth {
                    let crc = crc32(&[&[0xA2], &report[..74]]);
                    assert_eq!(&report[74..78], &crc.to_le_bytes());
                }
            };

            // Title stops rumble and releases both triggers; two writes time out (100 ms each).
            for pause in [RESEND_MS, 2 * RESEND_MS] {
                let idx = sent_reports.len();
                assert_eq!(
                    held.send_if_owed(
                        Sony::DualSense,
                        bluetooth,
                        output_len,
                        release,
                        |r| {
                            sent_reports.push(r.to_vec());
                            clock.set(clock.get() + ms(100));
                            false
                        },
                        || clock.get(),
                    ),
                    Some(false)
                );
                assert_eq!(sent_reports.len(), idx + 1);
                assert_release_wire(&sent_reports[idx]);
                assert_eq!(held.triggers, active_triggers);
                assert_eq!(held.motors, (0x8000, 0x4000));

                // Not retried before the post-write backoff expires.
                clock.set(clock.get() + ms(pause - 1));
                assert_eq!(
                    held.send_if_owed(
                        Sony::DualSense,
                        bluetooth,
                        output_len,
                        release,
                        |r| {
                            sent_reports.push(r.to_vec());
                            true
                        },
                        || clock.get(),
                    ),
                    None
                );
                assert_eq!(sent_reports.len(), idx + 1);
                clock.set(clock.get() + ms(1));
            }

            // Third attempt succeeds; wire report still carries effect_off (0x05).
            assert_eq!(
                held.send_if_owed(
                    Sony::DualSense,
                    bluetooth,
                    output_len,
                    release,
                    |r| {
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                ),
                Some(true)
            );
            assert_eq!(sent_reports.len(), 4);
            assert_release_wire(&sent_reports[3]);
            assert_eq!(held.triggers, Triggers::default());
            assert_eq!(held.motors, (0, 0));

            // Once accepted, subsequent polls emit no further release reports.
            clock.set(clock.get() + ms(RESEND_MS));
            assert_eq!(
                held.send_if_owed(
                    Sony::DualSense,
                    bluetooth,
                    output_len,
                    release,
                    |r| {
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                ),
                None
            );
            assert_eq!(sent_reports.len(), 4);
        }
    }

    #[test]
    fn next_retry_wait_ms_tracks_owed_state_and_rounds_sub_ms_up() {
        use super::{Held, RESEND_MS, Target, Triggers};
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let released = Triggers::default();
        let active = Target {
            motors: (0x8000, 0x4000),
            triggers: released,
            lightbar: Some([1, 2, 3]),
        };
        let idle = Target {
            motors: (0, 0),
            triggers: released,
            lightbar: None,
        };
        let mut held = Held::new();
        held.wrote(true, active, start);

        // Matching state (and `None` lightbar after an earlier colour) owes nothing.
        assert_eq!(held.next_retry_wait_ms(active, start), None);
        assert_eq!(
            held.next_retry_wait_ms(
                Target {
                    lightbar: None,
                    ..active
                },
                start
            ),
            None
        );

        // Differing state with no prior failure is due immediately.
        assert_eq!(held.next_retry_wait_ms(idle, start), Some(0));

        // After a failure, sub-millisecond remainders round up to at least 1 ms.
        held.wrote(false, idle, start);
        assert_eq!(
            held.next_retry_wait_ms(idle, start),
            Some(RESEND_MS as u32)
        );
        assert_eq!(
            held.next_retry_wait_ms(idle, start + Duration::from_micros(500)),
            Some(RESEND_MS as u32)
        );
        assert_eq!(
            held.next_retry_wait_ms(
                idle,
                start + Duration::from_millis(RESEND_MS - 1) + Duration::from_nanos(999_999)
            ),
            Some(1)
        );
        assert_eq!(
            held.next_retry_wait_ms(idle, start + Duration::from_millis(RESEND_MS)),
            Some(0)
        );
        assert_eq!(
            held.next_retry_wait_ms(idle, start + Duration::from_millis(RESEND_MS + 25)),
            Some(0)
        );

        // Wanting what the pad already holds still returns `None` even with `failed` set.
        assert_eq!(held.next_retry_wait_ms(active, start), None);

        // Escalate backoff on `idle`, then switch to a new target: uses short pause.
        let mut now = start;
        for pause in [RESEND_MS, 2 * RESEND_MS, 4 * RESEND_MS] {
            now += Duration::from_millis(pause);
            held.wrote(false, idle, now);
        }
        assert_eq!(held.next_retry_wait_ms(idle, now), Some(2000));
        let other = Target {
            motors: (0x1000, 0),
            triggers: released,
            lightbar: None,
        };
        assert_eq!(held.next_retry_wait_ms(other, now), Some(RESEND_MS as u32));
    }

    /// When a stop-rumble / trigger-release report fails while no input packets
    /// arrive, the silent wait clamps to `RESEND_MS` (250 ms) rather than
    /// `QUIET_MS` (500 ms), skips quiet reset / `full_reports` at 250 ms,
    /// retries and clears the owed state at deadline, and resumes the 500 ms
    /// quiet probe cadence afterward.
    #[test]
    fn silent_pad_wakes_at_resend_deadline_without_premature_quiet_reset_until_accepted() {
        use super::{
            OutputRetry, QUIET_MS, QuietWait, RESEND_MS, Sony, Target, TimeoutOutcome, Triggers,
            effect_off, vibration_for_mode,
        };
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let ms = Duration::from_millis;
        let active_triggers = Triggers {
            left: vibration_for_mode(1.0, false),
            right: vibration_for_mode(0.5, false),
        };
        let active = Target {
            motors: (0x8000, 0x4000),
            triggers: active_triggers,
            lightbar: None,
        };
        let release = Target {
            motors: (0, 0),
            triggers: Triggers::default(),
            lightbar: None,
        };

        for bluetooth in [false, true] {
            let output_len = if bluetooth { 547 } else { 48 };
            let common = if bluetooth { 3 } else { 1 };
            let clock = Cell::new(Instant::now());
            let mut output = OutputRetry::new(Sony::DualSense, bluetooth, output_len);
            let mut sent_reports: Vec<Vec<u8>> = Vec::new();
            let mut quiet_probes = 0usize;

            // Active rumble and trigger vibration are accepted first.
            assert_eq!(
                output.send_if_owed(
                    active,
                    |r| {
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                    || false,
                ),
                Some(true)
            );
            assert!(!output.write_failed);

            // Title stops rumble and releases triggers, then no input packets arrive.
            // The outer-loop write fails after timing out (100 ms).
            assert_eq!(
                output.send_if_owed(
                    release,
                    |r| {
                        sent_reports.push(r.to_vec());
                        clock.set(clock.get() + ms(100));
                        false
                    },
                    || clock.get(),
                    || false,
                ),
                Some(false)
            );
            assert!(output.write_failed);
            assert_eq!(output.held.motors, active.motors);
            assert_eq!(output.held.triggers, active_triggers);

            let mut quiet_wait = QuietWait::new(clock.get());

            // Wait timeout must clamp to RESEND_MS (250 ms), not QUIET_MS (500 ms).
            let first_wait = quiet_wait.wait_ms(&output, release, clock.get());
            assert_eq!(first_wait, RESEND_MS as u32);
            assert!(first_wait < QUIET_MS);

            // Advance to the 250 ms retry deadline; pad still has not sent an input packet.
            clock.set(clock.get() + ms(u64::from(first_wait)));
            let outcome = quiet_wait.on_timeout(
                &mut output,
                release,
                |r| {
                    sent_reports.push(r.to_vec());
                    true
                },
                || clock.get(),
                || false,
                || {
                    quiet_probes += 1;
                    true
                },
            );
            assert_eq!(outcome, TimeoutOutcome::Continue);
            // Must NOT trigger a premature quiet reset / full_reports probe at 250 ms.
            assert_eq!(quiet_probes, 0);
            // Retry succeeded and cleared owed state + write_failed flag.
            assert_eq!(sent_reports.len(), 3);
            assert_eq!((sent_reports[2][common + 2], sent_reports[2][common + 3]), (0, 0));
            assert_eq!(&sent_reports[2][common + 10..common + 21], &effect_off());
            assert_eq!(&sent_reports[2][common + 21..common + 32], &effect_off());
            assert!(!output.write_failed);
            assert_eq!(output.held.motors, (0, 0));
            assert_eq!(output.held.triggers, Triggers::default());
            assert_eq!(output.held.failed, None);
            assert_eq!(output.held.next_retry_wait_ms(release, clock.get()), None);

            // Remaining silence wait is the leftover 250 ms to reach QUIET_MS (500 ms).
            let second_wait = quiet_wait.wait_ms(&output, release, clock.get());
            assert_eq!(second_wait, QUIET_MS - RESEND_MS as u32);

            clock.set(clock.get() + ms(u64::from(second_wait)));
            let outcome = quiet_wait.on_timeout(
                &mut output,
                release,
                |r| {
                    sent_reports.push(r.to_vec());
                    true
                },
                || clock.get(),
                || false,
                || {
                    quiet_probes += 1;
                    true
                },
            );
            assert_eq!(outcome, TimeoutOutcome::Continue);
            assert_eq!(quiet_probes, 1);
            assert_eq!(sent_reports.len(), 3);
            assert_eq!(quiet_wait.wait_ms(&output, release, clock.get()), QUIET_MS);
        }
    }

    /// Repeated output-report failures while a pad stays silent still double
    /// the retry backoff (`250 -> 500 -> 1000 -> 2000 -> 4000 ms`) while
    /// `QUIET_MS` (500 ms) quiet probes continue strictly at 500 ms intervals.
    #[test]
    fn silent_pad_repeated_failures_double_backoff_while_keeping_quiet_probes_at_500ms() {
        use super::{
            OutputRetry, QUIET_MS, QuietWait, RESEND_MOST_MS, RESEND_MS, Sony, Target,
            TimeoutOutcome, Triggers,
        };
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let release = Target {
            motors: (0, 0),
            triggers: Triggers::default(),
            lightbar: None,
        };
        let mut output = OutputRetry::new(Sony::DualSense, true, 547);
        let mut retry_times_ms = Vec::new();
        let mut probe_times_ms = Vec::new();

        // Initial outer-loop write fails at t=0.
        assert_eq!(
            output.send_if_owed(
                release,
                |_| {
                    retry_times_ms.push(clock.get().duration_since(t0).as_millis() as u64);
                    false
                },
                || clock.get(),
                || false,
            ),
            Some(false)
        );
        assert!(output.write_failed);

        let mut quiet_wait = QuietWait::new(clock.get());
        for _ in 0..29 {
            let wait_ms = quiet_wait.wait_ms(&output, release, clock.get());
            assert!((1..=QUIET_MS).contains(&wait_ms));
            clock.set(clock.get() + ms(u64::from(wait_ms)));
            let outcome = quiet_wait.on_timeout(
                &mut output,
                release,
                |_| {
                    retry_times_ms.push(clock.get().duration_since(t0).as_millis() as u64);
                    false
                },
                || clock.get(),
                || false,
                || {
                    probe_times_ms.push(clock.get().duration_since(t0).as_millis() as u64);
                    true
                },
            );
            assert_eq!(outcome, TimeoutOutcome::Continue);
        }

        // Retries happen at exact doubling backoff deltas: 250, 500, 1000, 2000, 4000, 4000.
        assert_eq!(retry_times_ms, [0, 250, 750, 1750, 3750, 7750, 11750]);
        let retry_deltas: Vec<u64> = retry_times_ms.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            retry_deltas,
            [RESEND_MS, 500, 1000, 2000, RESEND_MOST_MS, RESEND_MOST_MS]
        );

        // Quiet probes stay strictly on the 500 ms QUIET_MS cadence throughout.
        let expected_probes: Vec<u64> = (1..=23).map(|n| n * u64::from(QUIET_MS)).collect();
        assert_eq!(probe_times_ms, expected_probes);

        // Quiet probe failure exits cleanly as "not answering", and releasing exits as "exiting".
        clock.set(clock.get() + ms(u64::from(QUIET_MS)));
        assert_eq!(
            quiet_wait.on_timeout(
                &mut output,
                release,
                |_| false,
                || clock.get(),
                || false,
                || false,
            ),
            TimeoutOutcome::Exit("not answering")
        );
        assert_eq!(
            quiet_wait.on_timeout(
                &mut output,
                release,
                |_| panic!("must not write when releasing"),
                || clock.get(),
                || true,
                || panic!("must not probe when releasing"),
            ),
            TimeoutOutcome::Exit("exiting")
        );

        // A pad with no output reports (or null write event) never spins below QUIET_MS.
        let no_output = OutputRetry::new(Sony::DualSense, false, 0);
        let no_out_wait = QuietWait::new(clock.get());
        assert_eq!(no_out_wait.wait_ms(&no_output, release, clock.get()), QUIET_MS);

        // Realistic 100 ms write-timeout latency still spaces retries from write end
        // (250 -> 500 -> 1000 -> 2000 -> 4000 ms) while never firing quiet probes early.
        let t1 = Instant::now();
        let clock = Cell::new(t1);
        let mut timed_out_output = OutputRetry::new(Sony::DualSense, true, 547);
        let mut write_windows = Vec::new();
        let mut probe_spans = Vec::new();
        timed_out_output.send_if_owed(
            release,
            |_| {
                let start = clock.get();
                clock.set(start + ms(100));
                write_windows.push((start, clock.get()));
                false
            },
            || clock.get(),
            || false,
        );
        let mut wait_state = QuietWait::new(clock.get());
        let mut last_probe = clock.get();
        while write_windows.len() < 6 {
            let wait_ms = wait_state.wait_ms(&timed_out_output, release, clock.get());
            clock.set(clock.get() + ms(u64::from(wait_ms)));
            wait_state.on_timeout(
                &mut timed_out_output,
                release,
                |_| {
                    let start = clock.get();
                    clock.set(start + ms(100));
                    write_windows.push((start, clock.get()));
                    false
                },
                || clock.get(),
                || false,
                || {
                    let now = clock.get();
                    probe_spans.push(now.duration_since(last_probe).as_millis() as u64);
                    last_probe = now;
                    true
                },
            );
        }
        let end_to_next_start: Vec<u64> = write_windows
            .windows(2)
            .map(|w| w[1].0.duration_since(w[0].1).as_millis() as u64)
            .collect();
        assert_eq!(
            end_to_next_start,
            [RESEND_MS, 500, 1000, 2000, RESEND_MOST_MS]
        );
        assert!(probe_spans.iter().all(|&span| span >= u64::from(QUIET_MS)));
    }

    /// On a silent pad, if a nonzero motor write fails and the title sets
    /// both motors to zero during backoff without any incoming input read,
    /// both wait scheduling and retry/quiet-probe timeouts snapshot the latest
    /// `pad.rumble` (releasing the pad lock before I/O) and preserve it across
    /// `on_quiet` so no stale nonzero output report goes out.
    #[cfg(windows)]
    #[test]
    fn silent_pad_refreshes_zero_rumble_during_backoff_and_quiet_probe() {
        use super::{
            CONNECTED_NOW, LIVE_LIGHTBAR, LIVE_TRIGGER_INTENSITY, OutputRetry, PadState, QUIET_MS,
            QuietWait, RELEASING, RESEND_MS, Sony, TITLE_LIGHTBAR, TimeoutOutcome, Triggers,
            clear_effects, host, rumble, sync_active_hooks,
        };
        use std::cell::Cell;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset {
            pad_ids: Vec<u64>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                for id in self.pad_ids.drain(..) {
                    host::on_pad_disconnected(id);
                }
                LIVE_TRIGGER_INTENSITY.store(0xFF, Ordering::Release);
                *LIVE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *TITLE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                RELEASING.store(false, Ordering::Release);
                CONNECTED_NOW.store(false, Ordering::Release);
                sync_active_hooks();
                clear_effects();
            }
        }
        let mut reset = Reset {
            pad_ids: Vec::new(),
        };

        RELEASING.store(false, Ordering::Release);
        LIVE_TRIGGER_INTENSITY.store(0xFF, Ordering::Release);
        clear_effects();
        *LIVE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(None);
        *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        let ms = Duration::from_millis;

        for (idx, bluetooth) in [false, true].into_iter().enumerate() {
            let output_len = if bluetooth { 547 } else { 48 };
            let common = if bluetooth { 3 } else { 1 };
            let pad_id = 9200 + idx as u64;
            reset.pad_ids.push(pad_id);

            // 1. Accepted idle state `(0, 0)`, followed by a failed nonzero write,
            //    then title zeroes motors during backoff without an input read.
            host::insert_test_pad(pad_id, false);
            rumble(pad_id, 0, 0);
            let mut feedback = host::ReaderFeedback::new(
                pad_id,
                OutputRetry::new(Sony::DualSense, bluetooth, output_len),
            );
            let clock = Cell::new(Instant::now());
            assert_eq!(
                feedback.send_if_owed(
                    |_| {
                        assert!(host::test_pad_lock_free());
                        true
                    },
                    || clock.get(),
                ),
                Some(true)
            );
            rumble(pad_id, 0x8000, 0x4000);
            feedback.set_state(Some(PadState::default()), None);
            assert!(host::test_pad_has_state(pad_id));
            let mut sent_reports: Vec<Vec<u8>> = Vec::new();
            assert_eq!(
                feedback.send_if_owed(
                    |r| {
                        assert!(host::test_pad_lock_free());
                        sent_reports.push(r.to_vec());
                        clock.set(clock.get() + ms(100));
                        false
                    },
                    || clock.get(),
                ),
                Some(false)
            );
            assert_eq!(sent_reports.len(), 1);
            assert_eq!((sent_reports[0][common + 2], sent_reports[0][common + 3]), (0x40, 0x80));
            assert_eq!(feedback.output.held.motors, (0, 0));
            assert_eq!(feedback.wanted, (0x8000, 0x4000));

            let mut quiet_wait = QuietWait::new(clock.get());
            let first_wait = feedback.wait_ms(&quiet_wait, clock.get());
            assert_eq!(first_wait, RESEND_MS as u32);

            // Title sets both motors back to zero during backoff; no input read arrives.
            rumble(pad_id, 0, 0);
            clock.set(clock.get() + ms(u64::from(first_wait)));

            let mut quiet_probes = 0usize;
            let outcome = feedback.on_timeout(
                &mut quiet_wait,
                |r| {
                    assert!(host::test_pad_lock_free());
                    sent_reports.push(r.to_vec());
                    true
                },
                || clock.get(),
                || {},
                || {
                    assert!(host::test_pad_lock_free());
                    quiet_probes += 1;
                    true
                },
            );
            assert_eq!(outcome, TimeoutOutcome::Continue);
            assert_eq!(quiet_probes, 0);
            assert_eq!(
                sent_reports.len(),
                1,
                "stale nonzero report must not be sent at 250 ms retry"
            );
            assert_eq!(feedback.wanted, (0, 0));

            let second_wait = feedback.wait_ms(&quiet_wait, clock.get());
            assert_eq!(second_wait, QUIET_MS - RESEND_MS as u32);
            clock.set(clock.get() + ms(u64::from(second_wait)));
            let outcome = feedback.on_timeout(
                &mut quiet_wait,
                |r| {
                    assert!(host::test_pad_lock_free());
                    sent_reports.push(r.to_vec());
                    true
                },
                || clock.get(),
                || {},
                || {
                    assert!(host::test_pad_lock_free());
                    quiet_probes += 1;
                    true
                },
            );
            assert_eq!(outcome, TimeoutOutcome::Continue);
            assert_eq!(quiet_probes, 1);
            assert_eq!(
                sent_reports.len(),
                1,
                "stale nonzero report must not be sent at 500 ms quiet probe"
            );
            assert!(!host::test_pad_has_state(pad_id));
            assert_eq!(feedback.wanted, (0, 0));

            // 2. Previously accepted nonzero motors running; higher motor request fails,
            //    title zeroes motors during backoff -> retry sends `(0, 0)`, not stale nonzero.
            rumble(pad_id, 0x2000, 0x1000);
            feedback.set_state(Some(PadState::default()), None);
            assert_eq!(
                feedback.send_if_owed(
                    |r| {
                        assert!(host::test_pad_lock_free());
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                ),
                Some(true)
            );
            assert_eq!(feedback.output.held.motors, (0x2000, 0x1000));

            rumble(pad_id, 0x8000, 0x4000);
            feedback.set_state(Some(PadState::default()), None);
            assert_eq!(
                feedback.send_if_owed(
                    |r| {
                        assert!(host::test_pad_lock_free());
                        sent_reports.push(r.to_vec());
                        clock.set(clock.get() + ms(100));
                        false
                    },
                    || clock.get(),
                ),
                Some(false)
            );
            let mut quiet_wait = QuietWait::new(clock.get());
            let retry_wait = feedback.wait_ms(&quiet_wait, clock.get());
            assert_eq!(retry_wait, RESEND_MS as u32);

            rumble(pad_id, 0, 0);
            clock.set(clock.get() + ms(u64::from(retry_wait)));
            let idx_before = sent_reports.len();
            assert_eq!(
                feedback.on_timeout(
                    &mut quiet_wait,
                    |r| {
                        assert!(host::test_pad_lock_free());
                        sent_reports.push(r.to_vec());
                        true
                    },
                    || clock.get(),
                    || {},
                    || true,
                ),
                TimeoutOutcome::Continue
            );
            assert_eq!(sent_reports.len(), idx_before + 1);
            assert_eq!(
                (
                    sent_reports[idx_before][common + 2],
                    sent_reports[idx_before][common + 3]
                ),
                (0, 0)
            );
            assert_eq!(feedback.output.held.motors, (0, 0));
            assert_eq!(feedback.wanted, (0, 0));

            // 3. `on_quiet` preserves a motor change made before the quiet probe runs,
            //    even if the preceding write still carried the earlier request.
            rumble(pad_id, 0x2000, 0x1000);
            feedback.set_state(Some(PadState::default()), None);
            assert_eq!(
                feedback.send_if_owed(|_| true, || clock.get()),
                Some(true)
            );
            rumble(pad_id, 0x8000, 0x4000);
            feedback.set_state(Some(PadState::default()), None);
            let mut quiet_wait = QuietWait::new(clock.get());
            clock.set(clock.get() + ms(u64::from(QUIET_MS)));
            assert_eq!(
                feedback.on_timeout(
                    &mut quiet_wait,
                    |_| {
                        assert!(host::test_pad_lock_free());
                        // Title clears motors while the quiet-tick write is in flight.
                        rumble(pad_id, 0, 0);
                        false
                    },
                    || clock.get(),
                    || {},
                    || {
                        assert!(host::test_pad_lock_free());
                        true
                    },
                ),
                TimeoutOutcome::Continue
            );
            assert_eq!(
                feedback.wanted,
                (0, 0),
                "quiet probe must preserve current pad.rumble instead of keeping stale nonzero"
            );
            assert_eq!(feedback.wait_ms(&quiet_wait, clock.get()), RESEND_MS as u32);
            assert_eq!(feedback.output.held.triggers, Triggers::default());

            host::on_pad_disconnected(pad_id);
        }
    }

    /// When an overlapped output write times out in `GetOverlappedResultEx`
    /// while racing normal hardware completion, propagating the confirmed full
    /// write from drain updates `Held` so a subsequent return to the prior idle
    /// state immediately sends the corrective stop rather than being suppressed
    /// by `differs`.
    #[test]
    fn timeout_race_confirmed_full_write_updates_held_so_idle_sends_corrective_stop() {
        use super::{OutputRetry, Sony, Target, Triggers, crc32, write_report_with};
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let ms = Duration::from_millis;
        let idle = Target {
            motors: (0, 0),
            triggers: Triggers::default(),
            lightbar: None,
        };
        let active = Target {
            motors: (0x8000, 0x4000),
            triggers: Triggers::default(),
            lightbar: None,
        };

        for bluetooth in [false, true] {
            let output_len = if bluetooth { 547 } else { 48 };
            let common = if bluetooth { 3 } else { 1 };
            let clock = Cell::new(Instant::now());
            let mut output = OutputRetry::new(Sony::DualSense, bluetooth, output_len);
            let mut sent_reports: Vec<Vec<u8>> = Vec::new();

            // 1. Accept initial idle state `(0, 0)` and released triggers.
            assert_eq!(
                output.send_if_owed(
                    idle,
                    |r| {
                        write_report_with(
                            r.len(),
                            &mut (),
                            |_| true,
                            |_| {
                                sent_reports.push(r.to_vec());
                                true
                            },
                            |_| panic!("normal completion must not drain"),
                        )
                    },
                    || clock.get(),
                    || false,
                ),
                Some(true)
            );
            assert_eq!(output.held.motors, (0, 0));

            // 2. Nonzero rumble write hits wait timeout, but drain confirms full completion.
            let mut drained = false;
            assert_eq!(
                output.send_if_owed(
                    active,
                    |r| {
                        write_report_with(
                            r.len(),
                            &mut (),
                            |_| true,
                            |_| {
                                clock.set(clock.get() + ms(100));
                                false
                            },
                            |_| {
                                drained = true;
                                sent_reports.push(r.to_vec());
                                (true, r.len() as u32)
                            },
                        )
                    },
                    || clock.get(),
                    || false,
                ),
                Some(true)
            );
            assert!(drained);
            assert!(!output.write_failed);
            assert_eq!(output.held.failed, None);
            assert_eq!(output.held.motors, (0x8000, 0x4000));
            assert_eq!(
                (sent_reports[1][common + 2], sent_reports[1][common + 3]),
                (0x40, 0x80)
            );

            // 3. Title returns immediately to the previously accepted idle state:
            //    `differs` must see `(0x8000, 0x4000) != (0, 0)` and send corrective stop.
            assert!(output.held.owes(idle, clock.get()));
            assert_eq!(
                output.send_if_owed(
                    idle,
                    |r| {
                        write_report_with(
                            r.len(),
                            &mut (),
                            |_| true,
                            |_| {
                                sent_reports.push(r.to_vec());
                                true
                            },
                            |_| panic!("normal completion must not drain"),
                        )
                    },
                    || clock.get(),
                    || false,
                ),
                Some(true)
            );
            assert_eq!(sent_reports.len(), 3);
            assert_eq!((sent_reports[2][common + 2], sent_reports[2][common + 3]), (0, 0));
            if bluetooth {
                let crc = crc32(&[&[0xA2], &sent_reports[2][..74]]);
                assert_eq!(&sent_reports[2][74..78], &crc.to_le_bytes());
            }
            assert_eq!(output.held.motors, (0, 0));

            // 4. Negative controls: partial completion, zero-byte drain, aborted drain,
            //    immediate start failure, and empty report must all report `false`.
            assert!(!write_report_with(
                output_len,
                &mut (),
                |_| true,
                |_| false,
                |_| (true, (output_len - 1) as u32),
            ));
            assert!(!write_report_with(
                output_len,
                &mut (),
                |_| true,
                |_| false,
                |_| (true, 0),
            ));
            assert!(!write_report_with(
                output_len,
                &mut (),
                |_| true,
                |_| false,
                |_| (false, output_len as u32),
            ));
            assert!(!write_report_with(
                output_len,
                &mut (),
                |_| false,
                |_| panic!("must not wait after start failure"),
                |_| panic!("must not drain after start failure"),
            ));
            assert!(!write_report_with(
                0,
                &mut (),
                |_| panic!("must not start empty report"),
                |_| panic!("must not wait empty report"),
                |_| panic!("must not drain empty report"),
            ));

            // Confirm partial completion through `OutputRetry` does not advance `held.motors`.
            assert_eq!(
                output.send_if_owed(
                    active,
                    |r| write_report_with(
                        r.len(),
                        &mut (),
                        |_| true,
                        |_| false,
                        |_| (true, (r.len() - 1) as u32),
                    ),
                    || clock.get(),
                    || false,
                ),
                Some(false)
            );
            assert_eq!(output.held.motors, (0, 0));
            assert!(!output.held.owes(idle, clock.get()));
        }
    }

    /// An effect the title keeps on one trigger leaves the other trigger
    /// to `SetRumble`'s level; a trigger with an effect of its own keeps it.
    #[test]
    fn an_effect_on_one_trigger_leaves_the_other_to_its_level() {
        use super::{Triggers, per_trigger};
        let mut weapon = [0u8; 11];
        weapon[..4].copy_from_slice(&[0x25, 0x44, 0x00, 0x07]);
        let mut level = [0u8; 11];
        level[0] = 0x26;
        level[9] = 40;
        let built = Triggers { left: [0; 11], right: weapon };
        let levels = Triggers { left: level, right: level };
        assert_eq!(per_trigger(built, levels), Triggers { left: level, right: weapon });
        assert_eq!(per_trigger(Triggers::default(), levels), levels, "no effect: the levels");
        assert_eq!(per_trigger(built, Triggers::default()), built, "no level: the effects");
    }

    #[test]
    fn a_playstation_pad_is_found_by_its_device_path() {
        use super::{Sony, in_path};
        let usb = r"\\?\HID#VID_054C&PID_0CE6&MI_03#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bluetooth = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#9&2b3c4d&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let edge = r"\\?\HID#VID_054C&PID_0DF2#7&aa&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4 = r"\\?\HID#VID_054C&PID_09CC#7&bb&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let xbox = r"\\?\HID#VID_045E&PID_0B13&IG_00#7&cc&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let sony_other = r"\\?\HID#VID_054C&PID_1234#7&dd&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(in_path(usb), Some(Sony::DualSense));
        assert_eq!(in_path(bluetooth), Some(Sony::DualSense));
        assert_eq!(in_path(edge), Some(Sony::DualSense));
        assert_eq!(in_path(ds4), Some(Sony::DualShock4));
        assert_eq!(in_path(xbox), None);
        assert_eq!(in_path(sony_other), None);
        // Sony headphones share the vendor id: not a pad.
        let headphones = r"\\?\hid#{0000111e-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0d58#a&2&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(in_path(headphones), None);
        assert_eq!(in_path("no ids here"), None);
    }

    use super::*;

    #[test]
    fn automatic_input_prefers_the_remapper_in_any_slot_and_falls_back_to_hid() {
        let physical = PadState {
            buttons: A,
            ..PadState::default()
        };
        let remapped = PadState {
            buttons: Y,
            ..PadState::default()
        };
        let mut assigned = [None; super::super::PADS];
        let none = [None; super::super::PADS];
        let xinput = [None, None, Some(remapped), None];

        assert_eq!(
            slots(Mode::Auto, none, &mut assigned, || vec![(1, physical)])[0],
            Some(physical)
        );
        assert_eq!(
            slots(Mode::Auto, xinput, &mut assigned, || panic!(
                "HID not needed"
            )),
            xinput
        );
        assert_eq!(
            slots(Mode::Off, none, &mut assigned, || panic!("HID disabled")),
            none
        );
        assert_eq!(
            slots(Mode::Auto, none, &mut assigned, || vec![(2, physical)])[0],
            Some(physical)
        );
    }

    #[test]
    fn native_hid_slots_keep_rumble_owners_when_a_lower_slot_disconnects() {
        let mut owners = [u64::MAX; super::super::PADS];
        let a = PadState { buttons: A, ..PadState::default() };
        let b = PadState { buttons: B, ..PadState::default() };
        let poll = |owners: &mut [u64; super::super::PADS], pads: &[(u64, PadState)]| {
            // Slot 0 belongs to XInput. The native poll publishes each HID
            // owner's ID for the rumble callback before asking the next slot.
            for slot in 1..owners.len() {
                owners[slot] = hid_for_slot(slot, pads, |i| owners[i])
                    .map_or(u64::MAX, |(id, _)| id);
            }
            *owners
        };
        assert_eq!(poll(&mut owners, &[(7, a), (8, b)]), [u64::MAX, 7, 8, u64::MAX]);
        assert_eq!(poll(&mut owners, &[(8, b)]), [u64::MAX, u64::MAX, 8, u64::MAX]);
        assert_eq!(poll(&mut owners, &[(8, b), (9, a)]), [u64::MAX, 9, 8, u64::MAX]);
        assert_eq!(poll(&mut owners, &[(9, a), (8, b)]), [u64::MAX, 9, 8, u64::MAX]);
    }

    #[test]
    fn native_xinput_takeover_delivers_the_displaced_hid_button_in_the_same_poll() {
        let mut owners = [u64::MAX, 7, 8, 9];
        let pressed = PadState { buttons: A, ..PadState::default() };
        let other = PadState::default();
        let pads = [(7, other), (8, other), (9, pressed)];
        // XInput moved from slot 0 to slot 3 between polls.
        let xinput = read_xinput_slots(
            |slot| (slot == 3).then_some(other),
            |slot| owners[slot] = u64::MAX,
        );
        let readings = std::array::from_fn(|slot| xinput[slot].or_else(|| {
            let (id, state) = hid_for_slot(slot, &pads, |i| owners[i])?;
            owners[slot] = id;
            Some(state)
        }));
        assert_eq!(readings, [Some(pressed), Some(other), Some(other), Some(other)]);
        assert_eq!(owners, [9, 7, 8, u64::MAX]);
    }

    #[test]
    fn a_surviving_hid_pad_keeps_its_slot_through_disconnect_and_reconnect() {
        let a = PadState {
            buttons: A,
            ..PadState::default()
        };
        let b = PadState {
            buttons: B,
            ..PadState::default()
        };
        let x = PadState {
            buttons: X,
            ..PadState::default()
        };
        let xinput = [None, Some(x), None, None];
        let mut assigned = [None; super::super::PADS];
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(7, a), (8, b)]),
            [Some(a), Some(x), Some(b), None]
        );
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(8, b)]),
            [None, Some(x), Some(b), None]
        );
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(8, b), (9, a)]),
            [Some(a), Some(x), Some(b), None]
        );
    }

    #[test]
    fn the_pairing_report_holds_the_address() {
        let mut pairing = [0u8; 20];
        pairing[0] = 0x09;
        pairing[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(mac(&pairing), Some([1, 2, 3, 4, 5, 6]));
        // a pad that answered with nothing cannot be told apart
        assert_eq!(mac(&[0x09; 1]), None);
        assert_eq!(mac(&[0x09, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn a_usb_report_reads_as_a_pad() {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&[0, 255, 128, 128]); // left stick: left, down
        report[5] = 255; // L2
        report[8] = 0x20 | 2; // cross, D-pad right
        report[9] = 0x20 | 0x01; // options, L1
        let pad = parse(Sony::DualSense, &report, false).unwrap();
        assert_eq!(pad.buttons, A | RIGHT | MENU | LEFT_SHOULDER);
        assert_eq!(
            (pad.left_x, pad.left_y, pad.left_trigger),
            (-1.0, -1.0, 1.0)
        );
        assert!(pad.right_x.abs() < 0.01 && pad.right_y.abs() < 0.01);
    }

    #[test]
    fn bluetooth_reports_read_one_byte_further_in() {
        let mut report = [0u8; 78];
        report[0] = 0x31;
        report[2..6].copy_from_slice(&[128, 0, 255, 128]); // left up, right right
        report[7] = 255; // R2
        report[9] = 0x80 | 8; // triangle, D-pad centred
        let pad = parse(Sony::DualSense, &report, true).unwrap();
        assert_eq!(pad.buttons, Y);
        assert_eq!(
            (pad.left_y, pad.right_x, pad.right_trigger),
            (1.0, 1.0, 1.0)
        );
        // the same bytes over USB are not a pad report
        assert_eq!(parse(Sony::DualSense, &report, false), None);
    }

    #[test]
    fn the_short_bluetooth_report_reads_too() {
        let mut report = [0u8; 78];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&[128; 4]);
        report[5] = 0x40 | 4; // circle, D-pad down
        report[7] = 0x02; // touchpad click
        report[8] = 128; // L2 halfway
        let pad = parse(Sony::DualSense, &report, true).unwrap();
        assert_eq!(pad.buttons, B | DOWN | VIEW);
        assert!((pad.left_trigger - 0.5).abs() < 0.01);
    }

    // Ported from VIscosity's hid.rs tests (commit d8db7a0), adapted to
    // this reader: sticks centre at 127.5 here, so 128 reads as nearly 0.

    /// A DualSense USB report: sticks, triggers, counter, three button
    /// bytes, the rest zero.
    fn dualsense_usb(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x01;
        r[1..5].copy_from_slice(&sticks);
        r[5..7].copy_from_slice(&triggers);
        r[8..11].copy_from_slice(&buttons);
        r
    }

    fn at_rest(v: f32) -> bool {
        v.abs() < 0.01
    }

    #[test]
    fn a_dualsense_on_usb_reads_as_a_console_pad() {
        // Cross, R1, Options, D-pad down-left; left stick fully up and
        // left, right stick at rest, L2 full.
        let r = dualsense_usb([0, 0, 128, 128], [255, 0], [0x20 | 5, 0x02 | 0x20, 0]);
        let pad = parse(Sony::DualSense, &r, false).unwrap();
        assert_eq!(pad.buttons, A | RIGHT_SHOULDER | MENU | DOWN | LEFT);
        assert_eq!((pad.left_x, pad.left_y), (-1.0, 1.0));
        assert!(at_rest(pad.right_x) && at_rest(pad.right_y));
        assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
    }

    #[test]
    fn a_dualsense_on_bluetooth_reads_in_both_report_forms() {
        // The full report: the USB layout one byte later.
        let usb = dualsense_usb([255, 255, 0, 255], [0, 128], [0x80 | 8, 0x40, 0x02]);
        let mut full = vec![0x31, 0x00];
        full.extend(&usb[1..]);
        full.resize(78, 0);
        let pad = parse(Sony::DualSense, &full, true).unwrap();
        assert_eq!(pad, parse(Sony::DualSense, &usb, false).unwrap());
        assert_eq!(pad.buttons, Y | LEFT_STICK | VIEW);
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (1.0, -1.0, -1.0, -1.0)
        );
        // The short report before the full ones are asked for: buttons
        // before triggers.
        let short = [0x01, 128, 128, 128, 128, 0x10, 0x01, 0, 0, 255];
        let pad = parse(Sony::DualSense, &short, true).unwrap();
        assert_eq!(pad.buttons, X | UP | LEFT_SHOULDER);
        assert_eq!(pad.right_trigger, 1.0);
    }

    #[test]
    fn a_dualshock_4_reads_on_usb_and_bluetooth() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[1..5].copy_from_slice(&[128, 128, 255, 0]);
        usb[5] = 0x40 | 2; // circle, D-pad right
        usb[6] = 0x10 | 0x80; // share, R3
        usb[7] = 0x02; // touchpad click
        usb[8] = 0;
        usb[9] = 255;
        let pad = parse(Sony::DualShock4, &usb, false).unwrap();
        assert_eq!(pad.buttons, B | RIGHT | VIEW | RIGHT_STICK);
        assert_eq!(
            (pad.right_x, pad.right_y, pad.right_trigger),
            (1.0, 1.0, 1.0)
        );
        assert!(at_rest(pad.left_x) && at_rest(pad.left_y) && pad.left_trigger == 0.0);
        // The same 0x01 report on Bluetooth, before the full ones: the 10
        // bytes the pad sends then.
        assert_eq!(parse(Sony::DualShock4, &usb[..10], true), Some(pad));
        // The full Bluetooth report: two bytes further in.
        let mut bt = vec![0x11, 0xC0, 0x00];
        bt.extend(&usb[1..]);
        bt.resize(547, 0);
        assert_eq!(parse(Sony::DualShock4, &bt, true), Some(pad));
        // Reports that are not input state, or too short.
        assert_eq!(parse(Sony::DualShock4, &[0x05, 0, 0], false), None);
        assert_eq!(parse(Sony::DualShock4, &usb[..9], false), None);
        assert_eq!(parse(Sony::DualSense, &[], false), None);
        // A DualShock 4 report is not a DualSense's, nor the other way.
        assert_eq!(parse(Sony::DualSense, &bt, true), None);
        assert_eq!(parse(Sony::DualShock4, &[0x31; 78], true), None);
    }

    #[test]
    fn the_adapter_without_a_pad_reads_as_no_pad() {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        assert!(!dongle_empty(&report));
        report[31] = 0x04;
        assert!(dongle_empty(&report));
        // only the 64-byte USB report says so
        assert!(!dongle_empty(&report[..32]));
    }

    #[test]
    fn a_bluetooth_serial_number_holds_the_address_last_byte_first() {
        let pairing = Some([0x56, 0x34, 0x12, 0xEF, 0xCD, 0xAB]);
        assert_eq!(serial_mac("abcdef123456"), pairing);
        assert_eq!(serial_mac("AB:CD:EF:12:34:56"), pairing);
        assert_eq!(serial_mac("ab-cd-ef-12-34-56"), pairing);
        assert_eq!(serial_mac("000000000000"), None);
        assert_eq!(serial_mac("abcdef12345"), None);
        assert_eq!(serial_mac("abcdef1234567"), None);
        assert_eq!(serial_mac("Wireless Controller"), None);
        assert_eq!(serial_mac(""), None);
    }

    #[test]
    fn the_crc_is_ieee_crc_32() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn rumble_reports_put_the_motors_where_sony_reads_them() {
        let r = rumble_report(Sony::DualSense, false, 48, 0xFF00, 0x8000, Triggers::default());
        assert_eq!(r.len(), 48);
        assert_eq!(&r[..5], &[0x02, 0x03, 0x00, 0x80, 0xFF]);
        let r = rumble_report(Sony::DualShock4, false, 32, 0x1000, 0x2000, Triggers::default());
        assert_eq!(r.len(), 32);
        assert_eq!(&r[..6], &[0x05, 0x01, 0x00, 0x00, 0x20, 0x10]);
        // Over Bluetooth the CRC ends the 78-byte report however long the
        // write is.
        for pad in [Sony::DualSense, Sony::DualShock4] {
            for length in [78, 547] {
                let r = rumble_report(pad, true, length, 0xFFFF, 0, Triggers::default());
                assert_eq!(r.len(), length);
                let crc = crc32(&[&[0xA2], &r[..74]]);
                assert_eq!(&r[74..78], &crc.to_le_bytes());
                assert!(r[78..].iter().all(|&b| b == 0));
            }
        }
        let r = rumble_report(Sony::DualSense, true, 547, 0xFFFF, 0, Triggers::default());
        assert_eq!(&r[..7], &[0x31, 0x00, 0x10, 0x03, 0x00, 0x00, 0xFF]);
        let r = rumble_report(Sony::DualShock4, true, 547, 0xFFFF, 0, Triggers::default());
        assert_eq!(&r[..8], &[0x11, 0xC0, 0x00, 0x01, 0x00, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn dualsense_reports_carry_trigger_effects() {
        let triggers = Triggers {
            right: [0x06, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            left: [0x03, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
        };
        let r = rumble_report(Sony::DualSense, false, 48, 0, 0, triggers);
        assert_eq!(r[1], 0x03 | 0x04 | 0x08);
        assert_eq!(&r[11..22], &triggers.right);
        assert_eq!(&r[22..33], &triggers.left);

        // Bluetooth moves the shared part three bytes in, so the effects do
        // too.
        let r = rumble_report(Sony::DualSense, true, 547, 0, 0, triggers);
        assert_eq!(r[3], 0x03 | 0x04 | 0x08);
        assert_eq!(&r[13..24], &triggers.right);
        assert_eq!(&r[24..35], &triggers.left);

        // The DualShock 4 has no adaptive triggers; only the motors.
        let r = rumble_report(Sony::DualShock4, false, 32, 0, 0, triggers);
        assert_eq!(r[1], 0x01);
        assert!(r[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn trigger_levels_use_the_vibration_form_and_release_cleanly() {
        let eff = vibration(1.0);
        assert_eq!(eff[0], 0x26);
        assert_eq!(&eff[1..3], &[0xFF, 0x03]);
        assert_eq!(&eff[3..7], &[0xFF, 0xFF, 0xFF, 0x3F]);
        assert_eq!(eff[9], 80);
        assert_eq!(vibration(0.0), [0u8; 11]);

        let active = Triggers {
            left: eff,
            right: [0u8; 11],
        };
        let released = resolve_trigger_transition(active, Triggers::default());
        assert_eq!(released.left, effect_off());
        assert_eq!(released.right, [0u8; 11]);
    }

    #[test]
    fn title_presets_encode_multi_position_and_lightbar() {
        let pistol = title_presets::resistance([1, 1, 1, 1, 1, 1, 1, 1, 2, 1]);
        assert_eq!(pistol[0], 0x21);
        assert_eq!(&pistol[1..3], &[0xFF, 0x03]);
        // Zone 8 has strength 2 (encoded 1), others have strength 1 (encoded 0).
        let packed = u32::from_le_bytes(pistol[3..7].try_into().unwrap());
        assert_eq!((packed >> (3 * 8)) & 0x7, 1);
        assert_eq!((packed >> (3 * 7)) & 0x7, 0);

        let brake = title_presets::resistance(title_presets::VEH_BRAKE_HEAVY);
        assert_eq!(brake[0], 0x21);
        // Zones 0..=2 disabled (0), zones 3..=9 enabled -> 0b11_1111_1000 = 0x03F8.
        assert_eq!(&brake[1..3], &[0xF8, 0x03]);

        let usb = rumble_report_with_lightbar(
            Sony::DualSense,
            false,
            48,
            0,
            0,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_MAGENTA),
        );
        assert_eq!(usb[2] & 0x04, 0x04);
        assert_eq!(&usb[45..48], &[0xF3, 0x30, 0xD9]);

        let bt = rumble_report_with_lightbar(
            Sony::DualSense,
            true,
            547,
            0,
            0,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_RED),
        );
        assert_eq!(bt[4] & 0x04, 0x04);
        assert_eq!(&bt[47..50], &[0xFF, 0x00, 0x00]);
    }

    #[test]
    fn dualshock4_lightbar_report_sets_rgb_over_usb_and_bluetooth_and_resets_on_exit() {
        // USB report 0x05: flags at [1] (0x01 rumble | 0x02 LED = 0x03), RGB at [6..9].
        let usb = rumble_report_with_lightbar(
            Sony::DualShock4,
            false,
            32,
            0x8000,
            0x4000,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_MAGENTA),
        );
        assert_eq!(usb[0], 0x05);
        assert_eq!(usb[1], 0x03);
        assert_eq!((usb[4], usb[5]), (0x40, 0x80));
        assert_eq!(&usb[6..9], &title_presets::LIGHTBAR_MAGENTA);

        // Bluetooth report 0x11: flags at [3] (0x03), RGB at [8..11], valid CRC-32 at [74..78].
        let bt = rumble_report_with_lightbar(
            Sony::DualShock4,
            true,
            547,
            0x2000,
            0x1000,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_RED),
        );
        assert_eq!(bt[0], 0x11);
        assert_eq!(bt[1], 0xC0);
        assert_eq!(bt[3], 0x03);
        assert_eq!((bt[6], bt[7]), (0x10, 0x20));
        assert_eq!(&bt[8..11], &title_presets::LIGHTBAR_RED);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());

        // Exit release with reset_lightbar = true restores default PlayStation blue.
        let reset_usb = release_report(Sony::DualShock4, false, 32, true);
        assert_eq!(reset_usb[1], 0x03);
        assert_eq!((reset_usb[4], reset_usb[5]), (0, 0));
        assert_eq!(&reset_usb[6..9], &LIGHTBAR_DEFAULT);

        // Without a lightbar colour, LED flag stays clear (0x01).
        let no_led = rumble_report(Sony::DualShock4, false, 32, 0x8000, 0, Triggers::default());
        assert_eq!(no_led[1], 0x01);
        assert_eq!(&no_led[6..9], &[0, 0, 0]);
    }

    #[test]
    fn sony_pads_are_known_by_vendor_and_product() {
        assert_eq!(Sony::of(0x054C, 0x0CE6), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x0DF2), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x05C4), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x09CC), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0BA0), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0268), None); // DualShock 3
        assert_eq!(Sony::of(0x045E, 0x0B12), None);
    }

    #[test]
    fn env_parsers_trim_cmd_trailing_spaces() {
        // Windows cmd `set VAR=0 && ...` leaves a trailing space on the value.
        assert_eq!(parse_trigger_setting(None), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("   ")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("0")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("0 ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some(" off ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("FALSE")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("1 ")), TriggerSetting::ForceOn);
        assert_eq!(parse_trigger_setting(Some(" true ")), TriggerSetting::ForceOn);
        assert_eq!(parse_trigger_setting(Some("2 ")), TriggerSetting::Test);
        assert_eq!(parse_trigger_setting(Some(" 3 ")), TriggerSetting::Demo);

        assert_eq!(parse_dualsense_mode(None), Mode::Auto);
        assert_eq!(parse_dualsense_mode(Some("0 ")), Mode::Off);
        assert_eq!(parse_dualsense_mode(Some(" off ")), Mode::Off);
        assert_eq!(parse_dualsense_mode(Some("1 ")), Mode::Both);

        assert!(parse_flag(Some("1")));
        assert!(parse_flag(Some("1 ")));
        assert!(parse_flag(Some(" true ")));
        assert!(!parse_flag(Some("0 ")));
        assert!(!parse_flag(None));

        assert!(parse_wall_mode(Some("wall")));
        assert!(parse_wall_mode(Some("wall ")));
        assert!(parse_wall_mode(Some(" WALL ")));
        assert!(!parse_wall_mode(Some("0 ")));
        assert!(!parse_wall_mode(None));

        let wall = vibration_for_mode(1.0, true);
        assert_eq!(wall[0], 0x21);
        assert_eq!(wall[9], 0);
        let vib = vibration_for_mode(1.0, false);
        assert_eq!(vib[0], 0x26);
        assert_eq!(vib[9], 80);
    }

    #[test]
    fn exit_release_report_releases_both_triggers_and_stops_motors() {
        let usb = release_report(Sony::DualSense, false, 48, false);
        assert_eq!(usb[0], 0x02);
        assert_eq!(usb[1], 0x03 | 0x04 | 0x08);
        assert_eq!(usb[2] & 0x04, 0); // lightbar untouched
        assert_eq!((usb[3], usb[4]), (0, 0)); // motors off
        assert_eq!(&usb[11..22], &effect_off()); // R2 off (0x05)
        assert_eq!(&usb[22..33], &effect_off()); // L2 off (0x05)

        let bt = release_report(Sony::DualSense, true, 547, true);
        assert_eq!(bt[0], 0x31);
        assert_eq!(bt[3], 0x03 | 0x04 | 0x08);
        assert_eq!(bt[4] & 0x04, 0x04); // lightbar reset requested
        assert_eq!((bt[5], bt[6]), (0, 0));
        assert_eq!(&bt[13..24], &effect_off());
        assert_eq!(&bt[24..35], &effect_off());
        assert_eq!(&bt[47..50], &LIGHTBAR_DEFAULT);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());

        let ds4 = release_report(Sony::DualShock4, false, 32, false);
        assert_eq!(&ds4[..6], &[0x05, 0x01, 0x00, 0x00, 0x00, 0x00]);
    }

    #[cfg(windows)]
    fn pads() -> Vec<(u64, PadState)> {
        let mut out = Vec::new();
        pads_into(&mut out);
        out
    }

    /// With a pad connected: sends the fixed test effect (feedback on the
    /// right trigger, a weapon stop on the left) for a few seconds. A pad that
    /// takes it is easy to tell from one that does not.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a pad: cargo test -p larp-hle connected_playstation_triggers -- --ignored --nocapture"]
    fn connected_playstation_triggers() {
        use std::time::{Duration, Instant};
        // `trigger_setting` caches `LARP_DS_TRIGGERS` in a `LazyLock` for the
        // whole process, so the `2` this test needs would stay `Test` for every
        // later test of the binary: they scale their effects (7) and get the
        // fixed test effect instead (255) (#3502). Run in a process of its own,
        // as the descriptor tests of `larp-gpu` do.
        const CHILD: &str = "LARP_TEST_DS_TRIGGERS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out =
                std::process::Command::new(std::env::current_exe().expect("this test binary"))
                    .args([
                        "--exact",
                        "modules::gameinput::playstation::tests::connected_playstation_triggers",
                        "--ignored",
                        "--test-threads=1",
                    ])
                    .env(CHILD, "1")
                    .output()
                    .expect("the test binary started again");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            // One test run: a name that matches none passes with 0.
            assert!(out.status.success() && said.contains("1 passed;"), "{said}");
            return;
        }
        // SAFETY: this test has the process to itself; no other thread reads the environment.
        unsafe { std::env::set_var("LARP_DS_TRIGGERS", "2") };
        let found = Instant::now();
        while pads().is_empty() && found.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("sending the fixed trigger effect for 8 seconds");
        std::thread::sleep(Duration::from_secs(8));
    }

    #[test]
    fn zero_strength_vibration_releases_trigger_off() {
        // #875: mode 0x26 with strength 0 must emit effect_off (0x05), not an
        // all-zones-enabled payload with force=0 (which DualSense latches stiff).
        let zero_vib = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Vibration {
            position: 0,
            amplitude: 0,
            frequency: 40,
        });
        assert_eq!(zero_vib, effect_off());
        // Sub-threshold scalar rumble rounding to force=0 must not emit mode 0x26/0x21.
        assert_eq!(vibration_for_mode(0.05, false), [0u8; 11]);
        assert_eq!(vibration_for_mode(0.05, true), [0u8; 11]);
        let active = Triggers {
            left: [0; 11],
            right: vibration(0.5),
        };
        let released = resolve_trigger_transition(active, Triggers::default());
        assert_eq!(released.right, effect_off());
    }

    #[test]
    fn lightbar_color_parser_supports_off_and_named_presets() {
        assert_eq!(parse_lightbar_color("off"), Some([0, 0, 0]));
        assert_eq!(parse_lightbar_color(" OFF "), Some([0, 0, 0]));
        assert_eq!(parse_lightbar_color("blue"), Some(LIGHTBAR_DEFAULT));
        assert_eq!(parse_lightbar_color("#FF0080"), Some([0xFF, 0x00, 0x80]));
        assert_eq!(parse_lightbar_color("red "), Some(title_presets::LIGHTBAR_RED));
        assert_eq!(parse_lightbar_color("invalid"), None);
    }

    /// Six bytes that are not six hex digits are no colour: a character of
    /// more than one byte is not cut in two, and no sign is read as a digit.
    #[test]
    fn lightbar_color_parser_takes_six_hex_digits_only() {
        assert_eq!(parse_lightbar_color("0a1B2c"), Some([0x0A, 0x1B, 0x2C]));
        for other in [
            "€€",
            "#a\u{e9}bcd",
            "\u{200b}fff",
            "+1+2+3",
            "#+f+f+f",
            "12345",
            "1234567",
            "#",
        ] {
            assert_eq!(parse_lightbar_color(other), None, "{other:?}");
        }
    }

    static STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn live_lightbar_override_updates_and_returns_to_dynamic() {
        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *LIVE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *TITLE_LIGHTBAR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        let _reset = Reset;

        set_live_lightbar(Some("off"));
        assert_eq!(lightbar(), Some([0, 0, 0]));
        set_live_lightbar(Some("magenta"));
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_MAGENTA));
        set_live_lightbar(Some("blue"));
        assert_eq!(lightbar(), Some(LIGHTBAR_DEFAULT));
        set_live_lightbar(Some("dynamic"));
        assert_eq!(lightbar(), Some(LIGHTBAR_DEFAULT));
        *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(title_presets::LIGHTBAR_RED);
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_RED));
    }

    #[cfg(windows)]
    #[test]
    fn live_trigger_intensity_scales_and_releases_active_effects() {
        use std::sync::atomic::Ordering;

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                LIVE_TRIGGER_INTENSITY.store(0xFF, Ordering::Release);
                RELEASING.store(false, Ordering::Release);
                CONNECTED_NOW.store(false, Ordering::Release);
                sync_active_hooks();
                clear_effects();
            }
        }
        let _reset = Reset;

        CONNECTED_NOW.store(true, Ordering::Release);
        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Triggers {
            left: [0; 11],
            right: weapon,
        };

        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right[3], 7);
        set_live_trigger_intensity("medium");
        assert_eq!(triggers().right[3], 4);
        set_live_trigger_intensity("weak");
        assert_eq!(triggers().right[3], 2);
        set_live_trigger_intensity("off");
        assert_eq!(triggers(), Triggers::default());
        assert_eq!(
            resolve_trigger_transition(Triggers { left: [0; 11], right: weapon }, triggers()).right,
            effect_off()
        );
        // Switching back to strong restores the original full-strength effect immediately.
        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right, weapon);
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_is_idempotent_uninitialized_and_through_disconnect_with_active_trigger() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                RELEASING.store(false, Ordering::Release);
                CONNECTED_NOW.store(false, Ordering::Release);
                sync_active_hooks();
                clear_effects();
                super::super::haptics::reset_for_test();
            }
        }
        let _reset = Reset;

        // 1. Repeated shutdown when the PS5 backend was never initialized:
        //    idempotent, returns false, and never spawns the haptics thread.
        super::super::shutdown();
        super::super::shutdown();
        assert!(!super::super::stop_playstation_rumble());
        assert!(!super::super::haptics::player_started_for_test());
        assert_eq!(triggers(), Triggers::default());

        // Reset releasing flag for the active-trigger disconnect & shutdown scenarios.
        RELEASING.store(false, Ordering::Release);
        super::super::haptics::reset_for_test();

        // 2. Pad connects (partial init: state = None) while an adaptive trigger
        //    and dynamic lightbar are active, then disconnects mid-effect.
        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        let active = Triggers {
            left: [0; 11],
            right: weapon,
        };
        host::insert_test_pad(9001, true);
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(title_presets::LIGHTBAR_RED);
        assert_eq!(triggers(), active);
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_RED));

        host::on_pad_disconnected(9001);
        assert!(!CONNECTED_NOW.load(Ordering::Acquire));
        assert_eq!(triggers(), Triggers::default());
        assert_eq!(lightbar(), None);
        // Any active trigger transitions cleanly to DualSense mode 0x05 (off).
        let transition = resolve_trigger_transition(active, triggers());
        assert_eq!(transition.right, effect_off());

        // Repeated shutdown after disconnect must remain a fast no-op.
        super::super::shutdown();
        super::super::shutdown();
        assert!(!super::super::stop_playstation_rumble());

        // 3. Concurrent disconnect during shutdown while a trigger is active
        //    (e.g. host_gpu_failed + PadReleaseGuard unwinding simultaneously):
        //    first shutdown wakes promptly on disconnect, second is a no-op.
        RELEASING.store(false, Ordering::Release);
        super::super::haptics::reset_for_test();
        host::insert_test_pad(9002, true);
        *HOOKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        let disconnector = std::thread::spawn(|| {
            let limit = Instant::now() + Duration::from_secs(60);
            while !host::test_pad_stopped(9002) {
                assert!(Instant::now() < limit, "shutdown never stopped the pad");
                std::thread::sleep(Duration::from_millis(1));
            }
            let rel = release_report(Sony::DualSense, false, 48, true);
            assert_eq!(&rel[11..22], &effect_off());
            assert_eq!(&rel[22..33], &effect_off());
            host::on_pad_disconnected(9002);
        });
        // Long enough that a busy machine can't be taken for a wait that ran out.
        let limit = Duration::from_secs(60);
        let started = Instant::now();
        assert!(host::stop_rumble_within(limit));
        assert!(
            started.elapsed() < limit,
            "shutdown should wake when the pad finishes releasing"
        );
        disconnector.join().unwrap();
        // Second and third shutdown calls (e.g. PadReleaseGuard drop) are idempotent.
        super::super::shutdown();
        assert!(!stop_rumble());
        // Late `set_levels` during shutdown must not repopulate trigger state.
        set_levels(1.0, 1.0);
        assert_eq!(triggers(), Triggers::default());
    }

    /// With a pad connected: rumbles each PlayStation pad for a second, then
    /// prints every change of state for `LARP_PAD_SECONDS` (default 20).
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a pad: cargo test -p larp-hle connected_playstation_pads -- --ignored --nocapture"]
    fn connected_playstation_pads() {
        use std::time::{Duration, Instant};
        let found = Instant::now();
        while pads().is_empty() && found.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let ids: Vec<u64> = pads().iter().map(|&(id, _)| id).collect();
        eprintln!("PlayStation pads: {ids:?}");
        for &id in &ids {
            rumble(id, 0xFFFF, 0x8000);
        }
        std::thread::sleep(Duration::from_secs(1));
        for &id in &ids {
            rumble(id, 0, 0);
        }
        let seconds = std::env::var("LARP_PAD_SECONDS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(20);
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut last = Vec::new();
        while Instant::now() < end {
            let now = pads();
            if now != last {
                for (id, pad) in &now {
                    eprintln!(
                        "pad {id}: buttons {:#06x} lt {:.2} rt {:.2} left ({:.2}, {:.2}) right ({:.2}, {:.2})",
                        pad.buttons,
                        pad.left_trigger,
                        pad.right_trigger,
                        pad.left_x,
                        pad.left_y,
                        pad.right_x,
                        pad.right_y
                    );
                }
                last = now;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}
