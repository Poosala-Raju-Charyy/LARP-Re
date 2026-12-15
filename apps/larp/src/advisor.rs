//! Startup hardware & driver health advisor for `larp`.
//!
//! Checks (read-only, sub-millisecond, no admin required):
//! 1. Whether an NVIDIA GPU still has the default 512 MiB shader heap (`0x001ABC0F`),
//!    which can cause `0x887A0005` Device Lost crashes.
//! 2. Whether desktop RAM is running below its SMBIOS rated speed (XMP/EXPO off).
//! 3. Whether the selected host GPU has at most 8 GiB while the title keeps its default 4K output.
//!
//! Set `LARP_NO_ADVISOR=1` (or `on` / `true` / `yes`) to silence.

use larp_hle::settings::HeapRead;
use larp_hle::settings::{HeapTarget, nv_heap_command};

/// Whether `LARP_NO_ADVISOR` silences [`check`], read with
/// [`larp_core::switch::on`] so the words the settings layer maps onto
/// the advisor row (`1` / `true` / `on` / `yes` for `off` there) are the
/// words that silence here too.
#[cfg(any(windows, test))]
fn silenced() -> bool {
    silenced_for(std::env::var_os("LARP_NO_ADVISOR").as_deref())
}

/// `LARP_NO_ADVISOR` already read: the shared switch policy decides.
#[cfg(any(windows, test))]
fn silenced_for(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::value_on("LARP_NO_ADVISOR", value)
}

/// The heap size the advisor's command sets.
#[cfg(any(windows, test))]
const ADVISED_HEAP_MB: u32 = 2048;

#[cfg(windows)]
pub fn check(
    heap: Option<&HeapRead>,
    own_exe: Option<&std::path::Path>,
    cli_series_s: Option<bool>,
    menu_series_s: Option<bool>,
    resolution_chosen: bool,
) {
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
        eprintln!(
            "{}",
            larp_core::i18n::format("advisor.ram_below_rated", &[&configured, &rated])
        );
    }

    // 3. Settings are cheap; the existing host adapter is read only for a real hint.
    if let Some(gb) = low_vram_warning_gb(
        cli_series_s,
        || menu_series_s,
        resolution_chosen,
        || larp_gpu::host_dedicated_video_memory_bytes().and_then(is_low_vram),
    ) {
        eprintln!("{}", larp_core::i18n::format("advisor.low_vram_4k", &[&gb]));
    }
}

/// The advisor's lines that raise the heap to `mb` for `target`, with the
/// executable resolved for [`nv_heap_fix`], preferring `own_exe` captured
/// before `LARP_HOST_NAME` masks `std::env::current_exe()`.
pub(crate) fn heap_fix_for(
    own_exe: Option<&std::path::Path>,
    target: &HeapTarget,
    mb: u32,
) -> Vec<String> {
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
        HeapTarget::Ours => vec![format(
            "advisor.nv_heap_fix",
            &[&nv_heap_command(&exe, mb, false)],
        )],
        HeapTarget::Existing(name) => vec![
            format("advisor.nv_heap_existing_profile", &[name]),
            format(
                "advisor.nv_heap_fix_reassign",
                &[&nv_heap_command(&exe, mb, false)],
            ),
            format(
                "advisor.nv_heap_fix_existing",
                &[name, &nv_heap_command(&exe, mb, true)],
            ),
        ],
        HeapTarget::ByPath => Vec::new(),
    }
}

/// Does not read the host adapter unless the effective console is Series X and no resolution is
/// already selected. Keeping the adapter read as a closure makes the startup-cost gate testable.
#[cfg(any(windows, test))]
fn low_vram_warning_gb(
    command_line: Option<bool>,
    menu: impl FnOnce() -> Option<bool>,
    resolution_chosen: bool,
    host_vram_gb: impl FnOnce() -> Option<u64>,
) -> Option<u64> {
    if !resolution_chosen && defaults_to_4k(command_line, menu) {
        host_vram_gb()
    } else {
        None
    }
}

/// Cards at or under this much dedicated video memory struggle at the default 4K output.
#[cfg(any(windows, test))]
const LOW_VRAM_GIB: u64 = 8;

