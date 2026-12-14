//! After a crash: offer to raise NVIDIA's shader heap, with the user's consent.
//!
//! The driver's 512 MiB default is a known cause of `0x887A0005` Device Lost
//! (#2925, #3281). `larp nv-profile --mb 2048` fixes it, but it needs an
//! Administrator shell and most players never see the advisor's line: they
//! only see the game close. A driver update can also put the value back to
//! the default while the profile stays.
//!
//! So at the start of `larp run`, and only when every one of these holds:
//! - the last run ended in a device removal (`larp_gpu::removal_mark`),
//! - the heap this `larp.exe` gets is below the selected target size for this card,
//!   profile (`nvprofile::startup_heap`),
//! - the write would touch only our own profile or none
//!   (`nvprofile::writes_only_ours`: create-only, as asked of #3131),
//! - the user has not said "no" before ([`DECLINED`]) and the advisor is on
//!   (environment or settings menu, read after `run::menu_choices`),
//!
//! a Windows dialog says what happened, what would change and how to undo
//! it, and asks. Only a "Yes" runs `larp nv-profile --mb <size>` as
//! Administrator (Windows' own prompt follows); it is waited for, the heap
//! is read back, and the result is shown. A "No" is remembered and never
//! asked again. The size is 1024 MiB at or below 10.5 GiB of VRAM (and when
//! unknown) and 2048 MiB above that (README, step 3).

/// The file beside `larp.exe` that remembers a "no".
pub const DECLINED: &str = "nv-heap-declined.mark";

/// What the start found, for [`should_offer`].
#[derive(Clone, Copy, Debug)]
pub struct Found {
    /// The last run ended in a device removal.
    pub removed_last_run: bool,
    /// `nvprofile::startup_heap`: the size (none: the driver's default) and
    /// whether it was read from this program's own profile.
    pub heap: Option<(Option<u32>, bool)>,
    /// `nvprofile::writes_only_ours`.
    pub writes_only_ours: bool,
    /// [`DECLINED`] is there.
    pub declined: bool,
    /// `LARP_NO_ADVISOR=1`, from the environment or the settings menu.
    pub advisor_off: bool,
    /// The size that would be offered ([`size_for`] this card's VRAM).
    pub target: u32,
}

/// Whether to ask (the module's comment).
pub fn should_offer(found: Found) -> bool {
    let small = matches!(found.heap, Some((mb, true)) if mb.is_none_or(|mb| mb < found.target));
    found.removed_last_run && small && found.writes_only_ours && !found.declined && !found.advisor_off
}

/// The size offered for a card with `vram_mb` of video memory: 1024 MiB at
/// or below 10.5 GiB (and when it is not known), 2048 MiB above.
pub fn size_for(vram_mb: Option<u64>) -> u32 {
    match vram_mb {
        Some(mb) if mb > 10 * 1024 + 512 => 2048,
        _ => 1024,
    }
}

/// The dialog's text.
/// `exe` is the full path of the program that will be run as Administrator,
/// so the user can check which binary the Windows prompt is for.
pub fn question(mb: u32, now: Option<u32>, exe: &str) -> String {
    let now = now.map_or_else(|| "512 MiB (the driver's default)".to_owned(), |mb| format!("{mb} MiB"));
    format!(
        "The last run of larp ended with the GPU device removed (0x887A0005).\n\n\
         A common cause on NVIDIA is the driver's shader heap: larp.exe gets {now}.\n\n\
         Raise it to {mb} MiB? This adds larp.exe to the NVIDIA driver profile \
         \"Larp (shader heap)\". It changes nothing else, and Windows will ask \
         for Administrator once, to run:\n{exe}\n\n\
         Undo at any time: larp.exe nv-profile --remove\n\n\
         \"No\" is remembered and you will not be asked again."
    )
}

