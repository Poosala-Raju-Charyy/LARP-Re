use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::execute_own_retirement_tests::{FlagOnDrop, StateGuard, wait_for_flag};
use super::*;

struct LineGuard;

impl LineGuard {
    fn clear() {
        let mut g = line();
        g.line.clear();
        g.written.clear();
        g.by_copy.clear();
        g.lists = 0;
        g.settling = false;
        g.poke = false;
        g.landed.clear();
        g.in_hand.clear();
    }

    fn enter() -> Self {
        Self::clear();
        Self
    }
}

impl Drop for LineGuard {
    fn drop(&mut self) {
        Self::clear();
    }
}

fn assert_window_idle() {
    assert_eq!(registering_count(), 0);
    let win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    assert!(win.active.is_empty());
    assert!(win.pending_retired.is_empty());
    assert!(win.pending_release.is_empty());
}

mod mock_host {
    use std::ffi::c_void;
    use std::mem::{ManuallyDrop, offset_of, size_of};
    use std::ops::Deref;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_NOINTERFACE, E_POINTER, HANDLE, S_OK};
    use windows::Win32::System::Threading::SetEvent;
    use windows::core::{GUID, HRESULT, IUnknown, Interface};

    use super::super::*;

    /// Recorded mock queue operation:
    /// - `Execute(lists, guard_active, started, submitted_locked)`
    /// - `Signal(fence, value, guard_active, started, submitted_locked)`
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum QueueOp {
        Execute(Vec<usize>, bool, u64, bool),
        Signal(usize, u64, bool, u64, bool),
    }

    pub(super) struct ExecutePause {
        target_list: usize,
        entered: (Mutex<bool>, Condvar),
        release: (Mutex<bool>, Condvar),
        timed_out: AtomicBool,
    }

    impl ExecutePause {
        pub(super) fn new(target_list: usize) -> Arc<Self> {
            Arc::new(Self {
                target_list,
                entered: (Mutex::new(false), Condvar::new()),
                release: (Mutex::new(false), Condvar::new()),
                timed_out: AtomicBool::new(false),
            })
        }

        fn wait_flag((lock, cv): &(Mutex<bool>, Condvar), deadline: Instant) -> bool {
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*flag {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                flag = cv.wait_timeout(flag, left).unwrap_or_else(|e| e.into_inner()).0;
            }
            true
        }

        pub(super) fn wait_entered(&self) {
            assert!(
                Self::wait_flag(&self.entered, Instant::now() + Duration::from_secs(2)),
                "timed out waiting for ExecuteCommandLists entry"
            );
        }

        pub(super) fn allow_proceed(&self) {
            *self.release.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.release.1.notify_all();
        }

        fn block_until_released(&self, deadline: Instant) {
            *self.entered.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.entered.1.notify_all();
            // The COM callback must return normally even if the observer stalls.
            if !Self::wait_flag(&self.release, deadline) {
                self.timed_out.store(true, Ordering::Relaxed);
            }
        }

        pub(super) fn assert_released(&self) {
            assert!(
                !self.timed_out.load(Ordering::Relaxed),
                "timed out waiting for ExecutePause release"
            );
        }
    }

    #[test]
    fn execute_pause_records_expired_wait_and_accepts_release() {
        let expired = ExecutePause::new(0);
        expired.block_until_released(Instant::now());
        assert!(expired.timed_out.load(Ordering::Relaxed));

        let released = ExecutePause::new(0);
        released.allow_proceed();
        released.block_until_released(Instant::now() + Duration::from_secs(2));
        released.assert_released();
    }

    #[derive(Default)]
    pub(super) struct QueueState {
        pub(super) ops: Vec<QueueOp>,
        waits: Vec<(usize, u64)>,
        wait_locks: Vec<(usize, u64, bool)>,
        fences: Vec<usize>,
        submitted_ptr: usize,
        pause: Option<Arc<ExecutePause>>,
        wait_pause: Option<Arc<ExecutePause>>,
        defer_signal: bool,
        fail_signal_fence: Option<usize>,
        fail_wait_fence: Option<usize>,
    }

    impl QueueState {
        fn is_submitted_locked(&self) -> bool {
            self.submitted_ptr != 0
                && matches!(
                    // SAFETY: `MockHostGuard` pins boxed `Host` and zeroes `submitted_ptr` in `Drop`.
                    unsafe { &*(self.submitted_ptr as *const Mutex<[u64; 2]>) }.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                )
        }
    }

    #[repr(C)]
    struct SyncVtbl<const N: usize>([*const (); N]);
    // SAFETY: table holds only static function pointers.
    unsafe impl<const N: usize> Sync for SyncVtbl<N> {}

    #[repr(C)]
    struct ComHeader {
        #[allow(dead_code)]
        vtbl: *const *const (),
        refs: AtomicU32,
    }

    #[repr(C)]
    struct MockCom<T> {
        header: ComHeader,
        data: T,
    }

    struct MockFenceData {
        completed: AtomicU64,
        waiters: Mutex<Vec<(u64, usize)>>,
    }

    impl MockFenceData {
        fn complete_to(&self, value: u64) {
            self.completed.fetch_max(value, Ordering::SeqCst);
            let done = self.completed.load(Ordering::SeqCst);
            let mut waiters = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < waiters.len() {
                if waiters[i].0 <= done {
                    let (_, ev_raw) = waiters.swap_remove(i);
                    if ev_raw != 0 {
                        // SAFETY: `SetEventOnCompletion` caller passed a live Win32 event handle.
                        let _ = unsafe { SetEvent(HANDLE(ev_raw as *mut c_void)) };
                    }
                } else {
                    i += 1;
                }
            }
        }
    }

    pub(super) struct DeviceState {
        removed_queries: AtomicUsize,
        removed_reason: AtomicI32,
    }

    impl Default for DeviceState {
        fn default() -> Self {
            Self {
                removed_queries: AtomicUsize::new(0),
                removed_reason: AtomicI32::new(S_OK.0),
            }
        }
    }

    type MockDevice = MockCom<Arc<DeviceState>>;
    type MockQueue = MockCom<Arc<Mutex<QueueState>>>;
    type MockFence = MockCom<MockFenceData>;
    type MockGraphicsList = MockCom<()>;

    const KIND_DEVICE: u8 = 0;
    const KIND_QUEUE: u8 = 1;
    const KIND_FENCE: u8 = 2;
    const KIND_LIST: u8 = 3;
    const KIND_NON_CMD_LIST: u8 = 4;

    static UNEXPECTED_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn com_add_ref(this: *mut c_void) -> u32 {
        // SAFETY: every mock COM object starts with `#[repr(C)] ComHeader`.
        unsafe { &*this.cast::<ComHeader>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn com_query<const KIND: u8>(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        let ok = !iid.is_null() && {
            // SAFETY: caller supplied a non-null `iid`.
            let g = unsafe { &*iid };
            let base = *g == IUnknown::IID || *g == ID3D12Object::IID;
            match KIND {
                KIND_DEVICE => base || *g == ID3D12Device::IID,
                KIND_QUEUE => base || *g == ID3D12DeviceChild::IID || *g == ID3D12Pageable::IID || *g == ID3D12CommandQueue::IID,
                KIND_FENCE => base || *g == ID3D12DeviceChild::IID || *g == ID3D12Pageable::IID || *g == ID3D12Fence::IID,
                KIND_LIST => base || *g == ID3D12DeviceChild::IID || *g == ID3D12CommandList::IID || *g == ID3D12GraphicsCommandList::IID,
                _ => base || *g == ID3D12DeviceChild::IID || *g == ID3D12GraphicsCommandList::IID,
            }
        };
        if ok {
            // SAFETY: `this` is a live mock COM object.
            unsafe {
                com_add_ref(this);
                *out = this;
            }
            S_OK
        } else {
            // SAFETY: `out` checked non-null above.
            unsafe { *out = std::ptr::null_mut() };
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn com_release<T>(this: *mut c_void) -> u32 {
        // SAFETY: `this` was allocated via `Box::into_raw(Box<T>)` with `ComHeader` at offset 0.
        let prev = unsafe { &*this.cast::<ComHeader>() }.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            drop(unsafe { Box::from_raw(this.cast::<T>()) });
        }
        prev - 1
    }

    unsafe extern "system" fn mock_unexpected() -> HRESULT {
        UNEXPECTED_CALLS.fetch_add(1, Ordering::SeqCst);
        E_FAIL
    }

    // The optional card clock probes this once per process. The mock
    // implements only submission fences, independent of which test runs first.
    unsafe extern "system" fn no_clock_fence(
        _this: *mut c_void, _value: u64, _flags: D3D12_FENCE_FLAGS,
        _iid: *const GUID, _out: *mut *mut c_void,
    ) -> HRESULT {
        E_FAIL
    }

    unsafe extern "system" fn queue_wait(this: *mut c_void, fence: *mut c_void, value: u64) -> HRESULT {
        // SAFETY: `this` is a live `MockQueue`.
        let obj = unsafe { &*this.cast::<MockQueue>() };
        let (pause, fail_this) = {
            let mut s = obj.data.lock().unwrap_or_else(|e| e.into_inner());
            let locked = s.is_submitted_locked();
            s.waits.push((fence as usize, value));
            s.wait_locks.push((fence as usize, value, locked));
            let fail_once = s.fail_wait_fence == Some(fence as usize);
            if fail_once {
                s.fail_wait_fence = None;
            }
            let pause = s.wait_pause.as_ref().filter(|p| p.target_list == fence as usize).cloned();
            (pause, fail_once)
        };
        if let Some(pause) = pause {
            pause.block_until_released(Instant::now() + Duration::from_secs(2));
        }
        if fail_this {
            return E_FAIL;
        }
        S_OK
    }

    unsafe extern "system" fn device_removed_reason(this: *mut c_void) -> HRESULT {
        // SAFETY: `this` is a live `MockDevice`.
        let obj = unsafe { &*this.cast::<MockDevice>() };
        obj.data.removed_queries.fetch_add(1, Ordering::SeqCst);
        HRESULT(obj.data.removed_reason.load(Ordering::SeqCst))
    }

    unsafe extern "system" fn queue_execute(this: *mut c_void, num: u32, pp_lists: *const *mut c_void) {
        // SAFETY: `this` is a live `MockQueue`.
        let obj = unsafe { &*this.cast::<MockQueue>() };
        let lists = if num > 0 && !pp_lists.is_null() {
            // SAFETY: caller passed `num` command list pointers.
            unsafe { std::slice::from_raw_parts(pp_lists, num as usize) }.iter().map(|&p| p as usize).collect()
        } else {
            Vec::new()
        };
        let pause = {
            let mut s = obj.data.lock().unwrap_or_else(|e| e.into_inner());
            let locked = s.is_submitted_locked();
            s.ops.push(QueueOp::Execute(lists.clone(), registering_count() > 0, STARTED.load(Ordering::SeqCst), locked));
            s.pause.as_ref().filter(|p| lists.contains(&p.target_list)).cloned()
        };
        if let Some(pause) = pause {
            pause.block_until_released(Instant::now() + Duration::from_secs(2));
        }
    }

    unsafe extern "system" fn queue_signal(this: *mut c_void, fence: *mut c_void, value: u64) -> HRESULT {
        // SAFETY: `this` is a live `MockQueue`.
        let obj = unsafe { &*this.cast::<MockQueue>() };
        let (known, defer, fail_this) = {
            let mut s = obj.data.lock().unwrap_or_else(|e| e.into_inner());
            let locked = s.is_submitted_locked();
            s.ops.push(QueueOp::Signal(fence as usize, value, registering_count() > 0, STARTED.load(Ordering::SeqCst), locked));
            let fail_once = s.fail_signal_fence == Some(fence as usize);
            if fail_once {
                s.fail_signal_fence = None;
            }
            (s.fences.contains(&(fence as usize)), s.defer_signal, fail_once)
        };
        if fail_this {
            return E_FAIL;
        }
        if known && !defer && !fence.is_null() {
            // SAFETY: registered in `s.fences`, so `fence` points to a live `MockFence`.
            unsafe { &*fence.cast::<MockFence>() }.data.complete_to(value);
        }
        S_OK
    }

    unsafe extern "system" fn fence_completed(this: *mut c_void) -> u64 {
        // SAFETY: `this` is a live `MockFence`.
        unsafe { &*this.cast::<MockFence>() }.data.completed.load(Ordering::SeqCst)
    }

    unsafe extern "system" fn fence_set_event(this: *mut c_void, value: u64, event: HANDLE) -> HRESULT {
        // SAFETY: `this` is a live `MockFence`.
        let obj = unsafe { &*this.cast::<MockFence>() };
        let mut waiters = obj.data.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if obj.data.completed.load(Ordering::SeqCst) >= value {
            drop(waiters);
            if !event.0.is_null() {
                // SAFETY: caller supplied a valid Win32 event handle.
                let _ = unsafe { SetEvent(event) };
            }
        } else {
            waiters.push((value, event.0 as usize));
        }
        S_OK
    }

    unsafe extern "system" fn fence_signal(this: *mut c_void, value: u64) -> HRESULT {
        // SAFETY: `this` is a live `MockFence`.
        unsafe { &*this.cast::<MockFence>() }.data.complete_to(value);
        S_OK
    }

    const DEVICE_SLOTS: usize = size_of::<ID3D12Device_Vtbl>() / size_of::<*const ()>();
    const QUEUE_SLOTS: usize = size_of::<ID3D12CommandQueue_Vtbl>() / size_of::<*const ()>();
    const FENCE_SLOTS: usize = size_of::<ID3D12Fence_Vtbl>() / size_of::<*const ()>();
    const LIST_SLOTS: usize = size_of::<ID3D12GraphicsCommandList_Vtbl>() / size_of::<*const ()>();

    static DEVICE_VTBL: SyncVtbl<DEVICE_SLOTS> = SyncVtbl(const {
        let mut t = [mock_unexpected as *const (); DEVICE_SLOTS];
        t[0] = com_query::<KIND_DEVICE> as *const ();
        t[1] = com_add_ref as *const ();
        t[2] = com_release::<MockDevice> as *const ();
        t[offset_of!(ID3D12Device_Vtbl, CreateFence) / size_of::<*const ()>()] = no_clock_fence as *const ();
        t[offset_of!(ID3D12Device_Vtbl, GetDeviceRemovedReason) / size_of::<*const ()>()] = device_removed_reason as *const ();
        t
    });
    static QUEUE_VTBL: SyncVtbl<QUEUE_SLOTS> = SyncVtbl(const {
        let mut t = [mock_unexpected as *const (); QUEUE_SLOTS];
        t[0] = com_query::<KIND_QUEUE> as *const ();
        t[1] = com_add_ref as *const ();
        t[2] = com_release::<MockQueue> as *const ();
        t[offset_of!(ID3D12CommandQueue_Vtbl, ExecuteCommandLists) / size_of::<*const ()>()] = queue_execute as *const ();
        t[offset_of!(ID3D12CommandQueue_Vtbl, Signal) / size_of::<*const ()>()] = queue_signal as *const ();
        t[offset_of!(ID3D12CommandQueue_Vtbl, Wait) / size_of::<*const ()>()] = queue_wait as *const ();
        t
    });
    static FENCE_VTBL: SyncVtbl<FENCE_SLOTS> = SyncVtbl(const {
        let mut t = [mock_unexpected as *const (); FENCE_SLOTS];
        t[0] = com_query::<KIND_FENCE> as *const ();
        t[1] = com_add_ref as *const ();
        t[2] = com_release::<MockFence> as *const ();
        t[offset_of!(ID3D12Fence_Vtbl, GetCompletedValue) / size_of::<*const ()>()] = fence_completed as *const ();
        t[offset_of!(ID3D12Fence_Vtbl, SetEventOnCompletion) / size_of::<*const ()>()] = fence_set_event as *const ();
        t[offset_of!(ID3D12Fence_Vtbl, Signal) / size_of::<*const ()>()] = fence_signal as *const ();
        t
    });
    static LIST_VTBL: SyncVtbl<LIST_SLOTS> = SyncVtbl(const {
        let mut t = [mock_unexpected as *const (); LIST_SLOTS];
        t[0] = com_query::<KIND_LIST> as *const ();
        t[1] = com_add_ref as *const ();
        t[2] = com_release::<MockGraphicsList> as *const ();
        t
    });
    static NON_CMD_LIST_VTBL: SyncVtbl<LIST_SLOTS> = SyncVtbl(const {
        let mut t = [mock_unexpected as *const (); LIST_SLOTS];
        t[0] = com_query::<KIND_NON_CMD_LIST> as *const ();
        t[1] = com_add_ref as *const ();
        t[2] = com_release::<MockGraphicsList> as *const ();
        t
    });

    fn into_com<T, I: Interface>(vtbl: *const *const (), data: T) -> I {
        let raw = Box::into_raw(Box::new(MockCom {
            header: ComHeader { vtbl, refs: AtomicU32::new(1) },
            data,
        }));
        // SAFETY: `MockCom<T>` begins with vtable matching `I` and refcount 1.
        unsafe { I::from_raw(raw.cast()) }
    }

    pub(super) fn new_mock_fence(state: Option<&Arc<Mutex<QueueState>>>) -> ID3D12Fence {
        let fence: ID3D12Fence = into_com(
            FENCE_VTBL.0.as_ptr(),
            MockFenceData { completed: AtomicU64::new(0), waiters: Mutex::new(Vec::new()) },
        );
        if let Some(state) = state {
            state.lock().unwrap_or_else(|e| e.into_inner()).fences.push(fence.as_raw() as usize);
        }
        fence
    }

    pub(super) fn new_mock_graphics_list() -> ID3D12GraphicsCommandList {
        into_com(LIST_VTBL.0.as_ptr(), ())
    }

    pub(super) fn new_mock_non_command_list() -> ID3D12GraphicsCommandList {
        into_com(NON_CMD_LIST_VTBL.0.as_ptr(), ())
    }

    pub(super) struct MockHostGuard {
        host: ManuallyDrop<Box<Host>>,
        pub(super) device_state: Arc<DeviceState>,
        pub(super) graphics_state: Arc<Mutex<QueueState>>,
        pub(super) compute_state: Arc<Mutex<QueueState>>,
    }

    impl MockHostGuard {
        pub(super) fn new() -> Self {
            UNEXPECTED_CALLS.store(0, Ordering::SeqCst);
            let device_state: Arc<DeviceState> = Arc::default();
            let graphics_state: Arc<Mutex<QueueState>> = Arc::default();
            let compute_state: Arc<Mutex<QueueState>> = Arc::default();
            // SAFETY: plain auto-reset event creation.
            let event = unsafe { CreateEventW(None, false, false, None) }.expect("create host test event");
            let host = Box::new(Host {
                device: into_com(DEVICE_VTBL.0.as_ptr(), Arc::clone(&device_state)),
                queues: [
                    into_com(QUEUE_VTBL.0.as_ptr(), Arc::clone(&graphics_state)),
                    into_com(QUEUE_VTBL.0.as_ptr(), Arc::clone(&compute_state)),
                ],
                fences: [
                    new_mock_fence(Some(&graphics_state)),
                    new_mock_fence(Some(&compute_state)),
                ],
                submitted: Mutex::new([0; 2]),
                graphics_turn: GraphicsTurn::default(),
                graphics_queues: Err("mock has no Vulkan queue information".into()),
                signalled: [const { AtomicU64::new(0) }; 2],
                waited: Mutex::new([0; 2]),
                ordered: [const { AtomicU64::new(0) }; 2],
                sends_made: std::sync::atomic::AtomicBool::new(false),
                sends_at: AtomicU64::new(0),
                copy_queue: into_com::<Arc<Mutex<QueueState>>, _>(QUEUE_VTBL.0.as_ptr(), Arc::default()),
                copy_fence: new_mock_fence(None),
                copy_sent: AtomicU64::new(0),
                copy_waited: Mutex::new([0; 2]),
                tiles_fence: new_mock_fence(None),
                tiles_sent: AtomicU64::new(0),
                tiles_waited: AtomicU64::new(0),
                fg_fence: new_mock_fence(Some(&graphics_state)),
                fg_sent: AtomicU64::new(0),
                fg_waited: AtomicU64::new(0),
                fg_compute_turn: GraphicsTurn::default(),
                fg_pending: Mutex::new(Vec::new()),
                fg_pending_cv: Condvar::new(),
                event,
                rtv_size: 32,
                messages: None,
                presenter: Mutex::new(None),
                pix_queue_events: [Mutex::default(), Mutex::default()],
                adapter: None,
                nvidia_driver: false,
                uma: Some(false),
                cache_coherent_uma: false,
            });
            let submitted_ptr = (&raw const host.submitted) as usize;
            graphics_state.lock().unwrap_or_else(|e| e.into_inner()).submitted_ptr = submitted_ptr;
            compute_state.lock().unwrap_or_else(|e| e.into_inner()).submitted_ptr = submitted_ptr;
            Self { host: ManuallyDrop::new(host), device_state, graphics_state, compute_state }
        }

        pub(super) fn device_removed_queries(&self) -> usize {
            self.device_state.removed_queries.load(Ordering::SeqCst)
        }

        pub(super) fn set_device_removed_reason(&self, reason: HRESULT) {
            self.device_state.removed_reason.store(reason.0, Ordering::SeqCst);
        }

        pub(super) fn set_pause(&self, pause: Option<Arc<ExecutePause>>) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).pause = pause;
        }

        pub(super) fn set_graphics_wait_pause(&self, pause: Option<Arc<ExecutePause>>) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).wait_pause = pause;
        }

        pub(super) fn set_compute_wait_pause(&self, pause: Option<Arc<ExecutePause>>) {
            self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).wait_pause = pause;
        }

        pub(super) fn set_graphics_defer_signal(&self, defer: bool) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).defer_signal = defer;
        }

        pub(super) fn set_compute_defer_signal(&self, defer: bool) {
            self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).defer_signal = defer;
        }

        pub(super) fn set_fail_signal_fence(&self, fence: Option<usize>) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).fail_signal_fence = fence;
        }

        pub(super) fn set_fail_graphics_wait_fence(&self, fence: Option<usize>) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).fail_wait_fence = fence;
        }

        pub(super) fn take_ops(&self) -> Vec<QueueOp> {
            std::mem::take(&mut self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).ops)
        }

        pub(super) fn take_compute_ops(&self) -> Vec<QueueOp> {
            std::mem::take(&mut self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).ops)
        }

        pub(super) fn take_compute_waits(&self) -> Vec<(usize, u64)> {
            std::mem::take(&mut self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).waits)
        }

        pub(super) fn take_graphics_waits(&self) -> Vec<(usize, u64)> {
            std::mem::take(&mut self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).waits)
        }

        pub(super) fn take_graphics_wait_locks(&self) -> Vec<(usize, u64, bool)> {
            std::mem::take(&mut self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).wait_locks)
        }

        pub(super) fn take_compute_wait_locks(&self) -> Vec<(usize, u64, bool)> {
            std::mem::take(&mut self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).wait_locks)
        }

        pub(super) fn assert_no_unexpected_calls(&self) {
            assert_eq!(UNEXPECTED_CALLS.load(Ordering::SeqCst), 0, "unexpected D3D12 COM vtable call");
        }
    }

    impl Deref for MockHostGuard {
        type Target = Host;
        fn deref(&self) -> &Self::Target {
            &self.host
        }
    }

    impl Drop for MockHostGuard {
        fn drop(&mut self) {
            self.graphics_state.lock().unwrap_or_else(|e| e.into_inner()).submitted_ptr = 0;
            self.compute_state.lock().unwrap_or_else(|e| e.into_inner()).submitted_ptr = 0;
            let event = self.host.event;
            // SAFETY: `self.host` is dropped once here before closing `event`.
            unsafe {
                ManuallyDrop::drop(&mut self.host);
                let _ = CloseHandle(event);
            }
        }
    }
}

