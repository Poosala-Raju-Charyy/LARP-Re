//! Replacement programs whose non-opaque candidate walks hung an NVIDIA GPU (DXGI_ERROR_DEVICE_HUNG, #486)
//! have a second build with `LARP_OPAQUE_RAYS` defined (`apps/larp/build.rs`, into `nvidia-opaque/`), which
//! the layer takes on native Windows with an NVIDIA adapter (`larp_gpu::shader_replace`). In it every ray is
//! traced with all geometry opaque, so no triangle candidate comes back to the program and its candidate
//! loops do not run; the walks that keep the nearest front face and commit only back faces get their two
//! results back from `NEAREST_BACK_FACE`, which traces again. Without it the flags are the program's own. A
//! replacement made again from a translation would lose this.
//!
//! The flags are read as dxc reads them, for each build: the `LARP_OPAQUE_RAYS` blocks kept or left out,
//! `OPAQUE_RAYS(..)` and `force_opaque(..)` applied as the block defines them, numbers and `RAY_FLAG_*`
//! names evaluated, and each `TraceRayInline` call's flags combined with those of its query's template.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const FORCED_OPAQUE: [&str; 11] = [
    "17829ac71aab4e8d",
    "3592426e3e9142d8",
    "36f04a4ed0ad1d9b",
    "41d9434155880e8a",
    "6d7fe7745ab9c6d8",
    "9ac4b1d124bf5473",
    "a1b20bc47e3c9597",
    "afeea48bbb9913ad",
    "b58eb3ca6ee46427",
    "e8c962358d862e3f",
    "f22a76fcb967ee59",
];

/// The programs with walks that keep the nearest front face's t and commit only back faces (an inside
/// test), and how many each has: in the opaque build `NEAREST_BACK_FACE` follows each.
const BACK_FACE_WALKS: [(&str, usize); 6] = [
    ("3592426e3e9142d8", 1),
    ("41d9434155880e8a", 1),
    ("6d7fe7745ab9c6d8", 1),
    ("9ac4b1d124bf5473", 2),
    ("b58eb3ca6ee46427", 1),
    ("f22a76fcb967ee59", 2),
];

/// What each listed source has before its first ray query: with `LARP_OPAQUE_RAYS`, `OPAQUE_RAYS` (a
/// template's flags) and `force_opaque` (a call's) set `RAY_FLAG_FORCE_OPAQUE` and clear
/// `RAY_FLAG_FORCE_NON_OPAQUE`; without it they leave the flags as they are.
const GATE: [&str; 7] = [
    "#ifdef LARP_OPAQUE_RAYS",
    "#define OPAQUE_RAYS(f) (((f) & ~2u) | 1u)",
    "uint force_opaque(uint f) { return OPAQUE_RAYS(f); }",
    "#else",
    "#define OPAQUE_RAYS(f) (f)",
    "#define force_opaque(f) (f)",
    "#endif",
];

