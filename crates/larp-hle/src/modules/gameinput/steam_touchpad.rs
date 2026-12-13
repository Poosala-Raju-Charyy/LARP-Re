//! The touchpads of a pad with two, the Steam Controller's (2026, SDL's
//! "Triton"): the right one turns the camera as the mouse does, the finger's
//! motion pushing the right stick (`mouse::LookFilter`, Darner's curve); the
//! left one is the d-pad: pressed in, the quarter the finger is in (up, down,
//! left or right of the middle) is held until it is let go.
//!
//! The touchpads come from SDL where `SDL3.dll` sees them (`sdl`, Windows;
//! under Wine, winebus hands the Steam Controller on as an XInput pad with no
//! touchpads, so they stay out of reach there). A pad with one
//! touchpad (DualShock 4, DualSense) is left as it is. The right one's speed
//! is a factor (1 the default): the F10 menu's "Touchpad camera speed"
//! (`touchpad_speed`), `LARP_TOUCHPAD_SENS`.
//! While the pad's left trigger is held past half way (aiming; in a vehicle,
//! braking) it is times a factor of its own, as the title turns slower while
//! aiming: "Touchpad camera speed when aiming" (`touchpad_aim_speed`, 2 the
//! default), `LARP_TOUCHPAD_AIM_SENS`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use super::mouse::LookFilter;
use super::{DOWN, LEFT, PADS, PadState, RIGHT, UP, lock};

/// One touchpad: a finger is on it, where (0 to 1, from the left and from
/// the top; the last place while no finger is on it), it is pressed in.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Touch {
    pub down: bool,
    pub x: f32,
    pub y: f32,
    pub click: bool,
}

/// A pad's two touchpads, left and right.
pub(super) type Touchpads = [Touch; 2];

/// The right touchpad's motion as mouse counts: its width is this many
/// (with the mouse's scale, 800 counts a second, a finger crossing about
/// half its width a second turns at full speed at speed 1).
const COUNTS: f32 = 1500.0;
/// The left trigger this far down counts as aiming.
const AIMING: f32 = 0.5;
/// A press of the left touchpad this near its middle (a share of its width,
/// either way) holds no direction.
const MIDDLE: f32 = 0.1;

/// The default of the speed when aiming.
const AIM_SPEED: f32 = 2.0;

/// The right touchpad's speed, an `f32`'s bits, until the settings set it
/// ([`set_speed`]; their `LARP_TOUCHPAD_SENS` too).
static SPEED: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
/// Its factor while aiming ([`set_aim_speed`]).
static AIM: AtomicU32 = AtomicU32::new(AIM_SPEED.to_bits());

/// Sets `to` to `speed` (`default` for one that is not a number), within
/// [`super::TOUCHPAD_SPEEDS`], and says so when it changed.
fn set(to: &AtomicU32, speed: f64, default: f32, what: &str) {
    let speed = if speed.is_finite() {
        speed.clamp(
            *super::TOUCHPAD_SPEEDS.start(),
            *super::TOUCHPAD_SPEEDS.end(),
        ) as f32
    } else {
        default
    };
    if to.swap(speed.to_bits(), Ordering::Relaxed) != speed.to_bits() {
        tracing::info!(speed, "touchpads: {what}");
    }
}

/// Sets the right touchpad's speed (the settings' `touchpad_speed`), at once.
pub(super) fn set_speed(speed: f64) {
    set(&SPEED, speed, 1.0, "camera speed");
}

/// Sets its factor while aiming (the settings' `touchpad_aim_speed`), at once.
pub(super) fn set_aim_speed(speed: f64) {
    set(&AIM, speed, AIM_SPEED, "camera speed when aiming");
}

fn speed() -> f32 {
    f32::from_bits(SPEED.load(Ordering::Relaxed))
}

fn aim_speed() -> f32 {
    f32::from_bits(AIM.load(Ordering::Relaxed))
}

