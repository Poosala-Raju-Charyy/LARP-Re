//! Which imports do titles need, and which do we cover?
//!
//! A DLL found in the importing image's own directory counts as title-provided
//! under `title` only when it matches the loader's policy (not served by the
//! host allow-list or `larp-hle`, matching `load_title_dlls` / `WithTitleDlls`)
//! and directly exports the requested symbol (forwarders carry no RVA and are
//! left unresolved). `funcs` is a distinct-symbol count per DLL
//! while `hle + host + title + missing` counts each distinct `dll!symbol` once
//! across all images. A `dll!symbol` that one image resolves from its own
//! directory and another cannot resolve counts as `missing`, whatever the scan
//! order.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Result;
use larp_hle::{HleResolver, HostPolicy};
use larp_loader::Provenance;
use larp_pe::{ImageInfo, ImportModule, ImportSymbol};

#[derive(Default)]
struct DllStats {
    /// Each distinct function and the class it is counted under.
    functions: BTreeMap<String, Option<Provenance>>,
    hle: usize,
    host: usize,
    title: usize,
    missing: usize,
    images: BTreeSet<PathBuf>,
}

/// Lightweight record retained between the walk and classification passes:
/// keeps only `path`, `imports`, and `delay_imports` so sections, exports,
/// TLS, and CodeView metadata from `ImageInfo` are dropped immediately.
struct ScannedImage {
    path: PathBuf,
    imports: Vec<ImportModule>,
    delay_imports: Vec<ImportModule>,
}

/// Direct (non-forwarded) exported symbols of a title-owned DLL.
///
/// Forwarder entries carry `rva: None` and `forward: Some(...)`; because the
/// census does not verify whether a forward target resolves at runtime, only
/// direct exports with an RVA count as satisfied by the title DLL.
#[derive(Default)]
struct DllExports {
    names: BTreeSet<String>,
    ordinals: BTreeSet<u16>,
}

impl DllExports {
    fn from_info(info: &ImageInfo) -> Self {
        let mut names = BTreeSet::new();
        let mut ordinals = BTreeSet::new();
        for export in &info.exports {
            if export.rva.is_none() || export.forward.is_some() {
                continue;
            }
            ordinals.insert(export.ordinal);
            if let Some(name) = &export.name {
                names.insert(name.clone());
            }
        }
        Self { names, ordinals }
    }

    fn contains(&self, symbol: &ImportSymbol) -> bool {
        match symbol {
            ImportSymbol::Name { name, .. } => self.names.contains(name),
            ImportSymbol::Ordinal(ordinal) => self.ordinals.contains(ordinal),
        }
    }
}

type TitleExportIndex = BTreeMap<(PathBuf, String), DllExports>;

/// Indexes exports if `path` is a wanted title DLL, then drops every field of
/// `info` other than `imports` and `delay_imports`.
fn record_image(
    path: PathBuf,
    info: ImageInfo,
    host: &HostPolicy,
    title_exports: &mut TitleExportIndex,
) -> ScannedImage {
    if let Some(name) = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        && name.ends_with(".dll")
        && crate::run::title_dll(host, &name)
    {
        let dir = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        title_exports.insert((dir, name), DllExports::from_info(&info));
    }
    ScannedImage {
        path,
        imports: info.imports,
        delay_imports: info.delay_imports,
    }
}

