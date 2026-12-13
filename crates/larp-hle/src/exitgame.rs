//! The pause menu's "Exit Game" (build 1.0.2.1).
//!
//! The title's interface has a whole quit path: the Game page's Exit item, a
//! "Quit Game" warning, then a `StateDispatchScriptEvent` that sends the
//! scripts `EXIT_GAME`. A console has nowhere to quit to, so there the scripts
//! load the last save again. Here the event ends the title the way the
//! window's close button does (`lifecycle::end_title`: suspended, the pipeline
//! cache saved, then the process ends), and the scripts never get it.
//!
//! How: a receiver on the shared script-event hook ([`crate::scriptevents`])
//! takes `EXIT_GAME` and leaves every other event (Store, Photo Mode, New Game)
//! to the title's dispatcher.
//!
//! The item itself shows only while `pause_menu.DataProvider.ExitGameVisible`
//! is true, which a console build never sets. That binding is text in the
//! pause menu's screen resource (`pause_menu/screens/root/pause_menu_main`),
//! the resource `settings::pause` already reads whole, checks against its
//! content hash and patches with its own row. [`edit_resource`] is called on
//! that checked, patched copy: where it holds the Exit item's binding exactly
//! as the file has it (the length-prefixed path, the item's fields, then
//! `PREFAB_List_Item_Exit`), the name becomes `SavingAvailable` (as long a
//! name), so the item shows whenever the game can be saved, as Save does.
//! Those 15 bytes of the in-memory copy are all that changes, once a run; the
//! title's other reads are not looked at.
//!
//! The item is only shown once the receiver is registered: without the shared
//! hook (another build) choosing it would load the last save, so the title is
//! left as it is. An off value (`0`, `off`, `false`, `no`) leaves both alone.

use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, Ordering};

/// joaat("EXIT_GAME").
const EXIT_GAME: u32 = 0xF352_993A;
/// The Exit item's binding as the interface file holds it: a string (`fd ff`,
/// length with its NUL), the item's other fields, then the item's name.
const EXIT_BINDING: &[u8] = b"\xfd\xff\x28\x00\x00\x00pause_menu.DataProvider.ExitGameVisible\x00\
\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x0e\x00\x00\x00\x00\x00\x00\x00\
\xfd\xff\x16\x00\x00\x00PREFAB_List_Item_Exit";
/// Where `ExitGameVisible` starts in it, and what it becomes.
const NAME_AT: usize = 6 + "pause_menu.DataProvider.".len();
const BOUND_TO: &[u8; 15] = b"SavingAvailable";

/// Whether the item is shown: set once the receiver is registered.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether `LARP_EXIT_GAME` asks for the feature (unset or empty: yes).
fn wanted(value: Option<&OsStr>) -> bool {
    larp_core::switch::asked_in("LARP_EXIT_GAME", value).unwrap_or(true)
}

/// The receiver on the shared hook: takes `EXIT_GAME` only.
fn takes(hash: u32) -> bool {
    hash == EXIT_GAME
}

fn received(hash: u32) -> bool {
    if !takes(hash) {
        return false;
    }
    tracing::info!(
        "pause menu: Exit Game chosen; ending the title as its window's close button does"
    );
    crate::modules::lifecycle::end_title("Exit Game in the pause menu", Box::new(|| {}));
    true
}

/// Registers the receiver and shows the item, when `LARP_EXIT_GAME` asks for
/// it (an off word does not) and `dispatching` (the shared script-event hook
/// is in place).
pub fn install(dispatching: bool) {
    if !wanted(std::env::var_os("LARP_EXIT_GAME").as_deref()) {
        return;
    }
    if !dispatching {
        tracing::warn!("pause menu: no script-event hook; Exit Game is left to the title");
        return;
    }
    crate::scriptevents::register(received);
    ACTIVE.store(true, Ordering::Release);
    tracing::info!(
        "pause menu: Exit Game ends the title (LARP_EXIT_GAME=0 leaves it to the title)"
    );
}