/// The right touchpad's speed for `pad` now: times the aiming factor while
/// its left trigger is held.
fn speed_for(pad: &PadState) -> f32 {
    if pad.left_trigger >= AIMING {
        speed() * aim_speed()
    } else {
        speed()
    }
}

/// What a slot's touchpads did up to the last poll.
struct Follow {
    /// Where the finger was on the right touchpad, while it stays on.
    right: Option<(f32, f32)>,
    look: LookFilter,
    /// The direction the left touchpad's press holds, while it is pressed.
    held: Option<u32>,
    /// For the log: when `held` was taken, and the side the finger was last
    /// toward while it is.
    since: Option<Instant>,
    toward: u32,
}

impl Follow {
    const fn new() -> Follow {
        Follow {
            right: None,
            look: LookFilter::new(),
            held: None,
            since: None,
            toward: 0,
        }
    }

    /// The debug lines of host slot `slot`'s touchpads after a poll that
    /// found `before` held on the left one and the right one `touched`, and
    /// pushed the right stick by `push`: the right one touched (with that
    /// poll's push, none from the touch itself); a press of the left one and
    /// what it holds, the finger moving to another side while it is held,
    /// the release (let go, or the touchpads no longer coming).
    fn log(
        &mut self,
        slot: usize,
        (before, touched): (Option<u32>, bool),
        touch: Option<&Touchpads>,
        push: (f32, f32),
        now: Instant,
    ) {
        if let (false, Some((x, y))) = (touched, self.right) {
            tracing::debug!(
                "touchpads: host slot {slot} right touchpad touched at x {x:.2} y {y:.2}, \
                 camera push on this poll x {:.3} y {:.3}",
                push.0,
                push.1,
            );
        }
        let left = touch.map(|t| t[0]).unwrap_or_default();
        match (before, self.held) {
            (None, Some(held)) => {
                self.since = Some(now);
                self.toward = held;
                let finger = if left.down {
                    ""
                } else {
                    " with no finger on it"
                };
                tracing::debug!(
                    "touchpads: host slot {slot} left touchpad pressed at x {:.2} y {:.2}{finger}, holds {}",
                    left.x,
                    left.y,
                    held_name(held),
                );
            }
            (Some(held), None) => {
                let ms = self
                    .since
                    .take()
                    .map_or(0, |at| now.duration_since(at).as_millis());
                let how = if touch.is_some() {
                    "left touchpad let go"
                } else {
                    "touchpads no longer coming"
                };
                tracing::debug!(
                    "touchpads: host slot {slot} {how} after {ms} ms held, releasing {}",
                    held_name(held),
                );
            }
            (Some(_), Some(held)) if left.down => {
                let toward = direction(left.x, left.y);
                if toward != self.toward {
                    self.toward = toward;
                    tracing::debug!(
                        "touchpads: host slot {slot} left touchpad still holds {}, its finger now toward {}",
                        held_name(held),
                        side_name(toward),
                    );
                }
            }
            _ => {}
        }
    }

    /// `pad` with what `touch` does at `now` on top.
    fn apply(
        &mut self,
        pad: PadState,
        touch: Option<&Touchpads>,
        sens: f32,
        now: Instant,
    ) -> PadState {
        let [left, right] = touch.copied().unwrap_or_default();
        let (dx, dy) = match (self.right, right.down) {
            (Some((x, y)), true) => ((right.x - x) * COUNTS, (right.y - y) * COUNTS),
            _ => (0.0, 0.0),
        };
        self.right = right.down.then_some((right.x, right.y));
        let (look_x, look_y) = self.look.stick(dx, dy, sens, false, now);
        if !left.click {
            self.held = None;
        } else if self.held.is_none() {
            self.held = Some(direction(left.x, left.y));
        }
        PadState {
            buttons: pad.buttons | self.held.unwrap_or(0),
            right_x: (pad.right_x + look_x).clamp(-1.0, 1.0),
            right_y: (pad.right_y + look_y).clamp(-1.0, 1.0),
            ..pad
        }
    }
}

