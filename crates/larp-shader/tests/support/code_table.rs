//! The rules of the crate's own CODE table, read from the text of
//! `src/emit/by_hash/code.rs` for the tests that check them. This assumes the
//! table's layout: each rule starts at `Code {`, with `fnv: 0x..,` and
//! `from: 0x..,` each on one line, and its `words: &[` list is closed by `]`
//! outside `//` comments.

use std::path::Path;

/// The rules of `code.rs` whose `fnv` is `fnv`, in table order: where each starts in
/// the program and its words.
pub(super) fn rules(fnv: &str) -> Vec<(usize, Vec<u32>)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/emit/by_hash/code.rs");
    let rules = rules_in(&std::fs::read_to_string(path).unwrap(), fnv);
    assert!(!rules.is_empty(), "no rule with fnv {fnv}");
    rules
}

/// [`rules`] read from `table`, the text of a table laid out as `code.rs` is.
fn rules_in(table: &str, fnv: &str) -> Vec<(usize, Vec<u32>)> {
    let mut rules = Vec::new();
    for rule in table.split("Code {").skip(1) {
        if !rule.contains(&format!("fnv: {fnv},")) {
            continue;
        }
        let from = rule
            .split("from: 0x")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        let from = usize::from_str_radix(from, 16).unwrap();
        let mut words = Vec::new();
        let list = rule.split("words: &[").nth(1).unwrap();
        for line in list.lines().map(|l| l.split("//").next().unwrap().trim()) {
            let (line, end) = match line.split_once(']') {
                Some((line, _)) => (line, true),
                None => (line, false),
            };
            for word in line.split(',').map(str::trim).filter(|w| !w.is_empty()) {
                let hex = word.trim_start_matches("0x").replace('_', "");
                words.push(u32::from_str_radix(&hex, 16).unwrap());
            }
            if end {
                break;
            }
        }
        rules.push((from, words));
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::rules_in;

    /// Two rules of one program around a rule of another, laid out as `code.rs`
    /// lays them out. The second starts earlier in the program than the first,
    /// and the lists hold comments with words, commas and a `]` in them.
    const TABLE: &str = "
pub(crate) const CODE: &[Code] = &[
    Code {
        len: 8512,
        fnv: 0x0123_4567_89ab_cdef,
        from: 0x2a8,
        to: 0x2b8,
        every_host: true,
        words: &[
            0x3616_0E8F, // 2a8 v_and_b32 v11, 15, v7 (7): x
            // not a word: 0x0000_0001, nor the list's end ]
            0x2C18_0E84, 0xD746_000B, // two on one line
            0x0431_070B,
        ],
    },
    Code {
        len: 8512,
        fnv: 0x0123_4567_89ab_cdee,
        from: 0x40,
        to: 0x44,
        every_host: true,
        words: &[0xBF80_0000],
    },
    Code {
        len: 8512,
        fnv: 0x0123_4567_89ab_cdef,
        from: 0x1c,
        to: 0x24,
        every_host: false,
        words: &[0x7DA8_0EFF, 0x0000_0080], // closed on the words' line
    },
];
";

    #[test]
    fn rules_keep_their_offsets_and_word_order() {
        assert_eq!(
            rules_in(TABLE, "0x0123_4567_89ab_cdef"),
            [
                (
                    0x2a8,
                    vec![0x3616_0E8F, 0x2C18_0E84, 0xD746_000B, 0x0431_070B]
                ),
                (0x1c, vec![0x7DA8_0EFF, 0x0000_0080]),
            ]
        );
        // The rule between them, another program's, is read on its own.
        assert_eq!(
            rules_in(TABLE, "0x0123_4567_89ab_cdee"),
            [(0x40, vec![0xBF80_0000])]
        );
    }
}