/// Some(whole GiB, rounded) when bytes is a real but small amount of dedicated video memory.
#[cfg(any(windows, test))]
fn is_low_vram(bytes: u64) -> Option<u64> {
    const GIB: u64 = 1 << 30;
    let gib = bytes.saturating_add(GIB / 2) / GIB;
    (2..=LOW_VRAM_GIB).contains(&gib).then_some(gib)
}

/// Whether the title defaults to 4K: Series X does; Series S defaults to 1080p.
#[cfg(any(windows, test))]
fn defaults_to_4k(command_line: Option<bool>, menu: impl FnOnce() -> Option<bool>) -> bool {
    !command_line.or_else(menu).unwrap_or(false)
}

/// Whether a value names an output size offered by the title.
fn valid_output_size(value: &str) -> bool {
    let value = value.trim();
    let value = if value.eq_ignore_ascii_case("4k") || value.eq_ignore_ascii_case("2160p") {
        "3840x2160"
    } else if value.eq_ignore_ascii_case("1440p") {
        "2560x1440"
    } else if value.eq_ignore_ascii_case("1080p") {
        "1920x1080"
    } else if value.eq_ignore_ascii_case("936p") {
        "1664x936"
    } else if value.eq_ignore_ascii_case("720p") {
        "1280x720"
    } else {
        value
    };
    larp_game::settings::SETTINGS
        .iter()
        .find(|setting| setting.env == Some("LARP_RESOLUTION"))
        .is_some_and(|setting| {
            setting
                .choices
                .iter()
                .any(|choice| choice.text.eq_ignore_ascii_case(value))
        })
}

/// Environment overrides and title settings that fix the output size.
pub(crate) fn resolution_chosen_in(
    env: impl Fn(&str) -> Option<String>,
    settings: Option<&str>,
) -> bool {
    ["LARP_NATIVE_OUTPUT", "LARP_NATIVE_SIZE", "LARP_RESOLUTION"]
        .iter()
        .any(|key| env(key).is_some_and(|value| valid_output_size(&value)))
        || settings.is_some_and(ini_resolution_set)
}

/// Resolves the title's output-size choice without querying GPU state; explicit environment
/// choices are checked before the shared lazy menu reader is consulted.
pub(crate) fn resolution_chosen(menu: Option<&impl Fn(&str) -> Option<String>>) -> bool {
    if resolution_chosen_in(|key| std::env::var(key).ok(), None) {
        return true;
    }
    menu.and_then(|read| read("resolution"))
        .is_some_and(|value| valid_output_size(&value))
}

/// True when text has a supported, non-default resolution line.
fn ini_resolution_set(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.split([';', '#']).next().unwrap_or("").trim();
        line.split_once('=').is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("resolution") && valid_output_size(value)
        })
    })
}

#[cfg(not(windows))]
pub fn check(
    _heap: Option<&HeapRead>,
    _own_exe: Option<&std::path::Path>,
    _cli_series_s: Option<bool>,
    _menu_series_s: Option<bool>,
    _resolution_chosen: bool,
) {
}

/// Reads SMBIOS Type 17 (Memory Device) tables via `GetSystemFirmwareTable('RSMB', 0)`.
/// Returns `Some((configured_mts, rated_mts))` if any populated DIMM is running
/// meaningfully below its rated speed (e.g., 2133 vs 3200 MT/s).
#[cfg(windows)]
fn check_ram_below_rated() -> Option<(u16, u16)> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    unsafe extern "system" {
        fn GetSystemFirmwareTable(provider: u32, id: u32, buf: *mut u8, size: u32) -> u32;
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
#[cfg(any(windows, test))]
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
        assert!(
            fix[0].ends_with(r"D:\Games\Larp\bin\larp.exe nv-profile --mb 2048"),
            "{fix:?}"
        );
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
            fix[2].ends_with(
                r"D:\Games\Larp\bin\victory.exe nv-profile --mb 2048 --allow-existing-profile"
            ),
            "the opt-in, said as one: {fix:?}"
        );
        assert_eq!(
            fix.iter()
                .filter(|line| line.contains("--allow-existing-profile"))
                .count(),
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
        assert_eq!(
            parse_smbios_ram_below_rated(&unterminated),
            Some((2133, 3200))
        );
    }
}

