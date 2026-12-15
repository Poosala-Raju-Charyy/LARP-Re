//! Where build 1.0.2.1 keeps its UI state (RVAs from the image base): the
//! pause and front-end flags, the local player, and the HUD manager's table
//! of components.

use crate::mapmouse::ptr_ok;
use crate::memcheck::{self, Plain};

pub(crate) const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
pub(crate) const USER_PAUSE: usize = 0x0abb_e2e0;
pub(crate) const MENU_PAUSE: usize = 0x0abb_e2e1;
pub(crate) const SYS_PAUSE: usize = 0x0744_6278;
pub(crate) const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

/// The weapon / equipment / radio wheel.
pub(crate) const HUD_QUICK_SELECT: u32 = crate::namehash::joaat("hud_quick_select");
pub(crate) const HUD_PAUSE_MENU: u32 = crate::namehash::joaat("pause_menu");
pub(crate) const HUD_SHOP_MENU: u32 = crate::namehash::joaat("shop_menu");

/// A value of the title's memory, or `None` where it cannot be read now. The kernel checks each
/// read ([`memcheck::read_by_kernel`]): the state probe reads every present.
///
/// # Safety
///
/// `at` is in the title's image or in an object one of its pointers leads
/// to (as [`memcheck::read`]).
pub(crate) unsafe fn read<T: Plain>(at: usize) -> Option<T> {
    // SAFETY: the caller's guarantee, passed on.
    unsafe { memcheck::read_by_kernel(at) }
}

/// The pointer the title keeps at `at`, if it looks like one.
///
/// # Safety
///
/// As [`read`].
pub(crate) unsafe fn pointer(at: usize) -> Option<usize> {
    // SAFETY: the caller's guarantee, passed on.
    let value = unsafe { read::<u64>(at) }?;
    ptr_ok(value).then_some(value as usize)
}

/// A HUD component run by the standard state handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Component {
    /// Its state byte: 2 while shown.
    pub(crate) state: u8,
    held: u16,
    flags: u32,
}

impl Component {
    /// Shown, and nothing holds it.
    pub(crate) fn shown(self) -> bool {
        self.state == 2 && self.held == 0 && (self.flags & 2 != 0 || self.flags & 1 == 0)
    }
}

/// The HUD manager's table: `count` 16-byte entries at `entries`, sorted by
/// the components' name hashes.
#[derive(Clone, Copy)]
pub(crate) struct HudTable {
    base: usize,
    entries: usize,
    count: usize,
}

impl HudTable {
    /// The table of the image at `base`, when its HUD manager has one.
    ///
    /// # Safety
    ///
    /// `base` is the mapped build 1.0.2.1 image.
    pub(crate) unsafe fn of(base: usize) -> Option<Self> {
        // SAFETY: the manager slot is in the image's `.data`, the rest in
        // the objects its pointers lead to.
        unsafe {
            let manager = pointer(base + UI_HUD_MGR)?;
            let entries = pointer(manager + 0x20)?;
            let count = usize::from(read::<u16>(manager + 0x28)?);
            (1..=4096).contains(&count).then_some(Self { base, entries, count })
        }
    }

    /// Component `hash`, if the table has it and the standard state handler
    /// runs it.
    pub(crate) fn component(&self, hash: u32) -> Option<Component> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry = self.entries + mid * 16;
            // SAFETY: `of` found `count` entries at `entries`; each read
            // follows a pointer checked before it.
            unsafe {
                match read::<u32>(entry)?.cmp(&hash) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => {
                        let component = pointer(entry + 8)?;
                        let vtable = pointer(component)?;
                        if read::<u64>(vtable + 0x28)? != (self.base + HUD_STD_STATE_VFN) as u64 {
                            return None;
                        }
                        return Some(Component {
                            state: read(component + 0x3a)?,
                            held: read(component + 0x38)?,
                            flags: read(component + 0x34)?,
                        });
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The HUD names hash to the values the title's HUD manager keys by.
    #[test]
    fn hud_names_hash_to_the_titles_keys() {
        assert_eq!(HUD_QUICK_SELECT, 0x2c79_0e9c);
        assert_eq!(HUD_PAUSE_MENU, 0x01c4_6ad2);
        assert_eq!(HUD_SHOP_MENU, 0x4ce0_2008);
    }

    /// A HUD manager laid out in the test's own memory.
    struct Fake {
        slot: Box<u64>,
        manager: Box<[u64; 6]>,
        entries: Box<[[u64; 2]; 3]>,
        components: Box<[[u64; 8]; 3]>,
        vtables: Box<[[u64; 6]; 2]>,
    }

    impl Fake {
        fn base(&self) -> usize {
            &*self.slot as *const u64 as usize - UI_HUD_MGR
        }

        /// Components for the hashes 10, 20 and 30: shown, going away (state 3),
        /// and one run by another handler.
        fn new() -> Self {
            let mut fake = Self {
                slot: Box::new(0),
                manager: Box::new([0; 6]),
                entries: Box::new([[0; 2]; 3]),
                components: Box::new([[0; 8]; 3]),
                vtables: Box::new([[0; 6]; 2]),
            };
            let base = fake.base() as u64;
            fake.vtables[0][5] = base + HUD_STD_STATE_VFN as u64;
            fake.vtables[1][5] = base + HUD_STD_STATE_VFN as u64 + 0x10;
            for (i, (hash, state, vtable)) in [(10u64, 2u64, 0), (20, 3, 0), (30, 2, 1)].into_iter().enumerate() {
                fake.components[i][0] = fake.vtables[vtable].as_ptr() as u64;
                // +0x34 flags 0, +0x38 held 0, +0x3a state.
                fake.components[i][7] = state << 16;
                fake.entries[i] = [hash, fake.components[i].as_ptr() as u64];
            }
            fake.manager[4] = fake.entries.as_ptr() as u64;
            fake.manager[5] = 3;
            *fake.slot = &*fake.manager as *const [u64; 6] as u64;
            fake
        }
    }

    #[test]
    fn components_are_found_by_hash_with_their_state() {
        let fake = Fake::new();
        // SAFETY: the fake lives for the test and nothing writes it meanwhile.
        let table = unsafe { HudTable::of(fake.base()) }.expect("table");
        let shown = table.component(10).expect("shown component");
        assert_eq!((shown.state, shown.shown()), (2, true));
        let leaving = table.component(20).expect("component going away");
        assert_eq!((leaving.state, leaving.shown()), (3, false));
        assert_eq!(table.component(30), None, "another state handler");
        assert_eq!(table.component(25), None, "not in the table");
    }

    #[test]
    fn an_empty_or_held_component_is_not_shown() {
        let mut fake = Fake::new();
        fake.components[0][7] |= 1 << 0; // held at +0x38
        // SAFETY: as above.
        let table = unsafe { HudTable::of(fake.base()) }.expect("table");
        assert!(!table.component(10).expect("component").shown());
        fake.manager[5] = 0;
        // SAFETY: as above.
        assert!(unsafe { HudTable::of(fake.base()) }.is_none(), "no entries");
    }
}
