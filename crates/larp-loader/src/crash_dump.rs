//! A memory dump of the process when an exception nobody handles is about
//! to end it, next to the crash log, so a crash can be studied in a
//! debugger (WinDbg, Visual Studio) and not from its registers alone.
//!
//! `LARP_CRASH_DUMP`:
//! - unset or `small` (the default): threads and their stacks, the memory
//!   their registers and stacks point at, the modules' data sections (the
//!   title's globals among them) and the address space's layout. About
//!   250 MB on 1.0.2.1 in the world.
//! - `full`: all of the process's memory, as large as the process (often
//!   over 10 GB).
//! - `0`: none.
//!
//! The dump is written from outside the process. `MiniDumpWriteDump`
//! called on its own process stops the other threads while it reads them,
//! and it needs locks of the process (the loader's, the process heap's) as
//! it goes: when one of the stopped threads held one, the dump never ended,
//! nothing was resumed, and the faulting thread's bounded wait could not
//! end it either, as that thread was stopped too (a crash at the title's
//! streaming check left the game frozen for minutes with a 0-byte
//! `.dmp.part`). Microsoft's documentation of the function says to call it
//! from another process wherever possible for that reason. So:
//!
//! - A thread of its own, `larp-crash-dump`, is made when the crash log is
//!   set up ([`prepare`]) and parked until a crash wakes it, along with
//!   what the helper needs that can be known then (this program's path,
//!   the folder). At crash time the faulting thread only copies the
//!   exception, wakes it and waits a bounded time ([`Kind::fault_wait_ms`]):
//!   it starts no thread, allocates nothing and takes no lock it can wait on.
//! - That thread starts the helper, this same program with a subcommand
//!   (`larp crash-dump kind=… pid=… thread=… pointers=… out=…`, see
//!   [`crash_dump_helper`]), with no handles inherited, and waits for it a
//!   bounded time. The helper opens the crashed process, reads the
//!   exception through the faulting thread's own pointers (which stay
//!   valid while that thread waits) and writes the dump. Nothing of ours
//!   is stopped while the helper starts, so a lock another thread holds is
//!   let go; while the dump is written all of our threads may be stopped,
//!   and the helper needs none of our locks.
//! - The helper serves only another instance of this same program (by its
//!   full path), never this process or any other program's.
//! - The helper gives up after [`Kind::wait_ms`] and then ends the crashed
//!   process itself, with the exception's code: if it was the one keeping
//!   our threads stopped, none of them could end it.
//!
//! The dump is written as `….dmp.part` and named `….dmp` only once the helper
//! ended saying it is whole ([`settle`]), so a process ended while writing
//! (the title's watchdog, during a long `full` dump) leaves no cut-off file
//! that looks like a dump. The newest [`KEEP`] completed dumps are kept.
//! Interrupted writes can leave parts behind. Then the faulting thread goes
//! on to the title's filter and the system's end of the process, as it did
//! before.
//!
//! The dump is written inside the process, by the parked thread, as before
//! this was moved out, when `LARP_CRASH_DUMP_INSIDE=1` asks for it, under
//! Wine (its `MiniDumpWriteDump` of another process is not known to work
//! there), or when the helper cannot be started. That way keeps the risk
//! described above: a dump that never ends can hang the process.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_TIMEOUT, GetLastError, HANDLE, WAIT_OBJECT_0,
};

use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD, MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE, MiniDumpWithDataSegs,
    MiniDumpWithFullMemory, MiniDumpWithFullMemoryInfo, MiniDumpWithHandleData,
    MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules,
    MiniDumpWriteDump, ReadProcessMemory,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
    GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
    PROCESS_NAME_WIN32, PROCESS_TERMINATE, PROCESS_VM_READ, QueryFullProcessImageNameW, STARTUPINFOW, SetEvent, TerminateProcess, WaitForSingleObject,
};

/// Dumps kept in the folder; the oldest beyond these are deleted.
const KEEP: usize = 3;
/// The file names' start, to find our dumps among other files.
const PREFIX: &str = "crash-";
/// A dump being written, until it is whole.
const PART: &str = ".part";
/// The dump thread's stack.
const STACK: usize = 1 << 20;
/// The helper's subcommand (`apps/larp`'s `crash-dump`).
const SUBCOMMAND: &str = "crash-dump";
/// How much longer than the helper's own limit the dump thread waits for
/// the helper, and the faulting thread for the dump thread: each gives the
/// one it waits for time to end on its own first.
const HELPER_SLACK_MS: u32 = 30 * 1000;
const FAULT_SLACK_MS: u32 = 60 * 1000;

/// What `LARP_CRASH_DUMP` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Off,
    Small,
    Full,
}

