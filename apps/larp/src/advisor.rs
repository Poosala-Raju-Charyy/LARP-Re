//! Startup hardware & driver health advisor for `larp`.
//!
//! Checks (read-only, no admin required):
//! 1. Whether an NVIDIA GPU still has the default 512 MiB shader heap (`0x001ABC0F`),
//!    which can cause `0x887A0005` Device Lost crashes.
//! 2. Whether desktop RAM is running below its SMBIOS rated speed (XMP/EXPO off).
//! 3. Whether the title's GPU has at most 8 GiB of video memory while it still uses the
//!    default 4K output. A selected Series S or non-default resolution suppresses the hint.
//!
//! Set `LARP_NO_ADVISOR=1` (or `on` / `true` / `yes`) to silence.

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

#[cfg(windows)]
pub fn check(
    heap: Option<Option<u32>>,
    own_exe: Option<&std::path::Path>,
    cli_series_s: Option<bool>,
    menu_series_s: Option<bool>,
    resolution_chosen: bool,
) {
    if larp_hle::on_wine() || silenced() {
        return;
    }

    // 1. NVIDIA shader heap check
    if let Some(heap_mb) = heap
        && heap_mb.is_none_or(|mb| mb < 1024)
    {
        eprintln!("{}", larp_core::i18n::text("advisor.nv_heap_warn"));
        eprintln!("{}", heap_fix_for(own_exe));
    }

    // 2. SMBIOS Type 17 RAM speed vs rated speed check (XMP/EXPO off detection)
    if let Some((configured, rated)) = check_ram_below_rated() {
        eprintln!("{}", larp_core::i18n::format("advisor.ram_below_rated", &[&configured, &rated]));
    }

    // 3. Check the cheap settings first; DXGI factory creation is only needed for a real hint.
    if let Some(gb) = low_vram_warning_gb(
        cli_series_s,
        || menu_series_s,
        resolution_chosen,
        low_vram_gb,
    ) {
        eprintln!("{}", larp_core::i18n::format("advisor.low_vram_4k", &[&gb]));
    }
}

/// Does not invoke the GPU probe unless the effective console is Series X and no resolution is
/// already selected. Keeping the probe as a closure makes the startup-cost gate testable.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn low_vram_warning_gb(
    command_line: Option<bool>,
    menu: impl FnOnce() -> Option<bool>,
    resolution_chosen: bool,
    low_vram_gb: impl FnOnce() -> Option<u64>,
) -> Option<u64> {
    if !resolution_chosen && defaults_to_4k(command_line, menu) {
        low_vram_gb()
    } else {
        None
    }
}

/// Video memory of the GPU the title runs on, in whole GiB, when it is LOW_VRAM_GIB or less.
#[cfg(windows)]
fn low_vram_gb() -> Option<u64> {
    is_low_vram(main_adapter_vram()?)
}

/// Dedicated video memory in bytes of the adapter the title will use.
///
/// Adapters are listed in DXGI's high-performance order (IDXGIFactory6), as the host device
/// is created; without it, in enumeration order. See pick_vram.
#[cfg(windows)]
fn main_adapter_vram() -> Option<u64> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
        IDXGIAdapter1, IDXGIFactory1, IDXGIFactory6,
    };
    use windows::core::Interface;
    let mut adapters: Vec<(bool, u64)> = Vec::new();
    let mut add = |a: &IDXGIAdapter1| {
        // SAFETY: a is a live COM interface returned by the factory; GetDesc1 writes only to an owned descriptor.
        if let Ok(d) = unsafe { a.GetDesc1() } {
            let software = d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
            adapters.push((software, d.DedicatedVideoMemory as u64));
        }
    };
    let factory: IDXGIFactory1 = unsafe {
        // SAFETY: DXGI creates and returns an owned factory interface; no caller pointer is passed.
        CreateDXGIFactory1().ok()?
    };
    if let Ok(f6) = factory.cast::<IDXGIFactory6>() {
        let mut i = 0;
        while let Ok(a) = unsafe {
            // SAFETY: f6 is a live factory interface; enumeration ends when DXGI returns an error.
            f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
        } {
            add(&a);
            i += 1;
        }
        pick_vram(&adapters, true)
    } else {
        let mut i = 0;
        while let Ok(a) = unsafe {
            // SAFETY: factory is a live factory interface; enumeration ends when DXGI returns an error.
            factory.EnumAdapters1(i)
        } {
            add(&a);
            i += 1;
        }
        pick_vram(&adapters, false)
    }
}

/// Less dedicated memory than this is an integrated GPU's carve-out, not a graphics card.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const MIN_CARD_BYTES: u64 = 3 << 29; // 1.5 GiB

/// The video memory of the card the title runs on, from (is_software, dedicated_bytes) entries.
/// Software adapters (WARP) and integrated GPUs (under MIN_CARD_BYTES) never count.
/// In high-performance order, the first qualifying card is the title's; otherwise the card with
/// the most video memory is the best available fallback.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn pick_vram(adapters: &[(bool, u64)], in_preference_order: bool) -> Option<u64> {
    let mut cards = adapters
        .iter()
        .filter(|&&(software, bytes)| !software && bytes >= MIN_CARD_BYTES)
        .map(|&(_, bytes)| bytes);
    if in_preference_order {
        cards.next()
    } else {
        cards.max()
    }
}