/// Makes the Exit item bind to `SavingAvailable` in `resource`, a pause-menu
/// resource `settings::pause` has checked and patched, when it holds the
/// binding exactly as the interface file does.
pub(crate) fn edit_resource(resource: &mut [u8]) {
    if ACTIVE.load(Ordering::Acquire) && rebind(resource) {
        tracing::info!(
            "pause menu: the Game page shows its Exit item (ExitGameVisible bound to SavingAvailable)"
        );
    }
}

/// Rewrites the binding's name in the first exact copy of [`EXIT_BINDING`] in
/// `out`; whether it did.
fn rebind(out: &mut [u8]) -> bool {
    let Some(at) = out
        .windows(EXIT_BINDING.len())
        .position(|w| w == EXIT_BINDING)
    else {
        return false;
    };
    out[at + NAME_AT..at + NAME_AT + BOUND_TO.len()].copy_from_slice(BOUND_TO);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A resource with the binding at `at`, filler around it.
    fn resource_with_binding(len: usize, at: usize) -> Vec<u8> {
        let mut out: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
        out[at..at + EXIT_BINDING.len()].copy_from_slice(EXIT_BINDING);
        out
    }

    #[test]
    fn an_exact_binding_changes_only_its_fifteen_byte_name() {
        // As large as the patched screen resource, the binding past the 64 KiB mark.
        let at = 79_143;
        let before = resource_with_binding(107_135, at);
        let mut out = before.clone();
        assert!(rebind(&mut out));
        let name = at + NAME_AT..at + NAME_AT + BOUND_TO.len();
        assert_eq!(&out[name.clone()], BOUND_TO);
        assert_eq!(&before[name.clone()], b"ExitGameVisible");
        for (i, (a, b)) in before.iter().zip(&out).enumerate() {
            if !name.contains(&i) {
                assert_eq!(a, b, "byte {i} changed outside the name");
            }
        }
    }

    #[test]
    fn a_near_miss_is_left_alone() {
        // Every single-byte change of the binding, at each position.
        for i in 0..EXIT_BINDING.len() {
            let mut before = resource_with_binding(0x400, 0x80);
            before[0x80 + i] ^= 0x01;
            let mut out = before.clone();
            assert!(!rebind(&mut out), "matched with byte {i} changed");
            assert_eq!(out, before);
        }
    }

    #[test]
    fn a_truncated_binding_is_left_alone() {
        let full = resource_with_binding(0x200, 0x200 - EXIT_BINDING.len());
        for cut in 1..EXIT_BINDING.len() {
            let before = full[..full.len() - cut].to_vec();
            let mut out = before.clone();
            assert!(!rebind(&mut out), "matched with {cut} bytes cut");
            assert_eq!(out, before);
        }
        let mut short = EXIT_BINDING[..EXIT_BINDING.len() - 1].to_vec();
        assert!(!rebind(&mut short));
    }

    #[test]
    fn larp_exit_game_0_leaves_the_title_alone() {
        assert!(!wanted(Some(OsStr::new("0"))));
        assert!(!wanted(Some(OsStr::new(" 0 "))));
        assert!(!wanted(Some(OsStr::new("off"))));
        assert!(!wanted(Some(OsStr::new("\"no\""))));
        assert!(wanted(None));
        assert!(wanted(Some(OsStr::new("1"))));
        assert!(wanted(Some(OsStr::new("yes"))));
        assert!(wanted(Some(OsStr::new(""))));
        // Not installed: no receiver, and a resource with the binding stays as it is.
        assert!(!ACTIVE.load(Ordering::Acquire));
        let before = resource_with_binding(0x400, 0x40);
        let mut out = before.clone();
        edit_resource(&mut out);
        assert_eq!(out, before);
    }

    #[test]
    fn every_other_event_reaches_the_title() {
        assert!(takes(EXIT_GAME));
        for hash in [
            0,
            1,
            EXIT_GAME - 1,
            EXIT_GAME + 1,
            EXIT_GAME ^ 0x8000_0000,
            u32::MAX,
        ] {
            assert!(!takes(hash), "took {hash:#x}");
            // The receiver declines it, so the shared hook calls the title's function.
            assert!(!received(hash), "received {hash:#x}");
        }
    }
}
