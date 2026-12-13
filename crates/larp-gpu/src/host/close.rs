//! Opt-in recovery when a host command list fails
//! `ID3D12GraphicsCommandList::Close()` with `E_INVALIDARG`
//! (`LARP_CLOSE_RECOVER=1`, off by default).
//!
//! One invalid command in a recorded list causes `Close()` to return
//! `E_INVALIDARG`, which by default ends the run immediately so recording bugs
//! are not masked. By D3D12 specification, once `Close()` fails that command
//! list object can never be `Reset` again (even onto a different allocator).
//!
//! When `LARP_CLOSE_RECOVER` is enabled and `Close()` fails with `E_INVALIDARG`
//! within [`MOST_RECOVERED`], recovery:
//! 1. Creates a fresh closed empty direct command list on no allocator
//!    (`Host::make_closed_pair` via `ID3D12Device4::CreateCommandList1`).
//! 2. Installs that replacement list on `HostList` and drops the failed COM
//!    list before releasing allocator leases (`HostList::release`). Because
//!    a `HostList` is only opened after its previous GPU submission finished
//!    (`HostList::reset`) and the current recording was never submitted, dropping
//!    the failed list first is safe and detaches it from its allocator before
//!    the lease can trigger an allocator reset.
//! 3. Clears all CPU-side bookkeeping (`HostList::clear` inside
//!    `HostList::release`, rotating `HostList::id` to invalidate per-list
//!    `draw::State` caches) so neither discarded commands nor stale deferred
//!    writes or texture layout entries take effect. The list remains in the
//!    standard released closed-empty state (`HostList::released() == true`), so
//!    `Host::submit` skips it cleanly and the next `HostList::reset()` opens
//!    the replacement list on a new allocator lease.
//!
//! Non-`E_INVALIDARG` errors (`E_OUTOFMEMORY`, `DXGI_ERROR_DEVICE_REMOVED`,
//! `DXGI_ERROR_DEVICE_HUNG`, `DXGI_ERROR_DEVICE_RESET`, or any other HRESULT)
//! never recover, never spend recovery budget, and fail fatally with accurate
//! per-cause diagnostics.

use std::sync::atomic::AtomicU32;

use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};

use super::*;

/// Maximum number of failed closes recovered in one run; past this, fail fatally.
const MOST_RECOVERED: u32 = 1000;

/// Number of failed closes recovered so far in this run.
static RECOVERED: AtomicU32 = AtomicU32::new(0);

/// Whether `LARP_CLOSE_RECOVER` is enabled (opt-in; off by default).
fn close_recover_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_CLOSE_RECOVER"))
}

/// Whether `code` indicates GPU device removal, hang, or reset.
fn is_device_removed_error(code: windows::core::HRESULT) -> bool {
    matches!(
        code,
        DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DEVICE_RESET
    )
}

/// Formats the fatal failure message for an unrecovered `Close()` error,
/// reserving invalid-command attribution strictly for `E_INVALIDARG`.
fn fatal_message(e: &windows::core::Error) -> String {
    let code = e.code();
    if code == E_OUTOFMEMORY {
        format!("a host command list did not close ({e}): the PC ran out of memory")
    } else if is_device_removed_error(code) {
        format!("a host command list did not close ({e}): the graphics device was removed or reset")
    } else if code == E_INVALIDARG {
        format!("a host command list did not close ({e}): a command recorded into it was invalid")
    } else {
        format!("a host command list did not close ({e})")
    }
}

/// Claims one recovery slot within [`MOST_RECOVERED`], returning the 1-based
/// recovery count or `None` once the cap is reached.
fn claim_recovery(recovered: &AtomicU32) -> Option<u32> {
    let prev = recovered
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            (cur < MOST_RECOVERED).then_some(cur + 1)
        })
        .ok()?;
    Some(prev + 1)
}

type ClosedPair = (ID3D12GraphicsCommandList, ID3D12GraphicsCommandList7);

impl HostList {
    /// Closes the underlying D3D12 command list; on `E_INVALIDARG` with
    /// `LARP_CLOSE_RECOVER` enabled and within [`MOST_RECOVERED`], replaces the
    /// failed COM list with a newly created closed empty list and releases its
    /// allocator and CPU bookkeeping, otherwise aborts fatally.
    pub(super) fn close_or_recover(&mut self) {
        self.close_or_recover_with(close_recover_enabled(), &RECOVERED, || {
            host()
                .ok_or_else(windows::core::Error::empty)
                .and_then(Host::make_closed_pair)
        });
    }

