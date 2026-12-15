//! `larp verify`: is this game dump a supported, complete build?
//!
//! This is the game-build and dump-completeness contract: the BLAKE3 hash of
//! the original title executable, the build table the layer itself uses
//! (`larp_game::identify`), and the files the layer reads from the dump.
//! The runtime's layout, configuration and toolchain are `larp doctor`'s
//! contract; both may look at the same game files, but they answer different
//! questions. Build support is always asked of `larp_game::identify`, never
//! answered from a table copied here.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Result;
use walkdir::WalkDir;

use larp_game::KnownBuild;

/// The title executable the layer hashes.
pub const EXE_NAME: &str = "game_scarlett_master.exe";
/// The platform texture-table directory a complete dump carries beside the exe.
pub const TTDB_DIR: &str = r"data\ttdb";
/// The graphics texture database a complete dump carries.
pub const TTDB_GRAPHICS: &str = r"data\ttdb\graphics\ttdb_graphics.ttpf";
/// Its size in a complete dump.
pub const TTDB_GRAPHICS_BYTES: u64 = 34_411_776;
/// `.ttpf` tables under [`TTDB_DIR`] in the supported dump.
///
/// The missing-directory report that prompted this check saw the 46
/// `platform:/ttdb/*.ttpf` tables fail to mount; the available supported
/// dump (build `b99f876b...`) has exactly 46. More (mods) is fine; fewer means
/// part of the table set is missing.
pub const TTDB_EXPECTED_TTPF: usize = 46;
/// The package's nested archive directory, beside `data`.
pub const PACK_DIR: &str = "pack";
/// The package manifest (Windows keeps its name's case).
pub const MANIFEST: &str = "MicrosoftGame.config";

/// Top-level archives whose absence is a known startup failure.
pub const REQUIRED_RPFS: &[&str] = &["appdata0.rpf", "common.rpf", "levels.rpf"];

/// Further top-level archives a full dump has.
pub const COMMON_RPFS: &[&str] = &[
    "anim.rpf",
    "audio.rpf",
    "data.rpf",
    "movies.rpf",
    "navmeshes.rpf",
    "packs.rpf",
    "script.rpf",
    "shaders.rpf",
    "textures.rpf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub id: &'static str,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

impl Check {
    fn pass(id: &'static str, detail: impl Into<String>) -> Self {
        Self {
            id,
            status: Status::Pass,
            detail: detail.into(),
            fix: None,
        }
    }

    fn warn(id: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            id,
            status: Status::Warn,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }

    fn fail(id: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            id,
            status: Status::Fail,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Summary {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub game_dir: Option<PathBuf>,
    pub hash: Option<String>,
    pub build: Option<&'static str>,
    pub supported: bool,
    pub checks: Vec<Check>,
    pub summary: Summary,
    pub exit_status: u8,
}

impl Report {
    fn finish(
        game_dir: Option<PathBuf>,
        hash: Option<String>,
        build: Option<&'static str>,
        checks: Vec<Check>,
        strict: bool,
    ) -> Self {
        let mut summary = Summary::default();
        for check in &checks {
            match check.status {
                Status::Pass => summary.pass += 1,
                Status::Warn => summary.warn += 1,
                Status::Fail => summary.fail += 1,
            }
        }
        let exit_status = u8::from(summary.fail > 0 || (strict && summary.warn > 0));
        Self {
            game_dir,
            hash,
            build,
            supported: build.is_some(),
            checks,
            summary,
            exit_status,
        }
    }

    /// The stable machine-readable form, one object per run.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        let path = self.game_dir.as_ref().map(|p| p.to_string_lossy());
        out.push_str(&format!(
            "  \"game_dir\": {},\n",
            path.as_deref()
                .map_or_else(|| "null".to_owned(), json_string)
        ));
        out.push_str(&format!(
            "  \"hash\": {},\n",
            self.hash
                .as_deref()
                .map_or_else(|| "null".to_owned(), json_string)
        ));
        out.push_str(&format!(
            "  \"build\": {},\n",
            self.build.map_or_else(|| "null".to_owned(), json_string)
        ));
        out.push_str(&format!("  \"supported\": {},\n", self.supported));
        out.push_str("  \"checks\": [\n");
        for (i, check) in self.checks.iter().enumerate() {
            out.push_str(&format!(
                "    {{\"id\": {}, \"status\": {}, \"detail\": {}, \"fix\": {}}}",
                json_string(check.id),
                json_string(check.status.as_str()),
                json_string(&check.detail),
                check
                    .fix
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), json_string)
            ));
            if i + 1 != self.checks.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ],\n");
        out.push_str(&format!(
            "  \"summary\": {{\"pass\": {}, \"warn\": {}, \"fail\": {}}},\n",
            self.summary.pass, self.summary.warn, self.summary.fail
        ));
        out.push_str(&format!("  \"exit_status\": {}\n", self.exit_status));
        out.push('}');
        out
    }

    fn print_human(&self) {
        for check in &self.checks {
            println!(
                "{:<15} {:<4}  {}",
                label(check.id),
                check.status.as_str(),
                check.detail
            );
            if let Some(fix) = &check.fix {
                println!("{:<15} {:<4}  fix: {fix}", "", "");
            }
        }
        println!("");
        println!(
            "{:<15} {:<4}  {} pass, {} warn, {} fail",
            "result",
            if self.exit_status == 0 {
                "PASS"
            } else {
                "FAIL"
            },
            self.summary.pass,
            self.summary.warn,
            self.summary.fail
        );
    }
}