/// Counts one image's imports into `dlls`, classifying each `dll!symbol`.
///
/// An unresolved import promotes to `Provenance::Title` only when a wanted
/// title DLL with that filename exists in the importing image's own directory
/// and exports the requested symbol (mirroring `load_title_dlls` +
/// `WithTitleDlls::resolve`).
fn count_image(
    resolver: &HleResolver,
    title_exports: &TitleExportIndex,
    image: &ScannedImage,
    dlls: &mut BTreeMap<String, DllStats>,
    missing: &mut BTreeMap<(String, String), BTreeSet<PathBuf>>,
) {
    let image_dir = image.path.parent().unwrap_or_else(|| Path::new(""));
    for module in image.imports.iter().chain(&image.delay_imports) {
        let key = module.dll.to_ascii_lowercase();
        let stats = dlls.entry(key.clone()).or_default();
        stats.images.insert(image.path.clone());
        for e in &module.entries {
            let class = classify_import(
                resolver,
                image_dir,
                &module.dll,
                &e.symbol,
                title_exports,
            );
            if class.is_none() {
                missing
                    .entry((key.clone(), e.symbol.to_string()))
                    .or_default()
                    .insert(image.path.clone());
            }
            // Count each dll!function once across all images. Only `title`
            // depends on the importing image's directory, so an image that
            // cannot resolve a function another image got from its own
            // directory moves it from `title` to `missing`.
            match stats.functions.entry(e.symbol.to_string()) {
                Entry::Vacant(slot) => {
                    slot.insert(class);
                    match class {
                        Some(Provenance::Hle) => stats.hle += 1,
                        Some(Provenance::Host) => stats.host += 1,
                        Some(Provenance::Title) => stats.title += 1,
                        None => stats.missing += 1,
                    }
                }
                Entry::Occupied(mut slot) => {
                    if class.is_none() && *slot.get() == Some(Provenance::Title) {
                        slot.insert(None);
                        stats.title -= 1;
                        stats.missing += 1;
                    }
                }
            }
        }
    }
}

/// Where one `dll!symbol` import comes from, given the resolver's answer and
/// the loader-equivalent index of title DLL exports per directory.
fn classify_import(
    resolver: &HleResolver,
    image_dir: &Path,
    dll: &str,
    symbol: &ImportSymbol,
    title_exports: &TitleExportIndex,
) -> Option<Provenance> {
    if let Some(class) = resolver.classify(dll, symbol) {
        return Some(class);
    }
    let dll_lower = dll.to_ascii_lowercase();
    if !crate::run::title_dll(&resolver.host, &dll_lower) {
        return None;
    }
    title_exports
        .get(&(image_dir.to_path_buf(), dll_lower))
        .is_some_and(|exports| exports.contains(symbol))
        .then_some(Provenance::Title)
}

pub fn run(paths: Vec<PathBuf>, strict: bool, list_missing: bool) -> Result<()> {
    let paths = crate::default_paths(paths)?;
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });

    let mut failed = Vec::new();
    let mut scanned: Vec<ScannedImage> = Vec::new();
    let mut title_exports: TitleExportIndex = BTreeMap::new();

    for root in &paths {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if !entry.file_type().is_file() || !looks_like_pe(path) {
                continue;
            }
            let info = match std::fs::read(path)
                .map_err(anyhow::Error::from)
                .and_then(|d| ImageInfo::parse(&d).map_err(anyhow::Error::from))
            {
                Ok(info) => info,
                Err(e) => {
                    failed.push((path.to_path_buf(), e.to_string()));
                    continue;
                }
            };
            scanned.push(record_image(
                path.to_path_buf(),
                info,
                &resolver.host,
                &mut title_exports,
            ));
        }
    }

    let mut images = 0usize;
    let mut dlls: BTreeMap<String, DllStats> = BTreeMap::new();
    let mut missing: BTreeMap<(String, String), BTreeSet<PathBuf>> = BTreeMap::new();

    for image in &scanned {
        images += 1;
        count_image(&resolver, &title_exports, image, &mut dlls, &mut missing);
    }

    println!("{images} images scanned, {} unreadable", failed.len());
    for (p, e) in &failed {
        println!("  skipped {}: {e}", p.display());
    }
    println!(
        "\n{:<56} {:>6} {:>6} {:>6} {:>6} {:>8} {:>7}",
        "dll", "funcs", "hle", "host", "title", "missing", "images"
    );
    let (mut f, mut h, mut o, mut t, mut m) = (0, 0, 0, 0, 0);
    for (dll, s) in &dlls {
        println!(
            "{dll:<56} {:>6} {:>6} {:>6} {:>6} {:>8} {:>7}",
            s.functions.len(),
            s.hle,
            s.host,
            s.title,
            s.missing,
            s.images.len()
        );
        f += s.functions.len();
        h += s.hle;
        o += s.host;
        t += s.title;
        m += s.missing;
    }
    println!("{:<56} {f:>6} {h:>6} {o:>6} {t:>6} {m:>8}", "TOTAL");

    if list_missing {
        let mut rows: Vec<_> = missing.into_iter().collect();
        rows.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        println!("\nmissing (by number of images using it)");
        for ((dll, sym), users) in rows {
            println!("  {:>4}  {dll}!{sym}", users.len());
        }
    }
    Ok(())
}