impl Kind {
    /// From the variable's value; anything unknown is the default.
    pub(crate) fn parse(value: Option<&str>) -> Kind {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("0" | "off" | "none") => Kind::Off,
            Some("full") => Kind::Full,
            _ => Kind::Small,
        }
    }

    /// How long a dump may take: a `small` one took seconds on a real
    /// crash, a `full` one of a large process minutes; a lock the crash left
    /// held is never freed, so neither waits forever. The helper's limit.
    fn wait_ms(self) -> u32 {
        match self {
            Kind::Full => 20 * 60 * 1000,
            _ => 2 * 60 * 1000,
        }
    }

    /// How long the faulting thread waits for the dump thread.
    fn fault_wait_ms(self) -> u32 {
        self.wait_ms() + FAULT_SLACK_MS
    }

    /// The word the helper's command line gives it in.
    fn word(self) -> &'static str {
        match self {
            Kind::Full => "full",
            _ => "small",
        }
    }

    fn from_env() -> Kind {
        Kind::parse(std::env::var("LARP_CRASH_DUMP").ok().as_deref())
    }

    fn flags(self) -> MINIDUMP_TYPE {
        let common = MiniDumpWithThreadInfo
            | MiniDumpWithUnloadedModules
            | MiniDumpWithHandleData
            | MiniDumpWithFullMemoryInfo;
        match self {
            Kind::Full => common | MiniDumpWithFullMemory,
            _ => common | MiniDumpWithDataSegs | MiniDumpWithIndirectlyReferencedMemory,
        }
    }
}

