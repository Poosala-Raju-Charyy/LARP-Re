//! Let the title see the pad in use drop out. The keyboard's stand-in pad
//! connects whenever the host has no pad, so when the last one went the
//! title was handed another gamepad in the same poll: it never showed its
//! own "controller disconnected" screen (which pauses play, and which it did
//! show later, when the stand-in it had taken to went as the pad came
//! back). Now, when the pad in use goes, the stand-in is held back: the
//! title has no gamepad and shows that screen. The next key or mouse button
//! press brings the stand-in (the keyboard and mouse carry on, the title's
//! screen asks for its A); a pad connecting again is the title's to take.
//!
//! Only when the pad was the device in use (it pressed something after the
//! keyboard and mouse last did: a pad left idle, say switched off on its own
//! while the keyboard plays, changes nothing) and F10 and the pipeline hold
//! are not holding input.

/// What happened on the host since the last poll.
#[derive(Clone, Copy, Default)]
pub(super) struct Seen {
    /// A host pad is connected.
    pub any_pad: bool,
    /// A host pad has something pressed or off its rest.
    pub pad_pressed: bool,
    /// A key or mouse button went down.
    pub key_pressed: bool,
    /// F10 or the pipeline hold owns input.
    pub blocked: bool,
}

/// Whether a key or mouse button went down since the last poll: the mouse
/// window hook's press count moved, or a key is held now that was not.
/// Both are compared every poll, and keys one by one (a set of the 256
/// virtual keys, no allocation), so a key pressed while another is held
/// counts too.
pub(super) struct Presses {
    clicks: u32,
    keys: [u64; 4],
}

impl Presses {
    pub(super) fn new(clicks: u32) -> Self {
        Self { clicks, keys: [0; 4] }
    }

    /// `clicks`: the mouse press count now; `keys`: the virtual keys held now.
    pub(super) fn poll(&mut self, clicks: u32, keys: impl IntoIterator<Item = u8>) -> bool {
        let clicked = std::mem::replace(&mut self.clicks, clicks) != clicks;
        let mut held = [0u64; 4];
        for k in keys {
            held[usize::from(k >> 6)] |= 1 << (k & 63);
        }
        let typed = held.iter().zip(&self.keys).any(|(now, before)| now & !before != 0);
        self.keys = held;
        clicked || typed
    }
}

#[derive(Default)]
pub(super) struct DropPause {
    had_pad: bool,
    /// The last time a host pad pressed, and a key or mouse button, outside
    /// F10 and the pipeline hold (input the title never got does not say
    /// which device is in use).
    pad_last: Option<u64>,
    key_last: Option<u64>,
    held: bool,
}