/// Cheap pre-filter: an `MZ` header, regardless of extension (console
/// packages do not always use .exe/.dll).
fn looks_like_pe(path: &Path) -> bool {
    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"MZ"
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_pe::{CodeViewInfo, ExportInfo, SectionInfo, TlsInfo};

    fn name(symbol: &str) -> ImportSymbol {
        ImportSymbol::Name {
            hint: 0,
            name: symbol.to_string(),
        }
    }

    /// An empty image with the given fields set. `larp_pe::ImageInfo` has no
    /// `Default`, so tests spell out the fields they do not care about.
    fn empty_image(
        imports: Vec<ImportModule>,
        delay_imports: Vec<ImportModule>,
        exports: Vec<ExportInfo>,
    ) -> ImageInfo {
        ImageInfo {
            machine: 0,
            characteristics: 0,
            timestamp: 0,
            subsystem: 0,
            dll_characteristics: 0,
            image_base: 0,
            size_of_image: 0,
            entry_rva: 0,
            stack_reserve: 0,
            stack_commit: 0,
            sections: Vec::new(),
            imports,
            delay_imports,
            exports,
            tls: None,
            has_relocations: false,
            has_exception_table: false,
            has_load_config: false,
            codeview: None,
        }
    }

    fn export_names(names: &[&str]) -> Vec<ExportInfo> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| ExportInfo {
                name: Some((*n).to_string()),
                ordinal: (i + 1) as u16,
                rva: Some(0x1000 + i as u32 * 0x10),
                forward: None,
            })
            .collect()
    }

    fn imports(imports: Vec<ImportModule>) -> ImageInfo {
        empty_image(imports, Vec::new(), Vec::new())
    }

    fn delay_imports(delay_imports: Vec<ImportModule>) -> ImageInfo {
        empty_image(Vec::new(), delay_imports, Vec::new())
    }

    /// One imported module with the given symbols.
    fn module(dll: &str, symbols: &[&str]) -> ImportModule {
        ImportModule {
            dll: dll.to_string(),
            entries: symbols
                .iter()
                .map(|s| larp_pe::ImportEntry {
                    symbol: name(s),
                    iat_slot_rva: 0,
                })
                .collect(),
        }
    }

    /// Runs the two-pass census helpers on synthetic `(path, ImageInfo)` inputs.
    fn run_synthetic(
        resolver: &HleResolver,
        images: Vec<(PathBuf, ImageInfo)>,
    ) -> (
        TitleExportIndex,
        BTreeMap<String, DllStats>,
        BTreeMap<(String, String), BTreeSet<PathBuf>>,
    ) {
        let mut title_exports = TitleExportIndex::new();
        let scanned: Vec<ScannedImage> = images
            .into_iter()
            .map(|(path, info)| record_image(path, info, &resolver.host, &mut title_exports))
            .collect();
        let mut dlls = BTreeMap::new();
        let mut missing = BTreeMap::new();
        for img in &scanned {
            count_image(resolver, &title_exports, img, &mut dlls, &mut missing);
        }
        (title_exports, dlls, missing)
    }

    /// A DLL the scan did not see stays classified by the resolver alone.
    /// `GetModuleHandleW` is an HLE export of `kernel32.dll`, so it resolves
    /// with no host pass-through.
    #[test]
    fn import_from_unscanned_dll_is_still_hle() {
        let resolver = HleResolver::new(HostPolicy::none());
        let (index, dlls, missing) = run_synthetic(
            &resolver,
            vec![(
                PathBuf::from("game/title.exe"),
                imports(vec![module("kernel32.dll", &["GetModuleHandleW"])]),
            )],
        );
        assert_eq!(
            classify_import(
                &resolver,
                Path::new("game"),
                "kernel32.dll",
                &name("GetModuleHandleW"),
                &index
            ),
            Some(Provenance::Hle)
        );
        let stats = dlls.get("kernel32.dll").expect("kernel32 row");
        assert_eq!(stats.hle, 1);
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 0);
        assert!(missing.is_empty());
    }

    /// A DLL nobody implements and the scan did not see is still a gap.
    #[test]
    fn import_from_unscanned_unknown_dll_is_still_missing() {
        let resolver = HleResolver::new(HostPolicy::none());
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![(
                PathBuf::from("game/title.exe"),
                imports(vec![module("somemod.dll", &["SomeEntry"])]),
            )],
        );
        let stats = dlls.get("somemod.dll").expect("somemod row");
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 1);
        assert!(missing.contains_key(&("somemod.dll".to_string(), "SomeEntry".to_string())));
    }

    /// A delay-load import from an unknown DLL lands in `missing`.
    #[test]
    fn delay_import_from_unscanned_unknown_dll_is_missing() {
        let resolver = HleResolver::new(HostPolicy::none());
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![(
                PathBuf::from("game/title.exe"),
                delay_imports(vec![module("somemod.dll", &["SomeEntry"])]),
            )],
        );
        let stats = dlls.get("somemod.dll").expect("somemod row");
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 1);
        assert_eq!(missing.len(), 1);
    }

    /// Both normal and delay-load imports from a title DLL in the same
    /// directory that actually exports the symbol resolve to `title`.
    #[test]
    fn imports_from_same_dir_exporting_title_dll_are_title() {
        let resolver = HleResolver::new(HostPolicy::none());
        let dll_info = empty_image(Vec::new(), Vec::new(), export_names(&["InitGame", "Step"]));
        let title = empty_image(
            vec![module("GameCore.dll", &["InitGame"])],
            vec![module("GameCore.dll", &["Step"])],
            Vec::new(),
        );
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("game/title.exe"), title),
                (PathBuf::from("game/gamecore.dll"), dll_info),
            ],
        );
        let stats = dlls.get("gamecore.dll").expect("gamecore row");
        assert_eq!(stats.title, 2);
        assert_eq!(stats.missing, 0);
        assert!(missing.is_empty());
    }

    /// Forwarded exports in a same-directory title DLL carry no RVA and must
    /// not count as resolved by name or ordinal, while direct exports in the
    /// same DLL still resolve to `title`.
    #[test]
    fn forwarded_exports_in_same_dir_title_dll_stay_missing() {
        let resolver = HleResolver::new(HostPolicy::none());
        let dll_info = empty_image(
            Vec::new(),
            Vec::new(),
            vec![
                ExportInfo {
                    name: Some("Step".to_string()),
                    ordinal: 1,
                    rva: Some(0x1000),
                    forward: None,
                },
                ExportInfo {
                    name: Some("InitGame".to_string()),
                    ordinal: 2,
                    rva: None,
                    forward: Some("MissingMod.InitGame".to_string()),
                },
                ExportInfo {
                    name: None,
                    ordinal: 3,
                    rva: None,
                    forward: Some("MissingMod.#7".to_string()),
                },
                ExportInfo {
                    name: None,
                    ordinal: 4,
                    rva: Some(0x1010),
                    forward: None,
                },
            ],
        );
        let title = imports(vec![ImportModule {
            dll: "GameCore.dll".to_string(),
            entries: vec![
                larp_pe::ImportEntry {
                    symbol: name("Step"),
                    iat_slot_rva: 0,
                },
                larp_pe::ImportEntry {
                    symbol: name("InitGame"),
                    iat_slot_rva: 0,
                },
                larp_pe::ImportEntry {
                    symbol: ImportSymbol::Ordinal(3),
                    iat_slot_rva: 0,
                },
                larp_pe::ImportEntry {
                    symbol: ImportSymbol::Ordinal(4),
                    iat_slot_rva: 0,
                },
            ],
        }]);
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("game/title.exe"), title),
                (PathBuf::from("game/gamecore.dll"), dll_info),
            ],
        );
        let stats = dlls.get("gamecore.dll").expect("gamecore row");
        assert_eq!(stats.title, 2);
        assert_eq!(stats.missing, 2);
        assert_eq!(missing.len(), 2);
        assert!(missing.contains_key(&("gamecore.dll".to_string(), "InitGame".to_string())));
        assert!(missing.contains_key(&("gamecore.dll".to_string(), "#3".to_string())));
    }

    /// A scanned title DLL in the same directory that does NOT export the
    /// requested symbol must keep that import in `missing`.
    #[test]
    fn title_dll_without_requested_export_stays_missing() {
        let resolver = HleResolver::new(HostPolicy::none());
        let dll_info = empty_image(Vec::new(), Vec::new(), export_names(&["OtherExport"]));
        let title = imports(vec![module("GameCore.dll", &["InitGame"])]);
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("game/gamecore.dll"), dll_info),
                (PathBuf::from("game/title.exe"), title),
            ],
        );
        let stats = dlls.get("gamecore.dll").expect("gamecore row");
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 1);
        assert!(missing.contains_key(&("gamecore.dll".to_string(), "InitGame".to_string())));
    }

    /// A DLL with the same filename and export found only in a different
    /// directory / scan root is not mapped from `title_dir`, so the import
    /// must remain `missing`.
    #[test]
    fn title_dll_in_other_directory_stays_missing() {
        let resolver = HleResolver::new(HostPolicy::none());
        let dll_info = empty_image(Vec::new(), Vec::new(), export_names(&["InitGame"]));
        let title = imports(vec![module("GameCore.dll", &["InitGame"])]);
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("other_root/gamecore.dll"), dll_info),
                (PathBuf::from("title_root/title.exe"), title),
            ],
        );
        let stats = dlls.get("gamecore.dll").expect("gamecore row");
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 1);
        assert!(missing.contains_key(&("gamecore.dll".to_string(), "InitGame".to_string())));
    }

    /// A DLL rejected by the loader's `wanted` policy (served by `larp-hle` or
    /// the host allow-list) is never loaded from `title_dir`, so an
    /// unimplemented symbol from it stays `missing` even if a same-named DLL
    /// sits beside the executable and exports that symbol.
    #[test]
    fn hle_served_dll_in_title_dir_stays_missing_for_unimplemented_symbol() {
        let resolver = HleResolver::new(HostPolicy::none());
        let bogus_kernel = empty_image(
            Vec::new(),
            Vec::new(),
            export_names(&["UnimplementedKernelFn"]),
        );
        let title = imports(vec![module("kernel32.dll", &["UnimplementedKernelFn"])]);
        let (index, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("game/kernel32.dll"), bogus_kernel),
                (PathBuf::from("game/title.exe"), title),
            ],
        );
        assert!(
            !index.contains_key(&(PathBuf::from("game"), "kernel32.dll".to_string())),
            "HLE-served DLL must not be indexed as a title DLL"
        );
        let stats = dlls.get("kernel32.dll").expect("kernel32 row");
        assert_eq!(stats.title, 0);
        assert_eq!(stats.missing, 1);
        assert!(
            missing.contains_key(&(
                "kernel32.dll".to_string(),
                "UnimplementedKernelFn".to_string()
            ))
        );
    }

    /// Two-pass indexing keeps order independence: a title DLL visited before
    /// or after the executable resolves identically.
    #[test]
    fn title_dll_import_is_title_regardless_of_image_order() {
        let resolver = HleResolver::new(HostPolicy::none());
        let gamecore = empty_image(Vec::new(), Vec::new(), export_names(&["InitGame"]));
        let title = imports(vec![module("GameCore.dll", &["InitGame"])]);
        let (_, dlls, missing) = run_synthetic(
            &resolver,
            vec![
                (PathBuf::from("game/gamecore.dll"), gamecore),
                (PathBuf::from("game/title.exe"), title),
            ],
        );
        let stats = dlls.get("gamecore.dll").expect("gamecore.dll row");
        assert_eq!(stats.title, 1);
        assert_eq!(stats.missing, 0);
        assert_eq!(stats.hle, 0);
        assert_eq!(stats.host, 0);
        assert!(missing.is_empty());
    }

    /// Synthetic large-directory check: `record_image` drops sections, TLS,
    /// CodeView, and non-title-DLL exports immediately rather than retaining
    /// full `ImageInfo` records across the scan.
    #[test]
    fn retained_record_drops_unrelated_pe_metadata() {
        assert!(
            std::mem::size_of::<ScannedImage>() < std::mem::size_of::<ImageInfo>(),
            "ScannedImage must stay strictly smaller than full ImageInfo"
        );

        let host = HostPolicy::none();
        let mut title_exports = TitleExportIndex::new();
        let mut retained = Vec::new();
        for i in 0..64 {
            let mut info = empty_image(
                vec![module("GameCore.dll", &["InitGame"])],
                Vec::new(),
                export_names(&["ExeInternalExportA", "ExeInternalExportB"]),
            );
            info.sections = (0..32)
                .map(|s| SectionInfo {
                    name: format!(".sec{s}"),
                    rva: 0x1000 * (s + 1),
                    virtual_size: 0x1000,
                    file_offset: 0x200,
                    file_size: 0x200,
                    characteristics: 0,
                })
                .collect();
            info.tls = Some(TlsInfo {
                directory_rva: 0x1000,
                callbacks_va: 0x140001100,
                callback_rvas: vec![0x1200; 16],
            });
            info.codeview = Some(CodeViewInfo {
                guid: [0u8; 16],
                age: 1,
                pdb_path: format!("C:\\build\\game_{i}.pdb"),
            });
            retained.push(record_image(
                PathBuf::from(format!("dir_{i}/title_{i}.exe")),
                info,
                &host,
                &mut title_exports,
            ));
        }

        assert_eq!(retained.len(), 64);
        assert!(
            title_exports.is_empty(),
            "executable exports must not be retained in the title DLL index"
        );
        for img in &retained {
            assert_eq!(img.imports.len(), 1);
            assert!(img.delay_imports.is_empty());
        }
    }

    /// Two title folders import the same function, and only `a/` ships the
    /// DLL that exports it. `b/t.exe` cannot resolve it, so it counts as
    /// missing, and the totals are the same in either scan order.
    #[test]
    fn a_function_one_folder_lacks_is_missing_in_either_order() {
        let resolver = HleResolver::new(HostPolicy::none());
        let images = || {
            vec![
                (
                    PathBuf::from("a/gamecore.dll"),
                    empty_image(Vec::new(), Vec::new(), export_names(&["InitGame"])),
                ),
                (
                    PathBuf::from("a/t.exe"),
                    imports(vec![module("gamecore.dll", &["InitGame"])]),
                ),
                (
                    PathBuf::from("b/t.exe"),
                    imports(vec![module("gamecore.dll", &["InitGame"])]),
                ),
            ]
        };
        for reversed in [false, true] {
            let mut order = images();
            if reversed {
                order.reverse();
            }
            let (_, dlls, missing) = run_synthetic(&resolver, order);
            let stats = dlls.get("gamecore.dll").expect("gamecore row");
            assert_eq!(
                (stats.title, stats.missing),
                (0, 1),
                "reversed: {reversed}"
            );
            let key = ("gamecore.dll".to_string(), "InitGame".to_string());
            assert_eq!(missing.len(), 1, "reversed: {reversed}");
            assert_eq!(
                missing[&key],
                BTreeSet::from([PathBuf::from("b/t.exe")]),
                "reversed: {reversed}"
            );
        }
    }
}
