//! `LARP_CPU_REPORT=1` (off unless set; read at start): where the process's
//! CPU time goes, per thread, every 5 s and as an average at exit.
//!
//! A thread of its own takes a snapshot of the process's threads every 5 s
//! and reads each one's user and kernel time (`GetThreadTimes`). Each thread
//! is named by its description (the layer's threads are named) and where it
//! started: the title's image (`title+0x..`), or a module (`larp.exe+0x..`,
//! `ntdll.dll+0x..`). Threads with the same name (digits dropped) and the
//! same start are summed as one group, so "8 pipeline workers" are one line.
//!
//! The lines:
//! - `cpu: process` the process's CPU in cores (of the machine's logical
//!   processors), the machine's busy share and what other processes take.
//! - `cpu: groups` the 14 groups taking the most, in ms of CPU per second
//!   (1000 = one whole logical processor), the thread count, the kernel share
//!   and the busiest single thread of the group. A thread at 900+ ms/s is
//!   marked `SERIAL`: it runs all the time, and if the frame waits on it, it
//!   sets the frame rate no matter how many cores are free.
//! - at exit `cpu at exit`: the same over every 5 s since the heavy scene
//!   began (`larp_gpu::HEAVY_SCENE_SEEN`), top 24.
//!
//! Costs one snapshot and two calls per thread each 5 s (~0.1 ms).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

static ON: AtomicBool = AtomicBool::new(false);
static IMAGE: Mutex<(usize, usize)> = Mutex::new((0, 0));
static TOTAL: Mutex<Option<Totals>> = Mutex::new(None);

#[derive(Default)]
struct Totals {
    seconds: f64,
    process_ms: f64,
    groups: HashMap<String, Group>,
}

#[derive(Default, Clone)]
struct Group {
    ms: f64,
    kernel_ms: f64,
    threads: usize,
    max_ms: f64,
}

type Handle = *mut c_void;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn get(self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}

#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_pid: u32,
    base_pri: i32,
    delta_pri: i32,
    flags: u32,
}

struct Api {
    snapshot: unsafe extern "system" fn(u32, u32) -> Handle,
    first: unsafe extern "system" fn(Handle, *mut ThreadEntry) -> i32,
    next: unsafe extern "system" fn(Handle, *mut ThreadEntry) -> i32,
    open: unsafe extern "system" fn(u32, i32, u32) -> Handle,
    close: unsafe extern "system" fn(Handle) -> i32,
    times: unsafe extern "system" fn(Handle, *mut FileTime, *mut FileTime, *mut FileTime, *mut FileTime) -> i32,
    system_times: unsafe extern "system" fn(*mut FileTime, *mut FileTime, *mut FileTime) -> i32,
    describe: Option<unsafe extern "system" fn(Handle, *mut *mut u16) -> i32>,
    local_free: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
    query: Option<unsafe extern "system" fn(Handle, u32, *mut c_void, u32, *mut u32) -> i32>,
    module_from: unsafe extern "system" fn(u32, *const u16, *mut Handle) -> i32,
    module_name: unsafe extern "system" fn(Handle, *mut u16, u32) -> u32,
    pid: unsafe extern "system" fn() -> u32,
}

fn api() -> Option<Api> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    // SAFETY: both modules are always loaded; each name is a NUL-ended
    // string and each pointer is cast to the documented signature.
    unsafe {
        let k = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        let n = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        if k.is_null() {
            return None;
        }
        macro_rules! get {
            ($m:expr, $name:literal) => {
                std::mem::transmute(GetProcAddress($m, concat!($name, "\0").as_ptr())?)
            };
        }
        macro_rules! maybe {
            ($m:expr, $name:literal) => {
                if $m.is_null() {
                    None
                } else {
                    GetProcAddress($m, concat!($name, "\0").as_ptr()).map(|f| std::mem::transmute(f))
                }
            };
        }
        Some(Api {
            snapshot: get!(k, "CreateToolhelp32Snapshot"),
            first: get!(k, "Thread32First"),
            next: get!(k, "Thread32Next"),
            open: get!(k, "OpenThread"),
            close: get!(k, "CloseHandle"),
            times: get!(k, "GetThreadTimes"),
            system_times: get!(k, "GetSystemTimes"),
            describe: maybe!(k, "GetThreadDescription"),
            local_free: get!(k, "LocalFree"),
            query: maybe!(n, "NtQueryInformationThread"),
            module_from: get!(k, "GetModuleHandleExW"),
            module_name: get!(k, "GetModuleFileNameW"),
            pid: get!(k, "GetCurrentProcessId"),
        })
    }
}