/// What the file system says about a dump. Gathering is separate from
/// judging so that the checks can be tested without a real title.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub game_dir: PathBuf,
    pub is_dir: bool,
    pub exe: Option<u64>,
    pub hash: Option<String>,
    pub hash_error: Option<String>,
    pub ttdb: Option<u64>,
    pub ttdb_dir: bool,
    pub ttdb_ttpf: usize,
    pub manifest: bool,
    pub rpfs: Vec<String>,
    pub pack_rpfs: Option<usize>,
    /// Entries under `pack/` the walk could not read (permission errors,
    /// broken links, traversal loops). Any of them makes `pack_rpfs`
    /// partial, so the pack check must not claim a complete count.
    pub pack_scan_errors: usize,
    pub inside_repo: bool,
}

/// Reads the game folder; never writes to it.
pub fn collect(game_dir: &Path) -> Facts {
    let mut facts = Facts {
        game_dir: game_dir.to_path_buf(),
        is_dir: game_dir.is_dir(),
        ..Facts::default()
    };
    if !facts.is_dir {
        return facts;
    }
    let exe = game_dir.join(EXE_NAME);
    facts.exe = file_len(&exe);
    if facts.exe.is_some() {
        match hash_file(&exe) {
            Ok(hash) => facts.hash = Some(hash),
            Err(error) => facts.hash_error = Some(error.to_string()),
        }
    }
    facts.ttdb = file_len(&game_dir.join(TTDB_GRAPHICS));
    let ttdb_dir = game_dir.join(TTDB_DIR);
    facts.ttdb_dir = ttdb_dir.is_dir();
    facts.ttdb_ttpf = if facts.ttdb_dir {
        count_children(&ttdb_dir, "ttpf")
    } else {
        0
    };
    let pack_dir = game_dir.join(PACK_DIR);
    if pack_dir.is_dir() {
        let (count, errors) = count_files(&pack_dir, "rpf");
        facts.pack_rpfs = Some(count);
        facts.pack_scan_errors = errors;
    }
    facts.manifest = game_dir.join(MANIFEST).is_file();
    if let Ok(entries) = std::fs::read_dir(game_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("rpf"))
                && let Some(name) = path.file_name()
            {
                facts.rpfs.push(name.to_string_lossy().into_owned());
            }
        }
    }
    facts.rpfs.sort_by_key(|name| name.to_ascii_lowercase());
    facts.inside_repo = larp_core::ensure_outside_repo(game_dir).is_err();
    facts
}