// Drive the same queue path without spawning a real-device relay.
fn send(host: &Host, list: &ID3D12GraphicsCommandList, caller: &ID3D12Fence) -> windows::core::Result<()> {
    host.send_frame(list.cast()?, caller, 1, true)
}

fn land_ready(host: &Host) -> usize {
    // SAFETY: the mock owns both fences through the query.
    let completed = host.fences.each_ref().map(|f| unsafe { f.GetCompletedValue() });
    let items = {
        let mut line = line();
        let fences: Vec<_> = line.line.iter().map(|item| match item {
            Late::Run(f) => Some((f.queue, f.fence)),
            _ => None,
        }).collect();
        let n = landable(&fences, completed);
        if n == 0 {
            return 0;
        }
        line.settling = true;
        line.line.drain(..n).collect::<Vec<_>>()
    };
    let n = items.len();
    host.relay_land(items, &mut None);
    n
}

#[test]
fn run_own_retires_during_and_after_execution_without_another_submit() {
    let _state = StateGuard::enter(10, 10);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_graphics_defer_signal(true);
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    let pause = mock_host::ExecutePause::new(list.as_raw() as usize);
    host.set_pause(Some(Arc::clone(&pause)));
    let during = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let thread = s.spawn(|| send(&host, &list, &caller));
        pause.wait_entered();
        let submitted_free = host.submitted.try_lock().is_ok();
        let reserved = host.graphics_turn.busy.try_lock().map(|busy| *busy).unwrap_or(false);
        retire(FlagOnDrop(Arc::clone(&during)));
        pause.allow_proceed();
        thread.join().unwrap().unwrap();
        pause.assert_released();
        assert!(submitted_free && reserved, "queue turn must not hold either mutex in Execute");
    });
    let after = Arc::new(AtomicBool::new(false));
    retire(FlagOnDrop(Arc::clone(&after)));
    assert_window_idle();
    assert_eq!(submissions(), (11, 10));
    assert!(try_enter_idle_retire_gate().is_none());
    assert_eq!(land_ready(&host), 0);
    assert!(!during.load(Ordering::SeqCst) && !after.load(Ordering::SeqCst));
    // SAFETY: complete the mock flight after both retirements.
    unsafe { host.fences[crate::queues::GRAPHICS].Signal(1) }.unwrap();
    assert_eq!(land_ready(&host), 1);
    assert_eq!(submissions(), (11, 11));
    assert!(wait_for_flag(&during) && wait_for_flag(&after));
    assert_eq!(retired_waiting(), 0);
    host.assert_no_unexpected_calls();
}