/// How the asked write ended, from what [`elevate`] returned and the heap
/// read back afterwards (`None`: the read-back itself was not available).
///
/// [`elevate`]: larp_hle::settings::elevate
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Read back at or above the size asked.
    Set,
    /// The elevated command was not started (the prompt was refused or launch failed).
    Refused,
    /// `nv-profile` ran and failed (non-zero exit), and the read-back does
    /// not show the size.
    Failed(u32),
    /// `nv-profile` ran and the read-back shows a smaller heap.
    NotSet,
    /// The read-back was not available (driver or lookup), the profile has
    /// no heap value to read, or the child's exit code was not; the change
    /// cannot be confirmed either way.
    Unverified,
}

pub fn outcome(ended: larp_hle::settings::Elevated, read: Option<Option<u32>>, mb: u32) -> Outcome {
    use larp_hle::settings::Elevated;
    match (ended, read) {
        (_, Some(Some(read))) if read >= mb => Outcome::Set,
        (Elevated::Refused, _) => Outcome::Refused,
        (Elevated::Ended(code), _) if code != 0 => Outcome::Failed(code),
        (Elevated::Ended(_), Some(Some(_))) => Outcome::NotSet,
        (Elevated::Ended(_) | Elevated::Started, _) => Outcome::Unverified,
    }
}

/// The result dialog's text.
pub fn result_text(mb: u32, outcome: Outcome) -> String {
    match outcome {
        Outcome::Set => format!(
            "The shader heap for larp.exe is now {mb} MiB.\n\n\
             It is certain from the next start on.\n\
             Undo at any time: larp.exe nv-profile --remove"
        ),
        Outcome::Refused => format!(
            "Nothing was changed: the elevated command was not started. The Administrator prompt may have been refused, or Windows could not launch it.\n\n\
             To do it later, from an Administrator terminal: larp.exe nv-profile --mb {mb}"
        ),
        Outcome::Failed(code) => format!(
            "larp nv-profile failed (exit code {code}); the shader heap was not raised.\n\n\
             The log (logs\\play.log) has the details; by hand: larp.exe nv-profile --mb {mb}"
        ),
        Outcome::NotSet => format!(
            "larp nv-profile ran, but the driver still gives larp.exe less than {mb} MiB.\n\n\
             By hand, from an Administrator terminal: larp.exe nv-profile --mb {mb}"
        ),
        Outcome::Unverified => "larp nv-profile ran, but the result could not be read back from the driver.\n\n\
             Check it with: larp.exe nv-profile\n\
             Undo at any time: larp.exe nv-profile --remove"
            .to_owned(),
    }
}

#[cfg(windows)]
mod dialog {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }

    const MB_YESNO: u32 = 0x4;
    const MB_OK: u32 = 0x0;
    const MB_ICONWARNING: u32 = 0x30;
    const MB_ICONINFORMATION: u32 = 0x40;
    const MB_TOPMOST: u32 = 0x40000;
    const IDYES: i32 = 6;

    fn show(text: &str, kind: u32) -> i32 {
        let wide = larp_core::wide::zeroed;
        let (text, caption) = (wide(text), wide("larp: NVIDIA shader heap"));
        // SAFETY: zero-ended strings that live through the call; no owner.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), kind | MB_TOPMOST) }
    }

    /// Asks; true for "Yes".
    pub fn ask(text: &str) -> bool {
        show(text, MB_YESNO | MB_ICONWARNING) == IDYES
    }

    pub fn tell(text: &str) {
        show(text, MB_OK | MB_ICONINFORMATION);
    }
}