    fn close_or_recover_with(
        &mut self,
        recover_enabled: bool,
        recovered: &AtomicU32,
        replace: impl FnOnce() -> windows::core::Result<ClosedPair>,
    ) {
        // SAFETY: `self.list` is our open host command list ready to close.
        let closed = unsafe { self.list.Close() };
        if let Err(e) = closed
            && !self.replace_after_failure(&e, recover_enabled, recovered, replace)
        {
            fail(format_args!("{}", fatal_message(&e)));
        }
    }

    /// Replaces the failed D3D12 command list after `Close()` fails with
    /// `E_INVALIDARG`, drops the failed list before releasing the allocator
    /// lease, and clears all CPU-side recording state.
    ///
    /// State invalidation & allocator exclusivity:
    /// - `self.release()` runs `self.clear()`, rotating `self.id` via
    ///   `fresh_id()` so `draw::State` per-list caches invalidate on reuse, and
    ///   drops kept/held objects, deferred writes, and tracked texture entries.
    /// - Dropping `old_list7` and `old_list` before `self.release()` drops
    ///   `leases[LEASE_LIST]` ensures no unclosed/failed command list keeps
    ///   referencing the allocator when `recording` clears or `allocator.Reset`
    ///   runs; sibling lists on the thread can claim the allocator cleanly.
    fn replace_after_failure(
        &mut self,
        e: &windows::core::Error,
        recover_enabled: bool,
        recovered: &AtomicU32,
        replace: impl FnOnce() -> windows::core::Result<ClosedPair>,
    ) -> bool {
        if !recover_enabled || e.code() != E_INVALIDARG {
            return false;
        }
        let Some(n) = claim_recovery(recovered) else {
            return false;
        };
        let (new_list, new_list7) = match replace() {
            Ok(pair) => pair,
            Err(again) => {
                tracing::error!(
                    error = %again,
                    "CLOSE_RECOVER: failed to create replacement closed command list after Close() error"
                );
                return false;
            }
        };
        let old_list = std::mem::replace(&mut self.list, new_list);
        let old_list7 = std::mem::replace(&mut self.list7, new_list7);
        drop(old_list7);
        drop(old_list);
        self.release();
        if n <= 20 || n.is_power_of_two() {
            tracing::warn!(
                error = %e,
                recovered = n,
                "CLOSE_RECOVER: a host command list did not close (E_INVALIDARG); \
                 it was replaced with an empty closed list and its recorded state cleared \
                 (unset LARP_CLOSE_RECOVER to abort instead)"
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::io::Read;
    use std::mem::{offset_of, size_of};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        CloseHandle, E_FAIL, E_NOINTERFACE, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::*;
    use crate::host::pix_test_support::{mock_host_list, mock_host_list_from};

    const VTBL_SLOTS: usize = size_of::<ID3D12GraphicsCommandList7_Vtbl>() / size_of::<*const ()>();
    const SLOT_QI: usize = 0;
    const SLOT_ADD_REF: usize = 1;
    const SLOT_RELEASE: usize = 2;
    const SLOT_CLOSE: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, Close) / size_of::<*const ()>();
    const SLOT_RESET: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, Reset) / size_of::<*const ()>();
    const SLOT_END_EVENT: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, EndEvent) / size_of::<*const ()>();

    #[repr(C)]
    struct MockCloseComList {
        vtbl: *const [*const (); VTBL_SLOTS],
        refs: AtomicU32,
        close_hr: windows::core::HRESULT,
        close_calls: Arc<AtomicU32>,
        reset_calls: Arc<AtomicU32>,
        unexpected_calls: Arc<AtomicU32>,
        alive: Arc<AtomicBool>,
    }

    struct MockCloseCounters {
        close_calls: Arc<AtomicU32>,
        reset_calls: Arc<AtomicU32>,
        unexpected_calls: Arc<AtomicU32>,
        alive: Arc<AtomicBool>,
    }

