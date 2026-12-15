//! Memory the layer can make again, let go when the host cannot commit more.
//!
//! [`retry_commit_limit`] runs an allocation attempt; on
//! `ERROR_COMMITMENT_LIMIT` it takes [`reclaim_commit`]'s small, synchronous
//! rung and retries exactly once. If nothing is evictable it returns the first
//! failure without retrying. A second failure is returned as it is: there is
//! no loop.
//!
//! The synchronous rung is the translation cache
//! (`crate::pipeline::reclaim_translations`): unleased translations, oldest
//! first, up to the bytes the allocation asked for. It only takes the
//! translation cache's mutex, never translates, and never drops a COM object.
//! The larger stores (host copies of title-memory windows and idle upload
//! arenas) are asked for here, but trimmed by the periodic sweep
//! (`crate::host::reclaim_soon`), where their locks and COM releases are safe.
//!
//! Locks: called from `larp-hle`'s `xmem` while its physical-pages table is
//! held. This module takes only the translation cache's mutex, which never
//! takes `xmem`'s table (nor `SHADERS`, `QUEUE`, `DONE` or `making`), so the
//! order is `xmem` -> translation cache and never the reverse.
//!
//! Only the Windows `VirtualAlloc`/`VirtualAlloc2` paths use this retry:
//! they set `ERROR_COMMITMENT_LIMIT` in the thread's last-error. Rust's
//! `alloc_zeroed` does not document or guarantee that, so `resource`'s own
//! contiguous allocator deliberately does not retry (a stale last-error
//! could evict translations for an unrelated OOM).

use std::io::Error;

/// Reclaims what can be let go at once, up to `target` bytes, and asks the
/// next sweep for the larger stores. Returns the bytes reclaimed now. Called
/// by [`retry_commit_limit`], and safe to call directly.
pub fn reclaim_commit(target: u64) -> u64 {
    let translations = crate::pipeline::reclaim_translations(target);
    // The window copies and upload arenas are trimmed by the periodic sweep:
    // their locks and COM releases do not belong in a commit-failure path.
    crate::host::reclaim_soon();
    if translations > 0 {
        tracing::info!(
            translations_mib = translations >> 20,
            target_mib = target >> 20,
            "commit limit: reclaimed unleased translations; other reclaimable memory is trimmed at the next sweep"
        );
    } else {
        tracing::warn!(
            target_mib = target >> 20,
            "commit limit: no unleased translation to reclaim; other reclaimable memory is trimmed at the next sweep"
        );
    }
    translations
}

/// The result of an attempt that may have needed a reclaim.
#[derive(Debug)]
pub struct CommitRetry<T> {
    /// The attempt's last result.
    pub result: std::io::Result<T>,
    /// The bytes [`reclaim_commit`] (or the caller's reclaim) reported.
    pub reclaimed: u64,
    /// Whether a second attempt was made.
    pub tried_again: bool,
}

/// Runs `attempt`. On `ERROR_COMMITMENT_LIMIT`, runs `reclaim`; if it
/// reclaimed anything, runs `attempt` exactly once more. Any other failure,
/// or a reclaim that found nothing evictable, returns the first result. The
/// host's error is read from `std::io::Error::last_os_error` immediately after
/// the failing call, as Windows sets it.
pub fn retry_commit_limit<T>(
    mut attempt: impl FnMut() -> std::io::Result<T>,
    mut reclaim: impl FnMut() -> u64,
) -> CommitRetry<T> {
    let first = match attempt() {
        Ok(value) => {
            return CommitRetry {
                result: Ok(value),
                reclaimed: 0,
                tried_again: false,
            };
        }
        Err(error) if !commit_limit(&error) => {
            return CommitRetry {
                result: Err(error),
                reclaimed: 0,
                tried_again: false,
            };
        }
        Err(error) => error,
    };
    let reclaimed = reclaim();
    if reclaimed == 0 {
        // Nothing was evictable: the failure stands, as the guidance says.
        return CommitRetry {
            result: Err(first),
            reclaimed: 0,
            tried_again: false,
        };
    }
    CommitRetry {
        result: attempt(),
        reclaimed,
        tried_again: true,
    }
}

/// Whether `error` is the host refusing commit (the paging file is too small
/// for the request).
fn commit_limit(error: &Error) -> bool {
    error.raw_os_error()
        == Some(windows_sys::Win32::Foundation::ERROR_COMMITMENT_LIMIT as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn commit_limit_error() -> Error {
        Error::from_raw_os_error(windows_sys::Win32::Foundation::ERROR_COMMITMENT_LIMIT as i32)
    }

    #[test]
    fn a_commit_limit_failure_reclaims_once_and_retries() {
        let attempts = Cell::new(0);
        let reclaims = Cell::new(0);
        let outcome = retry_commit_limit(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    Err(commit_limit_error())
                } else {
                    Ok(7u32)
                }
            },
            || {
                reclaims.set(reclaims.get() + 1);
                1234
            },
        );
        assert!(outcome.tried_again);
        assert_eq!(outcome.reclaimed, 1234);
        assert_eq!(outcome.result.unwrap(), 7);
        assert_eq!(attempts.get(), 2);
        assert_eq!(reclaims.get(), 1);
    }

    #[test]
    fn a_repeated_commit_limit_failure_is_returned_without_looping() {
        let attempts = Cell::new(0);
        let outcome = retry_commit_limit(
            || {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(commit_limit_error())
            },
            || 4096,
        );
        assert!(outcome.tried_again);
        assert_eq!(outcome.reclaimed, 4096);
        assert!(outcome.result.is_err());
        assert_eq!(attempts.get(), 2, "the attempt is made exactly twice");
    }

    #[test]
    fn nothing_evictable_returns_the_first_failure_without_retrying() {
        let attempts = Cell::new(0);
        let outcome = retry_commit_limit(
            || {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(commit_limit_error())
            },
            || 0,
        );
        assert!(!outcome.tried_again);
        assert_eq!(outcome.reclaimed, 0);
        assert_eq!(attempts.get(), 1);
        assert!(outcome.result.is_err());
    }

    #[test]
    fn another_error_is_not_retried_or_reclaimed() {
        let attempts = Cell::new(0);
        let outcome = retry_commit_limit(
            || {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(Error::from_raw_os_error(5))
            },
            || panic!("only a commit-limit failure reclaims"),
        );
        assert!(!outcome.tried_again);
        assert_eq!(attempts.get(), 1);
        assert!(outcome.result.is_err());
    }
}