fn compute_flight(host: &Host) {
    let (submitted, sent) = host.submit(&[], true, false, crate::queues::COMPUTE, [0; 2]).unwrap();
    let flight = Flight {
        number: sent.number,
        queue: sent.queue,
        fence: sent.fence,
        lists: Vec::new(),
        order: Vec::new(),
        card: sent.card,
        back: sent.back,
        closed: sent.closed,
        backs: sent.backs,
        touch: sent.touch,
        layers: sent.layers,
        sent_at: sent.sent_at,
    };
    line().line.push(Late::Run(flight));
    drop(submitted);
}

#[test]
fn earlier_and_later_compute_cannot_bury_a_pending_graphics_flight() {
    let _state = StateGuard::enter(30, 30);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_graphics_defer_signal(true);
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    compute_flight(&host);
    send(&host, &list, &caller).unwrap();
    let after = Arc::new(AtomicBool::new(false));
    retire(FlagOnDrop(Arc::clone(&after)));
    compute_flight(&host);
    assert_eq!(host.take_compute_ops().len(), 2);
    assert_eq!(land_ready(&host), 1);
    assert_eq!(submissions(), (33, 31));
    assert!(!after.load(Ordering::SeqCst));
    assert_eq!(land_ready(&host), 0);
    // SAFETY: only the mock graphics fence is still pending.
    unsafe { host.fences[crate::queues::GRAPHICS].Signal(1) }.unwrap();
    assert_eq!(land_ready(&host), 2);
    assert_eq!(submissions(), (33, 33));
    assert!(wait_for_flag(&after));
    host.assert_no_unexpected_calls();
}

