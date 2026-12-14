//! `larp doctor`: checks the packaged runtime layout and prints PASS/WARN/FAIL
//! with a one-line fix. Read-only: no user file is changed.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Pass,
    Warn,
    Fail,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Pass => "PASS",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Check {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
    pub fix: Option<String>,
}

impl Check {
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Check {
            name,
            level: Level::Pass,
            detail: detail.into(),
            fix: None,
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Check {
            name,
            level: Level::Fail,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    fn push(&mut self, check: Check) {
        self.checks.push(check);
    }

    fn counts(&self) -> (usize, usize, usize) {
        let count = |level| self.checks.iter().filter(|c| c.level == level).count();
        (count(Level::Pass), count(Level::Warn), count(Level::Fail))
    }

    fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.level == Level::Fail)
    }

    pub fn exit_code(&self) -> i32 {
        i32::from(self.failed())
    }

    pub fn print(&self) {
        for check in &self.checks {
            // Shareable by default: mask profile components in any path.
            println!(
                "{:<5} {:<26} {}",
                check.level.as_str(),
                check.name,
                crate::ziplogs::sanitize_text(&check.detail)
            );
            if let Some(fix) = &check.fix {
                println!("      fix: {}", crate::ziplogs::sanitize_text(fix));
            }
        }
        let (pass, warn, fail) = self.counts();
        // The crate's `println!` override (main.rs) needs a format string;
        // an empty one writes the same blank line as the standard `println!()`.
        println!("");
        println!("{pass} passed, {warn} warnings, {fail} failed");
    }