/// The DXR ray flags (`D3D12_RAY_FLAGS`).
const RAY_FLAGS: [(&str, u32); 11] = [
    ("RAY_FLAG_NONE", 0x0),
    ("RAY_FLAG_FORCE_OPAQUE", 0x1),
    ("RAY_FLAG_FORCE_NON_OPAQUE", 0x2),
    ("RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH", 0x4),
    ("RAY_FLAG_SKIP_CLOSEST_HIT_SHADER", 0x8),
    ("RAY_FLAG_CULL_BACK_FACING_TRIANGLES", 0x10),
    ("RAY_FLAG_CULL_FRONT_FACING_TRIANGLES", 0x20),
    ("RAY_FLAG_CULL_OPAQUE", 0x40),
    ("RAY_FLAG_CULL_NON_OPAQUE", 0x80),
    ("RAY_FLAG_SKIP_TRIANGLES", 0x100),
    ("RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES", 0x200),
];
const FORCE_OPAQUE: u32 = 0x1;
const FORCE_NON_OPAQUE: u32 = 0x2;
const CULL_NON_OPAQUE: u32 = 0x80;
/// Groups of flags of which a ray may have at most one (DXR "Ray flags"): the opacity flags
/// (FORCE_OPAQUE, FORCE_NON_OPAQUE, CULL_OPAQUE, CULL_NON_OPAQUE), the facing culls, and the skips.
const EXCLUSIVE: [(&str, u32); 3] = [("opacity", 0xC3), ("facing culls", 0x30), ("skips", 0x300)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Build {
    /// The source as it is (`shader-replace/`).
    Base,
    /// With `LARP_OPAQUE_RAYS` defined (`nvidia-opaque/`).
    Opaque,
}

const BUILDS: [Build; 2] = [Build::Base, Build::Opaque];

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn source(hash: &str) -> String {
    let path = repo()
        .join("shaders/replace")
        .join(format!("{hash}.compute.hlsl"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn listed() -> BTreeSet<String> {
    FORCED_OPAQUE.iter().map(|h| (*h).to_owned()).collect()
}

/// The source's code as `build` compiles it, for the reads here: lines continued with `\` joined, `//`
/// comments left out, and the `#ifdef`/`#ifndef LARP_OPAQUE_RAYS` blocks kept or left out (with their
/// `#else`). Other conditionals are kept whole, both ways; one that names `LARP_OPAQUE_RAYS` otherwise
/// is refused, as it would not be read.
fn preprocessed(text: &str, build: Build) -> String {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut kept = String::new();
    // For each open conditional: `Some(taken)` for a `LARP_OPAQUE_RAYS` one, `None` for another.
    let mut open: Vec<Option<bool>> = Vec::new();
    for line in joined.lines() {
        let code = line.find("//").map_or(line, |at| &line[..at]);
        if let Some(directive) = code.trim_start().strip_prefix('#') {
            let mut words = directive.split_whitespace();
            let keyword = words.next().unwrap_or("");
            let name = words.next();
            match keyword {
                "ifdef" | "ifndef" if name == Some("LARP_OPAQUE_RAYS") => {
                    open.push(Some((keyword == "ifdef") == (build == Build::Opaque)));
                    continue;
                }
                "if" | "ifdef" | "ifndef" => {
                    assert!(!directive.contains("LARP_OPAQUE_RAYS"), "{line}: use #ifdef LARP_OPAQUE_RAYS");
                    open.push(None);
                    continue;
                }
                "elif" => {
                    assert!(!matches!(open.last(), Some(Some(_))), "{line}: #elif in a LARP_OPAQUE_RAYS block");
                    continue;
                }
                "else" => {
                    if let Some(Some(taken)) = open.last_mut() {
                        *taken = !*taken;
                    }
                    continue;
                }
                "endif" => {
                    open.pop().unwrap_or_else(|| panic!("{line}: closes nothing"));
                    continue;
                }
                _ => {}
            }
        }
        if open.iter().all(|o| o.unwrap_or(true)) {
            kept.push_str(code);
            kept.push('\n');
        }
    }
    assert!(open.is_empty(), "a conditional is not closed");
    kept
}

#[derive(Debug, PartialEq)]
enum Token {
    Number(u32),
    Name(String),
    Op(char),
}

fn tokens(expr: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = expr.char_indices().peekable();
    while let Some(&(at, first)) = chars.peek() {
        if first.is_whitespace() {
            chars.next();
            continue;
        }
        if first.is_ascii_alphanumeric() || first == '_' {
            let mut end = at;
            while let Some(&(i, c)) = chars.peek() {
                if !(c.is_ascii_alphanumeric() || c == '_') {
                    break;
                }
                end = i + c.len_utf8();
                chars.next();
            }
            let word = &expr[at..end];
            if first.is_ascii_digit() {
                let digits = word.trim_end_matches(['u', 'U']);
                let number = match digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => digits.parse(),
                };
                out.push(Token::Number(number.unwrap_or_else(|e| panic!("{expr}: {word}: {e}"))));
            } else {
                out.push(Token::Name(word.to_owned()));
            }
            continue;
        }
        assert!("|&~()".contains(first), "{expr}: {first:?} is not read here");
        out.push(Token::Op(first));
        chars.next();
    }
    out
}
/// The value of a flags expression in `build`: `|`, `&`, `~` and parentheses over numbers (`2u`,
/// `0x10u`) and `RAY_FLAG_*` names, with `OPAQUE_RAYS(f)` and `force_opaque(f)` as [`GATE`] defines them
/// for `build`. Anything else is refused, so nothing can pass unread.
fn value(expr: &str, build: Build) -> u32 {
    let tokens = tokens(expr);
    let mut reader = Reader { tokens: &tokens, at: 0, build, expr };
    let value = reader.or();
    assert_eq!(reader.at, tokens.len(), "{expr}: read only {} of its tokens", reader.at);
    value
}

struct Reader<'a> {
    tokens: &'a [Token],
    at: usize,
    build: Build,
    expr: &'a str,
}

impl Reader<'_> {
    fn eat(&mut self, op: char) -> bool {
        let found = self.tokens.get(self.at) == Some(&Token::Op(op));
        if found {
            self.at += 1;
        }
        found
    }

    fn or(&mut self) -> u32 {
        let mut value = self.and();
        while self.eat('|') {
            value |= self.and();
        }
        value
    }

    fn and(&mut self) -> u32 {
        let mut value = self.unary();
        while self.eat('&') {
            value &= self.unary();
        }
        value
    }

    fn unary(&mut self) -> u32 {
        let expr = self.expr;
        if self.eat('~') {
            return !self.unary();
        }
        if self.eat('(') {
            let value = self.or();
            assert!(self.eat(')'), "{expr}: a ( is not closed");
            return value;
        }
        let tokens = self.tokens;
        let token = tokens.get(self.at).unwrap_or_else(|| panic!("{expr}: ends early"));
        self.at += 1;
        match token {
            Token::Number(n) => *n,
            Token::Name(name) if name == "OPAQUE_RAYS" || name == "force_opaque" => {
                assert!(self.eat('('), "{expr}: {name} without (");
                let flags = self.or();
                assert!(self.eat(')'), "{expr}: {name}( is not closed");
                match self.build {
                    Build::Base => flags,
                    Build::Opaque => (flags & !FORCE_NON_OPAQUE) | FORCE_OPAQUE,
                }
            }
            Token::Name(name) => RAY_FLAGS
                .iter()
                .find(|(flag, _)| *flag == name.as_str())
                .map(|(_, v)| *v)
                .unwrap_or_else(|| panic!("{expr}: {name} is not a ray flag")),
            Token::Op(op) => panic!("{expr}: {op} where a value goes"),
        }
    }
}

/// What is wrong with a ray whose query's template has the flags `template` and whose call has `call`,
/// in `build`: two flags of a group of which a ray may have one (DXR), and in the opaque build a ray that
/// can give back a non-opaque candidate (neither FORCE_OPAQUE nor CULL_NON_OPAQUE).
fn faults(template: u32, call: u32, build: Build) -> Vec<String> {
    let flags = template | call;
    let mut faults: Vec<String> = EXCLUSIVE
        .iter()
        .filter(|(_, group)| (flags & group).count_ones() > 1)
        .map(|(what, group)| format!("{what} {:#x}", flags & group))
        .collect();
    if build == Build::Opaque && flags & (FORCE_OPAQUE | CULL_NON_OPAQUE) == 0 {
        faults.push(format!("non-opaque candidates ({flags:#x})"));
    }
    faults
}

/// The arguments of the call whose `(` is just before `rest`, split at its top-level commas.
fn arguments(rest: &str) -> Vec<&str> {
    let (mut depth, mut start, mut args) = (0usize, 0, Vec::new());
    for (i, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                args.push(rest[start..i].trim());
                return args;
            }
            ')' => depth -= 1,
            ',' if depth == 0 => {
                args.push(rest[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    panic!("a call is not closed: {}", &rest[..rest.len().min(80)]);
}

/// Each `RayQuery<..>` declaration: where it is, its template's flags, and its name.
fn queries(code: &str) -> Vec<(usize, &str, &str)> {
    code.match_indices("RayQuery<")
        .map(|(at, open)| {
            let rest = &code[at + open.len()..];
            let close = rest.find('>').expect("RayQuery template closes");
            let after = rest[close + 1..].trim_start();
            let len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (at, &rest[..close], &after[..len])
        })
        .collect()
}

/// The template of the query named `name` declared last before `at`.
fn template_at<'a>(queries: &[(usize, &'a str, &'a str)], name: &str, at: usize) -> Option<&'a str> {
    queries
        .iter()
        .rfind(|(declared, _, query)| *declared < at && *query == name)
        .map(|(_, template, _)| *template)
}

/// Each `TraceRayInline` call: where it is, what it is made on (`(q)` in `NEAREST_BACK_FACE`), and its
/// flags.
fn calls(code: &str) -> Vec<(usize, &str, &str)> {
    code.match_indices(".TraceRayInline(")
        .map(|(at, open)| {
            let before = code[..at].trim_end();
            let start = before
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || "_()".contains(c)))
                .map_or(0, |i| i + 1);
            let args = arguments(&code[at + open.len()..]);
            assert_eq!(args.len(), 4, "TraceRayInline with {args:?}");
            (at, &before[start..], args[1])
        })
        .collect()
}

/// The `NEAREST_BACK_FACE` uses (not its definition): where each is and the query it is on.
fn back_face_uses(code: &str) -> Vec<(usize, &str)> {
    code.match_indices("NEAREST_BACK_FACE(")
        .filter(|(at, _)| !code[..*at].trim_end().ends_with("#define"))
        .map(|(at, open)| {
            let args = arguments(&code[at + open.len()..]);
            assert_eq!(args.len(), 5, "NEAREST_BACK_FACE with {args:?}");
            (at, args[0])
        })
        .collect()
}
#[test]
fn listed_replacements_trace_only_opaque_geometry_when_built_with_larp_opaque_rays() {
    for hash in FORCED_OPAQUE {
        let text = source(hash);
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        let at = lines
            .iter()
            .position(|l| *l == GATE[0])
            .unwrap_or_else(|| panic!("{hash}: no {}", GATE[0]));
        assert_eq!(lines[at..].get(..GATE.len()), Some(&GATE[..]), "{hash}: the LARP_OPAQUE_RAYS block");
        assert!(
            text.find(GATE[0]) < text.find("RayQuery<"),
            "{hash}: the LARP_OPAQUE_RAYS block comes after a ray query"
        );
        for build in BUILDS {
            let code = preprocessed(&text, build);
            let queries = queries(&code);
            let calls = calls(&code);
            let mut traced = 0;
            for &(at, on, call) in &calls {
                if on == "(q)" {
                    continue; // NEAREST_BACK_FACE's, read at each use below
                }
                let template = template_at(&queries, on, at)
                    .unwrap_or_else(|| panic!("{hash}: {on}.TraceRayInline on no RayQuery"));
                let faults = faults(value(template, build), value(call, build), build);
                assert!(
                    faults.is_empty(),
                    "{hash}, {build:?} build: {on}.TraceRayInline({call}) on RayQuery<{template}>: {faults:?}"
                );
                traced += 1;
            }
            assert!(traced > 0, "{hash}: no ray query");
            if build == Build::Base {
                assert!(!code.contains("NEAREST_BACK_FACE"), "{hash}: NEAREST_BACK_FACE in the base build");
                continue;
            }
            let uses = back_face_uses(&code);
            let want = BACK_FACE_WALKS.iter().find(|(h, _)| *h == hash).map_or(0, |(_, n)| *n);
            assert_eq!(uses.len(), want, "{hash}: NEAREST_BACK_FACE uses");
            if want == 0 {
                continue;
            }
            let again = calls
                .iter()
                .find(|(_, on, _)| *on == "(q)")
                .map(|(_, _, flags)| *flags)
                .unwrap_or_else(|| panic!("{hash}: NEAREST_BACK_FACE traces nothing"));
            for (at, on) in uses {
                let template = template_at(&queries, on, at)
                    .unwrap_or_else(|| panic!("{hash}: NEAREST_BACK_FACE({on}) on no RayQuery"));
                let faults = faults(value(template, build), value(again, build), build);
                assert!(faults.is_empty(), "{hash}: NEAREST_BACK_FACE({on}) on RayQuery<{template}>: {faults:?}");
                assert_ne!(
                    value(template, Build::Base) & FORCE_NON_OPAQUE,
                    0,
                    "{hash}: NEAREST_BACK_FACE({on}) follows no non-opaque walk"
                );
            }
        }
    }
}

#[test]
fn the_flag_reading_catches_what_it_is_for() {
    let opaque = |template: &str, call: &str| {
        faults(value(template, Build::Opaque), value(call, Build::Opaque), Build::Opaque)
    };
    // Numbers are read: forced opaque, 0x84 (CULL_NON_OPAQUE | ACCEPT_FIRST_HIT) and 0x40 (CULL_OPAQUE)
    // keep a second opacity flag.
    assert!(!opaque("RAY_FLAG_NONE", "force_opaque(0x84u)").is_empty());
    assert!(!opaque("RAY_FLAG_NONE", "force_opaque(0x40u)").is_empty());
    // A flag beside the gate is not cleared by it.
    assert!(!opaque("RAY_FLAG_NONE", "force_opaque(0u) | RAY_FLAG_FORCE_NON_OPAQUE").is_empty());
    // The template's flags and the call's are read together.
    assert!(!opaque("RAY_FLAG_CULL_NON_OPAQUE", "force_opaque(RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)").is_empty());
    assert!(
        !opaque(
            "OPAQUE_RAYS(RAY_FLAG_CULL_BACK_FACING_TRIANGLES)",
            "RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_CULL_FRONT_FACING_TRIANGLES"
        )
        .is_empty()
    );
    // A ray left non-opaque.
    assert!(!opaque("RAY_FLAG_NONE", "2u | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES").is_empty());
    // What the sources do.
    let walk = "OPAQUE_RAYS(RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)";
    assert!(opaque(walk, "force_opaque(2u | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)").is_empty());
    let again = "RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_CULL_FRONT_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES";
    assert!(opaque(walk, again).is_empty());
    assert_eq!(value("force_opaque(2u | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)", Build::Base), 0x202);
    assert_eq!(value("force_opaque(2u | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)", Build::Opaque), 0x201);
}

#[test]
fn the_opaque_blocks_are_read_in_the_opaque_build_only() {
    let text = "a\n#ifdef LARP_OPAQUE_RAYS\nb // c\n#else\nd\n#endif\n#ifndef LARP_OPAQUE_RAYS\ne\n#endif\n\
                #if X\nf\n#else\ng\n#endif\n#define M(q) \\\n    h\n";
    let read = |build| -> Vec<String> {
        preprocessed(text, build)
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .collect()
    };
    assert_eq!(read(Build::Opaque), ["a", "b", "f", "g", "#define M(q) h"]);
    assert_eq!(read(Build::Base), ["a", "d", "e", "f", "g", "#define M(q) h"]);
}

#[test]
fn only_the_listed_sources_are_built_with_larp_opaque_rays() {
    let dir = repo().join("shaders/replace");
    let marked: BTreeSet<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "hlsl"))
        .filter(|p| {
            let text =
                std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            text.lines().any(|l| l.trim_start().starts_with(GATE[0]))
        })
        .filter_map(|p| Some(p.file_name()?.to_str()?.split('.').next()?.to_owned()))
        .collect();
    assert_eq!(marked, listed());
}

#[test]
fn the_build_writes_an_nvidia_opaque_build_of_each_listed_program_and_nothing_else() {
    let out = repo().join("target/shader-replace/nvidia-opaque");
    let programs: BTreeSet<String> = FORCED_OPAQUE.iter().map(|h| format!("{h}.compute.dxil")).collect();
    for (dir, subfolders) in [(out.clone(), &["heap-2097152"][..]), (out.join("heap-2097152"), &[][..])] {
        let (mut files, mut folders) = (BTreeSet::new(), BTreeSet::new());
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let entry = entry.unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let name = entry
                .file_name()
                .into_string()
                .unwrap_or_else(|n| panic!("{}: {n:?} is not Unicode", dir.display()));
            if entry.path().is_dir() {
                folders.insert(name);
            } else {
                files.insert(name);
            }
        }
        assert_eq!(files, programs, "{}: its files", dir.display());
        let subfolders: BTreeSet<String> = subfolders.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(folders, subfolders, "{}: its folders", dir.display());
    }
}