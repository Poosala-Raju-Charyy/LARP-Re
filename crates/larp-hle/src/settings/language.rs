//! Queries the supported build's native GET_CURRENT_LANGUAGE when LARP settings opens.

use std::{ffi::c_void, sync::OnceLock};

use larp_loader::LoadedImage;

// The title native takes a script call context. With no arguments, it
// reads the argument count and writes one value into the result slot.
#[repr(C)]
struct LanguageCall {
    args: *const c_void,
    result: *mut u64,
    count: i32,
}

const _: () = {
    assert!(size_of::<LanguageCall>() == 0x18);
    assert!(std::mem::offset_of!(LanguageCall, args) == 0x00);
    assert!(std::mem::offset_of!(LanguageCall, result) == 0x08);
    assert!(std::mem::offset_of!(LanguageCall, count) == 0x10);
};

type GetCurrentLanguage = unsafe extern "system" fn(*mut LanguageCall);
static GET_CURRENT_LANGUAGE: OnceLock<GetCurrentLanguage> = OnceLock::new();

/// Binds the checked zero-argument `GET_CURRENT_LANGUAGE` entry before the title runs.
///
/// # Safety
///
/// `image` must be the mapped, relocated Series 1.0.2.1 build, and no title
/// thread may be executing it yet.
pub unsafe fn install(image: &LoadedImage) {
    const RVA: u32 = 0x03e9_3220;
    const ENTRY: [u8; 11] = [
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x83, 0x79, 0x10, 0x00,
    ];
    let Ok(entry) = image.code_address(RVA) else {
        return;
    };
    // SAFETY: the caller identified the image, and its code address was checked.
    if unsafe { std::slice::from_raw_parts(entry as *const u8, ENTRY.len()) } != ENTRY {
        return;
    }
    // SAFETY: the entry matches the zero-argument native on the supported build.
    let get = unsafe { std::mem::transmute::<usize, GetCurrentLanguage>(entry) };
    let _ = GET_CURRENT_LANGUAGE.set(get);
}

/// Resolves the performance panel's language on the input thread, outside the settings lock.
pub(crate) fn for_performance_panel() -> Option<&'static str> {
    let follow = super::state().as_ref().is_some_and(|s| s.applied && super::menu::language_uses_title(s));
    if follow { title_language() } else { None }
}

pub(in crate::settings) fn title_language() -> Option<&'static str> {
    let get = GET_CURRENT_LANGUAGE.get()?;
    let mut result = 0;
    let mut call = LanguageCall {
        args: std::ptr::null(),
        result: &mut result,
        count: 0,
    };
    // SAFETY: this is the verified native. The zero-argument call acquires the
    // title's localization lock (using static TLS redirected by larp_loader::tls),
    // reads the global language hash, and keeps no pointer to `call`.
    unsafe { get(&mut call) };
    supported_language(result as u32)
}

const fn hash(tag: &str) -> u32 {
    let mut value = 0u32;
    let mut i = 0;
    while i < tag.len() {
        value = value.wrapping_add(tag.as_bytes()[i] as u32);
        value = value.wrapping_add(value << 10);
        value ^= value >> 6;
        i += 1;
    }
    value = value.wrapping_add(value << 3);
    value ^= value >> 11;
    value.wrapping_add(value << 15)
}

fn supported_language(value: u32) -> Option<&'static str> {
    const TAGS: &[&str] = &[
        "en", "de", "fr", "es", "es-mx", "it", "pl", "pt", "pt-br", "ru", "tr", "zh-cn", "zh-tw",
    ];
    TAGS.iter()
        .find(|tag| value == hash(tag))
        .and_then(|tag| larp_core::i18n::language_tag(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_hashes_use_supported_catalogs_only() {
        assert_eq!(supported_language(0x0865_9ed8), Some("en"));
        assert_eq!(supported_language(hash("es-mx")), Some("es"));
        assert_eq!(supported_language(hash("it")), Some("it"));
        assert_eq!(supported_language(hash("pt")), Some("pt-BR"));
        assert_eq!(supported_language(hash("zh-tw")), Some("zh-TW"));
        assert_eq!(supported_language(hash("ja")), None);
        assert_eq!(supported_language(0), None);
    }
}