/// Starts the report when `LARP_CPU_REPORT=1`; `base`/`size`: the title's
/// mapped image, to name the threads that start in it.
pub fn install(base: usize, size: usize) {
    // The project's switch reader: unset/off words stay off, an unknown
    // value turns it on with a warning (see `larp_core::switch::on`).
    if !larp_core::switch::on("LARP_CPU_REPORT") {
        return;
    }
    let Some(api) = api() else {
        tracing::warn!("cpu report (LARP_CPU_REPORT=1): the system calls it needs are not there; off");
        return;
    };
    *IMAGE.lock().unwrap_or_else(|e| e.into_inner()) = (base, size);
    *TOTAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Totals::default());
    ON.store(true, Relaxed);
    static EXIT_ONCE: std::sync::Once = std::sync::Once::new();
    EXIT_ONCE.call_once(|| {
        unsafe extern "C" {
            fn atexit(f: extern "C" fn()) -> i32;
        }
        extern "C" fn on_exit() {
            let _ = std::panic::catch_unwind(at_exit);
        }
        // SAFETY: registers `on_exit` with the C runtime to print the CPU summary on exit.
        unsafe { atexit(on_exit) };
    });
    tracing::info!(
        "cpu report (LARP_CPU_REPORT=1): every thread's CPU time, grouped by name and start, a `cpu:` line pair \
         every 5 s and `cpu at exit` (from the heavy scene on); 1000 ms/s = one logical processor busy"
    );
    let _ = std::thread::Builder::new().name("cpu report".into()).spawn(move || run(api));
}

struct Seen {
    handle: Handle,
    start: String,
    user: u64,
    kernel: u64,
}

fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: a NUL-ended string the system gave us.
    unsafe {
        while *p.add(n) != 0 && n < 512 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

fn start_of(api: &Api, h: Handle) -> String {
    let Some(query) = api.query else { return "?".into() };
    let mut addr: usize = 0;
    // SAFETY: class 9 (ThreadQuerySetWin32StartAddress) writes a pointer.
    let status = unsafe { query(h, 9, (&raw mut addr).cast(), size_of::<usize>() as u32, std::ptr::null_mut()) };
    if status < 0 || addr == 0 {
        return "?".into();
    }
    let (base, size) = *IMAGE.lock().unwrap_or_else(|e| e.into_inner());
    if addr >= base && addr < base + size {
        return format!("title+{:#x}", addr - base);
    }
    let mut module: Handle = std::ptr::null_mut();
    // FROM_ADDRESS | UNCHANGED_REFCOUNT.
    // SAFETY: `addr` is read as an address only.
    if unsafe { (api.module_from)(0x4 | 0x2, addr as *const u16, &mut module) } == 0 {
        return format!("{addr:#x}");
    }
    let mut buf = [0u16; 260];
    // SAFETY: `buf` is valid for its length.
    let n = unsafe { (api.module_name)(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or("?").to_ascii_lowercase();
    format!("{name}+{:#x}", addr - module as usize)
}

fn name_of(api: &Api, h: Handle) -> String {
    let Some(describe) = api.describe else { return String::new() };
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: the call allocates the string; we free it with LocalFree.
    if unsafe { describe(h, &mut p) } < 0 {
        return String::new();
    }
    let s = wide(p);
    if !p.is_null() {
        // SAFETY: allocated by GetThreadDescription.
        unsafe { (api.local_free)(p.cast()) };
    }
    s
}

/// The group a thread is summed in: its name with digits dropped, and where
/// it started (unnamed threads: the start alone).
fn group_key(name: &str, start: &str) -> String {
    let n: String = name.chars().filter(|c| !c.is_ascii_digit()).collect();
    let n = n.trim().trim_end_matches(['#', '-', '_', ' ']).to_string();
    // A start in a system module says little about which code runs.
    let start = if start.starts_with("ntdll.dll") || start.starts_with("kernel32.dll") || start.starts_with("ucrtbase.dll") {
        start.split('+').next().unwrap_or(start)
    } else {
        start
    };
    if n.is_empty() { format!("(no name) {start}") } else { format!("{n} [{start}]") }
}

fn run(api: Api) {
    // SAFETY: GetCurrentProcessId takes nothing and cannot fail.
    let pid = unsafe { (api.pid)() };
    let processors = std::thread::available_parallelism().map_or(8, |n| n.get());
    let mut seen: HashMap<u32, Seen> = HashMap::new();
    let mut sys_last = (0u64, 0u64, 0u64);
    let mut at = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let now = Instant::now();
        let secs = (now - at).as_secs_f64();
        // Never divide by the elapsed time below.
        if secs <= 0.0 {
            continue;
        }
        // The machine.
        let (mut idle, mut kern, mut user) = (FileTime::default(), FileTime::default(), FileTime::default());
        // SAFETY: three valid out pointers.
        if unsafe { (api.system_times)(&mut idle, &mut kern, &mut user) } == 0 {
            // Skip this sample; `at` and `sys_last` stay, so the next
            // sample's deltas span the whole interval since the last one.
            continue;
        }
        at = now;
        let sys_now = (idle.get(), kern.get(), user.get());
        let busy_share = {
            let total =
                sys_now.1.saturating_sub(sys_last.1).saturating_add(sys_now.2.saturating_sub(sys_last.2));
            let idle = sys_now.0.saturating_sub(sys_last.0);
            if sys_last.1 == 0 || total == 0 { f64::NAN } else { 1.0 - idle as f64 / total as f64 }
        };
        sys_last = sys_now;
        // The process's threads.
        // SAFETY: TH32CS_SNAPTHREAD of every process; filtered below.
        let snap = unsafe { (api.snapshot)(0x4, 0) };
        if snap as isize == -1 {
            continue;
        }
        let mut entry = ThreadEntry { size: size_of::<ThreadEntry>() as u32, usage: 0, thread_id: 0, owner_pid: 0, base_pri: 0, delta_pri: 0, flags: 0 };
        let mut alive: Vec<u32> = Vec::new();
        // SAFETY: `entry` is valid with its size set.
        let mut ok = unsafe { (api.first)(snap, &mut entry) } != 0;
        while ok {
            if entry.owner_pid == pid {
                alive.push(entry.thread_id);
            }
            entry.size = size_of::<ThreadEntry>() as u32;
            // SAFETY: as above.
            ok = unsafe { (api.next)(snap, &mut entry) } != 0;
        }
        // SAFETY: our snapshot handle.
        unsafe { (api.close)(snap) };
        let mut groups: HashMap<String, Group> = HashMap::new();
        let mut process_ms = 0.0;
        let mut kept: HashMap<u32, Seen> = HashMap::new();
        for tid in alive {
            let mut fresh = false;
            let mut s = match seen.remove(&tid) {
                Some(s) => s,
                None => {
                    // THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION.
                    // SAFETY: a thread id of this process.
                    let h = unsafe { (api.open)(0x40 | 0x800, 0, tid) };
                    if h.is_null() {
                        continue;
                    }
                    fresh = true;
                    Seen { handle: h, start: start_of(&api, h), user: 0, kernel: 0 }
                }
            };
            let (mut c, mut e, mut k, mut u) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
            // SAFETY: our handle and four valid out pointers.
            if unsafe { (api.times)(s.handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
                // SAFETY: our handle, not used again.
                unsafe { (api.close)(s.handle) };
                continue;
            }
            // A thread first seen this time counts nothing: what it ran
            // before is not known to be in this window.
            let (dk, du) = if fresh { (0, 0) } else { (k.get().saturating_sub(s.kernel), u.get().saturating_sub(s.user)) };
            s.kernel = k.get();
            s.user = u.get();
            let ms_s = (dk + du) as f64 / 1e4 / secs;
            let kms_s = dk as f64 / 1e4 / secs;
            process_ms += ms_s;
            let g = groups.entry(group_key(&name_of(&api, s.handle), &s.start)).or_default();
            g.ms += ms_s;
            g.kernel_ms += kms_s;
            g.threads += 1;
            g.max_ms = g.max_ms.max(ms_s);
            kept.insert(tid, s);
        }
        for (_, s) in seen.drain() {
            // SAFETY: handles of threads that ended.
            unsafe { (api.close)(s.handle) };
        }
        seen = kept;
        let other = if busy_share.is_nan() { f64::NAN } else { busy_share * processors as f64 - process_ms / 1000.0 };
        tracing::info!(
            "cpu: process {:.2} cores of {processors} ({:.0}% of the machine); the machine {:.0}% busy, other processes {:.2} cores; {} threads",
            process_ms / 1000.0,
            process_ms / 10.0 / processors as f64,
            busy_share * 100.0,
            other,
            groups.values().map(|g| g.threads).sum::<usize>(),
        );
        let mut list: Vec<(&String, &Group)> = groups.iter().collect();
        list.sort_by(|a, b| b.1.ms.total_cmp(&a.1.ms));
        tracing::info!("cpu: groups (ms of CPU per s): {}", text(&list, 14, 1.0));
        if larp_gpu::HEAVY_SCENE_SEEN.load(Relaxed) {
            let mut t = TOTAL.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = t.as_mut() {
                t.seconds += secs;
                t.process_ms += process_ms * secs;
                for (k, g) in groups {
                    let a = t.groups.entry(k).or_default();
                    a.ms += g.ms * secs;
                    a.kernel_ms += g.kernel_ms * secs;
                    a.threads = a.threads.max(g.threads);
                    a.max_ms = a.max_ms.max(g.max_ms);
                }
            }
        }
    }
}

fn text(list: &[(&String, &Group)], top: usize, scale: f64) -> String {
    list.iter()
        .take(top)
        .map(|(k, g)| {
            let ms = g.ms / scale;
            let serial = if g.max_ms >= 900.0 { " SERIAL" } else { "" };
            format!(
                "{k} x{}: {ms:.0} ({:.0}% kernel, busiest one {:.0}{serial})",
                g.threads,
                if g.ms > 0.0 { g.kernel_ms / g.ms * 100.0 } else { 0.0 },
                g.max_ms
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The average since the heavy scene began, at exit.
pub fn at_exit() {
    if !ON.load(Relaxed) {
        return;
    }
    // An exit can race the sampler thread holding this lock; skip the
    // summary rather than block during process teardown.
    let Ok(t) = TOTAL.try_lock() else { return };
    let Some(t) = t.as_ref() else { return };
    if t.seconds <= 0.0 {
        eprintln!("cpu at exit (LARP_CPU_REPORT=1): the heavy scene was not reached");
        return;
    }
    let mut list: Vec<(&String, &Group)> = t.groups.iter().collect();
    list.sort_by(|a, b| b.1.ms.total_cmp(&a.1.ms));
    let line = format!(
        "cpu at exit (LARP_CPU_REPORT=1), {:.0} s of the heavy scene: process {:.2} cores; groups (ms of CPU per s; \
         `busiest one` the highest 5 s value): {}",
        t.seconds,
        t.process_ms / t.seconds / 1000.0,
        text(&list, 24, t.seconds)
    );
    tracing::info!("{line}");
    eprintln!("{line}");
}

#[cfg(test)]
mod tests {
    use super::{Group, group_key, text};

    #[test]
    fn threads_group_by_name_without_digits_and_by_start() {
        assert_eq!(group_key("pipeline worker 3", "larp.exe+0x1234"), "pipeline worker [larp.exe+0x1234]");
        assert_eq!(group_key("pipeline worker 12", "larp.exe+0x1234"), "pipeline worker [larp.exe+0x1234]");
        assert_eq!(group_key("job #4", "title+0x10"), "job [title+0x10]");
        // A start in a system module keeps only the module.
        assert_eq!(group_key("io", "ntdll.dll+0x5a0"), "io [ntdll.dll]");
        assert_eq!(group_key("", "kernel32.dll+0x10"), "(no name) kernel32.dll");
        assert_eq!(group_key("42", "title+0x99"), "(no name) title+0x99");
    }

    #[test]
    fn a_thread_at_900_ms_a_second_is_serial() {
        let busy = Group { ms: 1900.0, kernel_ms: 190.0, threads: 2, max_ms: 950.0 };
        let calm = Group { ms: 400.0, kernel_ms: 0.0, threads: 4, max_ms: 120.0 };
        let (a, b) = ("render [title+0x1]".to_string(), "workers [larp.exe+0x2]".to_string());
        let line = text(&[(&a, &busy), (&b, &calm)], 14, 1.0);
        assert_eq!(
            line,
            "render [title+0x1] x2: 1900 (10% kernel, busiest one 950 SERIAL) | workers [larp.exe+0x2] x4: 400 (0% kernel, busiest one 120)"
        );
        // Averages at exit divide the sums by the seconds; `top` cuts.
        assert_eq!(text(&[(&a, &busy), (&b, &calm)], 1, 2.0), "render [title+0x1] x2: 950 (10% kernel, busiest one 950 SERIAL)");
    }
}
