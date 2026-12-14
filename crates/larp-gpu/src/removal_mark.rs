//! A file beside `larp.exe` that says the last run ended in a device removal.
//!
//! Left once when the host device is found removed ([`leave`], from
//! `host.rs` `log_removal_context`) and taken by the next `larp run`
//! ([`take`]), so a fix that needs the user's consent (`apps/larp`
//! `nvheap_auto.rs`) is offered only after a crash it could have caused,
//! never by default.

use std::path::PathBuf;

/// The file's name, beside `larp.exe`.
pub const FILE: &str = "device-removed.mark";

fn path() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(|dir| dir.join(FILE))
}

/// Leaves the mark. A folder that cannot be written is said in the log.
pub(crate) fn leave() {
    let Some(path) = path() else { return };
    if let Err(error) = std::fs::write(&path, b"the last run ended in a device removal\n") {
        tracing::warn!(path = %path.display(), %error, "device removal: could not leave the mark for the next start");
    }
}

/// Takes the mark: true if the last run left it.
pub fn take() -> bool {
    path().is_some_and(|path| std::fs::remove_file(path).is_ok())
}