#[test]
fn run_own_registers_before_waiting_for_submission_order() {
    let _state = StateGuard::enter(40, 40);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    let held = host.submitted.lock().unwrap();
    let registered = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let observed = Arc::clone(&registered);
        let thread = s.spawn(|| {
            ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                slot.set(Some((GuardHookStage::AfterActivePush,
                    Box::new(move || observed.store(true, Ordering::SeqCst)))));
            });
            send(&host, &list, &caller)
        });
        let entered = wait_for_flag(&registered);
        let ops = host.take_ops();
        retire_release(1, FlagOnDrop(Arc::clone(&released)));
        drop(held);
        thread.join().unwrap().unwrap();
        assert!(entered && ops.is_empty());
    });
    assert!(!released.load(Ordering::SeqCst));
    assert_eq!(land_ready(&host), 1);
    assert!(wait_for_flag(&released));
    assert_window_idle();
}

#[test]
fn run_own_respects_idle_gate_and_an_aborting_guard() {
    let _state = StateGuard::enter(20, 20);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    let gate = try_enter_idle_retire_gate().unwrap();
    let blocked = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let observed = Arc::clone(&blocked);
        let thread = s.spawn(|| {
            ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                slot.set(Some((GuardHookStage::BlockedOnRetireGate,
                    Box::new(move || observed.store(true, Ordering::SeqCst)))));
            });
            send(&host, &list, &caller)
        });
        let entered = wait_for_flag(&blocked);
        let ops = host.take_ops();
        drop(gate);
        thread.join().unwrap().unwrap();
        assert!(entered && ops.is_empty());
    });
    let guard = enter_submit_guard();
    let flag = Arc::new(AtomicBool::new(false));
    retire(FlagOnDrop(Arc::clone(&flag)));
    drop(guard);
    assert!(!flag.load(Ordering::SeqCst));
    assert_eq!(land_ready(&host), 1);
    assert!(wait_for_flag(&flag));
    assert_window_idle();
}

#[test]
fn run_own_cast_failure_and_synchronous_timing_leave_no_flight() {
    let _state = StateGuard::enter(55, 55);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    assert!(host.run_own(&mock_host::new_mock_non_command_list(), &caller, 1).is_err());
    assert!(host.take_ops().is_empty());
    let list = mock_host::new_mock_graphics_list();
    host.send_frame(list.cast().unwrap(), &caller, 1, false).unwrap();
    assert!(line().line.is_empty());
    assert_eq!(submissions(), (55, 55));
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn run_own_caller_signal_failure_stops_before_allocator_reuse() {
    // Isolate the process-wide, write-once failure reporter.
    const CHILD: &str = "RUN_OWN_CALLER_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .status()
            .unwrap();
        // A distinct exit code also catches a filter that matched no tests.
        assert_eq!(status.code(), Some(42));
        return;
    }

    on_failure(|message| std::panic::panic_any(message.to_owned()));
    let _state = StateGuard::enter(60, 60);
    let host = mock_host::MockHostGuard::new();
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    host.set_graphics_defer_signal(true);
    host.set_fail_signal_fence(Some(caller.as_raw() as usize));
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        send(&host, &list, &caller)
    }))
    .expect_err("neither Ok nor Err may return to the allocator pool");
    assert!(failure.downcast_ref::<String>().unwrap().contains("caller fence signal failed after execution"));
    let graphics = crate::queues::GRAPHICS;
    assert_eq!(host.signalled[graphics].load(Ordering::Acquire), 1);
    // SAFETY: both mock fences are live and neither has completed.
    unsafe {
        assert_eq!(caller.GetCompletedValue(), 0);
        assert_eq!(host.fences[graphics].GetCompletedValue(), 0);
    }
    assert_window_idle();
    host.assert_no_unexpected_calls();
    std::process::exit(42);
}

#[test]
fn run_own_retries_host_mark_when_caller_fence_is_pending() {
    let _state = StateGuard::enter(80, 80);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    host.set_graphics_defer_signal(true);
    host.set_fail_signal_fence(Some(host.fences[crate::queues::GRAPHICS].as_raw() as usize));
    send(&host, &list, &caller).unwrap();
    assert_eq!(host.take_ops().len(), 4);
    assert_eq!(host.signalled[crate::queues::GRAPHICS].load(Ordering::Acquire), 1);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn late_compute_waits_for_fg_flight_while_execute_is_paused() {
    let _state = StateGuard::enter(20, 20);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_graphics_defer_signal(true);
    let list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    let pause = mock_host::ExecutePause::new(list.as_raw() as usize);
    host.set_pause(Some(Arc::clone(&pause)));
    std::thread::scope(|s| {
        let thread = s.spawn(|| send(&host, &list, &caller));
        pause.wait_entered();
        compute_flight(&host);
        let waits = host.take_compute_waits();
        pause.allow_proceed();
        thread.join().unwrap().unwrap();
        pause.assert_released();
        assert_eq!(
            waits,
            vec![(host.fences[crate::queues::GRAPHICS].as_raw() as usize, 1)],
            "late COMPUTE submitted while FG is paused in ExecuteCommandLists must wait on the FG graphics fence mark"
        );
    });
    // SAFETY: complete the mock graphics fence so relay_land drains both flights cleanly.
    unsafe { host.fences[crate::queues::GRAPHICS].Signal(1) }.unwrap();
    assert_eq!(land_ready(&host), 2);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn order_frame_generation_waits_for_pending_compute_and_skips_completed_or_waited() {
    let _state = StateGuard::enter(20, 20);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;

    host.signalled[crate::queues::COMPUTE].store(1, Ordering::Release);
    let order1 = host.order_frame_generation();
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
    assert_eq!(host.waited.lock().unwrap()[crate::queues::GRAPHICS], 1);
    drop(order1);

    // Repeating for the same signalled compute value must not add a second Wait.
    let order2 = host.order_frame_generation();
    assert!(host.take_graphics_waits().is_empty());
    drop(order2);

    // Already-completed compute work requires no queue Wait.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2) }.unwrap();
    host.signalled[crate::queues::COMPUTE].store(2, Ordering::Release);
    let order3 = host.order_frame_generation();
    assert!(host.take_graphics_waits().is_empty());
    drop(order3);
    host.assert_no_unexpected_calls();
}

#[test]
fn streamline_stage_and_retire_orders_graphics_and_waits_for_present_fence() {
    let _state = StateGuard::enter(30, 30);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let pool = crate::dlssfg::TestCopyPool::new();

    host.signalled[crate::queues::COMPUTE].store(1, Ordering::Release);
    let l1 = pool.acquire().unwrap();
    let mut pending_lease = None;
    let mut pending_order = None;
    crate::slfg::stage_tagged_lease_for_test(&host, &mut pending_lease, &mut pending_order, l1);
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);

    host.set_graphics_defer_signal(true);
    let sl_fence = mock_host::new_mock_fence(Some(&host.graphics_state));
    let staged = pending_lease.take().unwrap();
    let staged_ref = staged.clone();
    crate::slfg::retire_lease_on_host(&host, &sl_fence, 1, pending_order.take(), staged);
    // Drop the extra clone; only the GPU fence keeps slot 1 busy now.
    drop(staged_ref);

    let l2 = pool.acquire().unwrap();
    let l3 = pool.acquire().unwrap();
    assert!(!crate::dlssfg::same_test_pair(&l2, &l3));
    assert!(pool.acquire().is_none());

    // Signal failure in Streamline's post-Present retirement must poison slot 2.
    host.set_fail_signal_fence(Some(sl_fence.as_raw() as usize));
    crate::slfg::retire_lease_on_host(&host, &sl_fence, 2, None, l2);

    // Completing fence value 1 frees slot 1 (not poisoned slot 2).
    unsafe { sl_fence.Signal(1) }.unwrap();
    let reused = pool.acquire().unwrap();
    assert!(!crate::dlssfg::same_test_pair(&reused, &l3));
    assert!(pool.acquire().is_none());
    drop((reused, l3));
    host.assert_no_unexpected_calls();
}

#[test]
fn run_own_post_execute_signal_failure_poisons_copy_pair_in_child() {
    const CHILD: &str = "RUN_OWN_COPY_POISON_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(43));
        return;
    }

    on_failure(|message| std::panic::panic_any(message.to_owned()));
    let _state = StateGuard::enter(70, 70);
    let host = mock_host::MockHostGuard::new();
    let pool = crate::dlssfg::TestCopyPool::new();

    // Pre-execute error (non-command-list cast failure) leaves pair reusable.
    let mut l_pre = pool.acquire().unwrap();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));
    let bad_list = mock_host::new_mock_non_command_list();
    assert!(!crate::dlssfg::run_own_with_test_lease(&host, &bad_list, &caller, 1, &mut l_pre));
    drop(l_pre);
    let mut l_reused = pool.acquire().unwrap();

    // Post-ExecuteCommandLists Signal failure unwinds via host::fail and poisons pair.
    let list = mock_host::new_mock_graphics_list();
    host.set_graphics_defer_signal(true);
    host.set_fail_signal_fence(Some(caller.as_raw() as usize));
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::dlssfg::run_own_with_test_lease(&host, &list, &caller, 1, &mut l_reused);
    }));
    assert!(failed.is_err());
    let poisoned_ref = l_reused.clone();
    drop(l_reused);

    let l2 = pool.acquire().unwrap();
    let l3 = pool.acquire().unwrap();
    assert!(!crate::dlssfg::same_test_pair(&poisoned_ref, &l2));
    assert!(!crate::dlssfg::same_test_pair(&poisoned_ref, &l3));
    // All 3 slots occupied ([poisoned, l2, l3]) -> 4th must step aside.
    assert!(pool.acquire().is_none());
    drop((poisoned_ref, l2, l3));
    host.assert_no_unexpected_calls();
    std::process::exit(43);
}

