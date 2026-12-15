//! Startup hardware & driver health advisor for `larp`.
//!
//! Checks (read-only, sub-millisecond, no admin required):
//! 1. Whether an NVIDIA GPU still has the default 512 MiB shader heap (`0x001ABC0F`),
//!    which can cause `0x887A0005` Device Lost crashes.
//! 2. Whether desktop RAM is running below its SMBIOS rated speed (XMP/EXPO off).
//!
//! Set `LARP_NO_ADVISOR=1` (or `on` / `true` / `yes`) to silence.

use larp_hle::settings::{HeapRead, HeapTarget, nv_heap_command};

/// Whether `LARP_NO_ADVISOR` silences [`check`], read with
/// [`larp_core::switch::on`] so the words the settings layer maps onto
/// the advisor row (`1` / `true` / `on` / `yes` for `off` there) are the
/// words that silence here too.
#[cfg(any(windows, test))]
fn silenced() -> bool {
    silenced_for(std::env::var_os("LARP_NO_ADVISOR").as_deref())
}

/// `LARP_NO_ADVISOR` already read: the shared switch policy decides.
fn silenced_for(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::value_on("LARP_NO_ADVISOR", value)
}

/// The heap size the advisor's command sets.
#[cfg(any(windows, test))]
const ADVISED_HEAP_MB: u32 = 2048;

#[cfg(windows)]
pub fn check(heap: Option<&HeapRead>, own_exe: Option<&std::path::Path>) {
    if larp_hle::on_wine() || silenced() {
        return;
    }

    // 1. NVIDIA shader heap check. A profile matched by the full path that
    // `nv-profile` does not write gets no command: the start's NVIDIA line
    // already says so.
    if let Some(read) = heap
        && read.mb.is_none_or(|mb| mb < 1024)
    {
        let fix = heap_fix_for(own_exe, &read.target, ADVISED_HEAP_MB);
        if !fix.is_empty() {
            eprintln!("{}", larp_core::i18n::text("advisor.nv_heap_warn"));
            for line in fix {
                eprintln!("{line}");
            }
        }
    }

    // 2. SMBIOS Type 17 RAM speed vs rated speed check (XMP/EXPO off detection)
    if let Some((configured, rated)) = check_ram_below_rated() {
        eprintln!("{}", larp_core::i18n::format("advisor.ram_below_rated", &[&configured, &rated]));
    }
}

/// The advisor's lines that raise the heap to `mb` for `target`, with the
/// executable resolved for [`nv_heap_fix`], preferring `own_exe` captured
/// before `LARP_HOST_NAME` masks `std::env::current_exe()`.
pub(crate) fn heap_fix_for(own_exe: Option<&std::path::Path>, target: &HeapTarget, mb: u32) -> Vec<String> {
    let fallback;
    let exe = match own_exe {
        Some(path) => Some(path),
        None => {
            fallback = std::env::current_exe().ok();
            fallback.as_deref()
        }
    };
    nv_heap_fix(exe, target, mb)
}

/// The shader heap fix with this `larp.exe` named in full. An administrator
/// PowerShell starts in `System32`, where a bare `larp.exe` is not found.
/// An executable in another program's profile gets both choices, since the
/// plain command is refused there; one matched by its full path to a profile
/// the command does not write gets none.
fn nv_heap_fix(exe: Option<&std::path::Path>, target: &HeapTarget, mb: u32) -> Vec<String> {
    use larp_core::i18n::format;
    let exe = exe.map_or_else(|| "larp.exe".to_owned(), |path| path.display().to_string());
    match target {
        HeapTarget::Ours => vec![format("advisor.nv_heap_fix", &[&nv_heap_command(&exe, mb, false)])],
        HeapTarget::Existing(name) => vec![
            format("advisor.nv_heap_existing_profile", &[name]),
            format("advisor.nv_heap_fix_reassign", &[&nv_heap_command(&exe, mb, false)]),
            format("advisor.nv_heap_fix_existing", &[name, &nv_heap_command(&exe, mb, true)]),
        ],
        HeapTarget::ByPath => Vec::new(),
    }
}

#[cfg(not(windows))]
pub fn check(_heap: Option<&HeapRead>, _own_exe: Option<&std::path::Path>) {}

/// Reads SMBIOS Type 17 (Memory Device) tables via `GetSystemFirmwareTable('RSMB', 0)`.
/// Returns `Some((configured_mts, rated_mts))` if any populated DIMM is running
/// meaningfully below its rated speed (e.g., 2133 vs 3200 MT/s).
#[cfg(windows)]
fn check_ram_below_rated() -> Option<(u16, u16)> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    unsafe extern "system" {
        fn GetSystemFirmwareTable(
            provider: u32,
            id: u32,
            buf: *mut u8,
            size: u32,
        ) -> u32;
    }
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if !(16..=4 * 1024 * 1024).contains(&size) {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), size) };
    if got < 16 || got > size {
        return None;
    }
    // RawSMBIOSData header is 8 bytes; table data starts at offset 8.
    parse_smbios_ram_below_rated(&buf[8..got as usize])
}