    pub fn json(&self) -> String {
        let checks: Vec<String> = self
            .checks
            .iter()
            .map(|c| {
                let fix = c
                    .fix
                    .as_ref()
                    .map_or_else(|| "null".to_owned(), |f| {
                        format!("\"{}\"", json_escape(&crate::ziplogs::sanitize_text(f)))
                    });
                format!(
                    "{{\"name\":\"{}\",\"status\":\"{}\",\"detail\":\"{}\",\"fix\":{}}}",
                    json_escape(c.name),
                    c.level.as_str().to_ascii_lowercase(),
                    json_escape(&crate::ziplogs::sanitize_text(&c.detail)),
                    fix
                )
            })
            .collect();
        let (pass, warn, fail) = self.counts();
        format!(
            "{{\"ok\":{},\"pass\":{pass},\"warn\":{warn},\"fail\":{fail},\"checks\":[{}]}}",
            !self.failed(),
            checks.join(",")
        )
    }
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The paths a check reads: the executable, the folder holding it (`bin\` in a
/// package, `target\<profile>\` in a source build), and the Larp root above
/// that folder. When the executable sits at a drive root there is no parent
/// above it, so `root` is the same folder as `bin`.
#[derive(Debug)]
pub(crate) struct Layout {
    pub exe: PathBuf,
    pub bin: PathBuf,
    pub root: PathBuf,
}

impl Layout {
    fn new(exe: PathBuf) -> Self {
        let exe = std::path::absolute(&exe).unwrap_or(exe);
        let bin = exe
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let root = bin
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| bin.clone(), Path::to_path_buf);
        Layout { exe, bin, root }
    }
}

pub fn run(json: bool) -> Result<i32> {
    let exe = std::env::current_exe().context("locating larp.exe")?;
    let report = inspect(&Layout::new(exe));
    if json {
        println!("{}", report.json());
    } else {
        report.print();
    }
    Ok(report.exit_code())
}

fn inspect(layout: &Layout) -> Report {
    let mut report = Report::default();
    report.push(check_exe_location(layout));
    report
}

fn check_exe_location(layout: &Layout) -> Check {
    let folder = layout.bin.file_name().and_then(|n| n.to_str());
    if folder.is_some_and(|n| n.eq_ignore_ascii_case("bin")) {
        return Check::pass(
            "larp.exe location",
            format!(
                "{} (Larp root: {})",
                layout.exe.display(),
                layout.root.display()
            ),
        );
    }
    // A source build is a supported way to run: the runtime looks for
    // `target/shader-replace` by itself (troubleshooting 2D). Two layouts count:
    // - plain profiles: `target\debug\` or `target\release\` directly under root
    // - target triples: `target\<triple>\debug\` or `target\<triple>\release\`,
    //   which Cargo produces with `--target`. Match exact triple names so an
    //   unrelated folder that merely sits next to the exe still fails.
    let under_target = layout
        .bin
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n.eq_ignore_ascii_case("target"));
    let profile_folder = folder
        .is_some_and(|n| n.eq_ignore_ascii_case("debug") || n.eq_ignore_ascii_case("release"));
    let inside_triple_dir = layout
        .bin
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|name| {
            name.to_string_lossy()
                .as_ref()
                .eq_ignore_ascii_case("x86_64-pc-windows-msvc")
                || name
                    .to_string_lossy()
                    .as_ref()
                    .eq_ignore_ascii_case("aarch64-pc-windows-msvc")
        });

    if (profile_folder && under_target) || (inside_triple_dir && profile_folder) {
        return Check::pass(
            "larp.exe location",
            format!(
                "{} (source build under {}; the runtime looks for target\\shader-replace)",
                layout.exe.display(),
                layout.bin.display()
            ),
        );
    }
    Check::fail(
        "larp.exe location",
        format!(
            "larp.exe is in {}, neither a bin\\ folder under the Larp root nor target\\<profile>\\ of a source build",
            layout.bin.display()
        ),
        "Copy larp.exe into Larp\\bin\\ beside shader-replace\\, dlss\\ and fsr\\, or run the build from target\\release\\.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(root: &Path) -> Layout {
        let bin = root.join("bin");
        Layout::new(bin.join("larp.exe"))
    }

    #[test]
    fn a_packaged_bin_layout_passes() {
        let root = std::env::temp_dir().join(format!("larp-doctor-slice1-{}", std::process::id()));
        let report = inspect(&layout(&root));
        let check = &report.checks[0];
        assert_eq!(check.level, Level::Pass);
        assert!(check.detail.contains("bin"), "{}", check.detail);
        assert_eq!(report.exit_code(), 0);
    }

    #[test]
    fn a_source_build_in_target_passes_as_a_source_build() {
        let root =
            std::env::temp_dir().join(format!("larp-doctor-slice1-src-{}", std::process::id()));
        for profile in ["debug", "release"] {
            let layout = Layout::new(root.join("target").join(profile).join("larp.exe"));
            let report = inspect(&layout);
            let check = &report.checks[0];
            assert_eq!(check.level, Level::Pass, "{profile}");
            assert!(check.detail.contains("source build"), "{}", check.detail);
            assert_eq!(report.exit_code(), 0);
        }
    }

    #[test]
    fn a_source_build_in_target_triple_passes_as_a_source_build() {
        // Test both common Windows MSVC triples plus any named profile under them
        let root =
            std::env::temp_dir().join(format!("larp-doctor-slice2-triple-{}", std::process::id()));
        for triple_profile in [
            ("x86_64-pc-windows-msvc", "debug"),
            ("x86_64-pc-windows-msvc", "release"),
            ("aarch64-pc-windows-msvc", "release"),
        ] {
            let layout = Layout::new(
                root.join("target")
                    .join(triple_profile.0)
                    .join(triple_profile.1)
                    .join("larp.exe"),
            );
            let report = inspect(&layout);
            let check = &report.checks[0];
            assert_eq!(check.level, Level::Pass);
            assert!(
                check.detail.contains("source build"),
                "{} {} {:?}: {}",
                triple_profile.0,
                triple_profile.1,
                layout.exe.display(),
                check.detail
            );
            assert!(check.detail.contains("source build"), "{}", check.detail);
            assert_eq!(report.exit_code(), 0);
        }
    }

    #[test]
    fn an_exe_outside_both_layouts_fails_with_a_fix() {
        let root = std::env::temp_dir().join(format!("larp-doctor-slice1-odd-{}", std::process::id()));
        let layout = Layout::new(root.join("something").join("larp.exe"));
        let report = inspect(&layout);
        let check = &report.checks[0];
        assert_eq!(check.level, Level::Fail);
        assert!(check.fix.is_some(), "a fix is offered");
        assert_eq!(report.exit_code(), 1);
    }

    #[test]
    fn json_is_one_line_and_escapes_quotes_and_backslashes() {
        let report = Report {
            checks: vec![Check::fail(
                "x",
                "a \"quote\" \\ path\nand a tab\t",
                "do \"it\"",
            )],
        };
        let json = report.json();
        assert!(!json.contains('\n'), "{json}");
        assert!(json.contains("\"ok\":false"), "{json}");
        assert!(json.contains("\\\"quote\\\""), "{json}");
        assert!(json.contains("\\\\ path"), "{json}");
        assert!(json.contains("\\n"), "{json}");
        assert!(json.contains("\"fix\":\"do \\\"it\\\"\""), "{json}");
    }

    #[test]
    fn shareable_output_masks_the_profile_in_both_forms() {
        let report = Report {
            checks: vec![Check::fail(
                "cache",
                r"cache is D:\Users\Example Name\game\cache and cannot be written",
                r"allow writes to D:\Users\Example Name\game\cache",
            )],
        };
        let json = report.json();
        assert!(!json.contains("Example Name"), "{json}");
        assert_eq!(json.matches("<user>").count(), 2, "{json}");
    }
}