#[test]
fn compute_between_early_fg_order_and_run_own_waits_for_fg_fence() {
    let _state = StateGuard::enter(90, 90);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;
    let graphics_fence_ptr = host.fences[crate::queues::GRAPHICS].as_raw() as usize;
    let fg_list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));

    // Prior compute submission must be waited on by frame generation.
    compute_flight(&host);

    let ordered = std::sync::Barrier::new(2);
    let proceed = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let fg_thread = s.spawn(|| {
            let order = host.order_frame_generation();
            ordered.wait();
            proceed.wait();
            host.run_own_ordered(&fg_list, &caller, 1, Some(order)).unwrap();
        });
        ordered.wait();
        assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
        host.set_graphics_defer_signal(true);

        // A concurrent compute submission arriving between early FG ordering
        // and `run_own_ordered` must not block on CPU and must wait for FG.
        compute_flight(&host);
        assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);
        // SAFETY: plain query of deferred mock FG fence.
        assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 0);

        proceed.wait();
        fg_thread.join().unwrap();
    });

    // While `fg_fence` remains deferred at 0, compute's queue wait still holds.
    // SAFETY: plain queries of deferred mock fences.
    unsafe {
        assert_eq!(host.fg_fence.GetCompletedValue(), 0);
        assert_eq!(host.fences[crate::queues::GRAPHICS].GetCompletedValue(), 0);
    }
    let ops = host.take_ops();
    let exec_pos = ops
        .iter()
        .position(|op| matches!(op, mock_host::QueueOp::Execute(lists, true, _, false) if lists.as_slice() == [fg_list.as_raw() as usize]))
        .expect("FG list execution recorded");
    let fg_pos = ops
        .iter()
        .position(|op| matches!(op, mock_host::QueueOp::Signal(f, 1, true, _, false) if *f == fg_fence_ptr))
        .expect("fg_fence signal recorded");
    assert!(exec_pos < fg_pos, "fg_fence signal must follow FG ExecuteCommandLists");
    let gfx_pos = ops
        .iter()
        .position(|op| matches!(op, mock_host::QueueOp::Signal(f, 1, false, _, false) if *f == graphics_fence_ptr))
        .expect("graphics fence signal recorded");
    assert!(fg_pos < gfx_pos, "graphics fence signal must follow fg_fence signal");

    // Complete FG and compute GPU fences and confirm all flights land cleanly.
    // SAFETY: only the mock fences remain pending.
    unsafe {
        host.fg_fence.Signal(1).unwrap();
        host.fences[crate::queues::GRAPHICS].Signal(1).unwrap();
        host.fences[crate::queues::COMPUTE].Signal(2).unwrap();
    }
    assert_eq!(land_ready(&host), 3);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn open_fg_order_caps_relay_and_serializes_post_fg_graphics_waits_and_drop() {
    let _state = StateGuard::enter(100, 100);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;
    let fg_list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));

    // Part 1: Dropping an unused reservation (e.g. failed list recording)
    // completes `fg_fence` cleanly so waiting compute work cannot stall.
    compute_flight(&host);
    let dropped_order = host.order_frame_generation();
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);
    drop(dropped_order);
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    // SAFETY: plain query of live mock fence.
    assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 1);
    host.take_ops();

    // Part 2: An open reservation caps `order_graphics_for_relay` at `floor`
    // and delays any `GRAPHICS.Wait(COMPUTE > floor)` until FG queues.
    let order = host.order_frame_generation();
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 2)]);
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 2)]);

    host.order_graphics_for_relay();
    assert!(host.take_graphics_waits().is_empty());

    let hook_entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let hook_flag = Arc::clone(&hook_entered);
    std::thread::scope(|s| {
        let graphics_waiter = s.spawn(|| {
            FG_WAIT_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    let (lock, cv) = &*hook_flag;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                })));
            });
            host.order(crate::queues::GRAPHICS, 3, crate::queues::WHY_SHARED);
        });

        let (lock, cv) = &*hook_entered;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut entered = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*entered {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for graphics waiter to block on open FG reservation");
            entered = cv.wait_timeout(entered, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(entered);
        assert!(host.take_graphics_waits().is_empty());

        host.run_own_ordered(&fg_list, &caller, 1, Some(order)).unwrap();
        graphics_waiter.join().unwrap();
    });

    let ops = host.take_ops();
    assert!(ops.iter().any(|op| matches!(op, mock_host::QueueOp::Signal(f, 2, true, _, false) if *f == fg_fence_ptr)));
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 3)]);

    // SAFETY: complete pending compute flights.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(3).unwrap(); }
    assert_eq!(land_ready(&host), 4);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn streamline_compute_between_stage_and_retire_waits_for_fg_fence() {
    let _state = StateGuard::enter(110, 110);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;
    let pool = crate::dlssfg::TestCopyPool::new();

    compute_flight(&host);
    let l1 = pool.acquire().unwrap();
    let mut pending_lease = None;
    let mut pending_order = None;
    crate::slfg::stage_tagged_lease_for_test(&host, &mut pending_lease, &mut pending_order, l1);
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);

    // Compute arriving while Streamline's Present has staged FG must wait on `fg_fence`.
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);
    // SAFETY: plain query of live mock fence.
    assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 0);

    host.set_graphics_defer_signal(true);
    let sl_fence = mock_host::new_mock_fence(Some(&host.graphics_state));
    let staged = pending_lease.take().unwrap();
    crate::slfg::retire_lease_on_host(&host, &sl_fence, 1, pending_order.take(), staged);
    // SAFETY: deferred signal leaves both fences at 0 until GPU completes Present.
    assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 0);
    assert!(pool.acquire().is_some());

    // SAFETY: complete deferred signals.
    unsafe {
        host.fg_fence.Signal(1).unwrap();
        sl_fence.Signal(1).unwrap();
        host.fences[crate::queues::COMPUTE].Signal(2).unwrap();
    }
    assert_eq!(land_ready(&host), 2);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