/// The d-pad bit for a press at `x`, `y` on the left touchpad: the side of
/// the middle it is furthest toward; none near the middle.
fn direction(x: f32, y: f32) -> u32 {
    let (dx, dy) = (x - 0.5, y - 0.5);
    if dx.abs().max(dy.abs()) < MIDDLE {
        0
    } else if dx.abs() > dy.abs() {
        if dx > 0.0 { RIGHT } else { LEFT }
    } else if dy > 0.0 {
        DOWN
    } else {
        UP
    }
}

/// A d-pad bit [`direction`] gives, as the log says what it holds.
fn held_name(dpad: u32) -> &'static str {
    match dpad {
        UP => "d-pad up",
        DOWN => "d-pad down",
        LEFT => "d-pad left",
        RIGHT => "d-pad right",
        _ => "nothing",
    }
}

/// The same, as the side of the middle the finger is toward.
fn side_name(dpad: u32) -> &'static str {
    match dpad {
        UP => "the top",
        DOWN => "the bottom",
        LEFT => "the left",
        RIGHT => "the right",
        _ => "the middle",
    }
}

static FOLLOW: Mutex<[Follow; PADS]> = Mutex::new([const { Follow::new() }; PADS]);

/// The pads with what their touchpads do on top (the poll's, once a poll).
pub(super) fn apply(pads: &mut [Option<PadState>; PADS], touch: &[Option<Touchpads>; PADS]) {
    follow_pads(&mut lock(&FOLLOW), pads, touch, Instant::now());
}