/// Cards at or under this much video memory struggle at the title's default 4K output.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const LOW_VRAM_GIB: u64 = 8;

/// Some(whole GiB, rounded) when bytes is a real but small amount of video memory.
/// Integrated GPUs report a few hundred MiB here, so under 2 GiB is not advised on.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn is_low_vram(bytes: u64) -> Option<u64> {
    const GIB: u64 = 1 << 30;
    let gib = bytes.saturating_add(GIB / 2) / GIB;
    (2..=LOW_VRAM_GIB).contains(&gib).then_some(gib)
}

/// Whether the title's default output is 4K: it is for the Series X, and 1080p for the
/// Series S. The console is the command line's, else the settings menu's, else Series X.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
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

/// The resolution gate over environment variables and the title settings file's text.
/// LARP_NATIVE_OUTPUT and LARP_NATIVE_SIZE also fix the output size (settings::env).
pub(crate) fn resolution_chosen_in(
    env: impl Fn(&str) -> Option<String>,
    settings: Option<&str>,
) -> bool {
    ["LARP_NATIVE_OUTPUT", "LARP_NATIVE_SIZE", "LARP_RESOLUTION"]
        .iter()
        .any(|key| env(key).is_some_and(|value| valid_output_size(&value)))
        || settings.is_some_and(ini_resolution_set)
}

/// Resolves the title's output-size choice without probing DXGI; explicit environment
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

/// Resolves the executable path for [`nv_heap_fix`], preferring `own_exe`
/// captured before `LARP_HOST_NAME` masks `std::env::current_exe()`.
#[cfg(any(windows, test))]
pub(crate) fn heap_fix_for(own_exe: Option<&std::path::Path>) -> String {
    let fallback;
    let exe = match own_exe {
        Some(path) => Some(path),
        None => {
            fallback = std::env::current_exe().ok();
            fallback.as_deref()
        }
    };
    nv_heap_fix(exe)
}

/// The shader heap fix with this `larp.exe` named in full. An administrator
/// PowerShell starts in `System32`, where a bare `larp.exe` is not found.
#[cfg(any(windows, test))]
fn nv_heap_fix(exe: Option<&std::path::Path>) -> String {
    let exe = exe.map_or_else(|| "larp.exe".to_owned(), |path| path.display().to_string());
    larp_core::i18n::format("advisor.nv_heap_fix", &[&nv_heap_command(&exe)])
}

/// `nv-profile --mb 2048` for `exe`: the bare path when it needs no quoting,
/// which runs in cmd.exe and PowerShell alike; otherwise a PowerShell call
/// with the path as a literal single-quoted string (quotes doubled), so `$`
/// and backticks in a folder name are not expanded.
#[cfg(any(windows, test))]
fn nv_heap_command(exe: &str) -> String {
    let bare = exe
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '\\' | ':' | '.' | '_' | '-'));
    if bare {
        return format!("{exe} nv-profile --mb 2048");
    }
    let mut quoted = String::with_capacity(exe.len() + 2);
    for c in exe.chars() {
        // PowerShell also reads the typographic single quotes as quotes.
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    format!("& '{quoted}' nv-profile --mb 2048")
}