/// A Win32 event, auto-reset; never closed (it lives for the process).
#[derive(Clone, Copy)]
struct Event(HANDLE);
// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Event, String> {
        // SAFETY: no name, no security attributes: a fresh unnamed event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(format!("CreateEventW: {}", std::io::Error::last_os_error()));
        }
        Ok(Event(handle))
    }

    fn set(self) {
        // SAFETY: our own live event.
        unsafe { SetEvent(self.0) };
    }

    /// Whether it was set within `ms`.
    fn wait(self, ms: u32) -> bool {
        // SAFETY: as above.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

/// The filter may return before the worker runs. Keep only the primary
/// exception and fixed-size context, never pointers into the filter's stack;
/// the address of the system's pointers is kept as a number, for the helper,
/// which reads it only while the faulting thread waits.
#[derive(Default)]
struct Snapshot {
    thread: u32,
    present: bool,
    /// The faulting thread's `EXCEPTION_POINTERS`, or 0.
    pointers: usize,
    record: EXCEPTION_RECORD,
    context: CONTEXT,
}

// SAFETY: the chain is detached before publication. ExceptionAddress is
// diagnostic data only. No raw pointer is dereferenced across threads.
unsafe impl Send for Snapshot {}

/// How the dump thread starts the helper: what is known before a crash.
struct Helper {
    /// The program, NUL-terminated (`lpApplicationName`).
    program: Vec<u16>,
    /// The command line up to the subcommand: the quoted program (and, in
    /// the tests, the test harness's words).
    lead: String,
}

impl Helper {
    /// This program, unless `LARP_CRASH_DUMP_INSIDE=1` or Wine keeps the
    /// dump inside the process (see the module's documentation).
    fn choose() -> Option<Helper> {
        if larp_core::switch::on("LARP_CRASH_DUMP_INSIDE") || larp_core::wine::on_wine() {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let mut lead = String::new();
        quote(exe.to_str()?, &mut lead);
        Some(Helper::new(&exe, lead))
    }

    fn new(program: &Path, lead: String) -> Helper {
        use std::os::windows::ffi::OsStrExt;
        Helper { program: program.as_os_str().encode_wide().chain([0]).collect(), lead }
    }

    /// Has the helper write the dump of the exception at `pointers` (an
    /// address in this process, or 0) on thread `thread` into `folder` and
    /// waits for it a bounded time. The outer error: the helper did not
    /// start (the dump is then written in this process).
    fn dump(&self, folder: &Path, kind: Kind, thread: u32, pointers: usize) -> Result<Result<(PathBuf, u64), String>, String> {
        // SAFETY: no arguments.
        let pid = unsafe { GetCurrentProcessId() };
        let (path, part) = names(folder, now(), pid);
        let out = part.to_str().ok_or("the dump folder's path is not Unicode")?;
        let line = command_line(&self.lead, kind, pid, thread, pointers, out);
        let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
        // SAFETY: plain data, for which all zeros is a value.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        // SAFETY: as above.
        let mut started: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated program and a writable NUL-terminated
        // command line; no handle is inherited, the environment and the
        // folder are this process's.
        let ok = unsafe {
            CreateProcessW(
                self.program.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut started,
            )
        } != 0;
        if !ok {
            return Err(format!("CreateProcessW: {}", std::io::Error::last_os_error()));
        }
        let waited = kind.wait_ms() + HELPER_SLACK_MS;
        // SAFETY: the handles CreateProcessW gave, each closed once.
        let exit = unsafe {
            CloseHandle(started.hThread);
            let mut code = 0;
            let exit = (WaitForSingleObject(started.hProcess, waited) == WAIT_OBJECT_0
                && GetExitCodeProcess(started.hProcess, &mut code) != 0)
                .then_some(code);
            CloseHandle(started.hProcess);
            exit
        };
        let size = std::fs::metadata(&part).ok().map(|m| m.len());
        Ok(match settle(exit, size, waited / 1000) {
            Settle::Rename(size) => std::fs::rename(&part, &path)
                .map_err(|e| format!("{} to {}: {e}", part.display(), path.display()))
                .map(|()| {
                    prune(folder, KEEP);
                    (path, size)
                }),
            Settle::Remove(why) => {
                let _ = std::fs::remove_file(&part);
                Err(why)
            }
            Settle::Leave(why) => Err(why),
        })
    }
}

/// What becomes of the helper's `.part` once it was waited for.
#[derive(Debug, PartialEq, Eq)]
enum Settle {
    /// Whole: named `.dmp` (its size).
    Rename(u64),
    /// Not whole: deleted, and why.
    Remove(String),
    /// The helper is still writing it: left alone, and why.
    Leave(String),
}

/// The `.part` is a dump only when the helper ended saying so (exit code
/// 0) and left a file with something in it. `exit`: the helper's exit code,
/// or `None` if it had not ended within `waited_s`; `size`: the part's
/// size, if there is one.
fn settle(exit: Option<u32>, size: Option<u64>, waited_s: u32) -> Settle {
    match (exit, size) {
        (None, _) => Settle::Leave(format!(
            "the dump was not written within {waited_s} s; its helper was left to finish if it can"
        )),
        (Some(0), Some(size)) if size > 0 => Settle::Rename(size),
        (Some(0), _) => Settle::Remove("the dump's helper ended without a file".into()),
        (Some(code), _) => Settle::Remove(format!(
            "the dump's helper failed: {} ({code:#x})",
            std::io::Error::from_raw_os_error(code as i32)
        )),
    }
}

/// `arg` as one word of a Windows command line (the rules programs built
/// with Microsoft's C runtime, and Rust's, split by), appended to `out`.
fn quote(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        let doubled = if c == '"' { 2 * backslashes + 1 } else { backslashes };
        out.extend(std::iter::repeat_n('\\', doubled));
        out.push(c);
        backslashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', 2 * backslashes));
    out.push('"');
}

/// The helper's command line: `lead`, the subcommand, and its words.
fn command_line(lead: &str, kind: Kind, pid: u32, thread: u32, pointers: usize, out: &str) -> String {
    let mut line = format!(
        "{lead} {SUBCOMMAND} kind={} pid={pid} thread={thread} pointers={pointers:#x} ",
        kind.word()
    );
    quote(&format!("out={out}"), &mut line);
    line
}

/// What the helper is asked to do.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    kind: Kind,
    pid: u32,
    thread: u32,
    /// The crashed process's `EXCEPTION_POINTERS`, or 0.
    pointers: usize,
    out: PathBuf,
}

/// The helper's words (after the subcommand), as [`command_line`] writes them.
fn parse_request(words: &[OsString]) -> Result<Request, String> {
    let (mut kind, mut pid, mut thread, mut pointers, mut out) = (None, None, None, None, None);
    for word in words {
        let word = word.to_str().ok_or_else(|| format!("{word:?} is not Unicode"))?;
        let (key, value) = word.split_once('=').ok_or_else(|| format!("{word:?} is not key=value"))?;
        let bad = |e: std::num::ParseIntError| format!("{word:?}: {e}");
        match key {
            "kind" => {
                kind = Some(match value {
                    "small" => Kind::Small,
                    "full" => Kind::Full,
                    _ => return Err(format!("{word:?}: small or full")),
                })
            }
            "pid" => pid = Some(value.parse::<u32>().map_err(bad)?),
            "thread" => thread = Some(value.parse::<u32>().map_err(bad)?),
            "pointers" => {
                let hex = value.strip_prefix("0x").ok_or_else(|| format!("{word:?}: not 0x…"))?;
                pointers = Some(usize::from_str_radix(hex, 16).map_err(bad)?);
            }
            // The file is created or emptied: only ever one of ours.
            "out" if value.ends_with(&format!(".dmp{PART}")) => out = Some(PathBuf::from(value)),
            _ => return Err(format!("{word:?} is not asked for")),
        }
    }
    let missing = |what: &str| format!("no {what}=");
    Ok(Request {
        kind: kind.ok_or_else(|| missing("kind"))?,
        pid: pid.ok_or_else(|| missing("pid"))?,
        thread: thread.ok_or_else(|| missing("thread"))?,
        pointers: pointers.ok_or_else(|| missing("pointers"))?,
        out: out.ok_or_else(|| missing("out"))?,
    })
}

/// `larp crash-dump …` (hidden): writes the dump a crashed larp process
/// asked for ([`command_line`]'s words, after the subcommand). The exit
/// code is 0 for a whole dump, else the Windows error (an `HRESULT` for
/// `MiniDumpWriteDump`'s own failures). Loads nothing of the game.
pub fn crash_dump_helper(words: &[OsString]) -> i32 {
    match parse_request(words) {
        // SAFETY: a request as the crashed process wrote it.
        Ok(request) => unsafe { dump_process(&request) as i32 },
        Err(why) => {
            eprintln!("larp {SUBCOMMAND}: {why}");
            ERROR_INVALID_PARAMETER as i32
        }
    }
}

/// A process handle, to end the crashed process from the helper's deadline.
struct Owned(HANDLE);
// SAFETY: a process handle may be used from any thread.
unsafe impl Send for Owned {}

/// Writes the dump `request` asks for from this, another, process; 0 or
/// the Windows error.
///
/// # Safety
/// `request.pointers` is 0 or the address of the exception's pointers in
/// the process `request.pid` (they are read from there, not here).
unsafe fn dump_process(request: &Request) -> u32 {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: no arguments.
    if request.pid == unsafe { GetCurrentProcessId() } {
        return ERROR_ACCESS_DENIED;
    }
    // SAFETY: plain calls; a null handle is checked.
    let process = unsafe {
        OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_DUP_HANDLE, 0, request.pid)
    };
    if process.is_null() {
        return last_error();
    }
    // Only another instance of this program is served: the helper reads
    // and may end the process it is given, which must not be just any.
    // SAFETY: `process` has PROCESS_QUERY_INFORMATION.
    let theirs = unsafe { image_path(process) };
    let ours = std::env::current_exe().ok();
    if !same_program(theirs.as_deref(), ours.as_deref()) {
        // SAFETY: our handle, closed once.
        unsafe { CloseHandle(process) };
        return ERROR_ACCESS_DENIED;
    }
    // The deadline: past it, the crashed process is ended, with its
    // exception's code (the end it was on its way to), and so is this one.
    // Its threads may be stopped by the dump that is not ending.
    // SAFETY: as above; a null handle is never used to end anything.
    let stop = Owned(unsafe { OpenProcess(PROCESS_TERMINATE, 0, request.pid) });
    // SAFETY: `process` may read the crashed process's memory.
    let code = unsafe { exception_code(process, request.pointers) }.unwrap_or(ERROR_TIMEOUT);
    let Ok(done) = Event::new() else { return last_error() };
    let limit = request.kind.wait_ms();
    std::thread::spawn(move || {
        let stop = stop;
        if !done.wait(limit) {
            // SAFETY: our own handle, or null (skipped); then this process.
            unsafe {
                if !stop.0.is_null() {
                    TerminateProcess(stop.0, code);
                }
                TerminateProcess(GetCurrentProcess(), ERROR_TIMEOUT);
            }
        }
    });
    let file = match std::fs::File::create(&request.out) {
        Ok(file) => file,
        Err(e) => return e.raw_os_error().map_or(1, |e| e as u32),
    };
    let exception = MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: request.thread,
        ExceptionPointers: request.pointers as *mut EXCEPTION_POINTERS,
        // The pointers are the crashed process's, read from there.
        ClientPointers: 1,
    };
    // SAFETY: a handle with the access the function asks for, an open
    // file, and the exception's pointers in the dumped process, which the
    // caller vouches for.
    let ok = unsafe {
        MiniDumpWriteDump(
            process,
            request.pid,
            file.as_raw_handle(),
            request.kind.flags(),
            if request.pointers == 0 { std::ptr::null() } else { &exception },
            std::ptr::null(),
            std::ptr::null(),
        )
    } != 0;
    let error = last_error();
    done.set();
    drop(file);
    // SAFETY: our handle, closed once.
    unsafe { CloseHandle(process) };
    if ok {
        0
    } else {
        let _ = std::fs::remove_file(&request.out);
        error.max(1)
    }
}