    // SAFETY: COM QueryInterface callback invoked via `MockCloseComList` vtable.
    unsafe extern "system" fn mock_qi(
        this: *mut c_void,
        iid: *const windows::core::GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::HRESULT {
        if ppv.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `iid` is validated non-null and readable as a `GUID`; `this` points to `MockCloseComList`.
        let matched = !iid.is_null()
            && unsafe {
                let g = *iid;
                g == windows::core::IUnknown::IID
                    || g == ID3D12GraphicsCommandList::IID
                    || g == ID3D12GraphicsCommandList7::IID
            };
        if matched {
            // SAFETY: `this` is a live `MockCloseComList` instance.
            let obj = unsafe { &*this.cast::<MockCloseComList>() };
            obj.refs.fetch_add(1, Ordering::Relaxed);
            // SAFETY: `ppv` is non-null output pointer per COM contract.
            unsafe { *ppv = this };
            windows::core::HRESULT(0)
        } else {
            // SAFETY: `ppv` is non-null output pointer per COM contract.
            unsafe { *ppv = std::ptr::null_mut() };
            E_NOINTERFACE
        }
    }

    // SAFETY: COM AddRef callback invoked via `MockCloseComList` vtable.
    unsafe extern "system" fn mock_add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `MockCloseComList` instance.
        let obj = unsafe { &*this.cast::<MockCloseComList>() };
        obj.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    // SAFETY: COM Release callback invoked via `MockCloseComList` vtable; frees at zero refs.
    unsafe extern "system" fn mock_release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `MockCloseComList` instance.
        let obj = unsafe { &*this.cast::<MockCloseComList>() };
        let prev = obj.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            obj.alive.store(false, Ordering::Release);
            // SAFETY: refcount reached zero; `this` came from `Box::into_raw`.
            drop(unsafe { Box::from_raw(this.cast::<MockCloseComList>()) });
        }
        prev - 1
    }

    // SAFETY: COM Close callback invoked via `MockCloseComList` vtable.
    unsafe extern "system" fn mock_close(this: *mut c_void) -> windows::core::HRESULT {
        // SAFETY: `this` is a live `MockCloseComList` instance.
        let obj = unsafe { &*this.cast::<MockCloseComList>() };
        obj.close_calls.fetch_add(1, Ordering::Relaxed);
        obj.close_hr
    }

    // SAFETY: COM Reset callback invoked via `MockCloseComList` vtable; counts calls to catch spec violations.
    unsafe extern "system" fn mock_reset(
        this: *mut c_void,
        _allocator: *mut c_void,
        _initial_state: *mut c_void,
    ) -> windows::core::HRESULT {
        // SAFETY: `this` is a live `MockCloseComList` instance.
        let obj = unsafe { &*this.cast::<MockCloseComList>() };
        obj.reset_calls.fetch_add(1, Ordering::Relaxed);
        E_FAIL
    }

    // SAFETY: COM EndEvent callback invoked via `MockCloseComList` vtable.
    unsafe extern "system" fn mock_end_event(_this: *mut c_void) {}

    // SAFETY: fallback vtable trap for unexpected D3D12 command-list calls in tests.
    unsafe extern "system" fn mock_unexpected(this: *mut c_void) -> usize {
        if !this.is_null() {
            // SAFETY: when non-null, `this` points to `MockCloseComList`.
            let obj = unsafe { &*this.cast::<MockCloseComList>() };
            obj.unexpected_calls.fetch_add(1, Ordering::Relaxed);
        }
        0
    }

    const fn build_mock_vtbl() -> [*const (); VTBL_SLOTS] {
        let mut t = [mock_unexpected as *const (); VTBL_SLOTS];
        t[SLOT_QI] = mock_qi as *const ();
        t[SLOT_ADD_REF] = mock_add_ref as *const ();
        t[SLOT_RELEASE] = mock_release as *const ();
        t[SLOT_CLOSE] = mock_close as *const ();
        t[SLOT_RESET] = mock_reset as *const ();
        t[SLOT_END_EVENT] = mock_end_event as *const ();
        t
    }

    #[repr(C)]
    struct SyncVtbl([*const (); VTBL_SLOTS]);
    // SAFETY: `SyncVtbl` holds only immutable function pointers with static lifetimes.
    unsafe impl Sync for SyncVtbl {}

    static MOCK_CLOSE_VTBL: SyncVtbl = SyncVtbl(build_mock_vtbl());

    fn make_mock_com_pair(close_hr: windows::core::HRESULT) -> (ClosedPair, MockCloseCounters) {
        let close_calls = Arc::new(AtomicU32::new(0));
        let reset_calls = Arc::new(AtomicU32::new(0));
        let unexpected_calls = Arc::new(AtomicU32::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let raw = Box::into_raw(Box::new(MockCloseComList {
            vtbl: &raw const MOCK_CLOSE_VTBL.0,
            refs: AtomicU32::new(2),
            close_hr,
            close_calls: Arc::clone(&close_calls),
            reset_calls: Arc::clone(&reset_calls),
            unexpected_calls: Arc::clone(&unexpected_calls),
            alive: Arc::clone(&alive),
        }));
        // SAFETY: `raw` points to a heap-allocated `MockCloseComList` with initial refcount 2.
        let list = unsafe { ID3D12GraphicsCommandList::from_raw(raw.cast()) };
        // SAFETY: `raw` shares the same COM object and the second initial reference transfers here.
        let list7 = unsafe { ID3D12GraphicsCommandList7::from_raw(raw.cast()) };
        (
            (list, list7),
            MockCloseCounters {
                close_calls,
                reset_calls,
                unexpected_calls,
                alive,
            },
        )
    }

    #[repr(C)]
    struct MockUnk {
        vtbl: *const [*const (); 3],
        refs: Arc<AtomicU32>,
    }

    // SAFETY: COM QueryInterface for minimal test `IUnknown`.
    unsafe extern "system" fn mock_unk_qi(
        this: *mut c_void,
        iid: *const windows::core::GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::HRESULT {
        if ppv.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `iid` checked non-null before read.
        if !iid.is_null() && unsafe { *iid == windows::core::IUnknown::IID } {
            // SAFETY: `this` points to live `MockUnk`.
            let obj = unsafe { &*this.cast::<MockUnk>() };
            obj.refs.fetch_add(1, Ordering::Relaxed);
            // SAFETY: `ppv` is non-null output pointer.
            unsafe { *ppv = this };
            windows::core::HRESULT(0)
        } else {
            // SAFETY: `ppv` is non-null output pointer.
            unsafe { *ppv = std::ptr::null_mut() };
            E_NOINTERFACE
        }
    }

    // SAFETY: COM AddRef for minimal test `IUnknown`.
    unsafe extern "system" fn mock_unk_add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` points to live `MockUnk`.
        let obj = unsafe { &*this.cast::<MockUnk>() };
        obj.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    // SAFETY: COM Release for minimal test `IUnknown`.
    unsafe extern "system" fn mock_unk_release(this: *mut c_void) -> u32 {
        // SAFETY: `this` points to live `MockUnk`.
        let obj = unsafe { &*this.cast::<MockUnk>() };
        let prev = obj.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            // SAFETY: refcount reached zero; `this` came from `Box::into_raw`.
            drop(unsafe { Box::from_raw(this.cast::<MockUnk>()) });
        }
        prev - 1
    }

    #[repr(C)]
    struct SyncUnkVtbl([*const (); 3]);
    // SAFETY: immutable static function pointers only.
    unsafe impl Sync for SyncUnkVtbl {}

    static MOCK_UNK_VTBL: SyncUnkVtbl = SyncUnkVtbl([
        mock_unk_qi as *const (),
        mock_unk_add_ref as *const (),
        mock_unk_release as *const (),
    ]);

    fn mock_unknown() -> (windows::core::IUnknown, Arc<AtomicU32>) {
        let refs = Arc::new(AtomicU32::new(1));
        let raw = Box::into_raw(Box::new(MockUnk {
            vtbl: &raw const MOCK_UNK_VTBL.0,
            refs: Arc::clone(&refs),
        }));
        // SAFETY: `raw` is a heap-allocated `MockUnk` with refcount 1.
        let unk = unsafe { windows::core::IUnknown::from_raw(raw.cast()) };
        (unk, refs)
    }

    fn drain_pipe(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    }

    fn run_child_bounded(
        mut cmd: std::process::Command,
        timeout: Duration,
    ) -> Result<(std::process::ExitStatus, String), String> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let stdout_rx = drain_pipe(child.stdout.take().expect("stdout was piped"));
        let stderr_rx = drain_pipe(child.stderr.take().expect("stderr was piped"));

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!("timed out after {}s", timeout.as_secs()));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("try_wait failed: {e}"));
                }
            }
        };

        let stdout = stdout_rx.join().unwrap_or_default();
        let stderr = stderr_rx.join().unwrap_or_default();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
        match status {
            Ok(status) => Ok((status, said)),
            Err(why) => Err(format!("{why}\n{said}")),
        }
    }

    #[test]
    fn close_recover_switch_defaults_off_and_reads_standard_words() {
        const EXPECT: &str = "CLOSE_RECOVER_TEST_EXPECT";
        if let Ok(want) = std::env::var(EXPECT) {
            let expected = match want.as_str() {
                "1" => true,
                "0" => false,
                other => panic!("unexpected {EXPECT}={other:?}"),
            };
            assert_eq!(close_recover_enabled(), expected, "LARP_CLOSE_RECOVER");
            return;
        }
        for (value, expected) in [
            (None, "0"),
            (Some("0"), "0"),
            (Some("off"), "0"),
            (Some("false"), "0"),
            (Some("no"), "0"),
            (Some(""), "0"),
            (Some("1"), "1"),
            (Some("on"), "1"),
        ] {
            let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
            cmd.args([
                "--exact",
                "host::close::tests::close_recover_switch_defaults_off_and_reads_standard_words",
                "--test-threads=1",
            ])
            .env(EXPECT, expected);
            match value {
                Some(v) => {
                    cmd.env("LARP_CLOSE_RECOVER", v);
                }
                None => {
                    cmd.env_remove("LARP_CLOSE_RECOVER");
                }
            }
            let (status, said) = run_child_bounded(cmd, Duration::from_secs(20))
                .unwrap_or_else(|why| panic!("LARP_CLOSE_RECOVER={value:?} child failed: {why}"));
            assert!(
                status.success() && said.contains("1 passed;"),
                "LARP_CLOSE_RECOVER={value:?} child failed ({status}):\n{said}"
            );
        }
    }

    #[test]
    fn fatal_messages_distinguish_oom_device_removed_invalidarg_and_fallback() {
        let oom = fatal_message(&windows::core::Error::from_hresult(E_OUTOFMEMORY));
        assert!(oom.contains("the PC ran out of memory"), "{oom}");
        assert!(!oom.contains("a command recorded into it was invalid"), "{oom}");

        for hr in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_RESET] {
            let msg = fatal_message(&windows::core::Error::from_hresult(hr));
            assert!(msg.contains("the graphics device was removed or reset"), "{msg}");
            assert!(!msg.contains("a command recorded into it was invalid"), "{msg}");
        }

        let inv = fatal_message(&windows::core::Error::from_hresult(E_INVALIDARG));
        assert!(inv.contains("a command recorded into it was invalid"), "{inv}");

        let e_access_denied = windows::core::HRESULT(0x8007_0005u32 as i32);
        for hr in [E_FAIL, e_access_denied] {
            let err = windows::core::Error::from_hresult(hr);
            let msg = fatal_message(&err);
            assert_eq!(msg, format!("a host command list did not close ({err})"));
            assert!(!msg.contains("a command recorded into it was invalid"), "{msg}");
        }
    }

    #[test]
    fn close_recovery_enforces_switch_e_invalidarg_cap_and_replacement_failure() {
        let (mut host_list, _log) = mock_host_list();
        let counter = AtomicU32::new(0);
        let invalid = windows::core::Error::from_hresult(E_INVALIDARG);

        // Disabled switch never calls `replace` or spends budget.
        assert!(!host_list.replace_after_failure(&invalid, false, &counter, || {
            panic!("replace must not run when disabled");
        }));
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Non-E_INVALIDARG errors never recover or spend budget.
        let e_access_denied = windows::core::HRESULT(0x8007_0005u32 as i32);
        for fatal in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_HUNG,
            DXGI_ERROR_DEVICE_RESET,
            E_OUTOFMEMORY,
            E_FAIL,
            e_access_denied,
        ] {
            let err = windows::core::Error::from_hresult(fatal);
            assert!(!host_list.replace_after_failure(&err, true, &counter, || {
                panic!("replace must not run for {fatal:?}");
            }));
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Replacement creation failure declines recovery without altering the list.
        let original_raw = host_list.list.as_raw();
        assert!(!host_list.replace_after_failure(&invalid, true, &counter, || {
            Err(windows::core::Error::from_hresult(E_OUTOFMEMORY))
        }));
        assert_eq!(host_list.list.as_raw(), original_raw);
        assert_eq!(counter.load(Ordering::Relaxed), 1);

        // Cap permits recovery #MOST_RECOVERED and blocks #MOST_RECOVERED + 1.
        let near_cap = AtomicU32::new(MOST_RECOVERED - 1);
        let (fresh_pair, fresh_counters) = make_mock_com_pair(windows::core::HRESULT(0));
        assert!(host_list.replace_after_failure(&invalid, true, &near_cap, || Ok(fresh_pair)));
        assert_eq!(near_cap.load(Ordering::Relaxed), MOST_RECOVERED);
        assert_ne!(host_list.list.as_raw(), original_raw);
        assert!(host_list.released());

        assert!(!host_list.replace_after_failure(&invalid, true, &near_cap, || {
            panic!("replace must not run past MOST_RECOVERED");
        }));
        assert_eq!(near_cap.load(Ordering::Relaxed), MOST_RECOVERED);

        drop(host_list);
        assert!(!fresh_counters.alive.load(Ordering::Acquire));
        assert_eq!(fresh_counters.unexpected_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn mock_com_failed_close_replaces_poisoned_list_without_calling_reset() {
        let ((list1, list1_7), c1) = make_mock_com_pair(E_INVALIDARG);
        let ((list2, list2_7), c2) = make_mock_com_pair(windows::core::HRESULT(0));
        let mut host_list = mock_host_list_from(list1, list1_7);
        let (unknown, refs) = mock_unknown();
        let raw = <windows::core::IUnknown as windows::core::Interface>::into_raw(unknown);
        // SAFETY: the mock has a valid IUnknown vtable prefix; this fixture is
        // only cloned and dropped, never used to call an ID3D12Resource method.
        let resource = unsafe {
            <windows::Win32::Graphics::Direct3D12::ID3D12Resource as windows::core::Interface>::from_raw(
                raw,
            )
        };
        let shadow = crate::shadow::mock_for_host_list(resource.clone());
        host_list.card_fills.lock().unwrap_or_else(|e| e.into_inner()).push((
            resource.clone(),
            0,
            Arc::clone(&shadow),
            0,
            4,
        ));
        host_list
            .card_declared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((Arc::clone(&shadow), 0x1000, 16));
        host_list
            .card_closed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((Arc::clone(&shadow), 0x2000, 16, Arc::clone(&shadow)));
        drop(resource);
        drop(shadow);
        assert_eq!(refs.load(Ordering::Acquire), 2, "card entries must hold live references before close");

        let raw1 = host_list.list.as_raw();
        let id_before = host_list.id();
        let (kept_obj, kept_refs) = mock_unknown();
        let sentinel = Arc::new(());

        host_list.keep(&kept_obj);
        host_list.hold(Box::new(Arc::clone(&sentinel)));
        host_list.deferred().writes.push((0x1000, crate::queue::Written::Value(0xABCD), 4));
        assert!(host_list.kept_for_test(&kept_obj));
        assert_eq!(kept_refs.load(Ordering::Relaxed), 2);
        assert_eq!(Arc::strong_count(&sentinel), 2);

        let counter = AtomicU32::new(0);
        // Exercises actual `self.list.Close()` returning `Err(E_INVALIDARG)` through the COM vtable.
        host_list.close_or_recover_with(true, &counter, || Ok((list2, list2_7)));

        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert_eq!(c1.close_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            c1.reset_calls.load(Ordering::Relaxed),
            0,
            "Reset must never be called on a COM command list whose Close() failed"
        );
        assert_eq!(c1.unexpected_calls.load(Ordering::Relaxed), 0);
        assert!(
            !c1.alive.load(Ordering::Acquire),
            "poisoned COM command list must be dropped once replaced"
        );

        assert_ne!(host_list.list.as_raw(), raw1);
        assert_ne!(host_list.id(), id_before, "list id must rotate after recovery");
        assert!(!host_list.kept_for_test(&kept_obj));
        assert_eq!(kept_refs.load(Ordering::Relaxed), 1, "kept COM object must release immediately");
        assert_eq!(Arc::strong_count(&sentinel), 1, "held object must drop immediately");
        assert!(host_list.deferred().writes.is_empty(), "deferred writes must clear");
        assert!(
            host_list.card_fills.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "pending card fills must be dropped before their scratch chunks are reused"
        );
        assert!(
            host_list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "card_declared must be cleared on failed close recovery"
        );
        assert!(
            host_list.card_closed.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "card_closed must be cleared on failed close recovery"
        );
        assert!(
            host_list.prelude(&mut PreludeNotes::default()).is_none(),
            "a recovered list must not submit an orphaned prelude"
        );
        assert_eq!(
            refs.load(Ordering::Acquire),
            0,
            "card-fill, card_declared, and card_closed resource/shadow refs must all drop"
        );
        assert!(
            crate::shadow::small_count_for_test() < (1u64 << 60),
            "mock Shadow drop must not underflow SMALL[0]"
        );
        assert!(host_list.released(), "recovered list must release its old allocator lease");
        assert!(host_list.untouched());

        // Subsequent close runs cleanly on the replacement COM list without calling Reset.
        host_list.close();
        assert_eq!(c2.close_calls.load(Ordering::Relaxed), 1);
        assert_eq!(c2.reset_calls.load(Ordering::Relaxed), 0);
        assert_eq!(c2.unexpected_calls.load(Ordering::Relaxed), 0);

        drop(host_list);
        assert!(!c2.alive.load(Ordering::Acquire));
    }

    /// Exercises replacement-based recovery on a live native D3D12 device:
    /// verifies that non-`E_INVALIDARG` failures (including a genuine D3D12
    /// double-`Close()` `E_FAIL`) refuse recovery, and across 8 record/close/
    /// submit/retire cycles (recovering every 4th close) with a sibling list
    /// sharing the thread's allocator pool verifies command-list object
    /// replacement (`as_raw` changes), allocator lease conservation, cleared
    /// deferred/layout state, rotated `id()`, safe execution of the closed empty
    /// replacement list, and clean command-list reuse afterward.
    #[test]
    #[ignore = "requires a D3D12 device; run in isolation"]
    fn native_d3d12_close_recovery_replaces_list_preserves_leases_and_reuses() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host D3D12 device");
            return;
        };

        struct EventGuard(HANDLE);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` is an owned fence completion event handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }

        let heap_props = |ty| D3D12_HEAP_PROPERTIES {
            Type: ty,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 0,
            VisibleNodeMask: 0,
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut src: Option<ID3D12Resource> = None;
        let mut dst: Option<ID3D12Resource> = None;
        // SAFETY: creating two 256-byte buffers on our live host D3D12 device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut src,
                )
                .expect("create upload buffer");
            host.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_READBACK),
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut dst,
                )
                .expect("create readback buffer");
        }
        let src = src.unwrap();
        let dst = dst.unwrap();

        // SAFETY: mapping upload buffer for its 256-byte range.
        unsafe {
            let mut p = std::ptr::null_mut();
            src.Map(0, None, Some(&mut p)).expect("map src");
            std::ptr::write_bytes(p.cast::<u8>(), 0xA5, 256);
            src.Unmap(0, None);
        }

        // SAFETY: creating an isolated D3D12 direct command queue for test execution.
        let queue: ID3D12CommandQueue = unsafe {
            host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .expect("create direct queue");
        // SAFETY: creating a fence on our live host D3D12 device.
        let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .expect("create fence");
        // SAFETY: creating an auto-reset event for fence completion waits.
        let event = EventGuard(unsafe { CreateEventW(None, false, false, None) }.expect("create fence event"));
        let mut fence_value = 0u64;

        let submit_and_wait = |list: &HostList, fence_value: &mut u64| {
            let cmd: ID3D12CommandList = list.list.cast().expect("cast command list");
            // SAFETY: `list` is closed and valid; we wait on `fence` before reuse.
            let wait = unsafe {
                queue.ExecuteCommandLists(&[Some(cmd)]);
                *fence_value += 1;
                queue.Signal(&fence, *fence_value).expect("signal fence");
                if fence.GetCompletedValue() < *fence_value {
                    fence
                        .SetEventOnCompletion(*fence_value, event.0)
                        .expect("set fence event");
                    Some(WaitForSingleObject(event.0, 10_000))
                } else {
                    None
                }
            };
            if let Some(wait) = wait {
                // SAFETY: `GetLastError` reads the thread's last-error slot immediately after `WaitForSingleObject`.
                assert_eq!(
                    wait,
                    WAIT_OBJECT_0,
                    "fence wait failed: {wait:?}, last_error={:?}",
                    unsafe { GetLastError() }
                );
            }
            // SAFETY: plain device-health query on our live host device.
            let reason = unsafe { host.device.GetDeviceRemovedReason() };
            assert!(reason.is_ok(), "device must stay healthy after submitting list: {reason:?}");
        };

        let read_dst = || -> [u8; 256] {
            let mut out = [0u8; 256];
            // SAFETY: GPU work has completed on `fence` before mapping readback buffer.
            unsafe {
                let mut p = std::ptr::null_mut();
                dst.Map(0, None, Some(&mut p)).expect("map dst");
                std::ptr::copy_nonoverlapping(p.cast::<u8>(), out.as_mut_ptr(), 256);
                dst.Unmap(0, None);
            }
            out
        };
        let zero_dst = || {
            // SAFETY: GPU work has completed on `fence` before mapping readback buffer.
            unsafe {
                let mut p = std::ptr::null_mut();
                dst.Map(0, None, Some(&mut p)).expect("map dst");
                std::ptr::write_bytes(p.cast::<u8>(), 0x00, 256);
                dst.Unmap(0, None);
            }
        };

        // Calling `Close()` on an already-closed D3D12 command list produces a genuine
        // non-E_INVALIDARG failure (`E_FAIL`), which must be refused without recovery.
        let (aux_closed, _) = host.make_closed_pair().expect("closed aux list");
        // SAFETY: `aux_closed` is a valid D3D12 command list; second close tests genuine D3D12 error.
        let double_close_err = unsafe { aux_closed.Close() }.expect_err("closing an already-closed list must fail");
        assert_ne!(double_close_err.code(), E_INVALIDARG);

        let mut list = host.new_list().expect("new HostList");
        let mut sibling = host.new_list().expect("sibling HostList");
        sibling.close();
        sibling.release();

        let local_counter = AtomicU32::new(0);
        assert!(!list.replace_after_failure(&double_close_err, true, &local_counter, || {
            panic!("genuine E_FAIL must not recover");
        }));

        let alive_before = crate::allocators::alive_count();
        let invalid = windows::core::Error::from_hresult(E_INVALIDARG);
        let mut recovered = 0u32;

        list.close();
        list.release();
        list.reset();

        for iter in 1..=8u32 {
            let sentinel = Arc::new(());
            let id_before = list.id();
            let raw_before = list.list.as_raw();
            let raw7_before = list.list7.as_raw();
            list.keep(&src);
            list.hold(Box::new(Arc::clone(&sentinel)));
            list.deferred()
                .writes
                .push((0x1000, crate::queue::Written::Value(0x1234), 4));
            // SAFETY: open list, valid 256-byte buffers in matching states.
            unsafe {
                list.list.CopyBufferRegion(&dst, 0, &src, 0, 256);
            }

            if iter.is_multiple_of(4) {
                zero_dst();
                // Close cleanly on the live device first so no debug-layer unclosed-drop
                // warning fires, then exercise the real COM replacement + release path
                // and verify `list.list`/`list.list7` swap to new COM objects.
                // SAFETY: `list.list` is an open host command list.
                unsafe { list.list.Close() }.expect("close before replacement recovery");
                assert!(
                    list.replace_after_failure(&invalid, true, &local_counter, || host.make_closed_pair()),
                    "E_INVALIDARG recovery must succeed on live D3D12"
                );
                recovered += 1;

                assert_ne!(list.list.as_raw(), raw_before, "poisoned COM list must be replaced");
                assert_ne!(list.list7.as_raw(), raw7_before, "poisoned List7 must be replaced");
                assert_ne!(list.id(), id_before, "list id must rotate after recovery");
                assert!(!list.kept_for_test(&src), "kept resource must clear on recovery");
                assert_eq!(Arc::strong_count(&sentinel), 1, "held object must drop immediately");
                assert!(list.deferred().writes.is_empty(), "deferred writes must clear");
                assert!(list.entries.lock().unwrap().is_empty(), "layout entries must clear");
                assert!(list.released(), "recovered closed list must release its old allocator lease");

                // Sibling list must immediately open on the thread's allocator pool.
                sibling.reset();
                sibling.close();
                sibling.release();

                // `CreateCommandList1` leaves the replacement list in `list.released()`,
                // with no allocator attached until `list.reset()` reopens it on a fresh
                // lease. `Host::submit` skips released lists cleanly instead of calling
                // `ExecuteCommandLists` on an un-reset list, leaving the device healthy
                // and `read_dst()` zeroed without running the discarded copy.
                host.execute(&[&list]);
                // SAFETY: plain device-health query on our live host device.
                let reason = unsafe { host.device.GetDeviceRemovedReason() };
                assert!(
                    reason.is_ok(),
                    "device must stay healthy after skipping released list: {reason:?}"
                );
                assert_eq!(read_dst(), [0x00; 256], "discarded copy must not execute");
            } else {
                list.close();
                assert!(list.kept_for_test(&src));
                assert_eq!(Arc::strong_count(&sentinel), 2);
                assert_eq!(list.deferred().writes.len(), 1);

                if iter == 1 || (iter - 1).is_multiple_of(4) {
                    zero_dst();
                    submit_and_wait(&list, &mut fence_value);
                    assert_eq!(read_dst(), [0xA5; 256], "subsequent normal copy must execute");
                }
            }

            list.release();
            assert!(list.released());
            assert_eq!(Arc::strong_count(&sentinel), 1);
            list.reset();
        }

        list.close();
        list.release();

        assert_eq!(recovered, 2);
        assert_eq!(local_counter.load(Ordering::Relaxed), 2);
        let alive_after = crate::allocators::alive_count();
        assert!(
            alive_after.saturating_sub(alive_before) <= 4,
            "allocator pool grew unexpectedly across 8 cycles: before={alive_before}, after={alive_after}"
        );
    }
}
