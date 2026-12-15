//! The title's take of a frame batch context, kept from breaking on an empty
//! pool (issue #2989).
//!
//! Each parallel batch of the title's job graph takes a context from a fixed
//! pool (three on the Series S profile). The take pops the pool's lock-free
//! free list and, when the list reads empty, jumps to an `int3`
//! (`0x80000003`, fatal without a debugger): the console's timing never gets
//! there. The runs that reached it so far are under Proton, with fsync and
//! ntsync both off, so no Wine-specific mechanism is named as the cause and
//! the handler is installed wherever the image's code matches the table.
//! The pool is at capacity most seconds of play, and a batch begun in a hitch
//! finds it empty while the contexts held come back within a few milliseconds.
//!
//! The handler here catches that one breakpoint: the take's own test reached
//! it (its address, the free list's empty index in `eax`, and `rsi` as the
//! take sets it before that test), not the take's other jump to the same
//! `int3`. It waits for a context to come back, 1 ms at a time for at most
//! [`WAIT_MOST`], and resumes the take at its test, which reloads the pool and
//! its head. The title's `lock cmpxchg` then decides which take gets the
//! context, so two takes waiting at once cannot both have it. When no context
//! comes back within [`WAIT_MOST`], the breakpoint goes on as it did.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{EXCEPTION_BREAKPOINT, GetLastError, NTSTATUS, SetLastError};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS, PVECTORED_EXCEPTION_HANDLER,
};

/// How long a take that found the pool empty waits for a context. In play
/// one comes back within a few milliseconds; a context not back by
/// then is not coming, and the breakpoint goes on.
pub const WAIT_MOST: Duration = Duration::from_secs(5);

/// Where the take breaks and how to send it back, as addresses in the
/// mapped image (`larp_game::hooks::FrameBatchTake`).
#[derive(Debug, Clone, Copy)]
pub struct EmptyTake {
    /// The pointer to the pool, and in the pool its free list's head.
    pub pool: usize,
    pub free_head: usize,
    pub free_index: u64,
    pub free_none: u64,
    /// The `int3`, the take's test to resume at, and `rsi` on the way from
    /// that test.
    pub breaks: usize,
    pub retest: usize,
    pub empty_rsi: u64,
}

impl EmptyTake {
    /// Whether a breakpoint at `at` with these registers is the empty
    /// pool's: the head's index in `eax`, `rsi` still the test's.
    ///
    /// The title compares all of `eax` with the empty index; this, and
    /// [`EmptyTake::free`], look only at the index bits (`free_index`). That
    /// is looser on purpose and cannot go wrong: at the `int3` the title's
    /// own `je` has already proved the equality (and `rsi` rules out the
    /// take's other jump there), and while waiting a misread can only cost a
    /// wait, never a wrong take, because the take resumes at its own test and
    /// the title's `lock cmpxchg` decides which take gets a context.
    fn is_empty_take(&self, at: usize, rax: u64, rsi: u64) -> bool {
        // Reported at the int3 or just past it.
        (at == self.breaks || at == self.breaks + 1)
            && rax & self.free_index == self.free_none
            && rsi == self.empty_rsi
    }

    /// Whether the pool's free list holds a context.
    ///
    /// # Safety
    /// `pool` is an aligned (8-byte) readable pointer to the pool's pointer,
    /// holding the pool or null, and a non-null pool is readable at
    /// `free_head` (an aligned u64). The pointer slot is read anew on every
    /// call, as an atomic word with Acquire ordering, so a pool another
    /// thread published is followed with the pool's own writes already
    /// visible; the title makes it once and keeps it.
    unsafe fn free(&self) -> bool {
        // SAFETY: as the contract. The slot is read atomically because the
        // title may publish the pool from another thread, and a plain read of
        // that slot would be a data race. Acquire pairs with the publishing
        // store (and with the head's `lock cmpxchg`), ordering prior writes
        // before the resume.
        unsafe {
            let pool = (*(self.pool as *const AtomicUsize)).load(Ordering::Acquire);
            if pool == 0 {
                return false;
            }
            let Some(head) = pool.checked_add(self.free_head) else {
                return false;
            };
            // SAFETY: as the contract; the head is inside the pool the title
            // keeps committed.
            (*(head as *const AtomicU64)).load(Ordering::Acquire) & self.free_index
                != self.free_none
        }
    }
}

