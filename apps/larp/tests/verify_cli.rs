//! Process-level parity for `larp verify --json --strict`.
//!
//! The supported build is identified by the BLAKE3 hash of the real title
//! executable, so a supported-dump fixture needs the real file. Set
//! `LARP_TEST_GAME_DIR` to a complete supported dump to run these checks;
//! without it the test skips (no game files live in the repository).
//!
//! The fixture hard-links the dump's executable, graphics database and
//! `.rpf` archives (no copies) and leaves out `MicrosoftGame.config`, so it
//! has exactly one warning. A hard link cannot cross volumes, so when the
//! system temporary folder is on another volume the fixture is made beside
//! the dump and removed afterwards.

use std::path::{Path, PathBuf};
use std::process::Command;

const EXE: &str = "game_scarlett_master.exe";

#[test]
fn strict_json_exit_status_matches_the_process_exit_code() {
    let Some(dump) = supported_dump() else {
        return;
    };
    let Some(fixture) = fixture_with_one_warning(&dump) else {
        return;
    };
    let exe = env!("CARGO_BIN_EXE_larp");

    let strict = run(exe, &fixture.dir, true);
    assert_eq!(
        strict.code,
        Some(1),
        "strict process exit\nstdout:\n{}\nstderr:\n{}",
        strict.stdout,
        strict.stderr
    );
    assert!(
        strict
            .stdout
            .contains("\"summary\": {\"pass\": 9, \"warn\": 1, \"fail\": 0}"),
        "strict JSON should show exactly one warning:\n{}",
        strict.stdout
    );
    assert!(
        strict.stdout.contains("\"exit_status\": 1"),
        "strict JSON exit_status should match the process exit:\n{}",
        strict.stdout
    );

    let relaxed = run(exe, &fixture.dir, false);
    assert_eq!(
        relaxed.code,
        Some(0),
        "non-strict process exit\nstdout:\n{}\nstderr:\n{}",
        relaxed.stdout,
        relaxed.stderr
    );
    assert!(
        relaxed
            .stdout
            .contains("\"summary\": {\"pass\": 9, \"warn\": 1, \"fail\": 0}"),
        "non-strict JSON should still show the one warning:\n{}",
        relaxed.stdout
    );
    assert!(
        relaxed.stdout.contains("\"exit_status\": 0"),
        "non-strict JSON exit_status should match the process exit:\n{}",
        relaxed.stdout
    );
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run(exe: &str, game_dir: &Path, strict: bool) -> Run {
    let mut command = Command::new(exe);
    command.arg("verify").arg(game_dir).arg("--json");
    if strict {
        command.arg("--strict");
    }
    let output = command.output().expect("running larp verify");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn supported_dump() -> Option<PathBuf> {
    let Some(dir) = std::env::var_os("LARP_TEST_GAME_DIR") else {
        eprintln!("skipping verify_cli: set LARP_TEST_GAME_DIR to a supported dump");
        return None;
    };
    let dir = std::path::absolute(PathBuf::from(dir)).ok()?;
    if !dir.join(EXE).is_file() {
        eprintln!("skipping verify_cli: {} has no {EXE}", dir.display());
        return None;
    }
    let report = run(env!("CARGO_BIN_EXE_larp"), &dir, false);
    if !report.stdout.contains("\"supported\": true")
        || !report.stdout.contains("\"warn\": 0")
        || !report.stdout.contains("\"fail\": 0")
    {
        eprintln!(
            "skipping verify_cli: {} is not a complete, supported dump:\n{}",
            dir.display(),
            report.stdout
        );
        return None;
    }
    Some(dir)
}

struct Fixture {
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture_with_one_warning(dump: &Path) -> Option<Fixture> {
    let base = scratch_base(dump)?;
    let dir = base.join(format!("larp-verify-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok()?;
    let fixture = Fixture { dir };

    link(&dump.join(EXE), &fixture.dir.join(EXE))?;
    link_tree(
        &dump.join("data").join("ttdb"),
        &fixture.dir.join("data").join("ttdb"),
    )?;
    link_tree(&dump.join("pack"), &fixture.dir.join("pack"))?;

    for entry in std::fs::read_dir(dump).ok()?.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("rpf"))
        {
            if let Some(name) = path.file_name() {
                link(&path, &fixture.dir.join(name))?;
            }
        }
    }
    // Deliberately no MicrosoftGame.config: the fixture's one warning.
    Some(fixture)
}

/// Hard-links every file below `from` into the same relative place under
/// `to`, so a whole `data\ttdb` or `pack` tree is present without copying.
fn link_tree(from: &Path, to: &Path) -> Option<()> {
    std::fs::create_dir_all(to).ok()?;
    for entry in std::fs::read_dir(from).ok()?.flatten() {
        let path = entry.path();
        let target = to.join(path.file_name()?);
        if path.is_dir() {
            link_tree(&path, &target)?;
        } else if path.is_file() {
            link(&path, &target)?;
        }
    }
    Some(())
}

/// A folder the fixture can be hard-linked into: the temporary folder when
/// it is on the dump's volume, else beside the dump (removed afterwards).
fn scratch_base(dump: &Path) -> Option<PathBuf> {
    let temp = std::env::temp_dir();
    if root_of(&temp) == root_of(dump) {
        return Some(temp);
    }
    let parent = dump.parent().filter(|parent| parent.is_dir())?;
    eprintln!(
        "verify_cli: system temporary folder is on another volume; fixture at {}",
        parent.display()
    );
    Some(parent.to_path_buf())
}

fn root_of(path: &Path) -> Option<PathBuf> {
    path.ancestors().last().map(Path::to_path_buf)
}

fn link(from: &Path, to: &Path) -> Option<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => Some(()),
        Err(error) => {
            eprintln!(
                "skipping verify_cli: cannot hard-link {}: {error}",
                from.display()
            );
            None
        }
    }
}