/// Judges the gathered facts. Warnings alone exit 0 unless `strict`.
pub fn evaluate(
    facts: &Facts,
    strict: bool,
    identify: impl Fn(&str) -> Option<&'static KnownBuild>,
) -> Report {
    if !facts.is_dir {
        let detail = format!(
            "{} does not exist or is not a folder",
            facts.game_dir.display()
        );
        return Report::finish(
            Some(facts.game_dir.clone()),
            None,
            None,
            vec![Check::fail(
                "game-dir",
                detail,
                "Point verify at the folder holding game_scarlett_master.exe (or set LARP_GAME_DIR).",
            )],
            strict,
        );
    }

    let mut checks = vec![Check::pass(
        "game-dir",
        facts.game_dir.display().to_string(),
    )];

    match facts.exe {
        Some(bytes) => checks.push(Check::pass(
            "executable",
            format!("{EXE_NAME} ({bytes} bytes)"),
        )),
        None => checks.push(Check::fail(
            "executable",
            format!("{EXE_NAME} is missing"),
            "Put game_scarlett_master.exe at the top of the game folder.",
        )),
    }

    let mut build = None;
    if let Some(hash) = &facts.hash {
        match identify(hash) {
            Some(known) => {
                build = Some(known.label);
                checks.push(Check::pass(
                    "build",
                    format!("recognized build: {} (blake3 {hash})", known.label),
                ));
            }
            None => checks.push(Check::fail(
                "build",
                format!("unsupported build (blake3 {hash})"),
                "Use the supported Xbox Series master dump; no hooks exist for other builds.",
            )),
        }
    } else if let Some(error) = &facts.hash_error {
        checks.push(Check::fail(
            "build",
            format!("cannot hash {EXE_NAME}: {error}"),
            "Re-copy game_scarlett_master.exe; it cannot be read.",
        ));
    } else {
        checks.push(Check::fail(
            "build",
            format!("not checked: {EXE_NAME} is missing"),
            "Put game_scarlett_master.exe at the top of the game folder.",
        ));
    }

    match facts.ttdb {
        Some(bytes) if bytes == TTDB_GRAPHICS_BYTES => checks.push(Check::pass(
            "ttdb-graphics",
            format!("{TTDB_GRAPHICS} ({bytes} bytes)"),
        )),
        Some(bytes) => checks.push(Check::warn(
            "ttdb-graphics",
            format!("{TTDB_GRAPHICS} is {bytes} bytes; expected {TTDB_GRAPHICS_BYTES}"),
            "Replace it with the complete file from the game package; a short dump crashes on world entry.",
        )),
        None => checks.push(Check::fail(
            "ttdb-graphics",
            format!("{TTDB_GRAPHICS} is missing"),
            "Restore it from a complete dump (34,411,776 bytes); incomplete dumps often omit the graphics subfolder.",
        )),
    }

    if !facts.ttdb_dir {
        checks.push(Check::fail(
            "ttdb-tables",
            format!("{TTDB_DIR} is missing"),
            format!(
                "Restore {TTDB_DIR} from a complete dump; {} platform:/ttdb tables fail to mount silently without it and the loading screen stalls.",
                TTDB_EXPECTED_TTPF
            ),
        ));
    } else if facts.ttdb_ttpf == 0 {
        checks.push(Check::fail(
            "ttdb-tables",
            format!("{TTDB_DIR} has no .ttpf tables"),
            format!(
                "Restore the {} .ttpf tables from a complete dump; their absence silently leaves the handle registry incomplete.",
                TTDB_EXPECTED_TTPF
            ),
        ));
    } else if facts.ttdb_ttpf < TTDB_EXPECTED_TTPF {
        checks.push(Check::warn(
            "ttdb-tables",
            format!(
                "{TTDB_DIR} has {} .ttpf table(s); the supported dump has {TTDB_EXPECTED_TTPF}",
                facts.ttdb_ttpf
            ),
            "Restore the missing .ttpf tables from a complete dump; fewer than the full set silently leaves the handle registry incomplete.",
        ));
    } else {
        checks.push(Check::pass(
            "ttdb-tables",
            format!("{TTDB_DIR} ({} .ttpf tables)", facts.ttdb_ttpf),
        ));
    }

    if facts.manifest {
        checks.push(Check::pass("manifest", MANIFEST));
    } else {
        checks.push(Check::warn(
            "manifest",
            format!("{MANIFEST} is missing"),
            "Restore MicrosoftGame.config from the package; without it the title id and storage fall back to 0.",
        ));
    }

    if facts.rpfs.is_empty() {
        checks.push(Check::fail(
            "rpf-archives",
            "no top-level .rpf archives",
            "Keep game_scarlett_master.exe in the same folder as appdata0.rpf and the other .rpf archives.",
        ));
    } else {
        checks.push(Check::pass(
            "rpf-archives",
            format!("{} top-level .rpf archive(s)", facts.rpfs.len()),
        ));
    }

    let missing_required: Vec<&str> = REQUIRED_RPFS
        .iter()
        .copied()
        .filter(|name| !has_rpf(&facts.rpfs, name))
        .collect();
    let missing_common: Vec<&str> = COMMON_RPFS
        .iter()
        .copied()
        .filter(|name| !has_rpf(&facts.rpfs, name))
        .collect();
    if !missing_required.is_empty() {
        checks.push(Check::fail(
            "rpf-common",
            format!("missing {}", missing_required.join(", ")),
            "Restore the missing archive(s) from a complete dump; keep them beside game_scarlett_master.exe.",
        ));
    } else if !missing_common.is_empty() {
        checks.push(Check::warn(
            "rpf-common",
            format!("missing common archive(s): {}", missing_common.join(", ")),
            "Restore them from a complete dump if that content fails to load.",
        ));
    } else {
        checks.push(Check::pass(
            "rpf-common",
            format!(
                "all {} common archives present",
                REQUIRED_RPFS.len() + COMMON_RPFS.len()
            ),
        ));
    }

    match facts.pack_rpfs {
        Some(count) if facts.pack_scan_errors > 0 => checks.push(Check::warn(
            "pack",
            format!(
                "{PACK_DIR} ({count} .rpf archives, scan incomplete: {} unreadable entrie(s))",
                facts.pack_scan_errors
            ),
            "Fix the unreadable entries under pack/ (permissions or broken links) and re-run larp verify; a partial scan cannot confirm every archive is present.",
        )),
        Some(count) if count > 0 => checks.push(Check::pass(
            "pack",
            format!("{PACK_DIR} ({count} .rpf archives)"),
        )),
        Some(_) => checks.push(Check::warn(
            "pack",
            format!("{PACK_DIR} has no .rpf archives"),
            "Restore pack/ from a complete dump if story or world content fails to load.",
        )),
        None => checks.push(Check::warn(
            "pack",
            format!("{PACK_DIR} is missing"),
            "Restore pack/ from a complete dump if story or world content fails to load.",
        )),
    }

    if facts.inside_repo {
        checks.push(Check::warn(
            "location",
            "the game folder is inside a larp source tree (a .larp-root ancestor)",
            "Move the dump outside the larp source tree; it is input the layer reads, never part of the repository.",
        ));
    } else {
        checks.push(Check::pass("location", "outside the larp source tree"));
    }

    Report::finish(
        Some(facts.game_dir.clone()),
        facts.hash.clone(),
        build,
        checks,
        strict,
    )
}