fn push_empty_flight(sent: Sent) {
    line().line.push(Late::Run(Flight {
        number: sent.number,
        queue: sent.queue,
        fence: sent.fence,
        lists: Vec::new(),
        order: Vec::new(),
        card: sent.card,
        back: sent.back,
        closed: sent.closed,
        backs: sent.backs,
        touch: sent.touch,
        layers: sent.layers,
        sent_at: sent.sent_at,
    }));
}

#[test]
fn slfg_before_present_drops_stale_order_before_reordering_with_compute() {
    let _state = StateGuard::enter(120, 120);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;
    let pool = crate::dlssfg::TestCopyPool::new();
    let sl_state = Mutex::new(crate::slfg::PendingSlot::default());

    // Frame 1 stages a tagged lease and open FG reservation (mark = 1, floor = 1).
    compute_flight(&host);
    let l1 = pool.acquire().unwrap();
    crate::slfg::before_present_restage_for_test(&host, &sl_state, l1);
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);

    // Compute submitted before `after_present` waits behind `fg_fence = 1`.
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);
    // SAFETY: plain query of deferred mock FG fence.
    assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 0);

    // Frame 2 arrives without frame 1 retiring: stale order must be dropped
    // outside `sl_state` before reordering behind compute 2.
    host.take_ops();
    let l2 = pool.acquire().unwrap();
    crate::slfg::before_present_restage_for_test(&host, &sl_state, l2);
    let ops = host.take_ops();
    assert!(ops.iter().any(|op| matches!(op, mock_host::QueueOp::Signal(f, 1, false, _, false) if *f == fg_fence_ptr)));
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 2)]);

    // Frame 1's stale pair was poisoned and cannot return to the 3-pair ring.
    let l3 = pool.acquire().unwrap();
    assert!(pool.acquire().is_none(), "poisoned frame-1 pair must remain excluded from the 3-pair ring");
    drop(l3);

    // Also verify `sl_state` and `host.submitted` are released while waiting on
    // another open FG reservation (`mark = 2`).
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 2)]);
    let other_sl_state = Mutex::new(crate::slfg::PendingSlot::default());
    let l_other = pool.acquire().unwrap();
    let hook_entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let hook_flag = Arc::clone(&hook_entered);
    std::thread::scope(|s| {
        let restager = s.spawn(|| {
            FG_WAIT_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    let (lock, cv) = &*hook_flag;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                })));
            });
            crate::slfg::before_present_restage_for_test(&host, &other_sl_state, l_other);
        });

        let (lock, cv) = &*hook_entered;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut entered = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*entered {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for restager to block on open FG reservation");
            entered = cv.wait_timeout(entered, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(entered);
        assert!(other_sl_state.try_lock().is_ok(), "sl_state mutex must not be held while ordering FG on host");
        assert!(host.submitted.try_lock().is_ok(), "host.submitted must not be held while waiting on FG");

        let sl_fence = mock_host::new_mock_fence(Some(&host.graphics_state));
        let (pending_lease, pending_order) = sl_state.lock().unwrap_or_else(|e| e.into_inner()).take();
        crate::slfg::retire_lease_on_host(&host, &sl_fence, 1, pending_order, pending_lease.unwrap());
        restager.join().unwrap();
    });

    let (other_lease, other_order) = other_sl_state.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(other_order);
    drop(other_lease);
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    // SAFETY: complete pending compute flights.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(3).unwrap(); }
    assert_eq!(land_ready(&host), 3);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn submit_does_not_hold_submitted_while_waiting_on_open_fg_order() {
    let _state = StateGuard::enter(130, 130);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;
    let fg_list = mock_host::new_mock_graphics_list();
    let caller = mock_host::new_mock_fence(Some(&host.graphics_state));

    compute_flight(&host);
    let order = host.order_frame_generation();
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);

    let hook_entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let hook_flag = Arc::clone(&hook_entered);
    std::thread::scope(|s| {
        let submitter = s.spawn(|| {
            FG_WAIT_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    let (lock, cv) = &*hook_flag;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                })));
            });
            let (submitted, sent) = host.submit(&[], true, false, crate::queues::GRAPHICS, [0, 2]).unwrap();
            push_empty_flight(sent);
            drop(submitted);
        });

        let (lock, cv) = &*hook_entered;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut entered = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*entered {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for submitter to block on open FG reservation");
            entered = cv.wait_timeout(entered, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(entered);
        assert!(host.submitted.try_lock().is_ok(), "host.submitted must not be held while waiting on open FG reservation");
        assert!(host.waited.try_lock().is_ok(), "host.waited must not be held while waiting on open FG reservation");
        assert!(host.take_graphics_waits().is_empty());

        host.run_own_ordered(&fg_list, &caller, 1, Some(order)).unwrap();
        submitter.join().unwrap();
    });

    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 2)]);
    // SAFETY: complete pending compute flights.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2).unwrap(); }
    assert_eq!(land_ready(&host), 4);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn same_thread_open_fg_order_clamps_graphics_wait_without_self_deadlock() {
    let _state = StateGuard::enter(140, 140);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;

    compute_flight(&host);
    let order = host.order_frame_generation();
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
    compute_flight(&host);
    assert_eq!(host.take_compute_waits(), vec![(fg_fence_ptr, 1)]);

    assert!(!host.order(crate::queues::GRAPHICS, 2, crate::queues::WHY_SHARED));
    let (submitted, sent) = host.submit(&[], true, false, crate::queues::GRAPHICS, [0, 2]).unwrap();
    push_empty_flight(sent);
    drop(submitted);
    assert!(
        host.take_graphics_waits().is_empty(),
        "same-thread submit must clamp to its own FG compute floor"
    );

    drop(order);
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert!(host.order(crate::queues::GRAPHICS, 2, crate::queues::WHY_SHARED));
    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 2)]);

    // SAFETY: complete pending compute flights.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2).unwrap(); }
    assert_eq!(land_ready(&host), 3);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn order_frame_generation_releases_submitted_before_graphics_wait() {
    let _state = StateGuard::enter(150, 150);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;

    compute_flight(&host);

    let pause = mock_host::ExecutePause::new(compute_fence);
    host.set_graphics_wait_pause(Some(Arc::clone(&pause)));

    let order = std::thread::scope(|s| {
        let fg_thread = s.spawn(|| host.order_frame_generation());
        pause.wait_entered();
        let compute_waits = match host.submitted.try_lock() {
            Ok(submitted) => {
                drop(submitted);
                let mut submitted = host.lock_submitted_clear_of_fg(crate::queues::COMPUTE);
                host.signal(&mut submitted, crate::queues::COMPUTE).unwrap();
                drop(submitted);
                Some(host.take_compute_wait_locks())
            }
            Err(_) => None,
        };
        pause.allow_proceed();
        let order = fg_thread.join().unwrap();
        pause.assert_released();
        let compute_waits = compute_waits.expect(
            "host.submitted must not be held during graphics Wait in order_frame_generation",
        );
        assert_eq!(
            compute_waits,
            vec![(fg_fence_ptr, 1, false)],
            "concurrent compute submitted during graphics Wait must wait behind published fg_fence mark without holding submitted"
        );
        order
    });

    assert_eq!(host.take_graphics_waits(), vec![(compute_fence, 1)]);
    assert_eq!(host.take_graphics_wait_locks(), vec![(compute_fence, 1, false)]);
    drop(order);
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // SAFETY: complete pending compute flight.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2).unwrap(); }
    assert_eq!(land_ready(&host), 1);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn order_frame_generation_retires_reservation_if_graphics_wait_unwinds_in_child() {
    const CHILD: &str = "ORDER_FG_WAIT_UNWIND_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(44));
        return;
    }

    on_failure(|message| std::panic::panic_any(message.to_owned()));
    let _state = StateGuard::enter(160, 160);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    let compute_fence = host.fences[crate::queues::COMPUTE].as_raw() as usize;

    compute_flight(&host);
    host.set_fail_graphics_wait_fence(Some(compute_fence));
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = host.order_frame_generation();
    }));
    let err = failed.expect_err("failing graphics queue Wait must unwind through order_frame_generation");
    assert!(err.downcast_ref::<String>().unwrap().contains("host queue could not be told to wait"));

    assert!(host.submitted.try_lock().is_ok(), "submitted lock must already be dropped before Host::order unwinds");
    assert!(
        !matches!(host.waited.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
        "waited lock must be released during unwind"
    );
    assert!(
        host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "FrameGenOrder drop on unwind must retire fg_pending entry"
    );
    // SAFETY: plain query of live mock fence.
    assert_eq!(unsafe { host.fg_fence.GetCompletedValue() }, 1);

    // SAFETY: complete pending compute flight.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(1).unwrap(); }
    assert_eq!(land_ready(&host), 1);
    assert_window_idle();
    host.assert_no_unexpected_calls();
    std::process::exit(44);
}

