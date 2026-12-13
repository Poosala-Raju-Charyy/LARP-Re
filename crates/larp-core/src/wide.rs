//! Zero-ended UTF-16 for Windows' `...W` calls.

/// `s` as UTF-16 with a trailing 0, the form a `PCWSTR` argument takes. Shared
/// by the shader heap dialogs (`apps/larp` `nvheap_auto.rs`, `larp-hle`
/// `settings/extra.rs`) and the TDR registry writer (`larp-gpu` `tdr.rs`).
pub fn zeroed(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::zeroed;

    #[test]
    fn ends_in_one_zero() {
        assert_eq!(zeroed(""), [0]);
        assert_eq!(zeroed("runas"), [0x72, 0x75, 0x6e, 0x61, 0x73, 0]);
        // A character outside the BMP is a surrogate pair, still one 0.
        assert_eq!(zeroed("\u{1F600}"), [0xD83D, 0xDE00, 0]);
    }
}