#[cfg(test)]
mod low_vram_tests {
    use super::{
        defaults_to_4k, ini_resolution_set, is_low_vram, low_vram_warning_gb, resolution_chosen,
        resolution_chosen_in,
    };

    const GIB: u64 = 1 << 30;

    #[test]
    fn only_series_x_defaults_to_4k() {
        assert!(defaults_to_4k(None, || None));
        assert!(defaults_to_4k(Some(false), || Some(true)));
        assert!(!defaults_to_4k(Some(true), || None));
        assert!(!defaults_to_4k(None, || Some(true)));
    }

    #[test]
    fn host_adapter_is_not_read_when_series_s_or_a_resolution_is_selected() {
        assert_eq!(
            low_vram_warning_gb(
                Some(true),
                || panic!("menu should not be read when the CLI selects Series S"),
                false,
                || panic!("host adapter must not be read for Series S"),
            ),
            None,
        );
        assert_eq!(
            low_vram_warning_gb(
                None,
                || Some(true),
                false,
                || panic!("host adapter must not be read for menu-selected Series S"),
            ),
            None,
        );
        assert_eq!(
            low_vram_warning_gb(
                None,
                || panic!("menu should not be read when a resolution is already selected"),
                true,
                || panic!("host adapter must not be read when a resolution is already selected"),
            ),
            None,
        );
    }

    #[test]
    fn host_adapter_is_read_only_when_a_default_4k_warning_is_needed() {
        let mut reads = 0;
        assert_eq!(
            low_vram_warning_gb(
                None,
                || None,
                false,
                || {
                    reads += 1;
                    Some(6)
                }
            ),
            Some(6),
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn low_vram_thresholds() {
        assert_eq!(is_low_vram(512 << 20), None);
        assert_eq!(is_low_vram(6 * GIB), Some(6));
        assert_eq!(is_low_vram(8 * GIB), Some(8));
        assert_eq!(is_low_vram(12 * GIB), None);
        assert_eq!(is_low_vram(u64::MAX), None);
    }

    #[test]
    fn resolution_is_chosen_from_environment_or_title_settings() {
        let none = |_: &str| None;
        assert!(!resolution_chosen_in(none, None));
        assert!(!resolution_chosen_in(none, Some("resolution = default\n")));
        assert!(resolution_chosen_in(none, Some("resolution = 1920x1080\n")));
        for var in ["LARP_RESOLUTION", "LARP_NATIVE_OUTPUT", "LARP_NATIVE_SIZE"] {
            let env = |key: &str| (key == var).then(|| "1920x1080".to_owned());
            assert!(resolution_chosen_in(env, None), "{var}");
            let alias = |key: &str| (key == var).then(|| "1080p".to_owned());
            assert!(resolution_chosen_in(alias, None), "{var} alias");
            let blank = |key: &str| (key == var).then(|| " ".to_owned());
            assert!(!resolution_chosen_in(blank, None), "{var} blank");
            let invalid = |key: &str| (key == var).then(|| "junk".to_owned());
            assert!(!resolution_chosen_in(invalid, None), "{var} invalid");
        }
        assert!(!ini_resolution_set("resolution = default\n"));
        assert!(!ini_resolution_set("; resolution = 1080p\n"));
        assert!(ini_resolution_set("resolution = 1080p ; accepted\n"));
        assert!(!ini_resolution_set("resolution = invalid\n"));
    }

    #[test]
    fn resolution_chosen_reuses_the_lazy_menu_reader() {
        use std::cell::Cell;

        if resolution_chosen_in(|key| std::env::var(key).ok(), None) {
            return;
        }
        let reads = Cell::new(0);
        let menu = |key: &str| {
            reads.set(reads.get() + 1);
            (key == "resolution").then(|| "1080p".to_owned())
        };
        assert!(resolution_chosen(Some(&menu)));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn eight_gib_warning_disappears_after_the_recommended_1080p_choice() {
        assert_eq!(
            low_vram_warning_gb(None, || None, false, || is_low_vram(8 * GIB)),
            Some(8)
        );
        let chosen = resolution_chosen_in(|_| None, Some("resolution = 1080p\n"));
        assert_eq!(
            low_vram_warning_gb(
                None,
                || None,
                chosen,
                || panic!("host adapter must not be read")
            ),
            None,
        );
    }
}