/// Parses raw SMBIOS table bytes (after the 8-byte `RawSMBIOSData` header)
/// for Type 17 (Memory Device) entries running meaningfully below their rated
/// speed.
fn parse_smbios_ram_below_rated(data: &[u8]) -> Option<(u16, u16)> {
    let mut i = 0usize;
    let mut worst: Option<(u16, u16)> = None;
    while i + 4 <= data.len() {
        let kind = data[i];
        let len = data[i + 1] as usize;
        if len < 4 || i + len > data.len() {
            break;
        }
        // SMBIOS Type 17: Memory Device
        // Offset 0x0C: Size (u16; 0 = empty slot, 0xFFFF = unknown)
        // Offset 0x15: Speed (rated MT/s, u16)
        // Offset 0x20: Configured Memory Speed (MT/s, u16, SMBIOS 2.7+)
        if kind == 17 && len >= 0x22 {
            let mem_size = u16::from_le_bytes([data[i + 0x0C], data[i + 0x0D]]);
            let rated = u16::from_le_bytes([data[i + 0x15], data[i + 0x16]]);
            let configured = u16::from_le_bytes([data[i + 0x20], data[i + 0x21]]);
            if mem_size != 0
                && mem_size != 0xFFFF
                && (2400..20000).contains(&rated)
                && configured >= 1600
                && configured.saturating_add(200) < rated
            {
                worst = Some(match worst {
                    Some((c, r)) if c <= configured => (c, r),
                    _ => (configured, rated),
                });
            }
        }
        // Advance past formatted area + double-NUL string section.
        let mut j = i + len;
        let mut terminated = false;
        while j + 1 < data.len() {
            if data[j] == 0 && data[j + 1] == 0 {
                j += 2;
                terminated = true;
                break;
            }
            j += 1;
        }
        if !terminated {
            break;
        }
        i = j;
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::parse_smbios_ram_below_rated;

    use super::{ADVISED_HEAP_MB, HeapTarget, nv_heap_command};

    #[test]
    fn no_advisor_switch_words_silence_the_advisor() {
        for word in ["1", "on", "ON", "true", "True", "yes", " YES "] {
            assert!(
                super::silenced_for(Some(std::ffi::OsStr::new(word))),
                "{word:?} should silence the advisor"
            );
        }
        for word in ["0", "off", "OFF", "false", "no", ""] {
            assert!(
                !super::silenced_for(Some(std::ffi::OsStr::new(word))),
                "{word:?} should not silence the advisor"
            );
        }
        assert!(
            !super::silenced_for(None),
            "unset should not silence the advisor"
        );
    }

    #[test]
    fn heap_command_is_the_bare_path_when_no_quoting_is_needed() {
        assert_eq!(
            nv_heap_command(r"D:\Games\Larp\bin\larp.exe", 2048, false),
            r"D:\Games\Larp\bin\larp.exe nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_single_quotes_a_path_with_a_space() {
        assert_eq!(
            nv_heap_command(r"C:\Games\My Larp\Larp\bin\larp.exe", 2048, false),
            r"& 'C:\Games\My Larp\Larp\bin\larp.exe' nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_keeps_dollar_literal_and_doubles_single_quotes() {
        assert_eq!(
            nv_heap_command(r"D:\$old\O'Neil\larp.exe", 2048, false),
            r"& 'D:\$old\O''Neil\larp.exe' nv-profile --mb 2048"
        );
        assert_eq!(
            nv_heap_command("D:\\a`b\\O\u{2019}s\\larp.exe", 2048, false),
            "& 'D:\\a`b\\O\u{2019}\u{2019}s\\larp.exe' nv-profile --mb 2048"
        );
    }

    /// The opt-in goes after the size, in the quoted form too, as
    /// `larp nv-profile` takes it (`main.rs`'s parser tests).
    #[test]
    fn heap_command_appends_the_existing_profile_opt_in_and_the_size() {
        assert_eq!(
            nv_heap_command(r"D:\Games\Larp\bin\victory.exe", 1024, true),
            r"D:\Games\Larp\bin\victory.exe nv-profile --mb 1024 --allow-existing-profile"
        );
        assert_eq!(
            nv_heap_command(r"C:\My Games\victory.exe", 2048, true),
            r"& 'C:\My Games\victory.exe' nv-profile --mb 2048 --allow-existing-profile"
        );
    }

    #[test]
    fn heap_fix_without_a_path_still_gives_a_command() {
        let fix = super::nv_heap_fix(None, &HeapTarget::Ours, ADVISED_HEAP_MB);
        assert_eq!(fix.len(), 1, "{fix:?}");
        assert!(fix[0].ends_with("larp.exe nv-profile --mb 2048"), "{fix:?}");
    }

    #[test]
    fn heap_fix_for_prefers_pre_alias_path() {
        let own = std::path::Path::new(r"D:\Games\Larp\bin\larp.exe");
        let fix = super::heap_fix_for(Some(own), &HeapTarget::Ours, ADVISED_HEAP_MB);
        assert!(fix[0].ends_with(r"D:\Games\Larp\bin\larp.exe nv-profile --mb 2048"), "{fix:?}");
    }

    /// An executable the driver lists in another program's profile: the
    /// plain command is refused there (`nvprofile::install_with`), so the
    /// advisor names the profile and gives the opt-in as a separate choice
    /// instead of only the refused command.
    #[test]
    fn heap_fix_in_an_existing_profile_names_it_and_gives_both_choices() {
        let own = std::path::Path::new(r"D:\Games\Larp\bin\victory.exe");
        let target = HeapTarget::Existing("Some Other Game".to_owned());
        let fix = super::nv_heap_fix(Some(own), &target, ADVISED_HEAP_MB);
        assert_eq!(fix.len(), 3, "{fix:?}");
        assert!(fix[0].contains("\"Some Other Game\""), "{fix:?}");
        assert!(
            fix[1].ends_with(r"D:\Games\Larp\bin\victory.exe nv-profile --mb 2048"),
            "the plain command, after a reassignment: {fix:?}"
        );
        assert!(fix[1].contains("NVIDIA Profile Inspector"), "{fix:?}");
        assert!(fix[2].contains("\"Some Other Game\""), "{fix:?}");
        assert!(
            fix[2].ends_with(r"D:\Games\Larp\bin\victory.exe nv-profile --mb 2048 --allow-existing-profile"),
            "the opt-in, said as one: {fix:?}"
        );
        assert_eq!(
            fix.iter().filter(|line| line.contains("--allow-existing-profile")).count(),
            1,
            "only the explicit choice opts in: {fix:?}"
        );
    }

    /// larp's own profile (control): one plain command, no opt-in.
    #[test]
    fn heap_fix_in_larps_own_profile_never_opts_in() {
        let own = std::path::Path::new(r"D:\Games\Larp\bin\larp.exe");
        let fix = super::nv_heap_fix(Some(own), &HeapTarget::Ours, ADVISED_HEAP_MB);
        assert_eq!(fix.len(), 1, "{fix:?}");
        assert!(!fix[0].contains("--allow-existing-profile"), "{fix:?}");
    }

    /// A full-path match `nv-profile` cannot write gets no command at all.
    #[test]
    fn heap_fix_for_a_profile_matched_by_path_gives_no_command() {
        let own = std::path::Path::new(r"D:\Games\Larp\bin\larp.exe");
        assert!(super::nv_heap_fix(Some(own), &HeapTarget::ByPath, ADVISED_HEAP_MB).is_empty());
    }

    fn type17(mem_size: u16, rated: u16, configured: u16, strings: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; 0x28];
        t[0] = 17;
        t[1] = t.len() as u8;
        t[0x0C..0x0E].copy_from_slice(&mem_size.to_le_bytes());
        t[0x15..0x17].copy_from_slice(&rated.to_le_bytes());
        t[0x20..0x22].copy_from_slice(&configured.to_le_bytes());
        if strings.is_empty() {
            t.extend_from_slice(&[0, 0]);
        } else {
            t.extend_from_slice(strings);
            t.push(0);
        }
        t
    }

    #[test]
    fn detects_xmp_off_and_picks_slowest_populated_dimm() {
        let mut table = Vec::new();
        // Type 0 header with a string section before Type 17 entries.
        table.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0]);
        table.extend_from_slice(b"BIOS\0\0");
        // Populated DIMM at rated speed (3200/3200): no warning.
        table.extend_from_slice(&type17(16384, 3200, 3200, b"DIMM_A1\0"));
        assert_eq!(parse_smbios_ram_below_rated(&table), None);

        // Add two underclocked DIMMs: 2666/3600 and 2133/3200 -> reports slowest (2133, 3200).
        table.extend_from_slice(&type17(16384, 3600, 2666, b"DIMM_A2\0"));
        table.extend_from_slice(&type17(16384, 3200, 2133, b"DIMM_B2\0"));
        assert_eq!(parse_smbios_ram_below_rated(&table), Some((2133, 3200)));
    }

    #[test]
    fn ignores_empty_and_unknown_size_slots() {
        let mut table = Vec::new();
        table.extend_from_slice(&type17(0, 3200, 2133, &[]));
        table.extend_from_slice(&type17(0xFFFF, 3200, 2133, &[]));
        assert_eq!(parse_smbios_ram_below_rated(&table), None);
    }

    #[test]
    fn ignores_out_of_range_configured_speeds_without_overflowing() {
        for configured in [u16::MAX - 100, u16::MAX] {
            let table = type17(16384, 3200, configured, &[]);
            assert_eq!(parse_smbios_ram_below_rated(&table), None);
        }
    }

    #[test]
    fn handles_truncated_and_malformed_tables_without_panicking() {
        assert_eq!(parse_smbios_ram_below_rated(&[]), None);
        assert_eq!(parse_smbios_ram_below_rated(&[17, 2, 0, 0]), None);
        assert_eq!(parse_smbios_ram_below_rated(&[17, 0x28, 0, 0, 0, 0]), None);
        // Valid Type 17 header without double-NUL terminator terminates cleanly.
        let mut unterminated = type17(16384, 3200, 2133, &[]);
        unterminated.pop();
        assert_eq!(parse_smbios_ram_below_rated(&unterminated), Some((2133, 3200)));
    }
}
