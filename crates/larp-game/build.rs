//! Embeds the prompt icon sets of `assets/prompts` (its README is the folder
//! contract) and fails the build on a file that breaks the contract, naming
//! it. The set named `test` is the tests' own and is embedded only for them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

#[path = "src/prompts/svg.rs"]
#[allow(dead_code, reason = "the build only checks files; the crate draws them")]
mod svg;

/// The size every icon file's viewBox has: one 64-pixel cell.
const CELL: [f64; 2] = [64.0, 64.0];

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("prompts");
    println!("cargo::rerun-if-changed={}", root.display());
    println!("cargo::rerun-if-changed=src/prompts/svg.rs");
    let mut sets = String::new();
    let mut test = String::from("&[]");
    for (name, dir) in sorted(&root, |path| path.is_dir()) {
        assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "assets/prompts/{name}: a set's folder name is lowercase letters, digits and _"
        );
        let mut files = String::from("&[");
        // `wide/` and anything not an .svg (the README) are not read.
        for (file, path) in sorted(&dir, |path| path.is_file()) {
            let Some(stem) = file.strip_suffix(".svg") else { continue };
            let at = format!("assets/prompts/{name}/{file}");
            assert!(svg::FILE_NAMES.contains(&stem), "{at}: not one of the file names the README lists");
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{at}: {e}"));
            let icon = svg::parse(&text).unwrap_or_else(|e| panic!("{at}: {e}"));
            assert!(icon.size == CELL, "{at}: the viewBox must be 0 0 64 64");
            write!(files, "({stem:?}, include_str!({:?})),", path.display().to_string()).unwrap();
        }
        files.push(']');
        if name == "test" {
            test = files;
        } else {
            write!(sets, "({name:?}, {files}),").unwrap();
        }
    }
    let generated = format!(
        "/// Each icon set's files: its name, then each file's name and text.\n\
         pub(super) const SETS: &[(&str, &[(&str, &str)])] = &[{sets}];\n\
         /// The tests' own set (`assets/prompts/test`).\n\
         #[cfg(test)]\n\
         pub(super) const TEST_SET: &[(&str, &str)] = {test};\n"
    );
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    std::fs::write(out.join("prompt_sets.rs"), generated).expect("OUT_DIR is writable");
}

/// The entries of `dir` that `keep` takes, by name, in name order; none when
/// the folder is not there.
fn sorted(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| keep(path))
        .filter_map(|path| Some((path.file_name()?.to_str()?.to_owned(), path)))
        .collect();
    found.sort();
    found
}