/// The offer at the start of `larp run` (the module's comment), after the
/// settings menu's choices are in the environment. Returns the heap read
/// back after a write, to replace `heap` for the rest of the start.
#[cfg(windows)]
pub fn offer(heap: Option<(Option<u32>, bool)>, own: Option<String>) -> Option<(Option<u32>, bool)> {
    // Checked before the mark is taken: with the advisor off the mark stays,
    // so the offer comes on the first start after the advisor is back on.
    if advisor_off(ADVISOR_OFF_VAR) {
        return None;
    }
    let removed_last_run = larp_gpu::removal_mark::take();
    if !removed_last_run {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let declined_at = exe.parent()?.join(DECLINED);
    let mb = size_for(larp_gpu::nvidia_vram_mb());
    let found = Found {
        removed_last_run,
        heap,
        writes_only_ours: crate::nvprofile::writes_only_ours(),
        declined: declined_at.exists(),
        advisor_off: advisor_off(ADVISOR_OFF_VAR),
        target: mb,
    };
    if !should_offer(found) {
        if found.declined {
            println!("nvidia         shader heap offer: declined before ({DECLINED}); `larp nv-profile --mb 1024` (or 2048) sets it by hand");
        }
        return None;
    }
    let now = heap.and_then(|(mb, _)| mb);
    println!("nvidia         device removal last run, shader heap below {mb} MiB: asking the user to raise it to {mb} MiB");
    if !dialog::ask(&question(mb, now, &exe.display().to_string())) {
        if let Err(error) = std::fs::write(&declined_at, b"the shader heap offer was declined\n") {
            println!("nvidia         shader heap offer declined; could not remember it ({error})");
        } else {
            println!(
                "nvidia         shader heap offer declined; not asked again (delete {DECLINED} to be asked after a future device removal)"
            );
        }
        return None;
    }
    let ended = larp_hle::settings::elevate(&format!("nv-profile --mb {mb}"), true);
    let after = own.and_then(|own| crate::nvprofile::startup_heap(Ok(own)));
    let text = result_text(mb, outcome(ended, after.map(|(read, _)| read), mb));
    println!("nvidia         shader heap offer: {}", text.lines().next().unwrap_or_default());
    dialog::tell(&text);
    after
}

/// The switch that turns the advisor off, and with it this offer.
const ADVISOR_OFF_VAR: &str = "LARP_NO_ADVISOR";

/// Whether the advisor switch `name` is on, read with the shared switch
/// words (`1`, `on`, `true`, `yes`, any case) so this gate agrees with the
/// settings menu.
fn advisor_off(name: &str) -> bool {
    larp_core::switch::on(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found() -> Found {
        Found {
            removed_last_run: true,
            heap: Some((None, true)),
            writes_only_ours: true,
            declined: false,
            advisor_off: false,
            target: 1024,
        }
    }

    #[test]
    fn asked_after_a_removal_with_the_default_heap() {
        assert!(should_offer(found()));
        assert!(should_offer(Found { heap: Some((Some(512), true)), ..found() }));
    }

    #[test]
    fn never_asked_by_default_without_a_removal() {
        assert!(!should_offer(Found { removed_last_run: false, ..found() }));
    }

    #[test]
    fn not_asked_when_the_heap_is_already_raised_or_unknown() {
        assert!(!should_offer(Found { heap: Some((Some(1024), true)), ..found() }));
        assert!(!should_offer(Found { heap: Some((Some(2048), true)), ..found() }));
        assert!(!should_offer(Found { heap: None, ..found() }));
        // A big card is offered 2048: an owned 1024 is still below that.
        assert!(should_offer(Found { heap: Some((Some(1024), true)), target: 2048, ..found() }));
        assert!(!should_offer(Found { heap: Some((Some(2048), true)), target: 2048, ..found() }));
        // Read through another profile: not ours to judge.
        assert!(!should_offer(Found { heap: Some((None, false)), ..found() }));
    }

    #[test]
    fn create_only_a_no_and_the_advisor_switch_are_respected() {
        assert!(!should_offer(Found { writes_only_ours: false, ..found() }));
        assert!(!should_offer(Found { declined: true, ..found() }));
        assert!(!should_offer(Found { advisor_off: true, ..found() }));
    }

    #[test]
    fn the_size_follows_the_readme() {
        assert_eq!(size_for(None), 1024);
        assert_eq!(size_for(Some(8 * 1024)), 1024);
        assert_eq!(size_for(Some(10 * 1024)), 1024);
        assert_eq!(size_for(Some(12 * 1024)), 2048);
        assert_eq!(size_for(Some(24 * 1024)), 2048);
    }

    #[test]
    fn the_question_says_what_changes_and_how_to_undo_it() {
        let q = question(2048, None, r"C:\Games\larp\larp.exe");
        assert!(q.contains(r"C:\Games\larp\larp.exe"));
        assert!(q.contains("512 MiB (the driver's default)"));
        assert!(q.contains("2048 MiB"));
        assert!(q.contains("Larp (shader heap)"));
        assert!(q.contains("nv-profile --remove"));
        assert!(q.contains("not be asked again"));
    }

    #[test]
    fn outcome_tells_a_failure_from_an_unverified_read_back() {
        use larp_hle::settings::Elevated::*;
        // #4980 review: a missing read-back after a successful run is not "nothing changed".
        assert_eq!(outcome(Ended(0), None, 2048), Outcome::Unverified);
        assert_eq!(outcome(Started, None, 2048), Outcome::Unverified);
        assert_eq!(outcome(Ended(0), Some(Some(2048)), 2048), Outcome::Set);
        // #4980 review nit: a profile with no heap value read is unknown, not smaller.
        assert_eq!(outcome(Ended(0), Some(None), 2048), Outcome::Unverified);
        assert_eq!(outcome(Ended(0), Some(Some(512)), 2048), Outcome::NotSet);
        assert_eq!(outcome(Ended(1), None, 2048), Outcome::Failed(1));
        assert_eq!(outcome(Ended(1), Some(None), 2048), Outcome::Failed(1));
        assert_eq!(outcome(Refused, None, 2048), Outcome::Refused);
        assert_eq!(outcome(Refused, Some(Some(2048)), 2048), Outcome::Set);
    }

    #[test]
    fn only_a_confirmed_failure_says_nothing_changed() {
        let not_started = result_text(2048, Outcome::Refused);
        assert!(not_started.starts_with("Nothing was changed"));
        assert!(not_started.contains("was not started"));
        assert!(not_started.contains("may have been refused"));
        assert!(!result_text(2048, Outcome::Unverified).contains("Nothing was changed"));
        assert!(result_text(2048, Outcome::Unverified).contains("could not be read back"));
        assert!(result_text(1024, Outcome::Refused).contains("--mb 1024"));
    }

    #[test]
    fn advisor_off_reads_every_switch_on_word() {
        for (i, value) in ["1", "on", "true", "yes", "ON", "True", " yes "].iter().enumerate() {
            let name = format!("LARP_TEST_NVHEAP_ADVISOR_ON_{i}");
            // SAFETY: a variable name only this test uses.
            unsafe { std::env::set_var(&name, value) };
            assert!(advisor_off(&name), "{value:?} should turn the advisor off");
        }
        for (i, value) in ["0", "off", "false", "no", ""].iter().enumerate() {
            let name = format!("LARP_TEST_NVHEAP_ADVISOR_OFF_{i}");
            // SAFETY: a variable name only this test uses.
            unsafe { std::env::set_var(&name, value) };
            assert!(!advisor_off(&name), "{value:?} should leave the advisor on");
        }
        assert!(!advisor_off("LARP_TEST_NVHEAP_ADVISOR_UNSET"));
    }

    #[test]
    fn target_heap_size_allows_1024_to_2048_upgrade() {
        let large_card = Found {
            heap: Some((Some(1024), true)),
            target: 2048,
            ..found()
        };
        assert!(should_offer(large_card));
        assert!(!should_offer(Found {
            heap: Some((Some(2048), true)),
            target: 2048,
            ..found()
        }));
    }

    #[test]
    fn size_for_uses_the_10_5_gib_boundary() {
        assert_eq!(size_for(None), 1024);
        assert_eq!(size_for(Some(10 * 1024 + 512)), 1024);
        assert_eq!(size_for(Some(10 * 1024 + 513)), 2048);
        assert_eq!(size_for(Some(12 * 1024)), 2048);
    }

    #[test]
    fn question_shows_the_full_executable_path() {
        let exe = r"C:\Games\Larp\bin\larp.exe";
        let text = question(2048, Some(512), exe);
        assert!(text.contains(exe));
    }
}