/// [`apply`] with the slots' state `follow` and the poll's time `now`: a slot
/// with no pad starts over.
fn follow_pads(
    follow: &mut [Follow; PADS],
    pads: &mut [Option<PadState>; PADS],
    touch: &[Option<Touchpads>; PADS],
    now: Instant,
) {
    for (slot, ((pad, touch), follow)) in pads
        .iter_mut()
        .zip(touch)
        .zip(follow.iter_mut())
        .enumerate()
    {
        match pad {
            Some(pad) => {
                let before = (follow.held, follow.right.is_some());
                let stick = (pad.right_x, pad.right_y);
                *pad = follow.apply(*pad, touch.as_ref(), speed_for(pad), now);
                let push = (pad.right_x - stick.0, pad.right_y - stick.1);
                follow.log(slot, before, touch.as_ref(), push, now);
            }
            None => {
                if let Some(held) = follow.held {
                    tracing::debug!(
                        "touchpads: host slot {slot} pad gone, releasing {}",
                        held_name(held)
                    );
                }
                *follow = Follow::new();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn finger(x: f32, y: f32) -> Touch {
        Touch {
            down: true,
            x,
            y,
            click: false,
        }
    }

    fn pads(left: Touch, right: Touch) -> Option<Touchpads> {
        Some([left, right])
    }

    #[test]
    fn the_right_touchpad_turns_the_right_stick_the_way_the_finger_moves() {
        let mut follow = Follow::new();
        let start = Instant::now();
        let mut pad = PadState::default();
        // A finger down, then moving right and up, a poll every 8 ms.
        for i in 0..6 {
            let t = i as f32 * 0.01;
            let at = start + Duration::from_millis(8 * i);
            pad = follow.apply(
                PadState::default(),
                pads(Touch::default(), finger(0.3 + t, 0.6 - t)).as_ref(),
                1.0,
                at,
            );
        }
        assert!(pad.right_x > 0.24, "right: {pad:?}");
        assert!(pad.right_y > 0.24, "up: {pad:?}");
        assert!(pad.right_x <= 1.0 && pad.right_y <= 1.0);
    }

    #[test]
    fn a_finger_put_down_elsewhere_or_resting_does_not_turn() {
        let mut follow = Follow::new();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let touch = |x| pads(Touch::default(), finger(x, 0.5));
        // First touch: no motion yet, wherever it lands.
        let pad = follow.apply(PadState::default(), touch(0.9).as_ref(), 1.0, at(0));
        assert_eq!((pad.right_x, pad.right_y), (0.0, 0.0));
        // Lifted, then down again far away: still no motion.
        follow.apply(
            PadState::default(),
            pads(Touch::default(), Touch::default()).as_ref(),
            1.0,
            at(8),
        );
        let pad = follow.apply(PadState::default(), touch(0.1).as_ref(), 1.0, at(16));
        assert_eq!((pad.right_x, pad.right_y), (0.0, 0.0));
        // Resting there: the stick stays still.
        for ms in [24, 32, 80, 160] {
            let pad = follow.apply(PadState::default(), touch(0.1).as_ref(), 1.0, at(ms));
            assert_eq!((pad.right_x, pad.right_y), (0.0, 0.0));
        }
    }

    #[test]
    fn the_right_stick_of_the_pad_still_counts() {
        let mut follow = Follow::new();
        let pad = PadState {
            right_x: -0.5,
            right_y: 0.25,
            ..PadState::default()
        };
        let out = follow.apply(pad, None, 1.0, Instant::now());
        assert_eq!((out.right_x, out.right_y), (-0.5, 0.25));
    }

    #[test]
    fn the_speeds_from_the_menu_hold_within_their_range_and_aiming_multiplies() {
        // One test: the speeds are the process's, and tests run side by side.
        set_speed(2.5);
        assert_eq!(speed(), 2.5);
        set_speed(100.0);
        assert_eq!(speed(), 20.0);
        set_speed(f64::NAN);
        assert_eq!(speed(), 1.0);

        set_speed(1.5);
        set_aim_speed(2.0);
        let aiming = |left_trigger| PadState {
            left_trigger,
            ..PadState::default()
        };
        assert_eq!(speed_for(&aiming(0.0)), 1.5);
        assert_eq!(speed_for(&aiming(0.3)), 1.5);
        assert_eq!(speed_for(&aiming(0.8)), 3.0);
        set_aim_speed(f64::NAN);
        assert_eq!(aim_speed(), AIM_SPEED);
        set_speed(1.0);
    }

    #[test]
    fn a_faster_speed_turns_further_for_the_same_motion() {
        let turn = |speed| {
            let mut follow = Follow::new();
            let start = Instant::now();
            let mut pad = PadState::default();
            for i in 0..4 {
                let at = start + std::time::Duration::from_millis(8 * i);
                let x = 0.5 + i as f32 * 0.002;
                pad = follow.apply(
                    PadState::default(),
                    pads(Touch::default(), finger(x, 0.5)).as_ref(),
                    speed,
                    at,
                );
            }
            pad.right_x
        };
        assert!(turn(2.0) > turn(1.0), "{} {}", turn(2.0), turn(1.0));
    }

    #[test]
    fn pressing_the_left_touchpad_holds_the_side_the_finger_is_on() {
        assert_eq!(direction(0.5, 0.1), UP);
        assert_eq!(direction(0.5, 0.9), DOWN);
        assert_eq!(direction(0.1, 0.5), LEFT);
        assert_eq!(direction(0.9, 0.5), RIGHT);
        assert_eq!(direction(0.55, 0.45), 0);
        assert_eq!(direction(0.8, 0.3), RIGHT);
    }

    #[test]
    fn the_left_touchpad_holds_the_direction_it_was_pressed_in_until_let_go() {
        let mut follow = Follow::new();
        let now = Instant::now();
        let press = |x, y, click| {
            pads(
                Touch {
                    down: true,
                    x,
                    y,
                    click,
                },
                Touch::default(),
            )
        };
        let with = PadState {
            buttons: super::super::A,
            ..PadState::default()
        };
        // Touched only: nothing.
        assert_eq!(
            follow
                .apply(with, press(0.5, 0.1, false).as_ref(), 1.0, now)
                .buttons,
            super::super::A
        );
        // Pressed at the top: up, with what the pad holds.
        assert_eq!(
            follow
                .apply(with, press(0.5, 0.1, true).as_ref(), 1.0, now)
                .buttons,
            super::super::A | UP
        );
        // The finger slides right while pressed: still up.
        assert_eq!(
            follow
                .apply(with, press(0.9, 0.5, true).as_ref(), 1.0, now)
                .buttons,
            super::super::A | UP
        );
        // Let go, pressed again on the right: right.
        follow.apply(with, press(0.9, 0.5, false).as_ref(), 1.0, now);
        assert_eq!(
            follow
                .apply(with, press(0.9, 0.5, true).as_ref(), 1.0, now)
                .buttons,
            super::super::A | RIGHT
        );
    }

    #[test]
    fn the_log_follows_a_press_the_finger_sliding_and_the_release() {
        let mut follow = Follow::new();
        let start = Instant::now();
        let mut poll = |x, y, click, ms| {
            let touch = pads(
                Touch {
                    down: true,
                    x,
                    y,
                    click,
                },
                Touch::default(),
            );
            let at = start + Duration::from_millis(ms);
            let before = (follow.held, follow.right.is_some());
            follow.apply(PadState::default(), touch.as_ref(), 1.0, at);
            follow.log(0, before, touch.as_ref(), (0.0, 0.0), at);
            (follow.since, follow.toward)
        };
        // Pressed at the top: held since then, the finger toward the top.
        assert_eq!(poll(0.5, 0.1, true, 0), (Some(start), UP));
        // Slid to the right while pressed: still since then, now toward the right.
        assert_eq!(poll(0.9, 0.5, true, 300), (Some(start), RIGHT));
        // Let go: no longer held.
        assert_eq!(poll(0.9, 0.5, false, 600).0, None);
        assert_eq!(held_name(UP), "d-pad up");
        assert_eq!(held_name(0), "nothing");
        assert_eq!(side_name(0), "the middle");
    }

    fn pressed_at(x: f32, y: f32) -> Option<Touchpads> {
        pads(
            Touch {
                down: true,
                x,
                y,
                click: true,
            },
            Touch::default(),
        )
    }

    #[test]
    fn the_d_pad_is_let_go_when_the_touchpads_stop_coming() {
        let mut follow = Follow::new();
        let now = Instant::now();
        let pad = PadState::default();
        assert_eq!(
            follow
                .apply(pad, pressed_at(0.5, 0.1).as_ref(), 1.0, now)
                .buttons,
            UP
        );
        // No touchpads from the source or the helper (a helper gone stale):
        // nothing held, and a press seen again takes its side anew.
        assert_eq!(follow.apply(pad, None, 1.0, now).buttons, 0);
        assert_eq!(follow.held, None);
        assert_eq!(
            follow
                .apply(pad, pressed_at(0.9, 0.5).as_ref(), 1.0, now)
                .buttons,
            RIGHT
        );
    }

    #[test]
    fn a_pad_that_goes_away_starts_over() {
        let mut follow = [const { Follow::new() }; PADS];
        let now = Instant::now();
        let mut pads = [None; PADS];
        let mut touch = [None; PADS];
        pads[1] = Some(PadState::default());
        touch[1] = pressed_at(0.5, 0.1);
        follow_pads(&mut follow, &mut pads, &touch, now);
        assert_eq!(pads[1].map(|p| p.buttons), Some(UP));
        // Disconnected: no pad in the slot, nothing held for it.
        let mut gone = [None; PADS];
        follow_pads(&mut follow, &mut gone, &touch, now);
        assert_eq!(follow[1].held, None);
        // Back with the left touchpad still pressed, now on the right: the
        // press is taken anew, not the old up.
        pads[1] = Some(PadState::default());
        touch[1] = pressed_at(0.9, 0.5);
        follow_pads(&mut follow, &mut pads, &touch, now);
        assert_eq!(pads[1].map(|p| p.buttons), Some(RIGHT));
    }
}