/// Runs the command, prints the report and returns the exit status.
pub fn run(game_dir: Option<PathBuf>, json: bool, strict: bool) -> Result<u8> {
    let game_dir = match game_dir {
        Some(dir) => dir,
        None => match larp_core::Config::load()?.game_dir {
            Some(dir) => dir,
            None => {
                let report = Report::finish(
                    None,
                    None,
                    None,
                    vec![Check::fail(
                        "game-dir",
                        "no game folder was given and LARP_GAME_DIR is not set",
                        "Pass a folder (larp verify <game_dir>) or set LARP_GAME_DIR.",
                    )],
                    strict,
                );
                print_report(&report, json);
                return Ok(report.exit_status);
            }
        },
    };
    let facts = collect(&game_dir);
    let report = evaluate(&facts, strict, larp_game::identify);
    print_report(&report, json);
    Ok(report.exit_status)
}

fn print_report(report: &Report, json: bool) {
    if json {
        println!("{}", report.to_json());
    } else {
        report.print_human();
    }
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
}

/// Files with `extension` directly in `dir`, following a directory link to
/// it. Used for the platform tables: `data\ttdb\graphics\ttdb_graphics.ttpf`
/// is checked separately and must not make a missing platform table look
/// complete.
fn count_children(dir: &Path, extension: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case(extension))
        })
        .count()
}