fn with_open_foreign_fg_order(host: &Host, body: impl FnOnce()) {
    let ordered = std::sync::Barrier::new(2);
    let release = (Mutex::new(false), std::sync::Condvar::new());
    struct NotifyOnDrop<'a>(&'a (Mutex<bool>, std::sync::Condvar));
    impl Drop for NotifyOnDrop<'_> {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.0.1.notify_all();
        }
    }

    std::thread::scope(|s| {
        let fg_thread = s.spawn(|| {
            let order = host.order_frame_generation();
            ordered.wait();
            let mut done = release.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                done = release.1.wait(done).unwrap_or_else(|e| e.into_inner());
            }
            drop(order);
        });
        let _notify = NotifyOnDrop(&release);
        ordered.wait();
        body();
        drop(_notify);
        fg_thread.join().unwrap();
    });
}

#[test]
fn wait_for_pending_fg_treats_device_removed_fence_sentinel_as_removal() {
    let _state = StateGuard::enter(170, 170);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);

    compute_flight(&host);

    with_open_foreign_fg_order(&host, || {
        compute_flight(&host);
        // Simulate D3D12 device removal where GetCompletedValue returns u64::MAX.
        // SAFETY: plain signal on mock compute fence.
        unsafe { host.fences[crate::queues::COMPUTE].Signal(u64::MAX).unwrap(); }
        let queries_before = host.device_removed_queries();
        assert_eq!(host.wait_for_pending_fg(2), None);
        assert!(
            host.device_removed_queries() > queries_before,
            "u64::MAX fence sentinel must reach GetDeviceRemovedReason instead of short-circuiting as completed"
        );
        assert!(!host.has_blocking_fg_for(2));
    });

    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(land_ready(&host), 2);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn pending_fg_fence_classifier_handles_sentinel_pending_and_completed() {
    assert!(!fence_reached(u64::MAX, 0));
    assert!(!fence_reached(u64::MAX, 2));
    assert!(!fence_reached(u64::MAX, u64::MAX));
    assert!(!fence_reached(1, 2));
    assert!(fence_reached(2, 2));
    assert!(fence_reached(5, 2));

    let mut probed = false;
    assert_eq!(
        classify_pending_fg_fence(u64::MAX, 2, || {
            probed = true;
            Ok(())
        }),
        PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED)
    );
    assert!(probed, "u64::MAX sentinel must probe GetDeviceRemovedReason");

    assert_eq!(
        classify_pending_fg_fence(u64::MAX, 2, || Err(DXGI_ERROR_DEVICE_HUNG.into())),
        PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_HUNG)
    );
    assert_eq!(
        classify_pending_fg_fence(u64::MAX, u64::MAX, || Ok(())),
        PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED)
    );
    assert_eq!(
        classify_pending_fg_fence(1, 2, || Ok(())),
        PendingFgFence::Pending
    );
    assert_eq!(
        classify_pending_fg_fence(1, 2, || Err(DXGI_ERROR_DEVICE_RESET.into())),
        PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_RESET)
    );
    assert_eq!(
        classify_pending_fg_fence(2, 2, || panic!("completed fence must not query device removal")),
        PendingFgFence::Completed
    );

    // Exercise non-sentinel device removal through MockHostGuard as well.
    let _state = StateGuard::enter(180, 180);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);
    compute_flight(&host);

    with_open_foreign_fg_order(&host, || {
        compute_flight(&host);
        assert!(host.has_blocking_fg_for(2), "below-target fence 0 < 2 with healthy device must block");
        host.set_device_removed_reason(DXGI_ERROR_DEVICE_HUNG);
        assert_eq!(
            host.pending_fg_fence_state(2),
            PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_HUNG)
        );
        assert!(!host.has_blocking_fg_for(2));
        assert_eq!(host.wait_for_pending_fg(2), None);
    });

    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    host.set_device_removed_reason(windows::Win32::Foundation::S_OK);
    // SAFETY: complete pending compute flights.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2).unwrap(); }
    assert_eq!(land_ready(&host), 2);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}

#[test]
fn wait_for_pending_fg_unlocks_fg_pending_during_fence_query_and_catches_mid_query_retire() {
    let _state = StateGuard::enter(190, 190);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();

    // Case 1: `fg_pending` must be unlocked during `fence_state`, and if `finish_pending_fg`
    // retires the reservation while unlocked, re-evaluation exits immediately with no missed wakeup.
    host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).push((1, 0));
    let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_count = Arc::clone(&hook_calls);
    FG_WAIT_HOOK.with(|slot| {
        slot.set(Some(Box::new(move || {
            hook_count.fetch_add(1, Ordering::SeqCst);
        })));
    });
    let mut queries = 0usize;
    let floor = host.wait_for_pending_fg_with(1, |effective| {
        queries += 1;
        assert_eq!(effective, 1);
        assert!(
            host.fg_pending.try_lock().is_ok(),
            "fg_pending must be unlocked while querying pending FG fence/device state"
        );
        host.finish_pending_fg(1);
        PendingFgFence::Pending
    });
    assert_eq!(floor, None);
    assert_eq!(queries, 1);
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "re-checking fg_pending after unlocked query must catch mid-query retirement without sleeping"
    );
    FG_WAIT_HOOK.with(|slot| {
        slot.set(None);
    });

    // Case 2: When still blocked after re-check, `wait_timeout` wakes promptly on `finish_pending_fg`.
    host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).push((2, 0));
    let hook_entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let hook_flag = Arc::clone(&hook_entered);
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            FG_WAIT_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    let (lock, cv) = &*hook_flag;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                })));
            });
            host.wait_for_pending_fg_with(1, |effective| {
                assert_eq!(effective, 1);
                assert!(
                    host.fg_pending.try_lock().is_ok(),
                    "fg_pending must stay unlocked during fence queries"
                );
                PendingFgFence::Pending
            })
        });

        let (lock, cv) = &*hook_entered;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut entered = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*entered {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for wait_for_pending_fg hook");
            entered = cv.wait_timeout(entered, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(entered);
        host.finish_pending_fg(2);
        assert_eq!(waiter.join().unwrap(), None);
    });
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    host.assert_no_unexpected_calls();
}

#[test]
fn lock_submitted_clear_of_fg_releases_submitted_around_compute_fg_wait_and_retries_on_bump() {
    let _state = StateGuard::enter(200, 200);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;

    // Part 1: `submitted` is unlocked during both `GetCompletedValue` and `queues[COMPUTE].Wait`.
    host.fg_sent.store(1, Ordering::Release);
    let mut poll_unlocked = Vec::new();
    let mut wait_unlocked = Vec::new();
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::COMPUTE,
        || {
            host.ensure_compute_behind_fg_with(
                || {
                    poll_unlocked.push(host.submitted.try_lock().is_ok());
                    0
                },
                |target| {
                    wait_unlocked.push(host.submitted.try_lock().is_ok());
                    assert_eq!(target, 1);
                    // SAFETY: live mock queue and fence.
                    unsafe { host.queues[crate::queues::COMPUTE].Wait(&host.fg_fence, target) }.unwrap();
                },
            );
        },
        |compute| {
            host.wait_for_pending_fg(compute);
        },
        |effective| host.pending_fg_fence_state(effective),
    );
    drop(submitted);
    assert_eq!(poll_unlocked, vec![true, true]);
    assert_eq!(wait_unlocked, vec![true]);
    assert_eq!(host.fg_waited.load(Ordering::Acquire), 1);
    assert_eq!(host.take_compute_wait_locks(), vec![(fg_fence_ptr, 1, false)]);

    // Part 2: Concurrent `fg_sent` bump between unlock and `submitted.lock()` forces a retry.
    let ensure_calls = std::sync::atomic::AtomicUsize::new(0);
    let mut wait_targets = Vec::new();
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::COMPUTE,
        || {
            ensure_calls.fetch_add(1, Ordering::SeqCst);
            host.ensure_compute_behind_fg_with(
                || 0,
                |target| {
                    assert!(host.submitted.try_lock().is_ok());
                    wait_targets.push(target);
                    // SAFETY: live mock queue and fence.
                    unsafe { host.queues[crate::queues::COMPUTE].Wait(&host.fg_fence, target) }.unwrap();
                },
            );
        },
        |_| {
            if ensure_calls.load(Ordering::SeqCst) == 1 {
                // Simulate `order_frame_generation` publishing mark 2 before `submitted.lock()`.
                host.fg_sent.store(2, Ordering::Release);
            }
        },
        |effective| host.pending_fg_fence_state(effective),
    );
    drop(submitted);
    assert_eq!(
        ensure_calls.load(Ordering::SeqCst),
        2,
        "concurrent fg_sent bump must trigger retry before granting submitted"
    );
    assert_eq!(wait_targets, vec![2]);
    assert_eq!(host.fg_waited.load(Ordering::Acquire), 2);
    assert_eq!(host.take_compute_wait_locks(), vec![(fg_fence_ptr, 2, false)]);
    host.assert_no_unexpected_calls();
}