/// The full path of `process`'s program.
///
/// # Safety
/// `process` has `PROCESS_QUERY_INFORMATION` (or the limited form).
unsafe fn image_path(process: HANDLE) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: a buffer of `len` units, its length passed in and out.
    let ok = unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } != 0;
    (ok && len > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..(len as usize).min(buf.len())])))
}

/// Whether two programs' full paths name the same file: compared as they
/// are, ignoring case (no canonicalizing, which fails on some drives).
/// An unknown path is never the same.
fn same_program(theirs: Option<&Path>, ours: Option<&Path>) -> bool {
    match (theirs.and_then(Path::to_str), ours.and_then(Path::to_str)) {
        (Some(a), Some(b)) => !a.is_empty() && a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

/// The calling thread's last Windows error.
fn last_error() -> u32 {
    // SAFETY: no arguments.
    unsafe { GetLastError() }
}

/// The code of the exception whose pointers are at `pointers` in `process`.
///
/// # Safety
/// `process` has `PROCESS_VM_READ`.
unsafe fn exception_code(process: HANDLE, pointers: usize) -> Option<u32> {
    /// Reads a `T` at `at` of `process`.
    unsafe fn read<T>(process: HANDLE, at: usize) -> Option<T> {
        let mut value = std::mem::MaybeUninit::<T>::uninit();
        let mut got = 0;
        // SAFETY: reads into our own buffer of `T`'s size; a short read is refused.
        let ok = unsafe {
            ReadProcessMemory(process, at as *const _, value.as_mut_ptr().cast(), size_of::<T>(), &mut got)
        } != 0;
        // SAFETY: all of `T` was read, and `T` here is plain data.
        (ok && got == size_of::<T>()).then(|| unsafe { value.assume_init() })
    }
    if pointers == 0 {
        return None;
    }
    // SAFETY: plain data, read from the other process.
    let pair: EXCEPTION_POINTERS = unsafe { read(process, pointers) }?;
    // SAFETY: as above.
    let record: EXCEPTION_RECORD = unsafe { read(process, pair.ExceptionRecord as usize) }?;
    Some(record.ExceptionCode as u32)
}

/// The parked dump thread and what passes between it and the faulting one.
struct Worker {
    kind: Kind,
    /// Set by the faulting thread: write the dump.
    ask: Event,
    /// Set by the dump thread: written, or not.
    done: Event,
    request: Mutex<Snapshot>,
    result: Mutex<Option<Result<(PathBuf, u64), String>>>,
}

impl Worker {
    fn new(kind: Kind) -> Result<Self, String> {
        Ok(Self {
            kind,
            ask: Event::new()?,
            done: Event::new()?,
            request: Mutex::default(),
            result: Mutex::new(None),
        })
    }

    /// Makes the dump thread for `folder`, parked until [`Worker::dump`];
    /// it has `helper` write the dump, or writes it itself if there is none
    /// or it does not start. Never freed: it lives for the process.
    fn start(folder: PathBuf, kind: Kind, helper: Option<Helper>) -> Result<&'static Worker, String> {
        let worker: &'static Worker = Box::leak(Box::new(Worker::new(kind)?));
        std::thread::Builder::new()
            .name("larp-crash-dump".into())
            .stack_size(STACK)
            .spawn(move || {
                loop {
                    if !worker.ask.wait(INFINITE) {
                        return;
                    }
                    let mut saved = worker.take_request();
                    let outside = helper.as_ref().map(|h| h.dump(&folder, worker.kind, saved.thread, saved.pointers));
                    let result = match outside {
                        Some(Ok(result)) => result,
                        not_started => {
                            let pointers = EXCEPTION_POINTERS {
                                ExceptionRecord: &mut saved.record,
                                ContextRecord: &mut saved.context,
                            };
                            let info = if saved.present { &raw const pointers } else { std::ptr::null() };
                            // SAFETY: both records and the pointer pair live on this
                            // worker's stack until the synchronous dump call returns.
                            let result = unsafe { write_to(&folder, worker.kind, saved.thread, info) };
                            match not_started {
                                Some(Err(why)) => result.map_err(|e| format!("{e} (written in the process: no helper: {why})")),
                                _ => result,
                            }
                        }
                    };
                    *worker.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    worker.done.set();
                }
            })
            .map_err(|e| format!("no thread for the dump: {e}"))?;
        Ok(worker)
    }

    fn take_request(&self) -> Snapshot {
        std::mem::take(&mut *self.request.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Has the dump thread write the dump of exception `info` on thread
    /// `thread`, and waits for it at most `wait_ms`.
    ///
    /// # Safety
    /// `info` and both records are null or readable until this returns.
    unsafe fn dump(&self, thread: u32, info: *const EXCEPTION_POINTERS, wait_ms: u32) -> Result<(PathBuf, u64), String> {
        {
            let mut saved = self.request.try_lock().map_err(|_| "dump request busy")?;
            saved.thread = thread;
            // SAFETY: the caller keeps the exception and records readable
            // during this copy. No borrowed data survives the lock release.
            if let Some(pair) = unsafe { info.as_ref() }
                && !pair.ExceptionRecord.is_null() && !pair.ContextRecord.is_null()
            {
                // SAFETY: both non-null records are valid by the contract above.
                unsafe {
                    saved.record = *pair.ExceptionRecord;
                    saved.context = *pair.ContextRecord;
                }
                saved.record.ExceptionRecord = std::ptr::null_mut();
                // The optional x64 XSTATE area follows CONTEXT and was not copied.
                #[cfg(target_arch = "x86_64")]
                { saved.context.ContextFlags &= !0x40; }
                saved.present = true;
                saved.pointers = info as usize;
            }
        }
        self.ask.set();
        if !self.done.wait(wait_ms) {
            return Err(format!(
                "the dump was not written within {} s (a lock the crash left held?); left to finish if it can",
                wait_ms / 1000
            ));
        }
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| Err("the dump's thread gave no result".into()))
    }
}

/// The dump thread, or why there is none.
static WORKER: OnceLock<Result<&'static Worker, String>> = OnceLock::new();

/// Makes the dump thread, parked, for dumps into `folder`, as
/// `LARP_CRASH_DUMP` says; call once, before title code runs.
pub(crate) fn prepare(folder: &Path) {
    WORKER.get_or_init(|| match Kind::from_env() {
        Kind::Off => Err("off (LARP_CRASH_DUMP=0)".into()),
        kind => Worker::start(folder.to_path_buf(), kind, Helper::choose()),
    });
}

/// Writes a dump for the exception `info` on the thread [`prepare`] made,
/// once per process (a second fault while dumping, or the title's filter
/// after ours, writes none). Returns the file and its size, or why there is
/// none.
///
/// # Safety
/// `info` is null or comes from the system, for an exception being
/// dispatched on this thread.
pub(crate) unsafe fn write(info: *const EXCEPTION_POINTERS) -> Result<(PathBuf, u64), String> {
    static DONE: AtomicBool = AtomicBool::new(false);
    let worker = match WORKER.get() {
        Some(Ok(worker)) => *worker,
        Some(Err(why)) => return Err(why.clone()),
        None => return Err("no crash log set up".into()),
    };
    if DONE.swap(true, Ordering::AcqRel) {
        return Err("one already written by this process".into());
    }
    // The dump names the faulting thread: this one.
    // SAFETY: no arguments.
    let thread = unsafe { GetCurrentThreadId() };
    // SAFETY: forwarded from the caller; the exception is being dispatched
    // on this thread, which waits in `dump`, so its pointers stay valid for
    // the helper while it does.
    unsafe { worker.dump(thread, info, worker.kind.fault_wait_ms()) }
}

/// Seconds since 1970, for the dump's name.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The dump's name in `folder`, and its name while being written.
fn names(folder: &Path, now: u64, pid: u32) -> (PathBuf, PathBuf) {
    (
        folder.join(format!("{PREFIX}{now}-{pid}.dmp")),
        folder.join(format!("{PREFIX}{now}-{pid}.dmp{PART}")),
    )
}

/// Writes the dump of exception `info` on thread `thread` into `folder`,
/// from inside this process.
///
/// # Safety
/// See [`write`]; `info`, if not null, stays valid while this runs.
unsafe fn write_to(
    folder: &Path,
    kind: Kind,
    thread: u32,
    info: *const EXCEPTION_POINTERS,
) -> Result<(PathBuf, u64), String> {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: no arguments.
    let pid = unsafe { GetCurrentProcessId() };
    let (path, part) = names(folder, now(), pid);
    let file = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let exception = MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: thread,
        ExceptionPointers: info.cast_mut(),
        ClientPointers: 0,
    };
    // SAFETY: our own process and an open file; the exception's pointers
    // are in this process (ClientPointers 0) and live while this runs.
    let ok = unsafe {
        MiniDumpWriteDump(
            GetCurrentProcess(),
            pid,
            file.as_raw_handle(),
            kind.flags(),
            if info.is_null() { std::ptr::null() } else { &exception },
            std::ptr::null(),
            std::ptr::null(),
        )
    } != 0;
    if !ok {
        let error = std::io::Error::last_os_error();
        drop(file);
        let _ = std::fs::remove_file(&part);
        return Err(format!("MiniDumpWriteDump: {error}"));
    }
    let size = file.metadata().map_or(0, |m| m.len());
    drop(file);
    std::fs::rename(&part, &path).map_err(|e| format!("{} to {}: {e}", part.display(), path.display()))?;
    prune(folder, KEEP);
    Ok((path, size))
}

/// Deletes all but the newest `keep` of our dumps in `folder` (by name,
/// which starts with the time). Another process may still be writing a part.
fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut dumps: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let stem = name.strip_prefix(PREFIX)?;
            let (time, pid) = stem.strip_suffix(".dmp")?.split_once('-')?;
            let time = time.parse::<u64>().ok()?;
            pid.parse::<u32>().ok()?;
            Some((time, e.path()))
        })
        .collect();
    dumps.sort();
    let excess = dumps.len().saturating_sub(keep);
    for (_, path) in dumps.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A lock around DbgHelp cannot stop other tests from unmapping memory
    // while MiniDumpWriteDump reads it (ERROR_PARTIAL_COPY). Give each real
    // dump its own process with only the selected test running.
    fn ran_in_child() -> bool {
        const CHILD: &str = "DUMP_TEST_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named test thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(CHILD, name)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn kinds() {
        assert_eq!(Kind::parse(None), Kind::Small);
        assert_eq!(Kind::parse(Some("small")), Kind::Small);
        assert_eq!(Kind::parse(Some(" FULL ")), Kind::Full);
        assert_eq!(Kind::parse(Some("0")), Kind::Off);
        assert_eq!(Kind::parse(Some("off")), Kind::Off);
        assert_eq!(Kind::parse(Some("what")), Kind::Small);
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-dump-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A small dump of this test process, with no exception: a real
    /// minidump file ("MDMP").
    #[test]
    fn writes_a_minidump() {
        if ran_in_child() {
            return;
        }
        let dir = folder("write");
        // SAFETY: no exception pointers.
        let (path, size) = unsafe { write_to(&dir, Kind::Small, GetCurrentThreadId(), std::ptr::null()) }.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(path.extension().unwrap(), "dmp");
        // Named whole: no part left.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On the parked thread, naming this one, as often as asked.
    #[test]
    fn writes_on_its_own_thread() {
        if ran_in_child() {
            return;
        }
        let dir = folder("thread");
        let worker = Worker::start(dir.clone(), Kind::Small, None).unwrap();
        for _ in 0..2 {
            // SAFETY: no exception pointers.
            let (path, _) = unsafe { worker.dump(GetCurrentThreadId(), std::ptr::null(), 60_000) }.unwrap();
            assert_eq!(&std::fs::read(&path).unwrap()[..4], b"MDMP");
            std::fs::remove_file(path).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delayed_worker_owns_exception_after_timeout() {
        let worker = Worker::new(Kind::Small).unwrap();
        {
            let mut nested = EXCEPTION_RECORD::default();
            let mut record = EXCEPTION_RECORD {
                ExceptionCode: -42,
                ExceptionRecord: &mut nested,
                ..Default::default()
            };
            let mut context = CONTEXT { Rip: 123, ContextFlags: 0x100041, ..Default::default() };
            let info = EXCEPTION_POINTERS { ExceptionRecord: &mut record, ContextRecord: &mut context };
            // SAFETY: the pair and both records are live until dump returns.
            assert!(unsafe { worker.dump(7, &info, 0) }.unwrap_err().contains("not written within"));
        }
        // Start the reader only after all of the filter's locals are gone.
        std::thread::spawn(move || {
            assert!(worker.ask.wait(0));
            let saved = worker.take_request();
            assert!(saved.present);
            assert_eq!(saved.thread, 7);
            assert_eq!(saved.record.ExceptionCode, -42);
            assert!(saved.record.ExceptionRecord.is_null());
            assert_eq!(saved.context.Rip, 123);
            assert_eq!(saved.context.ContextFlags, 0x100001);
        }).join().unwrap();
    }

    /// A dump not done in time: the faulting thread goes on, and the dump
    /// thread still finishes and names its file.
    #[test]
    fn waits_a_bounded_time() {
        if ran_in_child() {
            return;
        }
        let dir = folder("bounded");
        let worker = Worker::start(dir.clone(), Kind::Small, None).unwrap();
        // The worker must publish its result before signaling done.
        let gate = worker.result.lock().unwrap();
        // SAFETY: no exception pointers.
        let waited = unsafe { worker.dump(GetCurrentThreadId(), std::ptr::null(), 0) };
        assert!(waited.unwrap_err().contains("not written within 0 s"));
        drop(gate);
        assert!(worker.done.wait(60_000));
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.len() == 1 && names[0].ends_with(".dmp"), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_preserves_live_writer_part() {
        const PARENT: &str = "DUMP_TEST_PARENT_PID";
        if let Ok(pid) = std::env::var(PARENT) {
            let pid = pid.parse::<u32>().unwrap();
            prune(&std::env::temp_dir().join(format!("larp-dump-test-active-{pid}")), 0);
            return;
        }

        let dir = folder("active");
        let pid = std::process::id();
        let part = dir.join(format!("{PREFIX}10-{pid}.dmp{PART}"));
        let writer = std::fs::File::create(&part).unwrap();
        let old = dir.join(format!("{PREFIX}5-{pid}.dmp"));
        std::fs::write(&old, b"x").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_dump::tests::prune_preserves_live_writer_part"])
            .env(PARENT, pid.to_string())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!old.exists(), "child did not prune the completed dump");
        drop(writer);
        std::fs::rename(part, dir.join(format!("{PREFIX}10-{pid}.dmp"))).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_the_newest() {
        let dir = folder("prune");
        for t in [10, 30, 20, 40] {
            std::fs::write(dir.join(format!("{PREFIX}{t}-1.dmp")), b"x").unwrap();
        }
        std::fs::write(dir.join("other.dmp"), b"x").unwrap();
        std::fs::write(dir.join("crash-notes.part"), b"x").unwrap();
        prune(&dir, 2);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["crash-30-1.dmp", "crash-40-1.dmp", "crash-notes.part", "other.dmp"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The helper's command line, word by word, and its words read back.
    #[test]
    fn command_line_round_trip() {
        let mut lead = String::new();
        quote(r"C:\Games\My Larp\larp.exe", &mut lead);
        let line = command_line(&lead, Kind::Full, 4892, 18284, 0x6c_5e8f_e0a0, r"F:\a b\crash-7-4892.dmp.part");
        assert_eq!(
            line,
            r#""C:\Games\My Larp\larp.exe" crash-dump kind=full pid=4892 thread=18284 pointers=0x6c5e8fe0a0 "out=F:\a b\crash-7-4892.dmp.part""#
        );
        let words: Vec<OsString> = ["kind=full", "pid=4892", "thread=18284", "pointers=0x6c5e8fe0a0", r"out=F:\a b\crash-7-4892.dmp.part"]
            .map(OsString::from)
            .into();
        assert_eq!(
            parse_request(&words),
            Ok(Request {
                kind: Kind::Full,
                pid: 4892,
                thread: 18284,
                pointers: 0x6c_5e8f_e0a0,
                out: PathBuf::from(r"F:\a b\crash-7-4892.dmp.part"),
            })
        );
        let words: Vec<OsString> = ["kind=small", "pid=1", "thread=2", "pointers=0x0", r"out=x.dmp.part"].map(OsString::from).into();
        assert_eq!(parse_request(&words).unwrap().pointers, 0);
    }

    #[test]
    fn quoting_follows_the_runtime_rules() {
        let q = |arg: &str| {
            let mut out = String::new();
            quote(arg, &mut out);
            out
        };
        assert_eq!(q(r"C:\larp\larp.exe"), r"C:\larp\larp.exe");
        assert_eq!(q("a b"), r#""a b""#);
        assert_eq!(q(""), r#""""#);
        // Backslashes before the closing quote, or a quote, are doubled.
        assert_eq!(q(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(q(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn requests_that_are_not_whole_are_refused() {
        let parse = |words: &[&str]| parse_request(&words.iter().map(OsString::from).collect::<Vec<_>>());
        let good = ["kind=small", "pid=1", "thread=2", "pointers=0x10", "out=c.dmp.part"];
        assert!(parse(&good).is_ok());
        for at in 0..good.len() {
            let mut fewer = good.to_vec();
            fewer.remove(at);
            assert!(parse(&fewer).is_err(), "{fewer:?}");
        }
        for wrong in ["kind=off", "pid=x", "thread=-1", "pointers=10", "pointers=0xzz", "out=c.dmp", "out=notes.txt", "what=1", "pid"] {
            let mut words = good.to_vec();
            words.push(wrong);
            assert!(parse(&words).is_err(), "{wrong}");
        }
    }

    /// A part becomes a dump only when the helper ended saying it is whole.
    #[test]
    fn named_a_dump_only_when_whole() {
        assert_eq!(settle(Some(0), Some(250 << 20), 150), Settle::Rename(250 << 20));
        assert_eq!(settle(Some(0), Some(0), 150), Settle::Remove("the dump's helper ended without a file".into()));
        assert_eq!(settle(Some(0), None, 150), Settle::Remove("the dump's helper ended without a file".into()));
        let Settle::Remove(why) = settle(Some(0x8007_0005), Some(4096), 150) else { panic!() };
        assert!(why.starts_with("the dump's helper failed") && why.ends_with("(0x80070005)"), "{why}");
        let Settle::Leave(why) = settle(None, Some(4096), 150) else { panic!() };
        assert!(why.contains("not written within 150 s"), "{why}");
        assert_eq!(settle(None, None, 150), Settle::Leave(why));
    }

    /// The thread and code of a minidump's exception stream.
    fn exception_in(bytes: &[u8]) -> Option<(u32, u32)> {
        let at = |i: usize| bytes.get(i..i + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        let (streams, directory) = (at(8)? as usize, at(12)? as usize);
        (0..streams).find_map(|i| {
            let entry = directory + i * 12;
            // ExceptionStream: ThreadId, alignment, then the record's code.
            (at(entry)? == 6).then(|| at(entry + 8)).flatten().and_then(|rva| Some((at(rva as usize)?, at(rva as usize + 8)?)))
        })
    }

    /// An exception made on this thread's stack, as the system gives one
    /// to a filter: a breakpoint at this point.
    struct Made {
        record: EXCEPTION_RECORD,
        context: crate::crash::Aligned16,
    }

    impl Made {
        fn new() -> Box<Made> {
            let mut made = Box::new(Made {
                record: EXCEPTION_RECORD { ExceptionCode: 0x8000_0003_u32 as i32, ..Default::default() },
                context: crate::crash::Aligned16(CONTEXT::default()),
            });
            // SAFETY: an aligned context of our own.
            unsafe { windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureContext(&mut made.context.0) };
            made.record.ExceptionAddress = made.context.0.Rip as *mut _;
            made
        }

        fn pointers(&mut self) -> EXCEPTION_POINTERS {
            EXCEPTION_POINTERS { ExceptionRecord: &mut self.record, ContextRecord: &mut self.context.0 }
        }
    }

    /// For [`writes_a_dump_from_outside`]: a process to dump, with an
    /// exception whose pointers it says on its output.
    #[test]
    fn idle_child() {
        if std::env::var_os("DUMP_IDLE_CHILD").is_none() {
            return;
        }
        let mut made = Made::new();
        let info = made.pointers();
        // SAFETY: no arguments.
        println!("pointers {:#x} thread {}", &raw const info as usize, unsafe { GetCurrentThreadId() });
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(120));
        std::hint::black_box(&info);
    }

    /// The helper's work, from this process on another: a dump with the
    /// other's exception, read through its pointers there.
    #[test]
    fn writes_a_dump_from_outside() {
        use std::io::BufRead;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_dump::tests::idle_child", "--nocapture", "--test-threads=1"])
            .env("DUMP_IDLE_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let said = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            // (After the harness's `test … ... ` on the same line.)
            .find_map(|l| l.find("pointers ").map(|at| l[at..].to_owned()))
            .expect("the child says its pointers");
        let words: Vec<&str> = said.split_whitespace().collect();
        let pointers = usize::from_str_radix(words[1].trim_start_matches("0x"), 16).unwrap();
        let thread: u32 = words[3].parse().unwrap();
        let dir = folder("outside");
        let out = dir.join(format!("{PREFIX}1-{}.dmp{PART}", child.id()));
        let request = Request { kind: Kind::Small, pid: child.id(), thread, pointers, out: out.clone() };
        // SAFETY: the child's own pointers, live while it sleeps.
        let code = unsafe { dump_process(&request) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(code, 0);
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        assert_eq!(exception_in(&bytes), Some((thread, 0x8000_0003)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another program's process, or this one, is refused: nothing is
    /// written and nothing ended.
    #[test]
    fn serves_only_another_instance_of_this_program() {
        let mut other = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dir = folder("refused");
        for pid in [other.id(), std::process::id()] {
            let out = dir.join(format!("{PREFIX}1-{pid}.dmp{PART}"));
            let request = Request { kind: Kind::Small, pid, thread: 0, pointers: 0, out: out.clone() };
            // SAFETY: no pointers.
            assert_eq!(unsafe { dump_process(&request) }, ERROR_ACCESS_DENIED, "{pid}");
            assert!(!out.exists());
        }
        assert!(other.try_wait().unwrap().is_none(), "the other program was ended");
        let _ = other.kill();
        let _ = other.wait();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(same_program(Some(Path::new(r"C:\Larp\BIN\larp.exe")), Some(Path::new(r"c:\larp\bin\LARP.EXE"))));
        assert!(!same_program(Some(Path::new(r"C:\Windows\System32\PING.EXE")), Some(Path::new(r"C:\Larp\larp.exe"))));
        assert!(!same_program(None, Some(Path::new(r"C:\Larp\larp.exe"))));
    }

    /// For [`writes_through_the_helper`]: this test binary as the helper,
    /// given the words after the subcommand (other tests' runs pass none).
    #[test]
    fn as_helper() {
        let words: Vec<OsString> = std::env::args_os().collect();
        if let Some(at) = words.iter().position(|w| w == SUBCOMMAND) {
            std::process::exit(crash_dump_helper(&words[at + 1..]));
        }
    }

    /// The whole way: the parked thread starts the helper (this test
    /// binary), which dumps this process from outside, exception and all,
    /// and the part is named a dump.
    #[test]
    fn writes_through_the_helper() {
        if ran_in_child() {
            return;
        }
        let dir = folder("helper");
        let exe = std::env::current_exe().unwrap();
        let mut lead = String::new();
        quote(exe.to_str().unwrap(), &mut lead);
        lead.push_str(" --exact crash_dump::tests::as_helper --test-threads=1");
        let worker = Worker::start(dir.clone(), Kind::Small, Some(Helper::new(&exe, lead))).unwrap();
        let mut made = Made::new();
        let info = made.pointers();
        // SAFETY: the pointers and both records live until `dump` returns.
        let (path, size) = unsafe { worker.dump(GetCurrentThreadId(), &info, 60_000) }.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        assert_eq!(size, bytes.len() as u64);
        // SAFETY: no arguments.
        assert_eq!(exception_in(&bytes), Some((unsafe { GetCurrentThreadId() }, 0x8000_0003)));
        // Named whole: no part left.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