/// Files with `extension` below `dir`, following directory links (a symlink
/// farm is a supported way to assemble a dump). Returns the count and the
/// number of entries the walk could not read: permission errors, broken
/// links and traversal loops surface as errors instead of being dropped,
/// so a partial scan can never be reported as a complete count.
fn count_files(dir: &Path, extension: &str) -> (usize, usize) {
    let mut count = 0;
    let mut errors = 0;
    for entry in WalkDir::new(dir).follow_links(true) {
        match entry {
            Ok(entry) if entry.file_type().is_file() => {
                if entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case(extension))
                {
                    count += 1;
                }
            }
            Ok(_) => {}
            Err(_) => errors += 1,
        }
    }
    (count, errors)
}

/// BLAKE3 of the file's bytes, as `larp_loader::prepare` computes it.
fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn has_rpf(rpfs: &[String], name: &str) -> bool {
    rpfs.iter().any(|rpf| rpf.eq_ignore_ascii_case(name))
}

fn label(id: &str) -> &str {
    match id {
        "game-dir" => "game folder",
        "ttdb-graphics" => "ttdb graphics",
        "ttdb-tables" => "ttdb tables",
        "rpf-archives" => "rpf archives",
        "rpf-common" => "rpf common",
        other => other,
    }
}

/// A JSON string literal, escaped without pulling in a serialiser.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch < '\u{20}' => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn supported(_hash: &str) -> Option<&'static KnownBuild> {
        Some(&larp_game::KNOWN_BUILDS[0])
    }

    fn unknown(_hash: &str) -> Option<&'static KnownBuild> {
        None
    }

    /// A fresh folder under the system temporary folder.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-verify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the scratch folder");
        dir
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the scratch parent");
        }
        std::fs::write(path, b"").expect("the scratch file");
    }

    /// Creates the directory symlink `link -> target`, returning `false`
    /// when the platform refuses (Windows without the symlink privilege),
    /// so callers skip honestly instead of flaking.
    fn try_symlink_dir(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        let result = std::os::windows::fs::symlink_dir(target, link);
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(target, link);
        match result {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping: the platform refused to create a symlink: {error}");
                false
            }
            Err(error) => {
                panic!(
                    "creating the symlink {} -> {}: {error}",
                    link.display(),
                    target.display()
                )
            }
        }
    }

    fn ttdb_dir_path(dir: &Path) -> PathBuf {
        dir.join("data").join("ttdb")
    }

    fn ttdb_path(dir: &Path) -> PathBuf {
        ttdb_dir_path(dir)
            .join("graphics")
            .join("ttdb_graphics.ttpf")
    }

    /// A complete-looking dump, with a fake (small) executable.
    fn fake_dump(name: &str) -> PathBuf {
        let dir = scratch(name);
        std::fs::write(dir.join(EXE_NAME), b"not the real title").expect("the fake executable");
        let ttdb = ttdb_path(&dir);
        std::fs::create_dir_all(ttdb.parent().expect("the ttdb folder")).expect("the ttdb folder");
        std::fs::File::create(&ttdb)
            .expect("the ttdb file")
            .set_len(TTDB_GRAPHICS_BYTES)
            .expect("the ttdb size");
        // The graphics table plus the full set of platform tables, which are
        // counted on their own (the graphics file is not one of the 46).
        let ttdb_dir = ttdb_dir_path(&dir);
        for index in 1..=TTDB_EXPECTED_TTPF {
            touch(&ttdb_dir.join(format!("table_{index}.ttpf")));
        }
        touch(
            &dir.join(PACK_DIR)
                .join("core_restofworld")
                .join("core_restofworld.rpf"),
        );
        touch(&dir.join(MANIFEST));
        for name in REQUIRED_RPFS.iter().chain(COMMON_RPFS) {
            touch(&dir.join(name));
        }
        dir
    }

    fn status(report: &Report, id: &str) -> Status {
        report
            .checks
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("no {id} check in {report:?}"))
            .status
    }

    #[test]
    fn the_streamed_hash_is_blake3_of_the_executable() {
        let dir = scratch("hash");
        let bytes = b"the layer hashes the original bytes";
        std::fs::write(dir.join(EXE_NAME), bytes).expect("the fake executable");
        let facts = collect(&dir);
        assert_eq!(
            facts.hash.as_deref(),
            Some(blake3::hash(bytes).to_hex().as_str())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_complete_supported_dump_passes() {
        let dir = fake_dump("complete");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert!(report.supported);
        assert_eq!(report.build, Some(larp_game::KNOWN_BUILDS[0].label));
        assert_eq!(report.summary.fail, 0, "{report:?}");
        assert_eq!(report.summary.warn, 0, "{report:?}");
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.status == Status::Pass),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_ttdb_size_warns_and_strict_fails() {
        let dir = fake_dump("short-ttdb");
        std::fs::OpenOptions::new()
            .write(true)
            .open(ttdb_path(&dir))
            .expect("the ttdb file")
            .set_len(TTDB_GRAPHICS_BYTES - 1)
            .expect("the short ttdb size");
        let facts = collect(&dir);
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(status(&report, "ttdb-graphics"), Status::Warn);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.id == "ttdb-graphics" && check.fix.is_some())
        );
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The JSON object and the report's exit status are one value, not two:
    /// a supported dump with exactly one warning is `0` normally and `1`
    /// with `--strict`, in both places. The process-level half of this is
    /// `tests/verify_cli.rs`.
    #[test]
    fn a_single_warning_is_zero_normally_and_one_in_json_and_report_under_strict() {
        let dir = fake_dump("json-strict-parity");
        std::fs::remove_file(dir.join(MANIFEST)).expect("removing the manifest");
        let facts = collect(&dir);
        for (strict, expected) in [(false, 0_u8), (true, 1_u8)] {
            let report = evaluate(&facts, strict, supported);
            assert!(report.supported, "{report:?}");
            assert_eq!(report.summary.warn, 1, "{report:?}");
            assert_eq!(report.summary.fail, 0, "{report:?}");
            assert_eq!(report.exit_status, expected, "{report:?}");
            let json = report.to_json();
            assert!(
                json.contains(&format!("\"exit_status\": {expected}")),
                "strict={strict}, expected {expected}:\n{json}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_ttdb_file_fails_even_without_strict() {
        let dir = fake_dump("no-ttdb");
        std::fs::remove_file(ttdb_path(&dir)).expect("removing the ttdb file");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "ttdb-graphics"), Status::Fail);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_executable_fails() {
        let dir = fake_dump("no-exe");
        std::fs::remove_file(dir.join(EXE_NAME)).expect("removing the executable");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "executable"), Status::Fail);
        assert_eq!(status(&report, "build"), Status::Fail);
        assert_eq!(report.hash, None);
        assert!(!report.supported);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unknown_hash_is_an_unsupported_build() {
        let dir = fake_dump("unknown-build");
        let report = evaluate(&collect(&dir), false, unknown);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "build"), Status::Fail);
        assert!(report.hash.as_deref().is_some_and(|hash| !hash.is_empty()));
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "build" && check.detail.contains("unsupported build") })
        );
        assert!(!report.supported);
        assert_eq!(report.build, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_required_archive_fails() {
        let dir = fake_dump("no-appdata");
        std::fs::remove_file(dir.join("appdata0.rpf")).expect("removing appdata0.rpf");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "rpf-common"), Status::Fail);
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "rpf-common" && check.detail.contains("appdata0.rpf") })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_archives_at_all_fails() {
        let dir = fake_dump("no-rpf");
        for name in REQUIRED_RPFS.iter().chain(COMMON_RPFS) {
            std::fs::remove_file(dir.join(name)).expect("removing an archive");
        }
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "rpf-archives"), Status::Fail);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_common_archive_only_warns_until_strict() {
        let dir = fake_dump("no-navmeshes");
        std::fs::remove_file(dir.join("navmeshes.rpf")).expect("removing navmeshes.rpf");
        let facts = collect(&dir);
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(status(&report, "rpf-common"), Status::Warn);
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_manifest_warns_until_strict() {
        let dir = fake_dump("no-manifest");
        std::fs::remove_file(dir.join(MANIFEST)).expect("removing the manifest");
        let facts = collect(&dir);
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(status(&report, "manifest"), Status::Warn);
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_ttdb_directory_fails_without_strict() {
        let dir = fake_dump("no-ttdb-dir");
        std::fs::remove_dir_all(ttdb_dir_path(&dir)).expect("removing the ttdb directory");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "ttdb-tables"), Status::Fail);
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "ttdb-tables" && check.detail.contains("is missing") })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_ttdb_directory_fails_without_strict() {
        let dir = fake_dump("empty-ttdb-dir");
        std::fs::remove_dir_all(ttdb_dir_path(&dir)).expect("removing the ttdb directory");
        std::fs::create_dir_all(ttdb_dir_path(&dir)).expect("recreating the empty ttdb directory");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(status(&report, "ttdb-tables"), Status::Fail);
        assert!(report.checks.iter().any(|check| {
            check.id == "ttdb-tables" && check.detail.contains("no .ttpf tables")
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fewer_ttdb_tables_than_the_supported_dump_warn_until_strict() {
        let dir = fake_dump("few-ttdb-tables");
        for index in 10..TTDB_EXPECTED_TTPF {
            std::fs::remove_file(ttdb_dir_path(&dir).join(format!("table_{index}.ttpf")))
                .expect("removing a ttdb table");
        }
        let facts = collect(&dir);
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(report.summary.warn, 1, "{report:?}");
        assert_eq!(status(&report, "ttdb-tables"), Status::Warn);
        assert!(
            report.checks.iter().any(|check| {
                check.id == "ttdb-tables" && check.detail.contains("has 10 .ttpf table(s)")
            }),
            "{report:?}"
        );
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_graphics_table_is_not_counted_as_one_of_the_platform_tables() {
        let dir = fake_dump("graphics-not-a-platform-table");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(status(&report, "ttdb-tables"), Status::Pass, "{report:?}");
        // One platform table short, graphics file still present: 46 files
        // below data\ttdb, but only 45 platform tables.
        std::fs::remove_file(ttdb_dir_path(&dir).join("table_46.ttpf"))
            .expect("removing one platform table");
        let report = evaluate(&collect(&dir), false, supported);
        assert_eq!(status(&report, "ttdb-tables"), Status::Warn, "{report:?}");
        assert!(
            report.checks.iter().any(|check| {
                check.id == "ttdb-tables" && check.detail.contains("has 45 .ttpf table(s)")
            }),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_pack_only_warns_until_strict() {
        let dir = fake_dump("no-pack");
        std::fs::remove_dir_all(dir.join(PACK_DIR)).expect("removing pack");
        let facts = collect(&dir);
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(report.summary.warn, 1, "{report:?}");
        assert_eq!(status(&report, "pack"), Status::Warn);
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A traversal loop must surface as a counted error, never be dropped:
    /// the pack check downgrades from PASS to WARN (and FAIL under strict)
    /// so a partial scan cannot pass verification.
    #[test]
    fn a_link_loop_is_an_error_and_downgrades_the_pack_check() {
        let dir = fake_dump("link-loop");
        let pack = dir.join(PACK_DIR);
        // A symlink pointing at its own parent directory: walkdir must
        // detect the loop and yield an error for it.
        if !try_symlink_dir(&pack, &pack.join("self")) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let facts = collect(&dir);
        // The one real archive still counts; the loop is reported, not
        // silently dropped.
        assert_eq!(facts.pack_rpfs, Some(1), "{facts:?}");
        assert!(facts.pack_scan_errors >= 1, "{facts:?}");
        let report = evaluate(&facts, false, supported);
        // A partial scan must never PASS.
        assert_eq!(status(&report, "pack"), Status::Warn, "{report:?}");
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "pack" && check.detail.contains("scan incomplete") }),
            "{report:?}"
        );
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1, "{report:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreadable subtree must surface as a counted error too: the check
    /// downgrades instead of passing on a partial count. Unix-only because
    /// the portable way to deny a directory listing is the mode bits; the
    /// link-loop fixture covers the same path elsewhere.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_subtree_is_an_error_and_downgrades_the_pack_check() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fake_dump("unreadable-subtree");
        let locked = dir.join(PACK_DIR).join("locked");
        touch(&locked.join("hidden.rpf"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("locking the subtree");
        // A process that can read anything (e.g. root) would not produce the
        // error; skip honestly instead of flaking.
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("skipping: this process can read a 0o000 directory");
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let facts = collect(&dir);
        // The readable archive still counts; the unreadable subtree is
        // reported as an error, not silently dropped.
        assert_eq!(facts.pack_rpfs, Some(1), "{facts:?}");
        assert!(facts.pack_scan_errors >= 1, "{facts:?}");
        let report = evaluate(&facts, false, supported);
        assert_eq!(status(&report, "pack"), Status::Warn, "{report:?}");
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "pack" && check.detail.contains("scan incomplete") }),
            "{report:?}"
        );
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1, "{report:?}");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
            .expect("unlocking the subtree");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dump_inside_a_source_tree_warns_until_strict() {
        let dir = fake_dump("inside-repo");
        let mut facts = collect(&dir);
        facts.inside_repo = true;
        let report = evaluate(&facts, false, supported);
        assert_eq!(report.exit_status, 0, "{report:?}");
        assert_eq!(status(&report, "location"), Status::Warn);
        assert_eq!(evaluate(&facts, true, supported).exit_status, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_game_folder_is_a_single_failure() {
        let missing =
            std::env::temp_dir().join(format!("larp-verify-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let report = evaluate(&collect(&missing), false, supported);
        assert_eq!(report.exit_status, 1, "{report:?}");
        assert_eq!(report.checks.len(), 1);
        assert_eq!(status(&report, "game-dir"), Status::Fail);
    }

    #[test]
    fn json_has_a_stable_shape_and_escapes_values() {
        let dir = fake_dump("json");
        let mut facts = collect(&dir);
        facts.game_dir = PathBuf::from("D:\\dump \"one\"\nline");
        let report = evaluate(&facts, true, supported);
        let text = report.to_json();
        assert!(
            text.starts_with("{\n  \"game_dir\": \"D:\\\\dump \\\"one\\\"\\nline\",\n"),
            "{text}"
        );
        assert!(text.contains("  \"hash\": \""), "{text}");
        assert!(
            text.contains("  \"build\": \"Xbox Series master\",\n"),
            "{text}"
        );
        assert!(text.contains("  \"supported\": true,\n"), "{text}");
        assert!(
            text.contains("  \"checks\": [\n    {\"id\": \"game-dir\""),
            "{text}"
        );
        assert!(text.contains("\"status\": \"PASS\""), "{text}");
        assert!(text.contains("\"fix\": null"), "{text}");
        assert!(text.contains("\"id\": \"ttdb-tables\""), "{text}");
        assert!(text.contains("\"id\": \"pack\""), "{text}");
        assert!(
            text.contains("  \"summary\": {\"pass\": 10, \"warn\": 0, \"fail\": 0},\n"),
            "{text}"
        );
        assert!(text.contains("  \"exit_status\": 0\n}"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn json_nulls_the_missing_build_and_reports_the_exit_status() {
        let missing =
            std::env::temp_dir().join(format!("larp-verify-json-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let report = evaluate(&collect(&missing), false, supported);
        let text = report.to_json();
        assert!(text.contains("\"hash\": null"), "{text}");
        assert!(text.contains("\"build\": null"), "{text}");
        assert!(text.contains("\"supported\": false"), "{text}");
        assert!(text.contains("\"exit_status\": 1"), "{text}");
    }

    #[test]
    fn json_escaping_covers_quotes_backslashes_and_controls() {
        assert_eq!(
            json_string("a\"b\\c\nd\te\u{08}\u{0c}\u{1}"),
            "\"a\\\"b\\\\c\\nd\\te\\b\\f\\u0001\""
        );
    }
}