#[test]
fn concurrent_compute_threads_serialize_fg_compute_turn_and_issue_wait_once() {
    let _state = StateGuard::enter(210, 210);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    let fg_fence_ptr = host.fg_fence.as_raw() as usize;

    host.fg_sent.store(1, Ordering::Release);
    let pause = mock_host::ExecutePause::new(fg_fence_ptr);
    host.set_compute_wait_pause(Some(Arc::clone(&pause)));

    let c2_polled = Arc::new(AtomicBool::new(false));
    let c2_locked = Arc::new(AtomicBool::new(false));

    std::thread::scope(|s| {
        let c1 = s.spawn(|| {
            let mut submitted = host.lock_submitted_clear_of_fg(crate::queues::COMPUTE);
            host.signal(&mut submitted, crate::queues::COMPUTE).unwrap();
            drop(submitted);
        });

        pause.wait_entered();
        assert!(
            host.submitted.try_lock().is_ok(),
            "host.submitted must remain unlocked while compute waits on fg_fence"
        );
        // A graphics submission must not block behind `fg_compute_turn` while compute waits.
        let gfx_submitted = host.lock_submitted_clear_of_fg(crate::queues::GRAPHICS);
        drop(gfx_submitted);

        let c2 = s.spawn(|| {
            let mut submitted = host.lock_submitted_for_fg_with(
                crate::queues::COMPUTE,
                || {
                    host.ensure_compute_behind_fg_with(
                        || {
                            c2_polled.store(true, Ordering::SeqCst);
                            // SAFETY: live mock fence.
                            unsafe { host.fg_fence.GetCompletedValue() }
                        },
                        |target| {
                            // SAFETY: live mock queue and fence.
                            unsafe { host.queues[crate::queues::COMPUTE].Wait(&host.fg_fence, target) }.unwrap();
                        },
                    );
                },
                |compute| {
                    host.wait_for_pending_fg(compute);
                },
                |effective| host.pending_fg_fence_state(effective),
            );
            c2_locked.store(true, Ordering::SeqCst);
            host.signal(&mut submitted, crate::queues::COMPUTE).unwrap();
            drop(submitted);
        });

        assert!(wait_for_flag(&c2_polled));
        assert!(
            *host.fg_compute_turn.busy.lock().unwrap_or_else(|e| e.into_inner()),
            "fg_compute_turn must remain held by thread 1 during Wait"
        );
        assert!(
            !c2_locked.load(Ordering::SeqCst),
            "second compute thread must serialize on fg_compute_turn before acquiring submitted"
        );

        pause.allow_proceed();
        c1.join().unwrap();
        c2.join().unwrap();
        pause.assert_released();
    });

    assert_eq!(host.fg_waited.load(Ordering::Acquire), 1);
    assert_eq!(
        host.take_compute_wait_locks(),
        vec![(fg_fence_ptr, 1, false)],
        "concurrent compute threads must issue Wait(&fg_fence, 1) once without holding submitted"
    );
    assert_eq!(host.take_compute_ops().len(), 2);
    host.assert_no_unexpected_calls();
}

#[test]
fn lock_submitted_clear_of_fg_unlocks_submitted_during_recheck_query_and_revalidates() {
    let _state = StateGuard::enter(220, 220);
    let _line = LineGuard::enter();
    let host = mock_host::MockHostGuard::new();
    host.set_compute_defer_signal(true);

    compute_flight(&host);

    // Part 1: A foreign reservation appearing before `submitted` unlocks `submitted`
    // around the recheck fence query; injecting another foreign reservation in that
    // unlocked gap forces a retry even when the first query returned `Completed`, and
    // still-listed reservations on the retry exit cleanly without looping.
    let wait_calls = std::sync::atomic::AtomicUsize::new(0);
    let recheck_calls = std::sync::atomic::AtomicUsize::new(0);
    let mut recheck_targets = Vec::new();
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::GRAPHICS,
        || {},
        |compute| {
            assert_eq!(compute, 1);
            if wait_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).push((1, 0));
            }
        },
        |effective| {
            let call = recheck_calls.fetch_add(1, Ordering::SeqCst);
            assert!(call < 4, "still-listed reservation must not trigger infinite recheck loop");
            assert!(
                host.submitted.try_lock().is_ok(),
                "host.submitted must be unlocked during recheck fence query"
            );
            recheck_targets.push(effective);
            if call == 0 {
                std::thread::scope(|s| {
                    s.spawn(|| {
                        let _guard = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
                        host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).push((2, 0));
                    })
                    .join()
                    .unwrap();
                });
            }
            PendingFgFence::Completed
        },
    );
    drop(submitted);
    assert_eq!(
        wait_calls.load(Ordering::SeqCst),
        2,
        "mid-recheck foreign reservation must force retry"
    );
    assert_eq!(
        recheck_calls.load(Ordering::SeqCst),
        2,
        "still-listed reservations must exit on Completed without looping"
    );
    assert_eq!(recheck_targets, vec![1, 1]);

    // Part 2: A concurrent compute signal in the unlocked recheck gap forces a retry
    // against the updated compute value, and `DeviceRemoved` exits cleanly with
    // reservations still listed.
    let wait_calls = std::sync::atomic::AtomicUsize::new(0);
    let recheck_calls = std::sync::atomic::AtomicUsize::new(0);
    let mut recheck_targets = Vec::new();
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::GRAPHICS,
        || {},
        |_| {
            wait_calls.fetch_add(1, Ordering::SeqCst);
        },
        |effective| {
            let call = recheck_calls.fetch_add(1, Ordering::SeqCst);
            assert!(call < 4, "still-listed reservation must not trigger infinite DeviceRemoved recheck loop");
            assert!(
                host.submitted.try_lock().is_ok(),
                "host.submitted must be unlocked during recheck fence query"
            );
            recheck_targets.push(effective);
            if call == 0 {
                let mut s = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
                host.signal(&mut s, crate::queues::COMPUTE).unwrap();
                PendingFgFence::Completed
            } else {
                PendingFgFence::DeviceRemoved(DXGI_ERROR_DEVICE_HUNG)
            }
        },
    );
    drop(submitted);
    assert_eq!(
        wait_calls.load(Ordering::SeqCst),
        2,
        "mid-recheck compute signal must force retry"
    );
    assert_eq!(
        recheck_calls.load(Ordering::SeqCst),
        2,
        "still-listed reservations must exit on DeviceRemoved without looping"
    );
    assert_eq!(recheck_targets, vec![1, 2]);

    // Part 3: For `COMPUTE`, a concurrent `fg_sent` bump during the unlocked recheck
    // gap forces a retry through `ensure_compute_fg` before granting `submitted`.
    let ensure_calls = std::sync::atomic::AtomicUsize::new(0);
    let recheck_calls = std::sync::atomic::AtomicUsize::new(0);
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::COMPUTE,
        || {
            ensure_calls.fetch_add(1, Ordering::SeqCst);
            let sent = host.fg_sent.load(Ordering::Acquire);
            host.fg_waited.store(sent, Ordering::Release);
        },
        |_| {},
        |effective| {
            let call = recheck_calls.fetch_add(1, Ordering::SeqCst);
            assert!(call < 4, "COMPUTE recheck must not loop infinitely");
            assert_eq!(effective, 2);
            assert!(
                host.submitted.try_lock().is_ok(),
                "host.submitted must be unlocked during COMPUTE recheck fence query"
            );
            if call == 0 {
                host.fg_sent.store(1, Ordering::Release);
            }
            PendingFgFence::Completed
        },
    );
    drop(submitted);
    assert_eq!(ensure_calls.load(Ordering::SeqCst), 2);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 2);
    assert_eq!(host.fg_waited.load(Ordering::Acquire), 1);

    // Part 4: `Pending` retries through `wait_pending_fg` and succeeds once retired.
    let recheck_calls = std::sync::atomic::AtomicUsize::new(0);
    let submitted = host.lock_submitted_for_fg_with(
        crate::queues::GRAPHICS,
        || {},
        |_| {},
        |effective| {
            let call = recheck_calls.fetch_add(1, Ordering::SeqCst);
            assert!(call < 4, "Pending recheck must not loop infinitely");
            assert_eq!(effective, 2);
            assert!(
                host.submitted.try_lock().is_ok(),
                "host.submitted must be unlocked during Pending recheck fence query"
            );
            host.finish_pending_fg(1);
            host.finish_pending_fg(2);
            PendingFgFence::Pending
        },
    );
    drop(submitted);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 1);
    assert!(host.fg_pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // SAFETY: complete pending compute flight.
    unsafe { host.fences[crate::queues::COMPUTE].Signal(2).unwrap(); }
    assert_eq!(land_ready(&host), 1);
    assert_window_idle();
    host.assert_no_unexpected_calls();
}