#[cfg(not(windows))]
pub fn check(
    _heap: Option<Option<u32>>,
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

    use super::nv_heap_command;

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
            nv_heap_command(r"D:\Games\Larp\bin\larp.exe"),
            r"D:\Games\Larp\bin\larp.exe nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_single_quotes_a_path_with_a_space() {
        assert_eq!(
            nv_heap_command(r"C:\Games\My Larp\Larp\bin\larp.exe"),
            r"& 'C:\Games\My Larp\Larp\bin\larp.exe' nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_keeps_dollar_literal_and_doubles_single_quotes() {
        assert_eq!(
            nv_heap_command(r"D:\$old\O'Neil\larp.exe"),
            r"& 'D:\$old\O''Neil\larp.exe' nv-profile --mb 2048"
        );
        assert_eq!(
            nv_heap_command("D:\\a`b\\O\u{2019}s\\larp.exe"),
            "& 'D:\\a`b\\O\u{2019}\u{2019}s\\larp.exe' nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_fix_without_a_path_still_gives_a_command() {
        assert!(super::nv_heap_fix(None).ends_with("larp.exe nv-profile --mb 2048"));
    }

    #[test]
    fn heap_fix_for_prefers_pre_alias_path() {
        let own = std::path::Path::new(r"D:\Games\Larp\bin\larp.exe");
        let cmd = super::heap_fix_for(Some(own));
        assert!(cmd.ends_with(r"D:\Games\Larp\bin\larp.exe nv-profile --mb 2048"), "{cmd}");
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

#[cfg(test)]
mod low_vram_tests {
    use super::{
        defaults_to_4k, ini_resolution_set, is_low_vram, low_vram_warning_gb, pick_vram,
        resolution_chosen, resolution_chosen_in,
    };

    const GIB: u64 = 1 << 30;

    #[test]
    fn low_vram_thresholds() {
        assert_eq!(is_low_vram(6 * GIB), Some(6));
        assert_eq!(is_low_vram(8 * GIB), Some(8));
        assert_eq!(is_low_vram(12 * GIB), None);
        assert_eq!(is_low_vram(512 << 20), None);
        assert_eq!(is_low_vram(u64::MAX), None);
    }

    #[test]
    fn ini_resolution_ignores_defaults_and_comments() {
        assert!(!ini_resolution_set("resolution = default\n"));
        assert!(!ini_resolution_set("; resolution = 1920x1080\n"));
        assert!(!ini_resolution_set("frame_rate = 60\n"));
        assert!(ini_resolution_set(
            "[picture]\nresolution = 1920x1080 ; mine\n"
        ));
        assert!(ini_resolution_set("Resolution=2560x1440"));
        assert!(ini_resolution_set("resolution = 3840x2160"));
        assert!(ini_resolution_set("resolution = 1080p"));
        assert!(!ini_resolution_set("resolution = invalid"));
    }

    #[test]
    fn hybrid_laptop_picks_a_discrete_adapter() {
        let igpu = (false, 512 << 20);
        let rtx = (false, 6 * GIB);
        let warp = (true, 0);
        assert_eq!(pick_vram(&[rtx, igpu, warp], true), Some(6 * GIB));
        assert_eq!(pick_vram(&[igpu, rtx, warp], false), Some(6 * GIB));
        assert_eq!(pick_vram(&[igpu, rtx, warp], true), Some(6 * GIB));
        assert_eq!(pick_vram(&[warp], true), None);
        assert_eq!(pick_vram(&[igpu, warp], true), None);
        assert_eq!(pick_vram(&[warp, igpu], false), None);
        assert_eq!(pick_vram(&[], true), None);
    }

    #[test]
    fn only_the_series_x_defaults_to_4k() {
        assert!(defaults_to_4k(None, || None));
        assert!(defaults_to_4k(None, || Some(false)));
        assert!(!defaults_to_4k(None, || Some(true)));
        assert!(defaults_to_4k(Some(false), || Some(true)));
        assert!(!defaults_to_4k(Some(true), || Some(false)));
    }

    #[test]
    fn resolution_is_chosen_from_environment_or_title_settings() {
        let none = |_: &str| None;
        assert!(!resolution_chosen_in(none, None));
        assert!(!resolution_chosen_in(none, Some("resolution = default\n")));
        assert!(resolution_chosen_in(none, Some("resolution = 1920x1080\n")));
        for var in ["LARP_RESOLUTION", "LARP_NATIVE_OUTPUT", "LARP_NATIVE_SIZE"] {
            let env = |key: &str| (key == var).then(|| "1920x1080".to_string());
            assert!(resolution_chosen_in(env, None), "{var}");
            let alias = |key: &str| (key == var).then(|| "1080p".to_string());
            assert!(resolution_chosen_in(alias, None), "{var} alias");
            let blank = |key: &str| (key == var).then(|| " ".to_string());
            assert!(!resolution_chosen_in(blank, None), "{var} blank");
            let invalid = |key: &str| (key == var).then(|| "junk".to_string());
            assert!(!resolution_chosen_in(invalid, None), "{var} invalid");
        }
    }

    #[test]
    fn dxgi_probe_is_skipped_when_series_s_or_a_resolution_is_selected() {
        assert_eq!(
            low_vram_warning_gb(
                Some(true),
                || panic!("menu should not be read when the CLI selects Series S"),
                false,
                || panic!("DXGI must not run for Series S"),
            ),
            None,
        );
        assert_eq!(
            low_vram_warning_gb(
                None,
                || Some(true),
                false,
                || panic!("DXGI must not run for menu-selected Series S"),
            ),
            None,
        );
        assert_eq!(
            low_vram_warning_gb(
                None,
                || panic!("menu should not be read when a resolution is already selected"),
                true,
                || panic!("DXGI must not run when a resolution is already selected"),
            ),
            None,
        );
    }

    #[test]
    fn dxgi_probe_runs_only_when_a_default_4k_warning_is_needed() {
        let mut probes = 0;
        assert_eq!(
            low_vram_warning_gb(
                None,
                || None,
                false,
                || {
                    probes += 1;
                    Some(6)
                }
            ),
            Some(6),
        );
        assert_eq!(probes, 1);
    }

    #[test]
    fn eight_gib_series_x_warning_disappears_after_the_recommended_1080p_choice() {
        let before = low_vram_warning_gb(None, || None, false, || is_low_vram(8 * GIB));
        assert_eq!(before, Some(8));

        let accepted_recommendation = "resolution = 1080p\n";
        let resolution_chosen = resolution_chosen_in(|_| None, Some(accepted_recommendation));
        let after = low_vram_warning_gb(
            None,
            || None,
            resolution_chosen,
            || panic!("DXGI must not run after accepting the 1080p recommendation"),
        );
        assert_eq!(after, None);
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
}
