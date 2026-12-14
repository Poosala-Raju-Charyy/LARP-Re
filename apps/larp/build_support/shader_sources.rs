use std::path::{Path, PathBuf};

/// Lists replacement sources, returning an error instead of silently treating
/// a missing or unreadable source directory as an empty replacement set.
pub(crate) fn source_files(sources: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(sources).map_err(|e| {
        format!(
            "{}: cannot read replacement shader sources: {e}",
            sources.display()
        )
    })?;
    collect_paths(sources, entries.map(|entry| entry.map(|e| e.path())))
}

/// Collects the listed paths, failing on the first entry the directory
/// could not be read past, so a listing cut short is not taken for a
/// smaller replacement set.
pub(crate) fn collect_paths(
    sources: &Path,
    entries: impl Iterator<Item = std::io::Result<PathBuf>>,
) -> Result<Vec<PathBuf>, String> {
    entries.collect::<std::io::Result<Vec<_>>>().map_err(|e| {
        format!(
            "{}: cannot enumerate replacement shader sources: {e}",
            sources.display()
        )
    })
}

pub(crate) struct ShaderInputs {
    pub(crate) dirs: Vec<PathBuf>,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) includes: Vec<PathBuf>,
}

/// Walks `root` recursively and collects directories (`dirs`), tracked shader
/// inputs (`.hlsl`, `.hlsli`, `.h`, `.views`, `.interface` in `files`), and
/// shared headers (`.hlsli`, `.h` in `includes`) in sorted order.
pub(crate) fn collect_shader_inputs(root: &Path) -> Result<ShaderInputs, String> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut includes = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        dirs.push(dir.clone());
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: cannot read shader inputs: {e}", dir.display()))?;
        let children = collect_paths(&dir, entries.map(|entry| entry.map(|e| e.path())))?;
        for path in children {
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let Some(kind) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !matches!(kind, "hlsl" | "hlsli" | "h" | "views" | "interface") {
                continue;
            }
            if matches!(kind, "hlsli" | "h") {
                includes.push(path.clone());
            }
            files.push(path);
        }
    }
    dirs.sort();
    files.sort();
    includes.sort();
    Ok(ShaderInputs { dirs, files, includes })
}

/// Copies sidecar `from` to `to` only when `to` is missing or its bytes differ,
/// writing through a sibling `.part` file so `to` is never partially written and
/// matching destinations keep their modification time.
pub(crate) fn sync_sidecar(from: &Path, to: &Path) -> Result<bool, String> {
    let src = std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
    if let Ok(existing) = std::fs::read(to)
        && existing == src
    {
        return Ok(false);
    }
    let file_name = to
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{}: invalid sidecar filename", to.display()))?;
    let part = to.with_file_name(format!("{file_name}.part"));
    if let Err(e) = std::fs::write(&part, &src) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{}: {e}", part.display()));
    }
    if let Err(e) = std::fs::rename(&part, to) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{}: {e}", to.display()));
    }
    Ok(true)
}

/// Whether `source` (the text of a file in `dir`), or a file it includes by
/// a quoted name (`#include "view_heap_layout.hlsli"`, looked for beside the
/// file that includes it, as dxc does) and the files those include, holds
/// `needle`. `read` gives a file's text; one it cannot read is taken as not
/// holding it (dxc then fails on the include itself). Each file is read once.
pub(crate) fn mentions(
    source: &str,
    dir: &Path,
    needle: &str,
    read: &mut dyn FnMut(&Path) -> Option<String>,
) -> bool {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<(String, PathBuf)> = vec![(source.to_owned(), dir.to_owned())];
    while let Some((text, at)) = pending.pop() {
        if text.contains(needle) {
            return true;
        }
        for line in text.lines() {
            let Some(rest) = line.trim_start().strip_prefix("#include") else {
                continue;
            };
            let Some(name) = rest.trim().strip_prefix('"').and_then(|r| r.split('"').next()) else {
                continue;
            };
            let path = at.join(name);
            if seen.contains(&path) {
                continue;
            }
            seen.push(path.clone());
            if let Some(included) = read(&path) {
                let parent = path.parent().map_or_else(|| at.clone(), Path::to_path_buf);
                pending.push((included, parent));
            }
        }
    }
    false
}
