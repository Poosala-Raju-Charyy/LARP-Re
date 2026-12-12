//! Shared plumbing for every larp crate and tool.
//!
//! * [`config`]: where the user's files live (never inside the repository).
//! * [`policy`]: the runtime half of rule #1, refusing to write
//!   game-derived data into the source tree.
//! * [`logging`]: one tracing setup for all binaries.
//! * [`out`]: console lines that do not panic when they cannot be written.
//! * [`runinfo`]: facts about the run that the log's summaries repeat.
//! * [`wine`]: whether the process runs under Wine.

pub mod config;
pub mod i18n;
pub mod logging;
pub mod out;
pub mod pad;
#[cfg(test)]
mod placeholders;
pub mod policy;
pub mod runinfo;
pub mod switch;
pub mod wine;

pub use config::Config;
pub use policy::{PolicyError, ensure_outside_repo};

/// The first output buffer for a whole-buffer decompress: the compressed size
/// times eight (containers compress well past 8:1, so most streams decode in
/// one pass), at least 64 KiB, and never over the size the stream must fill.
/// Callers grow it only while decompression reports the buffer filled, so a
/// corrupt size claim is refused after this first allocation.
pub fn first_try(packed: usize, whole: usize) -> usize {
    packed.saturating_mul(8).max(64 << 10).min(whole)
}

/// Native ultrawide output selected and verified by the runner before GPU startup.
pub static NATIVE_OUTPUT: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