/// Waits while `free` says no context is free, 1 ms at a time, for at most
/// `most`. Returns how long it waited and whether one came back.
fn wait_for_free(free: impl Fn() -> bool, most: Duration) -> (Duration, bool) {
    let start = Instant::now();
    loop {
        if free() {
            return (start.elapsed(), true);
        }
        let waited = start.elapsed();
        if waited >= most {
            return (waited, false);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The take the handler acts for: set before the handler is registered (so
/// the handler never sees half an install), and taken back when the
/// registration fails, so that a later install can try again. Null: none.
static TAKE: AtomicPtr<EmptyTake> = AtomicPtr::new(null_mut());
/// Takes sent back so far, and the longest wait (µs).
static CAUGHT: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);

/// Whether the `n`th take caught (from 1) is logged: the first few, then
/// one in a hundred.
fn said(n: u64) -> bool {
    n <= 8 || n.is_multiple_of(100)
}

unsafe extern "system" fn on_break(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: passed on as the system gave it.
    unsafe { on_break_within(info, WAIT_MOST) }
}

/// The calling thread's last error, put back when the guard is dropped.
///
/// The handler's wait and its log lines run between any two of the title's
/// instructions, and either can set a last error: a failed write in a log sink,
/// or a tracing subscriber's own I/O. The title resumes with whatever the
/// handler leaves in `TEB->LastErrorValue`, so the guard restores the value when
/// the handler returns — after every log line, not before them.
struct LastErrorOnExit(u32);

impl Drop for LastErrorOnExit {
    fn drop(&mut self) {
        // SAFETY: restoring the value read when the guard was made, on the
        // thread that made it: the guard is made and dropped on one thread.
        unsafe { SetLastError(self.0) };
    }
}

/// [`on_break`], waiting at most `most`.
///
/// # Safety
/// `info` is an exception being dispatched, as a handler is given it.
unsafe fn on_break_within(info: *mut EXCEPTION_POINTERS, most: Duration) -> i32 {
    // SAFETY: the system passes the exception being dispatched. The record
    // comes first: an exception that is not a breakpoint never reads the
    // context, the take or the pool.
    let record = unsafe { &*(*info).ExceptionRecord };
    if record.ExceptionCode != EXCEPTION_BREAKPOINT as NTSTATUS {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let take = TAKE.load(Ordering::Acquire);
    if take.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: a take stored in TAKE is never freed while a handler is
    // registered (`install_with` frees it only when the registration failed).
    let take = unsafe { &*take };
    // SAFETY: the system gives the context of the thread that raised the
    // exception being dispatched.
    let context = unsafe { &mut *(*info).ContextRecord };
    if !take.is_empty_take(record.ExceptionAddress as usize, context.Rax, context.Rsi) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: the pool's pointer is in the image and the pool object stays
    // committed (`install`'s contract).
    //
    // The wait and the log lines run between any two of the title's
    // instructions, so the thread's last error is put back as it was (as in
    // `tls_watch.rs`): sleep and tracing must not clobber `TEB->LastErrorValue`.
    // The guard drops when this function returns, which is after the log lines
    // below — a subscriber that writes a file can set a last error while
    // emitting, and the title resumes with the value left then.
    // SAFETY: plain reads and writes of the calling thread's own value.
    let _last_error = unsafe { LastErrorOnExit(GetLastError()) };
    let (waited, came_back) = wait_for_free(|| unsafe { take.free() }, most);
    // The batch's kind is still in r8 (the take's third argument).
    let kind = context.R8 as u32;
    if !came_back {
        tracing::error!(
            "frame batch pool: a take (kind {kind:#x}) found it empty and no context came back in {} ms; \
             the title breaks (#2989)",
            most.as_millis()
        );
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let us = waited.as_micros() as u64;
    let longest = LONGEST_US.fetch_max(us, Ordering::Relaxed).max(us);
    let n = CAUGHT.fetch_add(1, Ordering::Relaxed) + 1;
    if said(n) {
        tracing::info!(
            "frame batch pool: a take (kind {kind:#x}) found it empty; a context came back after {} ms and the take \
             goes on, where the title would break (#2989; {n} so far, the longest wait {} ms)",
            waited.as_millis(),
            longest / 1000
        );
    }
    context.Rip = take.retest as u64;
    EXCEPTION_CONTINUE_EXECUTION
}

/// What [`install`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// The handler is registered.
    Done,
    /// A handler was registered before; nothing changed.
    AlreadyInstalled,
    /// The system did not register the handler: the take still breaks on an
    /// empty pool. A later install may try again.
    RegistrationFailed,
}

/// Puts the handler in, once.
///
/// # Safety
/// `take` is for the mapped image: `pool` its pointer to the pool, which
/// once made stays committed, `breaks` the take's `int3` and `retest` its
/// test of the head, from which to the `int3` only `rcx` and `rax` change.
pub unsafe fn install(take: EmptyTake) -> Install {
    install_with(take, |handler| {
        // Ahead of the crash report's handler, which reports this breakpoint
        // as a first-chance exception.
        // SAFETY: the handler reads the record and the pool, and changes the
        // context only of the one breakpoint it knows.
        unsafe { AddVectoredExceptionHandler(1, handler) }
    })
}

/// [`install`] with the registration passed in: `register` registers the
/// handler it is given and returns the system's cookie, null on failure.
///
/// Serialized: the take is published before the system registers the handler,
/// and a registration that fails takes it back. Without the lock, a second
/// install can see the first's speculative pointer and report
/// `AlreadyInstalled` while the first clears `TAKE`, leaving no handler
/// registered at all. The exception path never takes this lock, so a break
/// stays lock-free.
static INSTALL_LOCK: Mutex<()> = Mutex::new(());

fn install_with(
    take: EmptyTake,
    register: impl FnOnce(PVECTORED_EXCEPTION_HANDLER) -> *mut c_void,
) -> Install {
    // A lock poisoned by an earlier install that panicked still holds valid
    // state, so it is taken rather than ending this install.
    let _guard = INSTALL_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fresh = Box::into_raw(Box::new(take));
    if TAKE
        .compare_exchange(null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // SAFETY: ours, never stored.
        drop(unsafe { Box::from_raw(fresh) });
        return Install::AlreadyInstalled;
    }
    if register(Some(on_break)).is_null() {
        // No handler was registered, so nothing can be reading it.
        TAKE.store(null_mut(), Ordering::Release);
        // SAFETY: ours, and no longer stored.
        drop(unsafe { Box::from_raw(fresh) });
        return Install::RegistrationFailed;
    }
    Install::Done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lock the tests of the process-wide `TAKE` share: Rust runs tests
    /// in parallel threads, and these ones both start from an empty global.
    /// Resetting it leaks the take rather than freeing it, so a handler an
    /// earlier test registered cannot read a freed box.
    static TEST_TAKE_LOCK: Mutex<()> = Mutex::new(());

    fn serial_take() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_TAKE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        TAKE.store(null_mut(), Ordering::Release);
        guard
    }

    const AT: usize = 0x1_408F_67E7;
    const EMPTY_RSI: u64 = 0xFFFF_FFFF_0000_0000;

    fn take(pool: usize) -> EmptyTake {
        EmptyTake {
            pool,
            free_head: 0x20,
            free_index: 0x1_FFFF,
            free_none: 0x1_FFFE,
            breaks: AT,
            retest: 0x1_408F_6607,
            empty_rsi: EMPTY_RSI,
        }
    }

    #[test]
    fn only_the_empty_pools_breakpoint_is_caught() {
        let t = take(0);
        // The registers of the breakpoint in #2989's runs: an ABA tag above
        // the empty index.
        let rax = 0x513B_0000_0000 | 0x1_FFFE;
        assert!(t.is_empty_take(AT, rax, EMPTY_RSI));
        assert!(
            t.is_empty_take(AT + 1, rax, EMPTY_RSI),
            "reported just past the int3"
        );
        assert!(
            !t.is_empty_take(AT, 0x513B_0000_0002, EMPTY_RSI),
            "a head with a free context"
        );
        assert!(
            !t.is_empty_take(AT, rax, 0),
            "the no-storage jump: a context was already taken"
        );
        assert!(!t.is_empty_take(AT + 2, rax, EMPTY_RSI), "another int3");
        assert!(
            !t.is_empty_take(0x1_4000_1000, rax, EMPTY_RSI),
            "a breakpoint elsewhere"
        );
    }

    #[test]
    fn the_free_list_is_read_as_the_title_keeps_it() {
        // A pool object with its head at +0x20, and the image's pointer to it.
        let mut pool = [0u64; 8];
        let pointer = pool.as_mut_ptr() as usize;
        let t = take(std::ptr::addr_of!(pointer) as usize);
        // SAFETY: index four is inside the live, aligned eight-word pool.
        let head = |value: u64| unsafe { (pointer as *mut u64).add(4).write_volatile(value) };
        head(0x7_0000_0000 | 0x1_FFFE);
        // SAFETY: pointer and pool are live, with an aligned head at +0x20.
        assert!(!unsafe { t.free() }, "empty, whatever the tag");
        head(0x7_0000_0000 | 0x2);
        // SAFETY: pointer and pool are live, with an aligned head at +0x20.
        assert!(unsafe { t.free() }, "context 2 free");
        let none = 0usize;
        // SAFETY: none is a live pointer slot containing the null sentinel.
        assert!(
            !unsafe { take(std::ptr::addr_of!(none) as usize).free() },
            "no pool made yet"
        );
    }

    #[test]
    fn a_free_context_is_taken_without_a_wait() {
        let looks = std::cell::Cell::new(0);
        let (_, came_back) = wait_for_free(
            || {
                looks.set(looks.get() + 1);
                true
            },
            WAIT_MOST,
        );
        assert!(came_back);
        assert_eq!(looks.get(), 1);
    }

    #[test]
    fn a_take_waits_until_a_context_comes_back() {
        let looks = std::cell::Cell::new(0);
        let (waited, came_back) = wait_for_free(
            || {
                looks.set(looks.get() + 1);
                looks.get() >= 4
            },
            WAIT_MOST,
        );
        assert!(came_back);
        assert_eq!(looks.get(), 4, "back at the fourth look");
        assert!(
            waited >= Duration::from_millis(3),
            "a millisecond between looks: {waited:?}"
        );
    }

    #[test]
    fn a_take_no_context_comes_back_for_breaks_after_the_most() {
        let most = Duration::from_millis(20);
        let (waited, came_back) = wait_for_free(|| false, most);
        assert!(!came_back);
        assert!(waited >= most, "{waited:?}");
    }

    /// A last error nothing in these tests would set by accident: the handler
    /// must leave exactly this behind, whatever its wait or its log lines did.
    const SEEDED_LAST_ERROR: u32 = 0x7A_11_E0;
    /// The value the subscriber below sets instead, so a restore that ran
    /// before the log lines shows up as this instead of the seed.
    const CLOBBERED_LAST_ERROR: u32 = 0xC0_BA_5E;

    /// A subscriber that sets the thread's last error on every event it sees.
    /// It stands in for larp's real one, whose sink writes a file and can set a
    /// last error while emitting: only an event that changes
    /// `TEB->LastErrorValue` can tell a restore made after the log lines from
    /// one made before them. `tracing` alone is enough — a subscriber is a
    /// trait, not a crate.
    struct ClobberingSubscriber;

    impl tracing::Subscriber for ClobberingSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, _event: &tracing::Event<'_>) {
            // SAFETY: this thread's own last error, as a log sink writing a
            // file would set it.
            unsafe { SetLastError(CLOBBERED_LAST_ERROR) };
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// `on_break` with a fabricated exception: what it returns, the `rip`
    /// it leaves, and the thread's last error it leaves — what the title
    /// resumes with.
    fn break_with(code: NTSTATUS, at: usize, rax: u64, rsi: u64) -> (i32, u64, u32) {
        break_within(code, at, rax, rsi, WAIT_MOST)
    }

    /// [`break_with`], waiting at most `most`. The thread's last error is
    /// seeded to [`SEEDED_LAST_ERROR`] and [`ClobberingSubscriber`] is the
    /// default for the call, so a handler that restored before logging would
    /// leave [`CLOBBERED_LAST_ERROR`] instead of the seed.
    fn break_within(
        code: NTSTATUS,
        at: usize,
        rax: u64,
        rsi: u64,
        most: Duration,
    ) -> (i32, u64, u32) {
        use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};
        // SAFETY: plain data; zero is a valid value for every field used.
        let (mut record, mut context): (EXCEPTION_RECORD, CONTEXT) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        record.ExceptionCode = code;
        record.ExceptionAddress = at as *mut c_void;
        context.Rax = rax;
        context.Rsi = rsi;
        context.Rip = at as u64;
        let mut info = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut context,
        };
        // SAFETY: seeding this thread's own last error, on this thread only.
        unsafe { SetLastError(SEEDED_LAST_ERROR) };
        let subscriber = tracing::subscriber::set_default(ClobberingSubscriber);
        // SAFETY: the record and context live across the call.
        let returned = unsafe { on_break_within(&mut info, most) };
        // Read before the subscriber is put back: this is the value the title
        // sees the moment the handler returns, not what a later log line did.
        // SAFETY: plain read of this thread's own value.
        let left = unsafe { GetLastError() };
        drop(subscriber);
        (returned, context.Rip, left)
    }

    /// The registration and the handler, in one test: both use the one
    /// global the handler reads. Held under a lock and started from a fresh
    /// global, because Rust runs tests in parallel threads and `TAKE` is
    /// process-wide (`docs/agents/testing.md`).
    #[test]
    fn a_failed_registration_installs_nothing_and_the_handler_resumes_only_the_empty_take() {
        let _serial = serial_take();
        // The log lines are rate-limited by `CAUGHT`, and only these two tests
        // ever raise it (both hold `TEST_TAKE_LOCK`). Starting at 0 means this
        // test's own catches log, so the last-error check on a resumed take
        // means something rather than only on the timeout path, which always
        // logs.
        CAUGHT.store(0, Ordering::Relaxed);
        // A pool whose free list holds context 2, and the image's pointer to it.
        let pool: &'static [AtomicU64; 8] = Box::leak(Box::default());
        pool[4].store(0x7_0000_0000 | 0x2, Ordering::Release);
        let pointer: &'static usize = Box::leak(Box::new(pool.as_ptr() as usize));
        let t = take(pointer as *const usize as usize);
        let empty = 0x513B_0000_0000 | 0x1_FFFE;
        let bp = EXCEPTION_BREAKPOINT as NTSTATUS;

        // The system refuses: not installed, the handler does nothing, and a
        // later install may try again.
        assert_eq!(install_with(t, |_| null_mut()), Install::RegistrationFailed);
        assert!(
            TAKE.load(Ordering::Acquire).is_null(),
            "a failed registration keeps no take"
        );
        assert_eq!(
            break_with(bp, AT, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_SEARCH, AT as u64, SEEDED_LAST_ERROR)
        );

        let mut registered = None;
        assert_eq!(
            install_with(t, |handler| {
                registered = handler;
                std::ptr::dangling_mut::<c_void>()
            }),
            Install::Done
        );
        assert_eq!(
            registered.map(|handler| handler as *const c_void),
            Some(on_break as *const c_void),
            "the handler itself is what is registered"
        );

        // Already in place: nothing is registered a second time. Passing a
        // closure that counts its calls is what proves the check runs before
        // the registration, not after it.
        let mut again = 0;
        assert_eq!(
            install_with(t, |_handler| {
                again += 1;
                std::ptr::dangling_mut::<c_void>()
            }),
            Install::AlreadyInstalled
        );
        assert_eq!(again, 0, "an install already in place registers nothing");

        // Anything but the empty take: the search goes on, rip unchanged, and
        // the seeded last error is still what the thread holds — the handler
        // returns before it waits or logs on these paths, so it changes nothing.
        let other = windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION as NTSTATUS;
        assert_eq!(
            break_with(other, AT, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_SEARCH, AT as u64, SEEDED_LAST_ERROR)
        );
        assert_eq!(
            break_with(bp, AT + 2, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_SEARCH, (AT + 2) as u64, SEEDED_LAST_ERROR)
        );
        assert_eq!(
            break_with(bp, AT, 0x513B_0000_0002, EMPTY_RSI),
            (EXCEPTION_CONTINUE_SEARCH, AT as u64, SEEDED_LAST_ERROR)
        );
        assert_eq!(
            break_with(bp, AT, empty, 0),
            (EXCEPTION_CONTINUE_SEARCH, AT as u64, SEEDED_LAST_ERROR)
        );

        // The empty take with a context free again: resumed at its test.
        assert_eq!(
            break_with(bp, AT, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_EXECUTION, t.retest as u64, SEEDED_LAST_ERROR)
        );
        assert_eq!(
            break_with(bp, AT + 1, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_EXECUTION, t.retest as u64, SEEDED_LAST_ERROR)
        );

        // The pool empty until another thread gives a context back while the
        // handler waits: not resumed before that, and resumed after.
        pool[4].store(empty, Ordering::Release);
        let given_back = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                given_back.store(true, Ordering::Release);
                pool[4].store(0x513C_0000_0000 | 0x1, Ordering::Release);
            });
            assert_eq!(
                break_with(bp, AT, empty, EMPTY_RSI),
                (EXCEPTION_CONTINUE_EXECUTION, t.retest as u64, SEEDED_LAST_ERROR)
            );
            assert!(
                given_back.load(Ordering::Acquire),
                "resumed before a context was back"
            );
        });

        // No context comes back in time: the breakpoint goes on to the
        // title's own end, rip unchanged. The third element is the seeded last
        // error, put back after the `no context came back` line the handler
        // writes here — a restore made before it would leave the subscriber's
        // value instead.
        pool[4].store(empty, Ordering::Release);
        let caught = CAUGHT.load(Ordering::Relaxed);
        assert_eq!(
            break_within(bp, AT, empty, EMPTY_RSI, Duration::from_millis(20)),
            (EXCEPTION_CONTINUE_SEARCH, AT as u64, SEEDED_LAST_ERROR)
        );
        assert_eq!(
            CAUGHT.load(Ordering::Relaxed),
            caught,
            "a take that breaks is not counted as caught"
        );
    }

    /// Installs at once must not leave no handler in place: the take is
    /// published before the registration and taken back when a registration
    /// fails, so an unserialized install can report `AlreadyInstalled` on
    /// another's speculative pointer while that one clears the take.
    #[test]
    fn installs_at_once_register_exactly_one_handler() {
        let _serial = serial_take();
        // A pool whose free list holds context 2, and the image's pointer to it.
        let pool: &'static [AtomicU64; 8] = Box::leak(Box::default());
        pool[4].store(0x7_0000_0000 | 0x2, Ordering::Release);
        let pointer: &'static usize = Box::leak(Box::new(pool.as_ptr() as usize));
        let t = take(pointer as *const usize as usize);
        let registered = std::sync::Arc::new(AtomicUsize::new(0));
        let done = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let registered = registered.clone();
                let done = done.clone();
                std::thread::spawn(move || {
                    let got = install_with(t, |handler| {
                        assert_eq!(
                            handler.map(|h| h as *const c_void),
                            Some(on_break as *const c_void),
                            "what is registered is this module's handler"
                        );
                        registered.fetch_add(1, Ordering::Relaxed);
                        std::ptr::dangling_mut::<c_void>()
                    });
                    if got == Install::Done {
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    got
                })
            })
            .collect();
        let results: Vec<Install> = threads
            .into_iter()
            .map(|thread| thread.join().expect("install threads do not panic"))
            .collect();

        assert_eq!(registered.load(Ordering::Relaxed), 1, "one handler registered");
        assert_eq!(done.load(Ordering::Relaxed), 1, "one install reports Done");
        assert_eq!(
            results
                .iter()
                .filter(|got| *got == &Install::AlreadyInstalled)
                .count(),
            5,
            "the rest find the install already in place"
        );
        assert!(
            !TAKE.load(Ordering::Acquire).is_null(),
            "a take is in place after the racing installs"
        );

        // And the handler that is registered does resume the empty take.
        let empty = 0x513B_0000_0000 | 0x1_FFFE;
        assert_eq!(
            break_with(EXCEPTION_BREAKPOINT as NTSTATUS, AT, empty, EMPTY_RSI),
            (EXCEPTION_CONTINUE_EXECUTION, t.retest as u64, SEEDED_LAST_ERROR)
        );
    }

    #[test]
    fn the_first_takes_are_logged_then_one_in_a_hundred() {
        let logged: Vec<u64> = (1..=300).filter(|&n| said(n)).collect();
        assert_eq!(logged, [1, 2, 3, 4, 5, 6, 7, 8, 100, 200, 300]);
    }
}