impl DropPause {
    /// One poll: whether the keyboard's stand-in pad is held back.
    pub(super) fn poll(&mut self, seen: Seen, now: u64) -> bool {
        if seen.pad_pressed && !seen.blocked {
            self.pad_last = Some(now);
        }
        if seen.key_pressed && !seen.blocked {
            self.key_last = Some(now);
        }
        let lost = self.had_pad && !seen.any_pad;
        let found = !self.had_pad && seen.any_pad;
        self.had_pad = seen.any_pad;
        if self.held {
            if found {
                tracing::info!("input: a pad connected after the pad in use dropped out");
                self.held = false;
            } else if seen.key_pressed && !seen.blocked {
                tracing::info!("input: a key or mouse button after the pad dropped out: the keyboard's stand-in pad connects");
                self.held = false;
            }
        } else if lost {
            let age = |t: Option<u64>| t.map(|t| (now - t) / 1000);
            if seen.blocked {
                tracing::info!("input: the pad in use is gone while F10 or the pipeline hold owns input: the stand-in pad connects");
            } else if !self.pad_last.is_some_and(|pad| self.key_last.is_none_or(|key| pad > key)) {
                tracing::info!(
                    pad_ms_ago = ?age(self.pad_last),
                    keys_ms_ago = ?age(self.key_last),
                    "input: a pad is gone, but keyboard or mouse pressed last (or the pad never did): the stand-in pad connects"
                );
            } else {
                tracing::info!(
                    "input: the pad in use is gone: the title is left with no gamepad (its own controller-disconnected \
                     screen) until a key, mouse button or pad"
                );
                self.held = true;
            }
        }
        self.held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAD: Seen = Seen { any_pad: true, pad_pressed: false, key_pressed: false, blocked: false };
    const NONE: Seen = Seen { any_pad: false, ..PAD };
    const KEY: Seen = Seen { key_pressed: true, ..NONE };

    fn used(p: &mut DropPause, at: u64) {
        p.poll(Seen { pad_pressed: true, ..PAD }, at);
        p.poll(PAD, at + 8_000);
    }

    #[test]
    fn every_key_and_mouse_press_counts_once_whatever_else_is_held() {
        const W: u8 = b'W';
        const E: u8 = b'E';
        let mut p = Presses::new(7);
        // Key down, up, down: both downs count (each poll compares its own
        // state, so one pressing does not hide the other).
        let steps: [(u32, &[u8], bool); 11] = [
            (7, &[W], true),
            (7, &[W], false),
            (7, &[], false),
            (7, &[W], true),
            // A click with a key going up in the same poll, then the key
            // down again: the key's down still counts.
            (8, &[], true),
            (8, &[W], true),
            // Key down, mouse down, key up, mouse up, key down.
            (9, &[W], true),
            (9, &[], false),
            (9, &[W], true),
            // A second key while the first is held.
            (9, &[W, E], true),
            (9, &[E], false),
        ];
        for (i, (clicks, keys, pressed)) in steps.into_iter().enumerate() {
            assert_eq!(p.poll(clicks, keys.iter().copied()), pressed, "step {i}");
        }
        // Keys in each quarter of the set, the last one included.
        let mut p = Presses::new(0);
        for k in [0u8, 63, 64, 127, 128, 200, 255] {
            assert!(p.poll(0, [k]), "key {k}");
            assert!(!p.poll(0, [k]), "key {k} held");
        }
    }

    #[test]
    fn input_during_f10_does_not_change_which_device_was_in_use() {
        // Pad in use, keys typed in F10, F10 closed, then the pad goes: hold.
        let mut p = DropPause::default();
        used(&mut p, 0);
        p.poll(Seen { blocked: true, ..PAD }, 16_000);
        p.poll(Seen { key_pressed: true, blocked: true, ..PAD }, 24_000);
        p.poll(PAD, 32_000);
        assert!(p.poll(NONE, 40_000));
        // Keyboard in use, the pad pressed in F10 only: no hold.
        let mut p = DropPause::default();
        used(&mut p, 0);
        p.poll(Seen { key_pressed: true, ..PAD }, 16_000);
        p.poll(Seen { pad_pressed: true, blocked: true, ..PAD }, 24_000);
        p.poll(PAD, 32_000);
        assert!(!p.poll(NONE, 40_000));
    }

    #[test]
    fn the_pad_in_use_going_holds_the_stand_in_back_until_a_key() {
        let mut p = DropPause::default();
        used(&mut p, 0);
        assert!((16_000..10_000_000).step_by(8_000).all(|t| p.poll(NONE, t)));
        // The key that ends it reaches the title on the stand-in.
        assert!(!p.poll(KEY, 10_000_000));
        assert!(!p.poll(NONE, 10_008_000));
    }

    #[test]
    fn a_pad_connecting_again_ends_it_and_another_drop_holds_again() {
        let mut p = DropPause::default();
        used(&mut p, 0);
        assert!(p.poll(NONE, 16_000));
        assert!(!p.poll(PAD, 1_000_000));
        // Still the device pressed last: going again holds again.
        assert!(p.poll(NONE, 2_000_000));
        assert!(!p.poll(PAD, 3_000_000));
        // The keyboard pressed since: a drop does not hold.
        p.poll(Seen { key_pressed: true, ..PAD }, 3_100_000);
        assert!(!p.poll(NONE, 3_200_000));
        assert!(!p.poll(PAD, 3_300_000));
        used(&mut p, 4_000_000);
        assert!(p.poll(NONE, 4_016_000));
    }

    #[test]
    fn no_hold_when_the_keyboard_was_in_use_f10_holds_input_or_the_pad_never_pressed() {
        let mut p = DropPause::default();
        used(&mut p, 0);
        p.poll(Seen { key_pressed: true, ..PAD }, 20_000);
        assert!(!p.poll(NONE, 30_000));
        let mut p = DropPause::default();
        used(&mut p, 0);
        assert!(!p.poll(Seen { blocked: true, ..NONE }, 16_000));
        assert!(!p.poll(NONE, 24_000));
        let mut p = DropPause::default();
        p.poll(PAD, 0);
        assert!(!p.poll(NONE, 8_000));
        // A key while F10 is open does not end a hold.
        let mut p = DropPause::default();
        used(&mut p, 0);
        assert!(p.poll(NONE, 16_000));
        assert!(p.poll(Seen { blocked: true, ..KEY }, 24_000));
    }
}
