//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination, an address (a request whose destination is physical pages
//! fails, [`execute`]). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A BCPack request from a file is served from the decoded-result store
//! when it holds the same request's bytes, and its decoded bytes are kept
//! there when not ([`store`]); every other request is decoded.
//! Diagnostics builds count the requests and their time ([`stats`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use larp_formats::bcpack::{self, Tables};
use larp_gpu::mips::Destination;

mod destinations;
mod stats;
mod store;

use stats::{Phase, Served, Stamp};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;
/// What a request reports when running it panicked on a worker
/// (`execute_guarded`, `landed_guarded`): the worker fails it with this
/// rather than dying and leaving its lane's staging held, its status
/// unwritten and `close_lane` waiting on its `running` set forever.
/// `E_FAIL`: the panic is a fault on our side, not something wrong with
/// the title's request, so it is not reported as `E_INVALIDARG`.
const WORKER_PANICKED: HRESULT = E_FAIL;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let seeks = seek_penalty(&file);
    tracing::debug!(path = name, iid = iid_text(iid), seek_penalty = ?seeks, "dstorage: file opened");
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, seeks, id));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::debug!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::debug!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::new(desc.priority, desc.capacity);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

/// The staging size override in MiB, clamped to the documented 16..512
/// (None leaves the title's requested size). The parse is widened to
/// `u128` so a value past `u64` clamps like a valid-huge one instead of
/// falling through to the default.
fn staging_mb(value: Option<&str>) -> Option<u64> {
    let mb = value?.trim().parse::<u128>().ok()?;
    Some(mb.clamp(16, 512) as u64)
}

fn staging_override() -> Option<u64> {
    static BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let value = std::env::var("LARP_DSTORAGE_STAGING_MB")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_STAGING_MB"))
            .ok();
        staging_mb(value.as_deref()).map(|mb| mb << 20)
    })
}

/// The title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    let effective = staging_override().unwrap_or_else(|| u64::from(size));
    tracing::debug!(requested = size, effective, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = effective;
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    file: std::fs::File,
    /// Handles the workers read through, reopened from `file` and given
    /// back after each read. A synchronous handle runs one read at a time,
    /// so workers sharing `file` would wait for each other's reads.
    readers: Mutex<Vec<std::fs::File>>,
    /// No more handles are opened: `file` is on a drive that seeks (or one
    /// the host can't tell), or the host refused to reopen it. Reads that
    /// find `readers` empty go through `file`, one at a time as before.
    no_readers: AtomicBool,
    /// What the decoded-result store knows it by (`None`: its size and
    /// time could not be read; nothing of it is stored).
    id: Option<store::FileId>,
    /// The file's length, asked of the host once ([`File::len`]).
    len: std::sync::OnceLock<u64>,
}

impl File {
    /// `seeks`: whether the drive under `file` pays for seeks (`None`: the
    /// host can't tell). Reads go side by side only where it's known not to.
    fn new(file: std::fs::File, seeks: Option<bool>, id: Option<store::FileId>) -> Self {
        File {
            file,
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(seeks != Some(false)),
            id,
            len: std::sync::OnceLock::new(),
        }
    }

    /// The file's length: asked of the host at the first read and kept. The
    /// title's files are read-only archives, the same length while open;
    /// under Wine each ask is a wineserver round trip that the workers'
    /// reads queue on (about 1.7 ms a read with ten workers).
    fn len(&self) -> std::io::Result<u64> {
        if let Some(&len) = self.len.get() {
            return Ok(len);
        }
        let len = self.file.metadata()?.len();
        Ok(*self.len.get_or_init(|| len))
    }

    /// A handle of its own for one read: a returned one, else `file`
    /// reopened (`None` if the host refuses; read through `file` then).
    fn reader(&self) -> Option<std::fs::File> {
        if let Some(reader) = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_readers.load(Ordering::Relaxed) {
            return None;
        }
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
        const GENERIC_READ: u32 = 0x8000_0000;
        // SAFETY: `file` is an open handle; the new one is ours alone.
        let handle = unsafe { ReOpenFile(self.file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            if !self.no_readers.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %std::io::Error::last_os_error(), "dstorage: reopening a file failed");
            }
            return None;
        }
        // SAFETY: a handle we just opened and nobody else owns.
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

/// Whether the drive under `file` pays for seeks (a spinning disk), where
/// reads side by side could cost more seeks than they save. `None` if the
/// host can't tell.
fn seek_penalty(file: &std::fs::File) -> Option<bool> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_GUID,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
        StorageDeviceSeekPenaltyProperty,
    };
    // `\\?\Volume{...}\the\path`: the volume is the part before the 4th `\`.
    let mut path = vec![0u16; 512];
    loop {
        // SAFETY: `path` holds `path.len()` characters.
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID)
        } as usize;
        match n {
            0 => return None,
            n if n >= path.len() => path.resize(n + 1, 0),
            n => break path.truncate(n),
        }
    }
    let end = path.iter().enumerate().filter(|&(_, &c)| c == u16::from(b'\\')).nth(3)?.0;
    path.truncate(end);
    path.push(0);
    // SAFETY: a NUL-terminated path; no access is asked, only queries.
    let handle = unsafe {
        CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a handle we just opened and nobody else owns; closed on drop.
    let volume = unsafe { std::fs::File::from_raw_handle(handle) };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut size = 0u32;
    // SAFETY: both buffers are the sizes passed; the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            (&raw mut answer).cast(),
            size_of_val(&answer) as u32,
            &mut size,
            std::ptr::null_mut(),
        )
    };
    (ok != 0 && size as usize >= size_of_val(&answer)).then_some(answer.IncursSeekPenalty)
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
    /// Workers that started; zero when every spawn failed, so
    /// [`scheduler`] reports none instead of queueing work no worker runs.
    workers_started: AtomicUsize,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const PRIORITY_CLASSES: usize = 4;
const COST: [u64; PRIORITY_CLASSES] = [1000, 100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;
/// Maximum smaller requests that may bypass a blocked minimum-virtual-time
/// winner before `Lanes::start` pauses bypasses so in-flight staging drains.
const MAX_HOL_BYPASS: usize = 4;

#[derive(Clone, Copy)]
struct BlockedWinner {
    lane: u64,
    seq: u64,
    bypasses: usize,
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    destinations: destinations::Destinations,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Blocked minimum-virtual-time winner and its bypass count for HoL fairness.
    blocked: Option<BlockedWinner>,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; PRIORITY_CLASSES],
    now: u64,
    lane_now: [u64; PRIORITY_CLASSES],
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started (with when they
    /// were submitted, and their destination: [`Command::Read`]), status
    /// entries not written, reads running, and failures not yet reported.
    reads: VecDeque<(u64, QueuedRequest, Stamp, Option<Destination>)>,
    statuses: VecDeque<(u64, Status)>,
    /// Reads running, each with its destination range if it names an
    /// address ([`Request::address_destination`]).
    running: BTreeMap<u64, Option<(usize, usize)>>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
}

// SAFETY: requests point into title memory and our own objects; file sources
// and status arrays count their references atomically, and title buffers stay
// valid until the title has seen them complete.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    staging: u64,
    queued: Stamp,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn total_ram_gib() -> Option<u64> {
    None
}

/// Physical-RAM worker tiers matching `larp_gpu::pipeline::make::memory_cap`.
///
/// Unset `LARP_DSTORAGE_WORKERS` shares system RAM with concurrent host
/// D3D12 pipeline compilation (~400–600 MiB working set per compile worker,
/// capped by the same tiers) and DirectStorage staging (`STAGING` = 32 MiB
/// default, plus per-worker decode allocations and thread stacks). Bounding
/// default decompression workers to `memory_cap(ram_gib)` (4 at <=16 GiB,
/// 6 at <=24 GiB, 12 at <=32 GiB, 16 at <=64 GiB, 24 above, 8 if unknown;
/// `GlobalMemoryStatusEx` rounds `ullTotalPhys >> 30` down, so 16/24/32/64 GiB
/// hosts typically report 15/23/31/63 GiB) prevents thread/allocator pressure
/// on high-core-count, 16–32 GiB PCs while workers run at
/// `THREAD_PRIORITY_BELOW_NORMAL`. Explicit `LARP_DSTORAGE_WORKERS` /
/// `DARNER_DSTORAGE_WORKERS` stays uncapped by RAM (`clamp(1, 64)`).
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

fn dstorage_workers_for(ram_gib: Option<u64>, parallelism: usize) -> usize {
    parallelism.max(1).min(memory_cap(ram_gib))
}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    destinations: Default::default(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: staging_override().unwrap_or(STAGING),
                    starved: false,
                    blocked: None,
                    clock: [0; PRIORITY_CLASSES],
                    now: 0,
                    lane_now: [0; PRIORITY_CLASSES],
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
                workers_started: AtomicUsize::new(0),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get());
        let ram_capped = dstorage_workers_for(total_ram_gib(), parallelism);
        let default_workers = if larp_gpu::host_is_uma() {
            ram_capped.min(4)
        } else {
            ram_capped
        };
        let workers = std::env::var("LARP_DSTORAGE_WORKERS")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_WORKERS"))
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 64))
            .unwrap_or(default_workers);
        let started = (0..workers)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(|| work(scheduler))
                    .is_ok()
            })
            .count();
        scheduler.workers_started.store(started, Ordering::Release);
        tracing::debug!(workers = started, "dstorage: workers");
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(stats::report);
    });
    available(scheduler)
}

/// The scheduler itself once a worker runs; none when none started, so
/// requests fail instead of waiting on `finished` for a worker that never ran.
fn available(scheduler: &'static Scheduler) -> Option<&'static Scheduler> {
    (scheduler.workers_started.load(Ordering::Acquire) > 0).then_some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Keeps BCPack requests' decoded bytes in `dir` (a folder of the cache)
/// across runs ([`store`]).
pub fn use_cache(dir: std::path::PathBuf) {
    store::open(dir);
}

/// Requests waiting for a worker and running, over every queue.
#[cfg(feature = "diagnostics")]
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler) {
    #[cfg(windows)]
    // SAFETY: pseudo-handle is valid for the current thread; keep decompression below title threads.
    unsafe {
        windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
        );
    }
    let mut lanes = scheduler.lock();
    loop {
        let Some(job) = lanes.start() else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(lanes);
        lanes = run_job(scheduler, job, execute, larp_gpu::mips::landed);
    }
}

/// Runs one started job to its finish: the request, the early staging
/// release for a buffer destination, the mip landing, then `finish`.
/// A panic in the request or the landing fails the request
/// ([`WORKER_PANICKED`]) instead of killing this worker, after whose
/// death no job of its running ones would finish: their staging would
/// never be freed, their status never written, and their lane never
/// closed. So `finish` runs on every path, and the job's staging is
/// released exactly once on each of them: either the early
/// [`Lanes::release_staging`] takes it (zeroing `job.staging`, so
/// `finish` subtracts nothing), or `finish` subtracts it; `finish`
/// also removes the job from its lane's `running` set, once.
///
/// Returns the lock `finish` left held, which `work` takes its next
/// job under.
fn run_job<'a>(
    scheduler: &'a Scheduler,
    mut job: Job,
    execute: fn(&Request, Option<&Destination>) -> Result<Served, HRESULT>,
    landed: fn(Destination, bool),
) -> MutexGuard<'a, Lanes> {
    stats::started(job.queued);
    let mut result = execute_guarded(&job, execute);
    // Release source staging budget before synchronous mip landing so another
    // queued read can enter staging without waiting on GPU upload scheduling.
    if matches!(job.into, Some(Destination::Buffer(_))) && job.staging > 0 {
        let mut lanes = scheduler.lock();
        lanes.release_staging(&mut job);
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
    }
    // A read into a mip handle's transient buffer: its bytes are in
    // (or failed), and the buffer it completes is detiled and its copy
    // queued here, before the status entry after it is written
    // (`Lanes::finish`): a view the title writes after the status never
    // names a level whose copy is not queued. Its hold on the buffer's
    // memory goes with it.
    let landed_panicked = match job.into.take() {
        Some(into) => landed_guarded(&job, into, result.is_ok(), landed),
        None => false,
    };
    if landed_panicked && result.is_ok() {
        result = Err(WORKER_PANICKED);
    }
    stats::finished(&job.request, *result.as_ref().unwrap_or(&Served::Failed));
    // Release the file handle before taking the scheduler lock and before
    // `Lanes::finish` publishes status completion.
    job.request.release_file();
    let mut lanes = scheduler.lock();
    lanes.finish(&job, result.map(drop));
    if std::mem::take(&mut lanes.starved) {
        scheduler.work.notify_all();
    }
    scheduler.finished.notify_all();
    lanes
}

/// `execute` with its panic caught: the request fails
/// ([`WORKER_PANICKED`], said here) and this worker lives to its
/// `finish` in [`run_job`]. The request runs without the scheduler
/// lock held and the job is only read, so unwinding out of it leaves
/// nothing of the scheduler's locked or borrowed. It costs nothing
/// when the request returns: `catch_unwind` consults the unwind
/// table only on a panic.
fn execute_guarded(
    job: &Job,
    execute: fn(&Request, Option<&Destination>) -> Result<Served, HRESULT>,
) -> Result<Served, HRESULT> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(&job.request, job.into.as_ref()))) {
        Ok(result) => result,
        Err(payload) => {
            tracing::error!(
                lane = job.lane,
                seq = job.seq,
                options = format_args!("{:#x}", job.request.options),
                offset = job.request.offset,
                source_size = job.request.source_size,
                destination_size = job.request.destination_size,
                intermediate_size = job.request.intermediate_size,
                tag = job.request.tag,
                name = text(job.request.name),
                panic = panic_text(&*payload),
                hr = format_args!("{:#010x}", WORKER_PANICKED as u32),
                "dstorage: request panicked; failing it and keeping the worker"
            );
            Err(WORKER_PANICKED)
        }
    }
}

/// `larp_gpu::mips::landed` with its panic caught (and said): whether
/// it panicked. As in [`execute_guarded`], no scheduler lock is held.
fn landed_guarded(job: &Job, into: Destination, ok: bool, landed: fn(Destination, bool)) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| landed(into, ok))) {
        Ok(()) => false,
        Err(payload) => {
            tracing::error!(
                lane = job.lane,
                seq = job.seq,
                ok,
                destination_size = job.request.destination_size,
                name = text(job.request.name),
                panic = panic_text(&*payload),
                hr = format_args!("{:#010x}", WORKER_PANICKED as u32),
                "dstorage: landing a read panicked; failing the request and keeping the worker"
            );
            true
        }
    }
}

/// A caught panic's message, for the log.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown".to_owned()
    }
}

impl Lanes {
    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). If the winning lane's
    /// front request exceeds remaining staging, allows up to `MAX_HOL_BYPASS`
    /// smaller front requests from other lanes to bypass, then pauses bypasses
    /// until in-flight staging drains enough for the blocked winner (or
    /// `staged == 0` for oversized requests).
    fn start(&mut self) -> Option<Job> {
        if let Some(blocked) = self.blocked {
            let still_front = self
                .lanes
                .get(&blocked.lane)
                .and_then(|l| l.reads.front())
                .is_some_and(|(seq, ..)| *seq == blocked.seq);
            if !still_front {
                self.blocked = None;
            }
        }

        let clock = self.clock;
        let staged = self.staged;
        let staging = self.staging;
        let key = |l: &Lane, seq: u64| (clock[l.class], l.class, l.clock, seq);
        let fits = |bytes: u64| staged == 0 || staged.saturating_add(bytes) <= staging;

        let (_, winner_id, winner_seq, winner_staging) = self
            .lanes
            .iter()
            .filter_map(|(&id, l)| {
                let (seq, req, _, _) = l.reads.front()?;
                Some((key(l, *seq), id, *seq, staging_bytes(req)))
            })
            .min_by_key(|&(k, _, _, _)| k)?;

        let id = if fits(winner_staging) {
            if self.blocked.is_some_and(|b| b.seq == winner_seq) {
                self.blocked = None;
            }
            winner_id
        } else {
            // Preserve accumulated bypasses if another blocked leader takes
            // over while `staged > 0` so alternating leaders cannot starve.
            let bypasses = self.blocked.map_or(0, |b| b.bypasses);
            if self.blocked.is_none_or(|b| b.seq != winner_seq) {
                self.blocked = Some(BlockedWinner {
                    lane: winner_id,
                    seq: winner_seq,
                    bypasses,
                });
            }
            if bypasses >= MAX_HOL_BYPASS {
                self.starved = true;
                stats::refused();
                return None;
            }
            let Some(bypass_id) = self
                .lanes
                .iter()
                .filter_map(|(&id, l)| {
                    let (seq, req, _, _) = l.reads.front()?;
                    fits(staging_bytes(req)).then_some((key(l, *seq), id))
                })
                .min_by_key(|&(k, _)| k)
                .map(|(_, id)| id)
            else {
                self.starved = true;
                stats::refused();
                return None;
            };
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            bypass_id
        };
        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let (seq, request, queued, into) = lane.reads.pop_front()?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            into,
            staging,
            queued,
        })
    }

    fn release_staging(&mut self, job: &mut Job) {
        self.staged -= std::mem::take(&mut job.staging);
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            if let Some(dest) = lane.running.remove(&job.seq) { self.destinations.remove(dest); }
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers (on the title's
    /// Submit, or because the queue fills).
    fn submit(&mut self, id: u64) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let now = Stamp::now();
        for command in lane.unsubmitted.drain(..) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => lane.reads.push_back((seq, request, now, into)),
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
            }
        }
        lane.flush();
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 2).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeMap::new(),
            failures: BTreeMap::new(),
            closed: false,
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first_key_value().map(|r| *r.0)).any(|s| s < seq) {
                return;
            }
            let Some((_, status)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            stats::status_written(status.submitted);
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Plain file reads have a bounce buffer too;
/// zlib before BCPack also holds the inflated source alongside the input.
fn staging_bytes(request: &Request) -> u64 {
    let file = request.options & MEMORY_SOURCE == 0;
    let two_stages = request.options & ZLIB != 0 && request.options & BCPACK != 0;
    u64::from(file) * u64::from(request.source_size)
        + u64::from(two_stages) * u64::from(request.intermediate_size)
}

/// Notifies `larp_gpu::mips` that an unrun read's transient mip buffer failed
/// so its buffer and open mip-change counter are released. Must be called
/// without holding the scheduler lock.
fn drop_unrun(command: Command) {
    if let Command::Read(_, Some(into)) = command {
        larp_gpu::mips::landed(into, false);
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut dropped = Vec::new();
    let mut dropped_requests = Vec::new();
    let mut lanes = scheduler.lock();
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    for command in lane.unsubmitted.drain(..) {
        if let Command::Read(r, into) = command {
            destinations.remove(r.address_destination());
            dropped_requests.push(r);
            if let Some(into) = into {
                dropped.push(into);
            }
        }
    }
    for (_, r, _, into) in lane.reads.drain(..) {
        destinations.remove(r.address_destination());
        dropped_requests.push(r);
        if let Some(into) = into {
            dropped.push(into);
        }
    }
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
    drop(lanes);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers (such a request fails, [`execute`]).
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    _page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

impl Request {
    /// The range of title memory the read writes, if it names it by address
    /// (not with `PAGE_DESTINATION`).
    fn address_destination(&self) -> Option<(usize, usize)> {
        (self.options & PAGE_DESTINATION == 0).then_some((self.destination as usize, self.destination_size as usize))
    }

    /// Our file object for a file-backed request (`None` for memory sources,
    /// unsupported options that never dereference `source`, or null).
    fn file_source(&self) -> Option<*mut Instance<File>> {
        (self.options & !(ZLIB | BCPACK) == 0 && !self.source.is_null())
            .then(|| self.source.cast_mut().cast())
    }
}

/// A queued read request, holding a reference on its file source (if any) so
/// releasing an `IDStorageFile` after enqueueing cannot free it while the
/// request is still queued or running.
struct QueuedRequest {
    request: Request,
}

impl QueuedRequest {
    fn new(request: Request) -> Self {
        if let Some(file) = request.file_source() {
            add_ref_instance(file);
        }
        Self { request }
    }

    /// Releases the held file reference early (outside the scheduler lock and
    /// before status completion is published).
    fn release_file(&mut self) {
        if let Some(file) = self.request.file_source() {
            self.request.source = std::ptr::null();
            release(file);
        }
    }
}

impl Drop for QueuedRequest {
    fn drop(&mut self) {
        self.release_file();
    }
}

impl std::ops::Deref for QueuedRequest {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// Whether a read the layer serves, enqueued and not finished or dropped,
/// writes title memory in `[at, at + len)` by address: the streaming
/// allocator's question before it hands a released block out again
/// (`larp_gpu::pager` `install`).
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    let Some(scheduler) = scheduler() else {
        return false;
    };
    scheduler.lock().destinations.meets(at, len)
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
/// The destination is physical pages: the title's streaming pager's pool
/// named its pages so, and it does not run (`larp_gpu::pager`), so every
/// read names its destination by address. A request with it fails, said
/// once ([`execute`]).
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

enum Command {
    /// A read, with where its address destination lies, asked at its
    /// enqueue (`larp_gpu::mips::destination`; none for page
    /// destinations): from then on the request names that memory, and one
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`larp_gpu::mips::landed`) or is dropped
    /// unrun (a queue closed).
    Read(QueuedRequest, Option<Destination>),
    Status(Status),
}


/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// When the title submitted it.
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let into = request
        .address_destination()
        .map(|(at, len)| larp_gpu::mips::destination(at, len));
    queue(this, Command::Read(QueuedRequest::new(request), into));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(
        this,
        Command::Status(Status {
            array,
            index,
            submitted: Stamp::now(),
        }),
    );
}

/// Adds a command to the queue; blocks while the queue is full. A queue's
/// requests start at the title's Submit and not before.
///
/// The title fills a batch of up to 4,095 requests into a queue of 4,159
/// (`g_xmem_stream_batch_request_limit` 4095, set by sub_1428CB7D0; the
/// queue line in the log says its capacity) and only at its own Submit
/// (`xmem_pager_submit_vfn` 0x1400E88F0) makes their destinations: first
/// `xmem_pager_flush` 0x140F2C470 maps the batch's pages in its CPU window
/// (`XMemMapPhysicalPagesScatter`) and its GPU window (the page-mapping
/// copies) and writes each mapped page's physical frame into
/// `g_xmem_pager_page_frames` (`xmem_pager_set_page_frame` 0x1455AA6A0,
/// called only there), the array a page-destination request names; then
/// it enqueues the status entry and submits. A request started before
/// that reads the page array of the last mapping of those pages (no code
/// clears an entry when a page is unmapped: `xmem_pager_take_page_frame`
/// 0x14221BA60 leaves it) or zeros (`filled`), and an address destination
/// in the CPU window is written before its pages are mapped there: the
/// bytes go to the pages of the range's previous owner, and the pages the
/// title's resource gets keep what they held. The title sees the request
/// complete all the same and places the resource.
///
/// A queue submits on its own only when it is full and the title could
/// otherwise wait for room forever (never with the title's batches, which
/// fit).
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        drop_unrun(command);
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            drop(lanes);
            drop_unrun(command);
            return; // closed: dropped (a status releases its array; mip reads land failed)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with commands the title has not submitted: nothing would
        // ever make room. They go now.
        if !lane.unsubmitted.is_empty() {
            lanes.submit(id);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        drop(lanes);
        drop_unrun(command);
        return;
    };
    if let Command::Read(r, _) = &command { destinations.add(r.address_destination()); }
    lane.unsubmitted.push(command);
}

extern "system" fn submit(this: QueueRef) {
    let _zone = larp_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::trace!(commands = pending, "dstorage: submit");
    lanes.submit(id);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// A short actionable hint for common source-data failures.
fn failure_hint(hr: HRESULT) -> Option<&'static str> {
    match hr {
        INVALID_DATA => Some(
            "the compressed source was rejected as invalid; if this repeats for one title, verify its game files",
        ),
        END_OF_FILE => Some(
            "the requested range extends past the source length; check the request offset and file size",
        ),
        _ => None,
    }
}

/// A file's name for a log line: its last path component, with both `/` and
/// `\` taken as separators, trailing separators dropped and a drive-relative
/// `X:` prefix removed. Only a directory prefix is dropped: the component
/// itself is title-supplied data and may be anything. It is logged with `?`,
/// which escapes control characters instead of letting them break the line.
fn file_name(path: &str) -> &str {
    // A drive-relative `X:name` has no separator before its colon, and the
    // drive is not part of the name. Strip it before the last component is
    // taken: a colon later in the path can belong to that component
    // (`C:\dir\a:stream`).
    let path = match path.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() => {
            rest
        }
        _ => path,
    };
    let path = path.trim_end_matches(['\\', '/']);
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Says why a request failed; its result. `file` is the identity of the file
/// the request reads, when its source is one of ours and has already been
/// used as a file (the title keeps it open until the request completes): the
/// line then names the file and its size, never a directory. A memory source,
/// a plain copy and an early validation error have no identity and get no
/// such fields.
fn fail(request: &Request, file: Option<&store::FileId>, hr: HRESULT, why: &str) -> HRESULT {
    match file {
        Some(file) => tracing::warn!(
            options = format_args!("{:#x}", request.options),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            file = ?file_name(file.path()),
            file_size = file.size(),
            hr = format_args!("{:#010x}", hr as u32),
            hint = ?failure_hint(hr),
            "dstorage: request failed: {why}"
        ),
        None => tracing::warn!(
            options = format_args!("{:#x}", request.options),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            hr = format_args!("{:#010x}", hr as u32),
            hint = ?failure_hint(hr),
            "dstorage: request failed: {why}"
        ),
    }
    hr
}

/// Reads, inflates and/or unpacks, and writes one request; how it was
/// served.
fn execute(request: &Request, into: Option<&Destination>) -> Result<Served, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| fail(request, None, hr, why);
    if options & PAGE_DESTINATION != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                options = format_args!("{options:#x}"),
                destination_size = request.destination_size,
                name = text(request.name),
                "dstorage: requests that name their destination by physical pages are not supported: they fail \
                 with their destinations unwritten"
            );
        });
        return Err(E_NOTIMPL);
    }
    if options & !(ZLIB | BCPACK | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        if !matches!(into, Some(Destination::Title | Destination::Buffer(_))) {
            return Err(fail(E_INVALIDARG, "copying"));
        }
        // A file read into a title address is the kernel's write, and the
        // kernel does not fault into the GPU side's guard: a block guarded
        // again between `kernel_write_begins` and the read (the guard over all
        // the views of a page protects other views from other threads) made
        // the read fail with ERROR_INVALID_USER_BUFFER, and the title stops
        // at the failed request (runs amd-C and amd-C2, seconds after the
        // world's first frame). It is read beside and copied in: our copy
        // faults into the guard like the title's own writes.
        // Opening title pages before file I/O leaves them exposed throughout
        // the disk wait, and reports a write even if no bytes could be read.
        let bytes = if options & MEMORY_SOURCE == 0 {
            Some(read_file_bytes(request).map_err(|hr| fail(hr, "reading the plain source"))?)
        } else { None };
        return stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                if let Some(data) = &bytes { out.copy_from_slice(data); }
                else { read_into(request, out)?; }
                Ok(size)
            })
        })
        .map(|()| Served::Plain)
        .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    // The store: a BCPack request from a file it holds is written from
    // there, through the same destination path as a decode.
    let file = file_id(request);
    let wanted = store::wanted(request, file);
    let stored = wanted.as_ref().and_then(|w| stats::timed(Phase::Store, || w.get()));
    if let (Some(wanted), Some(stored)) = (&wanted, stored) {
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = vec![0; size];
            let n = unpacked_source(request, bc, file)
                .and_then(|source| unpack(request, bc, tables, &source, &mut decoded, file))
                .ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let n = bytes.len().min(size);
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })
        })?;
        return Ok(Served::Stored);
    }
    let source = unpacked_source(request, bc, file)?;
    let mut kept = None;
    stats::timed(Phase::Write, || {
        into_destination(request, into, size, |out| {
            let n = unpack(request, bc, tables, &source, out, file)?;
            if let Some(wanted) = &wanted {
                kept = stats::timed(Phase::Store, || wanted.keep(&out[..n]));
            }
            Ok(n)
        })
    })?;
    if let (Some(wanted), Some(kept)) = (wanted, kept) {
        wanted.put(kept);
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// The store's name for a request's file (none for a memory source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .id
        .as_ref()
}

/// A compressed request's source as the last stage takes it: read, and
/// with zlib before BCPack (the console's order) inflated.
fn unpacked_source(
    request: &Request,
    bc: u8,
    file: Option<&store::FileId>,
) -> Result<SourceBytes, HRESULT> {
    let two_stages = bc != 0 && request.options & ZLIB != 0;
    if two_stages && request.options & MEMORY_SOURCE == 0 {
        let intermediate_len = request.intermediate_size as usize;
        let (source, reservation) = read_file_bytes_with_headroom(request, intermediate_len)
            .map_err(|hr| fail(request, file, hr, "reading the source"))?;
        let mut packed = ScratchBuf::from_reservation(intermediate_len, reservation);
        let n = inflate(&source, packed.as_mut_slice()).map_err(|hr| fail(request, file, hr, "zlib"))?;
        packed.truncate(n);
        return Ok(SourceBytes::Scratch(packed));
    }
    let source =
        read_source(request).map_err(|hr| fail(request, file, hr, "reading the source"))?;
    if two_stages {
        let mut packed = ScratchBuf::take(ScratchSlot::Intermediate, request.intermediate_size as usize);
        let n = inflate(&source, packed.as_mut_slice()).map_err(|hr| fail(request, file, hr, "zlib"))?;
        packed.truncate(n);
        return Ok(SourceBytes::Scratch(packed));
    }
    Ok(source)
}

/// The last stage into `out` (the destination's size): BCPack with
/// `tables`, else zlib. Returns the bytes it produced.
fn unpack(
    request: &Request,
    bc: u8,
    tables: Option<&Tables>,
    source: &[u8],
    out: &mut [u8],
    file: Option<&store::FileId>,
) -> Result<usize, HRESULT> {
    match tables {
        Some(tables) => stats::timed(Phase::Unpack, || bcpack::decode(bc, source, out, tables))
            .map(|()| out.len())
            .map_err(|e| fail(request, file, INVALID_DATA, &e.to_string())),
        None => inflate(source, out).map_err(|hr| fail(request, file, hr, "zlib")),
    }
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || inflate_into(source, out))
}

fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why}");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::trace!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables larp ships with.
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// Largest per-worker scratch buffer retained per slot between requests
/// (4 MiB per slot). Larger outlier requests allocate and free immediately
/// without evicting warm thread-local buffers while budget permits.
const SCRATCH_RETAIN_CAP: usize = 4 << 20;

/// Process-wide ceiling on combined active, retained, and in-flight evicting
/// scratch bytes across all workers (64 MiB), independent of
/// `LARP_DSTORAGE_STAGING_MB`. Requests above this single-buffer ceiling drain
/// all other active, idle, and evicting buffers before running alone so they
/// cannot deadlock.
const PROCESS_SCRATCH_BUDGET: usize = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScratchSlot {
    /// Compressed or plain file read bounce buffer.
    Source,
    /// Intermediate buffer between zlib inflate and BCPack decode.
    Intermediate,
}

impl ScratchSlot {
    const fn index(self) -> usize {
        match self {
            Self::Source => 0,
            Self::Intermediate => 1,
        }
    }
}

struct WorkerScratch {
    source: Vec<u8>,
    intermediate: Vec<u8>,
    active: usize,
    #[cfg(test)]
    allocs: usize,
    #[cfg(test)]
    waiting_need: usize,
}

impl WorkerScratch {
    const fn new() -> Self {
        Self {
            source: Vec::new(),
            intermediate: Vec::new(),
            active: 0,
            #[cfg(test)]
            allocs: 0,
            #[cfg(test)]
            waiting_need: 0,
        }
    }

    fn slot(&self, slot: ScratchSlot) -> &Vec<u8> {
        match slot {
            ScratchSlot::Source => &self.source,
            ScratchSlot::Intermediate => &self.intermediate,
        }
    }

    fn slot_mut(&mut self, slot: ScratchSlot) -> &mut Vec<u8> {
        match slot {
            ScratchSlot::Source => &mut self.source,
            ScratchSlot::Intermediate => &mut self.intermediate,
        }
    }
}

struct ScratchPool {
    active_bytes: usize,
    retained_bytes: usize,
    evicting_bytes: usize,
    workers: Vec<Option<WorkerScratch>>,
    free_ids: Vec<usize>,
    evict_cursor: usize,
}

impl ScratchPool {
    const fn new() -> Self {
        Self {
            active_bytes: 0,
            retained_bytes: 0,
            evicting_bytes: 0,
            workers: Vec::new(),
            free_ids: Vec::new(),
            evict_cursor: 0,
        }
    }

    fn total_bytes(&self) -> usize {
        self.active_bytes
            .saturating_add(self.retained_bytes)
            .saturating_add(self.evicting_bytes)
    }

    fn worker(&self, id: Option<usize>) -> Option<&WorkerScratch> {
        self.workers.get(id?)?.as_ref()
    }

    fn worker_mut(&mut self, id: Option<usize>) -> Option<&mut WorkerScratch> {
        self.workers.get_mut(id?)?.as_mut()
    }

    fn worker_active(&self, id: Option<usize>) -> usize {
        self.worker(id).map_or(0, |w| w.active)
    }

    fn slot_needed_new(&self, worker_id: Option<usize>, slot: ScratchSlot, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        if len <= SCRATCH_RETAIN_CAP
            && self.worker(worker_id).is_some_and(|w| w.slot(slot).capacity() >= len)
        {
            return 0;
        }
        target_capacity(len)
    }

    /// Evicts idle retained TLS buffers (other workers first, then unprotected
    /// slots of the requesting worker) until `need` bytes are queued for
    /// out-of-lock drop or no evictable idle buffers remain.
    ///
    /// Evicted capacities stay charged to `evicting_bytes` until
    /// [`drop_evicted`] frees the backing vectors outside the lock.
    fn evict_idle(
        &mut self,
        mut need: usize,
        protected: Option<(usize, [bool; 2])>,
    ) -> (Vec<Vec<u8>>, usize) {
        let mut evicted = Vec::new();
        let mut evicting = 0usize;
        let len = self.workers.len();
        if len == 0 || need == 0 {
            return (evicted, evicting);
        }
        let self_id = protected.map(|(id, _)| id);
        'evict: for include_self in [false, true] {
            for step in 0..len {
                if need == 0 {
                    break 'evict;
                }
                let id = (self.evict_cursor + step) % len;
                if include_self != (self_id == Some(id)) {
                    continue;
                }
                let Some(worker) = self.workers[id].as_mut() else {
                    continue;
                };
                for (idx, slot) in [&mut worker.source, &mut worker.intermediate].into_iter().enumerate() {
                    if need == 0 {
                        break;
                    }
                    if self_id == Some(id) && protected.is_some_and(|(_, keep)| keep[idx]) {
                        continue;
                    }
                    let cap = slot.capacity();
                    if cap > 0 {
                        self.retained_bytes -= cap;
                        self.evicting_bytes += cap;
                        evicting += cap;
                        need = need.saturating_sub(cap);
                        evicted.push(std::mem::take(slot));
                    }
                }
            }
            if !include_self {
                self.evict_cursor = (self.evict_cursor + 1) % len;
            }
        }
        if !evicted.is_empty() {
            stats::scratch_evict(evicted.len());
        }
        (evicted, evicting)
    }

    /// Evicts any retained slot of `worker_id` among `requests` whose capacity
    /// exceeds `target_capacity(len)` when shrinking back to target capacity
    /// covers `overflow` or the worker is about to run alone.
    fn evict_oversized_self(
        &mut self,
        worker_id: Option<usize>,
        requests: [(ScratchSlot, usize); 2],
        overflow: usize,
        running_alone: bool,
    ) -> (Vec<Vec<u8>>, usize) {
        let ScratchPool {
            retained_bytes,
            evicting_bytes,
            workers,
            ..
        } = self;
        let Some(worker) = worker_id.and_then(|id| workers.get_mut(id)?.as_mut()) else {
            return (Vec::new(), 0);
        };
        let mut seen = [false; 2];
        let mut oversized_savings = 0usize;
        let mut to_evict = [None; 2];
        for (target_slot, target_len) in requests {
            if target_len == 0 || target_len > SCRATCH_RETAIN_CAP {
                continue;
            }
            let idx = target_slot.index();
            if seen[idx] {
                continue;
            }
            seen[idx] = true;
            let cap = worker.slot(target_slot).capacity();
            let target_cap = target_capacity(target_len);
            if cap > target_cap {
                oversized_savings += cap - target_cap;
                to_evict[idx] = Some(target_slot);
            }
        }
        if oversized_savings == 0 || (overflow > oversized_savings && !running_alone) {
            return (Vec::new(), 0);
        }
        let mut evicted = Vec::new();
        let mut evicting = 0usize;
        for target_slot in to_evict.into_iter().flatten() {
            let slot = worker.slot_mut(target_slot);
            let cap = slot.capacity();
            if cap > 0 {
                *retained_bytes -= cap;
                *evicting_bytes += cap;
                evicting += cap;
                evicted.push(std::mem::take(slot));
            }
        }
        if !evicted.is_empty() {
            stats::scratch_evict(evicted.len());
        }
        (evicted, evicting)
    }
}

struct ScratchCoordinator {
    pool: Mutex<ScratchPool>,
    avail: Condvar,
}

static SCRATCH: ScratchCoordinator = ScratchCoordinator {
    pool: Mutex::new(ScratchPool::new()),
    avail: Condvar::new(),
};

#[cfg(feature = "diagnostics")]
fn scratch_bytes_now() -> (usize, usize, usize) {
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    (pool.active_bytes, pool.retained_bytes, pool.evicting_bytes)
}

/// Drops `evicted` outside `pool` while `evicting` remains charged in
/// `evicting_bytes` so physical pages return to the allocator before waiters
/// can reserve them, then re-acquires `pool`, clears `evicting_bytes`, and
/// notifies waiters.
fn drop_evicted<'a>(
    mut pool: MutexGuard<'a, ScratchPool>,
    evicted: Vec<Vec<u8>>,
    evicting: usize,
    _worker_id: Option<usize>,
) -> MutexGuard<'a, ScratchPool> {
    debug_assert_eq!(evicted.iter().map(Vec::capacity).sum::<usize>(), evicting);
    drop(pool);
    #[cfg(test)]
    queue_tests::pause_before_eviction_drop(&evicted, _worker_id);
    drop(evicted);
    pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.evicting_bytes -= evicting;
    SCRATCH.avail.notify_all();
    pool
}

struct ThreadSlot(usize);

impl ThreadSlot {
    fn new() -> Self {
        let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
        let id = if let Some(id) = pool.free_ids.pop() {
            pool.workers[id] = Some(WorkerScratch::new());
            id
        } else {
            let id = pool.workers.len();
            pool.workers.push(Some(WorkerScratch::new()));
            id
        };
        Self(id)
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut worker) = pool.workers[self.0].take() else {
            return;
        };
        let mut evicted = Vec::new();
        let mut evicting = 0usize;
        for slot in [&mut worker.source, &mut worker.intermediate] {
            let cap = slot.capacity();
            if cap > 0 {
                pool.retained_bytes -= cap;
                pool.evicting_bytes += cap;
                evicting += cap;
                evicted.push(std::mem::take(slot));
            }
        }
        if !evicted.is_empty() {
            pool = drop_evicted(pool, evicted, evicting, Some(self.0));
        }
        pool.free_ids.push(self.0);
    }
}

thread_local! {
    static WORKER_SLOT: ThreadSlot = ThreadSlot::new();
}

fn target_capacity(len: usize) -> usize {
    if len == 0 {
        0
    } else if len <= SCRATCH_RETAIN_CAP {
        len.checked_next_power_of_two()
            .map_or(SCRATCH_RETAIN_CAP, |n| n.min(SCRATCH_RETAIN_CAP))
    } else {
        len
    }
}

fn alloc_scratch_vec(len: usize, reservation: &mut ScratchReservation) {
    #[cfg(test)]
    maybe_panic_before_scratch_alloc();

    let reserved = reservation.reserved;
    let worker_id = reservation.worker_id;
    let buf = if len <= SCRATCH_RETAIN_CAP {
        let mut v = Vec::with_capacity(reserved);
        v.resize(len, 0);
        v
    } else {
        vec![0u8; len]
    };
    let actual = buf.capacity();
    if cfg!(test) || actual != reserved {
        let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if let Some(w) = pool.worker_mut(worker_id) {
            w.allocs += 1;
        }
        if actual != reserved {
            pool.active_bytes = pool.active_bytes - reserved + actual;
            if let Some(w) = pool.worker_mut(worker_id) {
                w.active = w.active - reserved + actual;
            }
            // Keep the guard aligned with the capacity charged to the pool
            // before any later operation can unwind.
            reservation.reserved = actual;
            stats::scratch_peak(pool.total_bytes());
        }
    }
    reservation.buf = buf;
    reservation.reserved = actual;
    stats::scratch_alloc(len > SCRATCH_RETAIN_CAP);
}

fn release_or_retain(
    mut buf: Vec<u8>,
    reserved: usize,
    slot: ScratchSlot,
    worker_id: Option<usize>,
) {
    if reserved == 0 && buf.capacity() == 0 {
        return;
    }
    // Free oversized buffers outside the lock before releasing active budget so
    // physical pages return before the next waiting worker allocates.
    if buf.capacity() > SCRATCH_RETAIN_CAP {
        drop(buf);
        buf = Vec::new();
    }
    let mut discarded = Vec::new();
    let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    let ScratchPool {
        active_bytes,
        retained_bytes,
        evicting_bytes,
        workers,
        ..
    } = &mut *pool;
    *active_bytes -= reserved;
    if let Some(worker) = worker_id.and_then(|id| workers.get_mut(id)?.as_mut()) {
        worker.active -= reserved;
        let retain_cap = buf.capacity();
        if retain_cap > 0 && retain_cap <= SCRATCH_RETAIN_CAP {
            let retained = worker.slot_mut(slot);
            let old_cap = retained.capacity();
            if retain_cap > old_cap || (retain_cap == old_cap && buf.len() > retained.len()) {
                let delta = retain_cap - old_cap;
                let total_after = active_bytes
                    .saturating_add(*retained_bytes)
                    .saturating_add(*evicting_bytes)
                    .saturating_add(retain_cap);
                if total_after <= PROCESS_SCRATCH_BUDGET {
                    *retained_bytes += delta;
                    discarded = std::mem::replace(retained, buf);
                    buf = Vec::new();
                }
            }
        }
    }
    let mut evicted = Vec::new();
    let mut evicting = 0usize;
    for vec in [buf, discarded] {
        let cap = vec.capacity();
        if cap > 0 {
            *evicting_bytes += cap;
            evicting += cap;
            evicted.push(vec);
        }
    }
    if !evicted.is_empty() {
        drop(drop_evicted(pool, evicted, evicting, worker_id));
    } else {
        drop(pool);
        SCRATCH.avail.notify_all();
    }
}

/// Active budget hold for a second-stage [`ScratchSlot::Intermediate`] buffer,
/// acquired atomically alongside the source read so concurrent two-stage
/// requests cannot exhaust the budget on `Source` and deadlock waiting for
/// `Intermediate`.
struct ScratchReservation {
    buf: Vec<u8>,
    reserved: usize,
    slot: ScratchSlot,
    worker_id: Option<usize>,
    // Bind to the originating thread because Drop updates that thread's slot.
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ScratchReservation {
    const fn empty(slot: ScratchSlot) -> Self {
        Self {
            buf: Vec::new(),
            reserved: 0,
            slot,
            worker_id: None,
            _local: std::marker::PhantomData,
        }
    }
}

impl Drop for ScratchReservation {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        let reserved = std::mem::take(&mut self.reserved);
        release_or_retain(buf, reserved, self.slot, self.worker_id);
    }
}

/// Reusable per-worker byte buffer checked out from [`WORKER_SLOT`] and
/// returned on drop (subject to [`SCRATCH_RETAIN_CAP`] and the process-wide
/// [`PROCESS_SCRATCH_BUDGET`] across both active and retained buffers).
///
/// The backing `Vec<u8>` keeps its high-water initialized length so repeat
/// requests avoid per-request `VirtualAlloc`/`VirtualFree` TLB shootdowns and
/// redundant zero-fills while remaining safe Rust.
struct ScratchBuf {
    buf: Vec<u8>,
    len: usize,
    reserved: usize,
    slot: ScratchSlot,
    worker_id: Option<usize>,
    // Bind to the originating thread because Drop updates that thread's slot.
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ScratchBuf {
    const fn empty(slot: ScratchSlot) -> Self {
        Self {
            buf: Vec::new(),
            len: 0,
            reserved: 0,
            slot,
            worker_id: None,
            _local: std::marker::PhantomData,
        }
    }

    fn take(slot: ScratchSlot, len: usize) -> Self {
        Self::take_with_reservation(slot, len, slot, 0).0
    }

    fn take_with_reservation(
        slot: ScratchSlot,
        len: usize,
        reserve_slot: ScratchSlot,
        reserve_len: usize,
    ) -> (Self, ScratchReservation) {
        debug_assert!(reserve_len == 0 || slot != reserve_slot);
        if len == 0 && reserve_len == 0 {
            return (Self::empty(slot), ScratchReservation::empty(reserve_slot));
        }
        let worker_id = WORKER_SLOT.try_with(|s| s.0).ok();
        let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());

        // Drop undersized warm buffers before accounting for the larger
        // replacement so old and new allocations do not overlap in RAM.
        let mut undersized = Vec::new();
        let mut undersized_bytes = 0usize;
        {
            let ScratchPool {
                retained_bytes,
                evicting_bytes,
                workers,
                ..
            } = &mut *pool;
            if let Some(worker) = worker_id.and_then(|id| workers.get_mut(id)?.as_mut()) {
                for (target_slot, target_len) in [(slot, len), (reserve_slot, reserve_len)] {
                    if target_len > 0 && target_len <= SCRATCH_RETAIN_CAP {
                        let s = worker.slot_mut(target_slot);
                        let cap = s.capacity();
                        if cap > 0 && cap < target_len {
                            *retained_bytes -= cap;
                            *evicting_bytes += cap;
                            undersized_bytes += cap;
                            undersized.push(std::mem::take(s));
                        }
                    }
                }
            }
        }
        if !undersized.is_empty() {
            pool = drop_evicted(pool, undersized, undersized_bytes, worker_id);
        }

        loop {
            let src_need = pool.slot_needed_new(worker_id, slot, len);
            let mid_need = if reserve_len > 0 {
                pool.slot_needed_new(worker_id, reserve_slot, reserve_len)
            } else {
                0
            };
            let need = src_need.saturating_add(mid_need);
            if need == 0 {
                break;
            }
            let this_active = pool.worker_active(worker_id);
            let total = pool.total_bytes();
            if total.saturating_add(need) <= PROCESS_SCRATCH_BUDGET {
                break;
            }
            let overflow = total.saturating_add(need) - PROCESS_SCRATCH_BUDGET;
            let protected = worker_id.map(|id| {
                let mut keep = [false; 2];
                if len > 0 && src_need == 0 {
                    keep[slot.index()] = true;
                }
                if reserve_len > 0 && mid_need == 0 {
                    keep[reserve_slot.index()] = true;
                }
                (id, keep)
            });
            let (evicted, evicting) = pool.evict_idle(overflow, protected);
            if !evicted.is_empty() {
                pool = drop_evicted(pool, evicted, evicting, worker_id);
                continue;
            }
            let running_alone = pool.active_bytes == this_active && pool.evicting_bytes == 0;
            let (evicted, evicting) = pool.evict_oversized_self(
                worker_id,
                [(slot, len), (reserve_slot, reserve_len)],
                overflow,
                running_alone,
            );
            if !evicted.is_empty() {
                pool = drop_evicted(pool, evicted, evicting, worker_id);
                continue;
            }
            if running_alone {
                break;
            }
            #[cfg(test)]
            if let Some(w) = pool.worker_mut(worker_id) {
                w.waiting_need = need;
            }
            stats::scratch_wait();
            pool = SCRATCH.avail.wait(pool).unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            if let Some(w) = pool.worker_mut(worker_id) {
                w.waiting_need = 0;
            }
        }

        let mut checkout = |target_slot: ScratchSlot, target_len: usize| -> (Vec<u8>, usize) {
            if target_len == 0 {
                return (Vec::new(), 0);
            }
            let ScratchPool { active_bytes, retained_bytes, workers, .. } = &mut *pool;
            let worker = worker_id.and_then(|id| workers.get_mut(id)?.as_mut());
            if target_len <= SCRATCH_RETAIN_CAP
                && let Some(worker) = worker
                && worker.slot(target_slot).capacity() >= target_len
            {
                let buf = std::mem::take(worker.slot_mut(target_slot));
                let cap = buf.capacity();
                *retained_bytes -= cap;
                *active_bytes += cap;
                worker.active += cap;
                return (buf, cap);
            }
            let reserved = target_capacity(target_len);
            *active_bytes += reserved;
            if let Some(worker) = worker_id.and_then(|id| workers.get_mut(id)?.as_mut()) {
                worker.active += reserved;
            }
            (Vec::new(), reserved)
        };

        let (src_buf, src_reserved) = checkout(slot, len);
        let (mid_buf, mid_reserved) = checkout(reserve_slot, reserve_len);
        let peak = pool.total_bytes();
        drop(pool);

        // Turn both checked-out reservations into drop guards before any
        // allocation or resize can unwind through execute_guarded.
        let mut src_reservation = ScratchReservation {
            buf: src_buf,
            reserved: src_reserved,
            slot,
            worker_id,
            _local: std::marker::PhantomData,
        };
        let mid_reservation = ScratchReservation {
            buf: mid_buf,
            reserved: mid_reserved,
            slot: reserve_slot,
            worker_id,
            _local: std::marker::PhantomData,
        };
        stats::scratch_peak(peak);

        if len > 0 {
            if src_reservation.buf.capacity() >= len {
                if src_reservation.buf.len() < len {
                    src_reservation.buf.resize(len, 0);
                }
                stats::scratch_reuse();
            } else {
                let old = std::mem::take(&mut src_reservation.buf);
                drop(old);
                alloc_scratch_vec(len, &mut src_reservation);
            }
        }

        let src_buf = std::mem::take(&mut src_reservation.buf);
        let src_reserved = std::mem::take(&mut src_reservation.reserved);
        drop(src_reservation);
        (
            Self {
                buf: src_buf,
                len,
                reserved: src_reserved,
                slot,
                worker_id,
                _local: std::marker::PhantomData,
            },
            mid_reservation,
        )
    }

    fn from_reservation(len: usize, mut res: ScratchReservation) -> Self {
        let slot = res.slot;
        let worker_id = res.worker_id;
        if len == 0 {
            drop(res);
            return Self::empty(slot);
        }
        if res.buf.capacity() >= len {
            if res.buf.len() < len {
                res.buf.resize(len, 0);
            }
            stats::scratch_reuse();
        } else {
            // Keep the reservation charged while releasing any undersized
            // backing buffer and growing it, so unwind always has a guard.
            let old = std::mem::take(&mut res.buf);
            drop(old);
            alloc_scratch_vec(len, &mut res);
        }
        let buf = std::mem::take(&mut res.buf);
        let reserved = std::mem::take(&mut res.reserved);
        drop(res);
        Self {
            buf,
            len,
            reserved,
            slot,
            worker_id,
            _local: std::marker::PhantomData,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buf[..self.len]
    }

    fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }
}

impl std::ops::Deref for ScratchBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Drop for ScratchBuf {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        let reserved = std::mem::take(&mut self.reserved);
        release_or_retain(buf, reserved, self.slot, self.worker_id);
    }
}

#[cfg(test)]
impl std::fmt::Debug for ScratchBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchBuf").field("len", &self.len).finish()
    }
}

#[cfg(test)]
impl PartialEq for ScratchBuf {
    fn eq(&self, other: &Self) -> bool {
        &**self == &**other
    }
}

#[cfg(test)]
impl<const N: usize> PartialEq<[u8; N]> for ScratchBuf {
    fn eq(&self, other: &[u8; N]) -> bool {
        &**self == other.as_slice()
    }
}

#[cfg(test)]
impl<const N: usize> PartialEq<&[u8; N]> for ScratchBuf {
    fn eq(&self, other: &&[u8; N]) -> bool {
        &**self == other.as_slice()
    }
}

#[cfg(test)]
impl PartialEq<[u8]> for ScratchBuf {
    fn eq(&self, other: &[u8]) -> bool {
        &**self == other
    }
}

/// Source bytes for the decode stage: either borrowed directly from a memory
/// source or backed by a reusable per-worker [`ScratchBuf`].
enum SourceBytes {
    Borrowed(&'static [u8]),
    Scratch(ScratchBuf),
}

impl std::ops::Deref for SourceBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Scratch(buf) => buf,
        }
    }
}

#[cfg(test)]
impl std::fmt::Debug for SourceBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceBytes").field("len", &self.len()).finish()
    }
}

/// Compile-time invariant check: [`ScratchBuf`], [`ScratchReservation`], and
/// [`SourceBytes`] must stay `!Send + !Sync` because their `Drop` returns
/// accounting through the originating thread's [`WORKER_SLOT`] entry.
#[allow(dead_code)] // Type-checked in non-test builds and invoked by `queue_tests`.
fn assert_scratch_guards_not_send_or_sync() {
    trait NotSend<Marker> {
        fn check() {}
    }
    impl<T: ?Sized> NotSend<()> for T {}
    impl<T: ?Sized + Send> NotSend<u8> for T {}

    trait NotSync<Marker> {
        fn check() {}
    }
    impl<T: ?Sized> NotSync<()> for T {}
    impl<T: ?Sized + Sync> NotSync<u8> for T {}

    <ScratchBuf as NotSend<_>>::check();
    <ScratchBuf as NotSync<_>>::check();
    <ScratchReservation as NotSend<_>>::check();
    <ScratchReservation as NotSync<_>>::check();
    <SourceBytes as NotSend<_>>::check();
    <SourceBytes as NotSync<_>>::check();
}

#[cfg(test)]
static SCRATCH_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
struct ScratchAllocPanicProbe {
    reached: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
thread_local! {
    static SCRATCH_ALLOC_PANIC_PROBE: std::cell::RefCell<Option<ScratchAllocPanicProbe>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn maybe_panic_before_scratch_alloc() {
    let probe = SCRATCH_ALLOC_PANIC_PROBE.with(|slot| slot.borrow_mut().take());
    if let Some(probe) = probe {
        let _ = probe.reached.send(());
        let _ = probe
            .resume
            .recv_timeout(std::time::Duration::from_secs(10));
        panic!("test-injected scratch allocation panic");
    }
}

#[cfg(test)]
fn current_scratch_worker_id() -> Option<usize> {
    WORKER_SLOT.try_with(|s| s.0).ok()
}

#[cfg(test)]
fn scratch_worker_exists(id: usize) -> bool {
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.workers.get(id).is_some_and(Option::is_some)
}

#[cfg(test)]
fn scratch_active_bytes() -> usize {
    SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner()).active_bytes
}

#[cfg(test)]
fn scratch_retained_bytes() -> usize {
    SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner()).retained_bytes
}

#[cfg(test)]
fn scratch_evicting_bytes() -> usize {
    SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner()).evicting_bytes
}

#[cfg(test)]
fn thread_scratch_active_bytes() -> usize {
    let id = current_scratch_worker_id();
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.worker_active(id)
}

#[cfg(test)]
fn thread_scratch_caps() -> (usize, usize) {
    let id = current_scratch_worker_id();
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.worker(id)
        .map_or((0, 0), |w| (w.source.capacity(), w.intermediate.capacity()))
}

#[cfg(test)]
fn thread_scratch_alloc_count() -> usize {
    let id = current_scratch_worker_id();
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.worker(id).map_or(0, |w| w.allocs)
}

#[cfg(test)]
fn scratch_has_waiter_for(need: usize) -> bool {
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    pool.workers
        .iter()
        .flatten()
        .any(|w| w.waiting_need == need)
}

#[cfg(test)]
fn drain_idle_scratch_for_test() {
    let mut pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    let ScratchPool {
        retained_bytes,
        evicting_bytes,
        workers,
        ..
    } = &mut *pool;
    let mut out = Vec::new();
    let mut evicting = 0usize;
    for w in workers.iter_mut().flatten() {
        for slot in [&mut w.source, &mut w.intermediate] {
            let cap = slot.capacity();
            if cap > 0 {
                *retained_bytes -= cap;
                *evicting_bytes += cap;
                evicting += cap;
                out.push(std::mem::take(slot));
            }
        }
    }
    if !out.is_empty() {
        drop(drop_evicted(pool, out, evicting, None));
    }
}

#[cfg(test)]
fn assert_scratch_pool_consistent() {
    let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
    let mut sum_retained = 0usize;
    let mut sum_active = 0usize;
    for w in pool.workers.iter().flatten() {
        sum_retained += w.source.capacity() + w.intermediate.capacity();
        sum_active += w.active;
    }
    assert_eq!(pool.retained_bytes, sum_retained);
    assert_eq!(pool.active_bytes, sum_active);
    assert_eq!(pool.evicting_bytes, 0);
    assert!(pool.total_bytes() <= PROCESS_SCRATCH_BUDGET);
}

/// Checks `request.source`'s file length and verifies `[offset, offset + source_size)`
/// stays within the file before checking out or growing scratch buffers.
fn check_file_range(request: &Request) -> Result<(), HRESULT> {
    if request.source_size == 0 {
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let file_len = state.len().map_err(|error| from_win32(&error))?;
    if request
        .offset
        .checked_add(u64::from(request.source_size))
        .is_none_or(|end| end > file_len)
    {
        return Err(END_OF_FILE);
    }
    Ok(())
}

/// Reads `request.source`'s file for `source_size` bytes at `offset` into a
/// reusable per-worker scratch buffer, optionally reserving budget for an
/// `Intermediate` inflate buffer atomically after the EOF range check.
fn read_file_bytes_with_headroom(
    request: &Request,
    intermediate_len: usize,
) -> Result<(ScratchBuf, ScratchReservation), HRESULT> {
    let size = request.source_size as usize;
    if size == 0 {
        return Ok((
            ScratchBuf::empty(ScratchSlot::Source),
            if intermediate_len > 0 {
                ScratchBuf::take_with_reservation(
                    ScratchSlot::Source,
                    0,
                    ScratchSlot::Intermediate,
                    intermediate_len,
                )
                .1
            } else {
                ScratchReservation::empty(ScratchSlot::Intermediate)
            },
        ));
    }
    check_file_range(request)?;
    let (mut bytes, reservation) = ScratchBuf::take_with_reservation(
        ScratchSlot::Source,
        size,
        ScratchSlot::Intermediate,
        intermediate_len,
    );
    // Test-only pause after allocation; the probe retains its lifetime guard
    // in worker TLS until the enclosing execute call has finished.
    #[cfg(test)]
    queue_tests::observe_plain_payload(bytes.len());
    read_into(request, bytes.as_mut_slice())?;
    Ok((bytes, reservation))
}

/// Reads `request.source`'s file for `source_size` bytes at `offset`.
///
/// The range is checked against the file's length first: a request past the
/// end fails with [`END_OF_FILE`] instead of checking out or growing scratch
/// for the size it asked for (a title ask can be `u32::MAX`, 4 GiB).
fn read_file_bytes(request: &Request) -> Result<ScratchBuf, HRESULT> {
    read_file_bytes_with_headroom(request, 0).map(|(buf, _)| buf)
}

/// A compressed request's source: borrowed from memory, or read from the
/// file into a reusable per-worker scratch buffer.
fn read_source(request: &Request) -> Result<SourceBytes, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(SourceBytes::Borrowed(bytes));
    }
    Ok(SourceBytes::Scratch(read_file_bytes(request)?))
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_from(request, out))
}

fn read_from(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let reader = state.reader();
    let file = reader.as_ref().unwrap_or(&state.file);
    let mut done = 0;
    let read = loop {
        if done == out.len() {
            break Ok(());
        }
        match file.seek_read(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => break Err(from_win32(&error)),
        }
    };
    if let Some(reader) = reader {
        state.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    read
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so the address is written in place.
/// `into` is where the destination lies, asked at the request's enqueue
/// ([`Command::Read`]). One inside a mip handle's transient buffer
/// (`larp_gpu::mips::read_into`) is the layer's own memory: written
/// there, with nothing announced. One that is a handle, or that runs past
/// such a buffer, is no memory to write: the request fails.
fn into_destination(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: into the destination");
    match into {
        Some(Destination::Title) => {}
        Some(Destination::Buffer(_)) => {
            // SAFETY: the buffer holds the request's `destination_size`
            // bytes, at least `len`, and the request's hold keeps them until
            // it has run.
            let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
            return fill(out).map(drop);
        }
        // (None: a page destination, which `execute` fails before.)
        Some(Destination::Refused) | None => return Err(E_INVALIDARG),
    }
    // Opens the guarded blocks. `fill` writes from user mode (a file read is
    // read beside first, see `execute`), so a block guarded again meanwhile
    // faults into the guard instead of failing the write.
    larp_gpu::kernel_write_begins(request.destination as usize, len);
    // SAFETY: the title's destination holds `destination_size` bytes, at
    // least `len`, and nothing else writes it until completion.
    let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
    let done = fill(out);
    // The GPU side is told the bytes changed once they are in: `fill` reads
    // the file and decodes, and told before it a submission or a texture
    // drain that began meanwhile took the destination half written, with
    // nothing to tell it again. (After a failure too: part may be written.)
    larp_gpu::kernel_wrote(request.destination as usize, len);
    done.map(drop)
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
/// Spare slots follow, as on the factory: a method a newer interface adds
/// logs its offset instead of jumping into whatever lies past the table.
static QUEUE_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn invalid_source_errors_include_a_repair_hint() {
        assert!(failure_hint(INVALID_DATA).is_some_and(|hint| {
            hint.contains("compressed source") && hint.contains("verify its game files")
        }));
        assert!(failure_hint(END_OF_FILE).is_some_and(|hint| {
            hint.contains("requested range") && hint.contains("file size")
        }));
        assert_eq!(failure_hint(E_INVALIDARG), None);
    }

    /// The queue's table has spare slots past the 2020 ones, each its own
    /// logging stub, so a newer method never jumps past the table.
    #[test]
    fn the_queue_table_has_room_after_its_last_method() {
        let table = &QUEUE_VTABLE.0;
        assert!(table.len() >= 16, "{} slots", table.len());
        let spares = &table[12..];
        assert!(spares.iter().all(|f| !f.is_null()));
        for (i, f) in spares.iter().enumerate() {
            assert!(!spares[..i].contains(f), "spare slot {} repeats", 12 + i);
        }
    }

    #[test]
    fn the_staging_gate_charges_plain_files_and_the_overlapping_decode_buffers() {
        let base = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 64 << 20,
            source: std::ptr::null(), offset: 0, source_size: 8 << 20, intermediate_size: 24 << 20,
            tag: 0, name: std::ptr::null(),
        };
        let size = |options| staging_bytes(&Request { options, ..base });
        assert_eq!(size(0) * 4, STAGING);
        assert_eq!(size(MEMORY_SOURCE), 0);
        assert_eq!(size(ZLIB), 8 << 20);
        assert_eq!(size(ZLIB | 2), STAGING);
        assert_eq!(size(MEMORY_SOURCE | ZLIB | 2), 24 << 20);
    }

    #[test]
    fn staging_mb_is_clamped_to_the_documented_range() {
        assert_eq!(staging_mb(Some("16")), Some(16));
        assert_eq!(staging_mb(Some("512")), Some(512));
        assert_eq!(staging_mb(Some("15")), Some(16));
        assert_eq!(staging_mb(Some("513")), Some(512));
        assert_eq!(staging_mb(Some(" 100 ")), Some(100));
    }

    #[test]
    fn a_staging_size_past_u64_clamps_like_a_valid_huge_one() {
        // u64::MAX, 2^64, and u128::MAX: past the old parse width a value
        // used to fall through to the title's size instead of clamping.
        assert_eq!(staging_mb(Some("18446744073709551615")), Some(512));
        assert_eq!(staging_mb(Some("18446744073709551616")), Some(512));
        assert_eq!(staging_mb(Some("340282366920938463463374607431768211455")), Some(512));
        assert_eq!(staging_mb(Some("abc")), None);
        assert_eq!(staging_mb(Some("-5")), None);
        assert_eq!(staging_mb(Some("")), None);
        assert_eq!(staging_mb(None), None);
    }

    /// Workers reading one file at once each read through a handle of
    /// their own, which is kept for the next read.
    #[test]
    fn concurrent_reads_of_a_file_take_handles_of_their_own() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-readers-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            file: std::fs::File::open(&path).unwrap(),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            id: None,
            len: std::sync::OnceLock::new(),
        };
        let (mut a, mut b) = (state.reader().unwrap(), state.reader().unwrap());
        let handles = [state.file.as_raw_handle(), a.as_raw_handle(), b.as_raw_handle()];
        assert!(handles[0] != handles[1] && handles[0] != handles[2] && handles[1] != handles[2]);
        // Each its own file object (a duplicated handle would share one, and
        // its reads would still wait for each other): positions are apart.
        use std::io::Seek;
        a.seek(std::io::SeekFrom::Start(9)).unwrap();
        assert_eq!(b.stream_position().unwrap(), 0);
        state.readers.lock().unwrap().extend([a, b]);

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset: 40, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        let mut out = [0u8; 16];
        assert_eq!(read_from(&request, &mut out), Ok(()));
        assert_eq!(out[..], bytes[40..56]);
        let mut past = [0u8; 32];
        assert_eq!(read_from(&request, &mut past), Err(END_OF_FILE));
        // SAFETY: created above and not shared.
        assert_eq!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len(), 2);
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// Only a drive known not to seek reads side by side: one that seeks,
    /// or one the host can't tell, keeps reading through its one handle.
    #[test]
    fn only_a_drive_known_not_to_seek_reads_side_by_side() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-seeks-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        for (seeks, side_by_side) in [(Some(false), true), (Some(true), false), (None, false)] {
            let state = File::new(std::fs::File::open(&path).unwrap(), seeks, None);
            assert_eq!(state.reader().is_some(), side_by_side, "{seeks:?}");
            let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
            let request = Request {
                options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
                source: file.cast_const(), offset: 8, source_size: 16, intermediate_size: 0, tag: 0,
                name: std::ptr::null(),
            };
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request, &mut out), Ok(()));
            assert_eq!(out[..], bytes[8..24]);
            // A reopened handle is kept for the next read; none is opened otherwise.
            // SAFETY: created above and not shared.
            let kept = unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len();
            assert_eq!(kept, usize::from(side_by_side), "{seeks:?}");
            release::<File>(file.cast());
        }

        // The real query, through `open_file`: the file starts the way
        // `File::new` says for whatever this drive answers.
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        assert_eq!(open_file(std::ptr::null(), wide.as_ptr(), std::ptr::null(), &mut raw), 0);
        // SAFETY: just created and not shared.
        let state = &unsafe { &*raw.cast::<Instance<File>>() }.state;
        assert_eq!(state.no_readers.load(Ordering::Relaxed), seek_penalty(&state.file) != Some(false));
        release::<File>(raw.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// A file the host refuses to reopen (here: held without sharing)
    /// stops trying and reads through its own handle, to the end and past.
    #[test]
    fn a_file_that_cannot_be_reopened_reads_through_its_own_handle() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("larp-dstorage-unshared-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            file: std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap(),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            id: None,
            len: std::sync::OnceLock::new(),
        };
        assert!(state.reader().is_none());
        assert!(state.no_readers.load(Ordering::Relaxed));

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = |offset| Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        for _ in 0..2 {
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request(48), &mut out), Ok(()));
            assert_eq!(out[..], bytes[48..64]);
            assert_eq!(read_from(&request(56), &mut out), Err(END_OF_FILE));
        }
        // SAFETY: created above and not shared.
        assert!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().is_empty());
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    fn queue_for_test() -> *mut Instance<Queue> {
        let desc = QueueDesc { source_type: 0, capacity: 8, priority: 0, name: std::ptr::null(), unknown: 1 };
        let mut raw = std::ptr::null_mut();
        assert_eq!(create_queue(std::ptr::null(), &desc, std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    #[test]
    fn cancelling_a_queue_leaves_an_overlapping_running_read_protected() {
        let (a, b) = (queue_for_test(), queue_for_test());
        let mut bytes = [0u8; 96];
        let source = [1u8; 32];
        let at = bytes.as_ptr() as usize;
        let r = Request {
            options: MEMORY_SOURCE, destination: bytes.as_mut_ptr().cast(), _page_offset: 0, destination_size: 32,
            source: source.as_ptr().cast(), offset: 0, source_size: 32, intermediate_size: 0, tag: 0, name: std::ptr::null(),
        };
        enqueue_request(a, &r);
        enqueue_request(b, &r);
        enqueue_request(b, &Request { destination: bytes[64..].as_mut_ptr().cast(), ..r });
        assert!(destination_in_flight(at + 64, 32));

        let scheduler = scheduler().unwrap();
        let job = {
            let mut lanes = scheduler.lock();
            // SAFETY: the test holds its newly created queue until `release`.
            let id = unsafe { (*a).state.id };
            lanes.submit(id);
            assert!(lanes.destinations.meets(at, 32));
            let job = lanes.start().expect("the submitted read");
            assert_eq!(job.lane, id);
            job
        };
        close(b);
        assert!(!destination_in_flight(at + 64, 32));
        assert!(destination_in_flight(at + 31, 1));
        scheduler.lock().finish(&job, Err(E_INVALIDARG));
        assert!(!destination_in_flight(at, 32));
        release(a);
        release(b);
    }

    #[test]
    fn dstorage_workers_are_capped_by_installed_memory() {
        assert_eq!(dstorage_workers_for(Some(15), 16), 4);
        assert_eq!(dstorage_workers_for(Some(16), 16), 4);
        assert_eq!(dstorage_workers_for(Some(17), 16), 6);
        assert_eq!(dstorage_workers_for(Some(23), 16), 6);
        assert_eq!(dstorage_workers_for(Some(24), 16), 6);
        assert_eq!(dstorage_workers_for(Some(25), 16), 12);
        assert_eq!(dstorage_workers_for(Some(31), 24), 12);
        assert_eq!(dstorage_workers_for(Some(32), 16), 12);
        assert_eq!(dstorage_workers_for(Some(33), 32), 16);
        assert_eq!(dstorage_workers_for(Some(63), 32), 16);
        assert_eq!(dstorage_workers_for(Some(64), 32), 16);
        assert_eq!(dstorage_workers_for(Some(65), 32), 24);
        assert_eq!(dstorage_workers_for(Some(128), 32), 24);
        assert_eq!(dstorage_workers_for(None, 12), 8);
        assert_eq!(dstorage_workers_for(Some(32), 4), 4);
        assert_eq!(dstorage_workers_for(Some(16), 0), 1);
    }

    #[test]
    fn scheduler_is_none_when_no_worker_started() {
        // Pure construction: the started count is a field, so no spawn
        // failure needs staging; `available` is the decision `scheduler` makes.
        let with_workers = |started| {
            Box::leak(Box::new(Scheduler {
                lanes: Mutex::new(test_lanes(32 << 20)),
                work: Condvar::new(),
                finished: Condvar::new(),
                workers_started: AtomicUsize::new(started),
            }))
        };
        let none: &'static Scheduler = with_workers(0);
        assert!(available(none).is_none());
        let some: &'static Scheduler = with_workers(1);
        assert!(std::ptr::eq(
            available(some).expect("a worker started"),
            some
        ));
    }

    fn test_lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            destinations: Default::default(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            blocked: None,
            clock: [0; PRIORITY_CLASSES],
            now: 0,
            lane_now: [0; PRIORITY_CLASSES],
        }
    }

    fn test_req(source_size: u32, options: u64) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn submit_keeps_command_capacity_and_global_read_order_across_batches() {
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        let mut capacity = None;
        let mut address = None;
        for (batch, id) in [1, 2, 1].into_iter().enumerate() {
            let lane = lanes.lanes.get_mut(&id).unwrap();
            for item in 0..4 {
                let mut request = test_req(16, 0);
                request.tag = (batch * 4 + item) as u64;
                lane.unsubmitted.push(Command::Read(QueuedRequest::new(request), None));
            }
            if id == 1 {
                let held = *capacity.get_or_insert(lane.unsubmitted.capacity());
                let at = *address.get_or_insert(lane.unsubmitted.as_ptr());
                assert_eq!(lane.unsubmitted.capacity(), held);
                assert_eq!(lane.unsubmitted.as_ptr(), at);
            }
            lanes.submit(id);
            let lane = &lanes.lanes[&id];
            assert!(lane.unsubmitted.is_empty());
            if id == 1 {
                assert_eq!(lane.unsubmitted.capacity(), capacity.unwrap());
                assert_eq!(lane.unsubmitted.as_ptr(), address.unwrap());
            }
        }
        assert_eq!(lanes.next_seq, 12);
        let mut reads: Vec<_> = lanes.lanes.values().flat_map(|lane| {
            lane.reads.iter().map(|(seq, request, _, _)| (*seq, request.tag))
        }).collect();
        reads.sort_unstable();
        assert_eq!(reads, (0..12).map(|n| (n, n)).collect::<Vec<_>>());
        lanes.submit(1);
        assert_eq!(lanes.next_seq, 12);
        assert_eq!(lanes.lanes[&1].unsubmitted.capacity(), capacity.unwrap());
    }

    fn status_array_for_test(count: u32) -> Array {
        let mut raw = std::ptr::null_mut();
        assert_eq!(create_status_array(std::ptr::null(), count, std::ptr::null(), std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    fn test_status(array: Array, index: u32) -> Command {
        add_ref_instance(array);
        unsafe { &*array }.state.entries[index as usize].store(E_PENDING, Ordering::Release);
        Command::Status(Status { array, index, submitted: Stamp::now() })
    }

    #[test]
    fn repeated_submit_preserves_status_boundaries_and_releases_status_ownership() {
        let array = status_array_for_test(2);
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        for _ in 0..3 {
            let lane = lanes.lanes.get_mut(&1).unwrap();
            lane.unsubmitted.push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
            lane.unsubmitted.push(test_status(array, 0));
            lane.unsubmitted.push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
            lane.unsubmitted.push(test_status(array, 1));
            lanes.submit(1);
            assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 3);
            let first = lanes.start().unwrap();
            let second = lanes.start().unwrap();
            lanes.finish(&second, Err(E_INVALIDARG));
            assert_eq!(status_result(array, 0), E_PENDING);
            assert_eq!(status_result(array, 1), E_PENDING);
            lanes.finish(&first, Ok(()));
            assert_eq!(status_result(array, 0), S_OK);
            assert_eq!(status_result(array, 1), E_INVALIDARG);
            assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
            assert!(lanes.lanes[&1].statuses.is_empty());
            assert!(lanes.lanes[&1].running.is_empty());
        }
        release(array);
    }

    #[test]
    fn closing_unsubmitted_status_releases_ownership_without_completing_it() {
        let queue = queue_for_test();
        let array = status_array_for_test(1);
        enqueue_status(queue, array, 0);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 2);
        close(queue);
        assert_eq!(status_result(array, 0), E_PENDING);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(queue);
        release(array);
    }

    fn panicking_execute(_request: &Request, _into: Option<&Destination>) -> Result<Served, HRESULT> {
        panic!("injected execute panic");
    }

    fn succeeding_execute(_request: &Request, _into: Option<&Destination>) -> Result<Served, HRESULT> {
        Ok(Served::Plain)
    }

    fn panicking_landed(_into: Destination, _ok: bool) {
        panic!("injected landed panic");
    }

    fn quiet_landed(_into: Destination, _ok: bool) {}

    /// A scheduler of one lane, its one plain read started (16 staging
    /// bytes held, the job in `running`), for `run_job`.
    fn scheduler_with_started_read(into: Option<Destination>) -> (Scheduler, Job, Array) {
        let array = status_array_for_test(1);
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.get_mut(&1).unwrap().unsubmitted.push(Command::Read(QueuedRequest::new(test_req(16, 0)), into));
        lanes.lanes.get_mut(&1).unwrap().unsubmitted.push(test_status(array, 0));
        lanes.submit(1);
        let scheduler = Scheduler {
            lanes: Mutex::new(lanes),
            work: Condvar::new(),
            finished: Condvar::new(),
            workers_started: AtomicUsize::new(1),
        };
        let mut lanes = scheduler.lock();
        let job = lanes.start().expect("the submitted read");
        assert_eq!(lanes.staged, 16);
        assert_eq!(lanes.lanes[&1].running.len(), 1);
        drop(lanes);
        (scheduler, job, array)
    }

    /// What `run_job` must leave behind on every path: no staging held,
    /// nothing running (the set `close_lane` waits on), the status
    /// written.
    fn assert_lane_freed(scheduler: &Scheduler, array: Array, hr: HRESULT) {
        let lanes = scheduler.lock();
        assert_eq!(lanes.staged, 0, "the job's staging is released exactly once");
        assert!(lanes.lanes[&1].running.is_empty(), "close_lane would not wait");
        assert!(lanes.lanes[&1].statuses.is_empty(), "the status entry was written");
        assert_eq!(status_result(array, 0), hr);
    }

    #[test]
    fn a_panicking_execute_fails_the_request_and_frees_its_lane() {
        let (scheduler, job, array) = scheduler_with_started_read(None);
        drop(run_job(&scheduler, job, panicking_execute, quiet_landed));
        assert_lane_freed(&scheduler, array, WORKER_PANICKED);
        release(array);
    }

    #[test]
    fn a_panicking_landing_fails_the_request_and_frees_its_lane() {
        let (scheduler, job, array) = scheduler_with_started_read(Some(Destination::Title));
        drop(run_job(&scheduler, job, succeeding_execute, panicking_landed));
        assert_lane_freed(&scheduler, array, WORKER_PANICKED);
        release(array);
    }

    #[test]
    fn a_job_that_runs_and_lands_reports_success() {
        let (scheduler, job, array) = scheduler_with_started_read(Some(Destination::Title));
        drop(run_job(&scheduler, job, succeeding_execute, quiet_landed));
        assert_lane_freed(&scheduler, array, S_OK);
        release(array);
    }

    include!("dstorage/submit_bench.rs");

    fn push_read(lanes: &mut Lanes, id: u64, source_size: u32) {
        lanes
            .lanes
            .get_mut(&id)
            .unwrap()
            .unsubmitted
            .push(Command::Read(QueuedRequest::new(test_req(source_size, 0)), None));
        lanes.submit(id);
    }

    #[test]
    fn queue_priority_preserves_all_four_console_classes() {
        let classes = [-1, 0, 1, 2].map(|priority| Lane::new(priority, 8).class);
        assert_eq!(classes, [0, 1, 2, 3]);
        assert_eq!(Lane::new(i8::MIN, 8).class, 0);
        assert_eq!(Lane::new(i8::MAX, 8).class, 3);
    }

    #[test]
    fn realtime_lane_has_its_own_virtual_clock_after_high_starts() {
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(1, 8));
        lanes.lanes.insert(3, Lane::new(2, 8));
        push_read(&mut lanes, 1, 1 << 20);
        push_read(&mut lanes, 2, 1 << 20);
        push_read(&mut lanes, 3, 1 << 20);

        // The first high-priority request ties at virtual time zero and starts
        // before real-time. Once high advances its class clock, real-time must
        // win before another high lane; the old three-class clamp merged them.
        let high = lanes.start().expect("high-priority request starts");
        assert_eq!(high.lane, 1);
        lanes.finish(&high, Ok(()));

        let realtime = lanes.start().expect("real-time request starts next");
        assert_eq!(realtime.lane, 3);
        lanes.finish(&realtime, Ok(()));
    }

    #[test]
    fn start_bypasses_head_of_line_blocking_across_lanes_and_allows_first_large_request() {
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));

        // First large request (> staging) is still allowed when staged == 0.
        push_read(&mut lanes, 1, 20 << 20);
        let mut large = lanes.start().expect("first large request allowed");
        assert_eq!(large.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.release_staging(&mut large);
        assert_eq!(lanes.staged, 0);
        assert_eq!(large.staging, 0);
        lanes.finish(&large, Ok(()));
        assert_eq!(lanes.staged, 0);

        // Hold 10 MiB in flight; high-priority lane 1 wants 12 MiB (doesn't fit),
        // normal-priority lane 2 wants 4 MiB (fits) -> lane 2 starts instead of HoL blocking.
        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB request fits");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 4 << 20);

        let small = lanes.start().expect("smaller lane 2 request bypasses HoL");
        assert_eq!(small.lane, 2);
        assert_eq!(lanes.staged, 14 << 20);
        assert!(!lanes.starved);

        // Now only lane 1's 12 MiB remains and doesn't fit -> starved.
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        lanes.finish(&small, Ok(()));
        assert_eq!(lanes.staged, 0);
        let now_fits = lanes.start().expect("lane 1 fits once staging freed");
        assert_eq!(now_fits.lane, 1);
        lanes.finish(&now_fits, Ok(()));
    }

    #[test]
    fn start_prevents_hol_starvation_under_sustained_small_requests() {
        // 1. Sustained stream of small requests while a holding job keeps staging > 0.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        let mut bypasses = 0usize;
        for _ in 0..(MAX_HOL_BYPASS + 4) {
            if let Some(job) = lanes.start() {
                assert_eq!(job.lane, 2, "only small fitting requests may bypass hold");
                bypasses += 1;
                lanes.finish(&job, Ok(()));
                push_read(&mut lanes, 2, 2 << 20);
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(bypasses, MAX_HOL_BYPASS);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("blocked large winner starts immediately after drain");
        assert_eq!(large.lane, 1);
        assert_eq!(large.staging, 12 << 20);
        lanes.finish(&large, Ok(()));

        // 2. Partial drain where hold finishes while a 6 MiB bypass stays in flight:
        //    subsequent 6 MiB requests cannot keep staged >= 6 MiB forever.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 8 << 20);
        let hold = lanes.start().expect("8 MiB hold starts");
        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);

        let mut in_flight = lanes.start().expect("first 6 MiB bypasses hold");
        assert_eq!(in_flight.lane, 2);
        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 6 << 20);

        let mut total_bypasses = 1usize;
        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 2, 6 << 20);
            if let Some(next) = lanes.start() {
                assert_eq!(next.lane, 2);
                total_bypasses += 1;
                lanes.finish(&in_flight, Ok(()));
                in_flight = next;
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(total_bypasses, MAX_HOL_BYPASS);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&in_flight, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("12 MiB winner starts once remaining bypass drains");
        assert_eq!(large.lane, 1);
        lanes.finish(&large, Ok(()));

        // 3. Oversized winner (> staging) still starts at staged == 0 even with small stream.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        push_read(&mut lanes, 1, 20 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        for _ in 0..MAX_HOL_BYPASS {
            let job = lanes.start().expect("bypass within budget");
            assert_eq!(job.lane, 2);
            lanes.finish(&job, Ok(()));
            push_read(&mut lanes, 2, 2 << 20);
        }
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes
            .start()
            .expect("oversized request starts when staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(&oversized, Ok(()));

        let resumed = lanes
            .start()
            .expect("small stream resumes once oversized finishes");
        assert_eq!(resumed.lane, 2);
        lanes.finish(&resumed, Ok(()));
    }

    /// One at a time for the tests that hand out a mip buffer. They ask
    /// `larp_gpu::mips` what lies at their buffer's address after it is
    /// freed, and that table is the process's: run together, one test's new
    /// buffer can be given the address another's has just left, which then
    /// reads as a buffer where the test expects the title's own memory.
    fn mip_buffers() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mip_handle_with_buffer(len: u64) -> (u64, *mut u8) {
        let handle = larp_gpu::mips::hand_out(&larp_gpu::mips::Range {
            kind: larp_gpu::mips::Kind::Whole,
            texinfo: 0x1000,
            class: 0,
            desc: [0; 14],
            first: 0,
            size: len,
            cpu_read: true,
            shifted: false,
            content: None,
        });
        let ptr = larp_gpu::mips::read_into(handle, 0, len);
        larp_gpu::mips::issued(handle);
        assert!(larp_gpu::mips::reads_pending(handle));
        assert!(matches!(
            larp_gpu::mips::destination(ptr as usize, len as usize),
            Destination::Buffer(_)
        ));
        (handle, ptr)
    }

    #[test]
    fn close_lane_releases_unsubmitted_mip_destinations() {
        let _one = mip_buffers();
        let q = queue_for_test();
        let (handle, ptr) = mip_handle_with_buffer(64);
        let req = Request {
            options: MEMORY_SOURCE,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size: 64,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        close(q);

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "closing a queue with an unsubmitted mip read must land it failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed after unsubmitted read is dropped"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    #[test]
    fn close_lane_releases_submitted_unstarted_mip_destinations() {
        let _one = mip_buffers();
        let q = queue_for_test();
        let (handle, ptr) = mip_handle_with_buffer(64);
        let scheduler = scheduler().unwrap();

        // Reserve 1 byte of staging while submitting a read whose staging size
        // equals `lanes.staging`, so workers cannot start it before `close(q)`
        // drains `lane.reads` (without blocking other tests' 0-staging reads).
        let source_size = {
            let mut lanes = scheduler.lock();
            lanes.staged += 1;
            u32::try_from(lanes.staging.max(1)).unwrap_or(u32::MAX)
        };

        let req = Request {
            options: 0,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        {
            let mut lanes = scheduler.lock();
            // SAFETY: test holds `q` until `release(q)`.
            let q_id = unsafe { (*q).state.id };
            lanes.submit(q_id);
            assert_eq!(lanes.lanes[&q_id].reads.len(), 1);
        }

        close(q);
        {
            let mut lanes = scheduler.lock();
            lanes.staged -= 1;
            scheduler.work.notify_all();
        }

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "closing a queue with a submitted unstarted mip read must land it failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed after queued read is dropped"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    #[test]
    fn enqueue_on_closed_queue_releases_mip_destination() {
        let _one = mip_buffers();
        let q = queue_for_test();
        close(q);

        let (handle, ptr) = mip_handle_with_buffer(64);
        let req = Request {
            options: MEMORY_SOURCE,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size: 64,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "enqueueing onto an already-closed queue must land the mip destination failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed when enqueue drops a read on a closed queue"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    fn open_file_for_test(path: &std::path::Path) -> *mut Instance<File> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        assert_eq!(open_file(std::ptr::null(), wide.as_ptr(), std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    #[test]
    fn file_read_completes_after_title_releases_file_handle() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("larp-dstorage-file-addref-{}", std::process::id()));
        let expected: Vec<u8> = (0..64u8).map(|b| b.wrapping_mul(3).wrapping_add(7)).collect();
        std::fs::write(&path, &expected).unwrap();

        let file = open_file_for_test(&path);
        // SAFETY: newly created file with refcount 1.
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);

        let q = queue_for_test();
        let array = status_array_for_test(1);
        let mut out = [0u8; 32];
        let req = Request {
            options: 0,
            destination: out.as_mut_ptr().cast(),
            _page_offset: 0,
            destination_size: out.len() as u32,
            source: file.cast(),
            offset: 16,
            source_size: out.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        // SAFETY: queue now holds a second reference on `file`.
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);

        // Title drops its own reference immediately after enqueueing, before Submit.
        assert_eq!(release::<File>(file), 1);

        enqueue_status(q, array, 0);
        submit(q);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !is_complete(array, 0) {
            assert!(std::time::Instant::now() < deadline, "file read did not complete in time");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        assert_eq!(status_result(array, 0), S_OK);
        assert_eq!(&out[..], &expected[16..48]);
        // `open_file` opens without `FILE_SHARE_DELETE`; immediate removal proves
        // the worker released the last `IDStorageFile` reference and closed its
        // OS handles before publishing status completion.
        std::fs::remove_file(&path).unwrap();

        release(array);
        release(q);
    }

    #[test]
    fn closing_queue_and_closed_enqueue_release_file_reference() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-file-close-{}", std::process::id()));
        std::fs::write(&path, [0x5Au8; 64]).unwrap();
        let file = open_file_for_test(&path);

        let make_req = |options: u64, source_size: u32| Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: file.cast(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };

        // 1. Unsubmitted file read dropped by `close(q)` releases its reference.
        let q1 = queue_for_test();
        enqueue_request(q1, &make_req(0, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);
        close(q1);
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        release(q1);

        // 2. Submitted-but-unstarted file read dropped by `close(q)` releases its reference.
        let q2 = queue_for_test();
        let scheduler = scheduler().unwrap();
        let source_size = {
            let mut lanes = scheduler.lock();
            lanes.staged += 1;
            u32::try_from(lanes.staging.max(1)).unwrap_or(u32::MAX)
        };
        enqueue_request(q2, &make_req(0, source_size));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);
        {
            let mut lanes = scheduler.lock();
            // SAFETY: test holds `q2` until `release(q2)`.
            let q_id = unsafe { (*q2).state.id };
            lanes.submit(q_id);
            assert_eq!(lanes.lanes[&q_id].reads.len(), 1);
        }
        close(q2);
        {
            let mut lanes = scheduler.lock();
            lanes.staged -= 1;
            scheduler.work.notify_all();
        }
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        release(q2);

        // 3. Enqueueing onto an already-closed queue releases its reference immediately.
        let q3 = queue_for_test();
        close(q3);
        enqueue_request(q3, &make_req(0, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);

        // 4. Memory-source and unsupported-option requests do not touch `file`'s refcount.
        let q4 = queue_for_test();
        enqueue_request(q4, &make_req(MEMORY_SOURCE, 16));
        enqueue_request(q4, &make_req(PAGE_DESTINATION, 16));
        enqueue_request(q4, &make_req(1 << 23, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        close(q4);
        release(q3);
        release(q4);

        assert_eq!(release::<File>(file), 0);
        std::fs::remove_file(&path).unwrap();
    }

    /// A file read whose range runs past the file's end fails with
    /// `END_OF_FILE` before the request's size is allocated.
    #[test]
    fn a_past_eof_file_read_fails_without_allocating_source_size() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("larp-dstorage-eof-{}.bin", std::process::id()));
        std::fs::write(&path, b"hello").unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = Request {
            options: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: u32::MAX,
            source: file.cast_const(),
            offset: 2,
            source_size: u32::MAX,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        assert_eq!(read_file_bytes(&request), Err(END_OF_FILE));
        assert_eq!(read_source(&request).unwrap_err(), END_OF_FILE);
        // A range that fits is still read, and its bytes still come back.
        let in_range = Request { offset: 1, source_size: 4, ..request };
        assert_eq!(read_file_bytes(&in_range).unwrap(), b"ello");
        // The length was asked once and kept for the reads after.
        // SAFETY: the file object made above, still alive.
        assert_eq!(unsafe { &*file.cast_const().cast::<Instance<File>>() }.state.len.get(), Some(&5));
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    fn wait_until(timeout: std::time::Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        pred()
    }

    #[test]
    fn past_eof_plain_and_compressed_reads_do_not_warm_or_grow_scratch() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("larp-dstorage-eof-scratch-{}.bin", std::process::id()));
        let bytes = vec![0x3Cu8; 16 << 10];
        std::fs::write(&path, &bytes).unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);

        std::thread::spawn({
            let file_addr = file as usize;
            move || {
                let file_ptr = file_addr as *const c_void;
                let warm_req = Request {
                    options: 0,
                    destination: std::ptr::null_mut(),
                    _page_offset: 0,
                    destination_size: 16 << 10,
                    source: file_ptr,
                    offset: 0,
                    source_size: 16 << 10,
                    intermediate_size: 0,
                    tag: 0,
                    name: std::ptr::null(),
                };
                assert_eq!(read_file_bytes(&warm_req).unwrap().len(), 16 << 10);
                let caps_before = thread_scratch_caps();
                let allocs_before = thread_scratch_alloc_count();
                assert_eq!(caps_before.0, 16 << 10);
                assert_eq!(caps_before.1, 0);

                // Past-EOF plain and compressed reads (both within and above SCRATCH_RETAIN_CAP)
                // must fail with END_OF_FILE before taking or growing scratch buffers.
                for (options, source_size, intermediate_size) in [
                    (0u64, 1u32 << 20, 0u32),
                    (0u64, 8u32 << 20, 0u32),
                    (ZLIB, 1u32 << 20, 0u32),
                    (ZLIB | 2, 8u32 << 20, 4u32 << 20),
                ] {
                    let eof_req = Request {
                        options,
                        offset: 1,
                        source_size,
                        intermediate_size,
                        ..warm_req
                    };
                    if options == 0 {
                        assert_eq!(read_file_bytes(&eof_req).unwrap_err(), END_OF_FILE);
                    } else {
                        assert_eq!(read_source(&eof_req).unwrap_err(), END_OF_FILE);
                        assert_eq!(unpacked_source(&eof_req, ((options & BCPACK) >> 1) as u8, None).unwrap_err(), END_OF_FILE);
                    }
                    assert_eq!(thread_scratch_caps(), caps_before);
                    assert_eq!(thread_scratch_alloc_count(), allocs_before);
                    assert_eq!(thread_scratch_active_bytes(), 0);
                }
            }
        })
        .join()
        .unwrap();

        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn short_read_after_cached_file_len_returns_scratch_cleanly() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("larp-dstorage-short-read-{}.bin", std::process::id()));
        let bytes = vec![0x7Au8; 256 << 10];
        std::fs::write(&path, &bytes).unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);

        std::thread::spawn({
            let file_addr = file as usize;
            let path = path.clone();
            move || {
                let file_ptr = file_addr as *const c_void;
                let seed_req = Request {
                    options: 0,
                    destination: std::ptr::null_mut(),
                    _page_offset: 0,
                    destination_size: 256 << 10,
                    source: file_ptr,
                    offset: 0,
                    source_size: 64,
                    intermediate_size: 0,
                    tag: 0,
                    name: std::ptr::null(),
                };
                // Cache the 256 KiB file length and warm a 256 KiB scratch buffer.
                assert_eq!(read_file_bytes(&seed_req).unwrap().len(), 64);
                let full_req = Request { source_size: 256 << 10, ..seed_req };
                let ptr_256k = read_file_bytes(&full_req).unwrap().as_ptr();

                // Truncate on disk after `File::len` cached 256 KiB.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(32)
                    .unwrap();

                assert_eq!(read_file_bytes(&full_req).unwrap_err(), END_OF_FILE);
                assert_eq!(thread_scratch_active_bytes(), 0);
                assert_eq!(thread_scratch_caps().0, 256 << 10);

                // Subsequent in-range read reuses the returned scratch buffer with 0 new allocations.
                let allocs_before = thread_scratch_alloc_count();
                let small_req = Request { source_size: 16, ..seed_req };
                let got = read_file_bytes(&small_req).unwrap();
                assert_eq!(got.as_ptr(), ptr_256k);
                assert_eq!(&*got, &bytes[..16]);
                assert_eq!(thread_scratch_alloc_count(), allocs_before);
            }
        })
        .join()
        .unwrap();

        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn worker_scratch_reuses_buffers_keeps_slots_disjoint_and_drops_outliers() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("larp-dstorage-reuse-{}.bin", std::process::id()));
        let raw_payload: Vec<u8> = (0..(128 << 10)).map(|i| ((i * 31) ^ (i >> 5)) as u8).collect();
        let mut comp_buf = vec![0u8; zlib_rs::compress_bound(raw_payload.len())];
        let (comp_slice, rc) = zlib_rs::compress_slice(&mut comp_buf, &raw_payload, zlib_rs::DeflateConfig::new(1));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let comp_len = comp_slice.len() as u32;
        std::fs::write(&path, &*comp_slice).unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);

        std::thread::spawn({
            let file_addr = file as usize;
            move || {
                // 1. Initial take allocates power-of-two capacity and returns on drop.
                let ptr_64k = {
                    let mut s = ScratchBuf::take(ScratchSlot::Source, 64 << 10);
                    assert_eq!(s.len(), 64 << 10);
                    s.as_mut_slice()[0] = 0xAA;
                    s.as_ptr()
                };

                // 2. Smaller subsequent request reuses the exact allocation without reallocation.
                let allocs_before = thread_scratch_alloc_count();
                {
                    let mut s = ScratchBuf::take(ScratchSlot::Source, 32 << 10);
                    assert_eq!(s.len(), 32 << 10);
                    assert_eq!(s.as_ptr(), ptr_64k);
                    s.truncate(12 << 10);
                    assert_eq!(s.len(), 12 << 10);
                    assert_eq!(s.buf.len(), 64 << 10);
                }
                assert_eq!(thread_scratch_alloc_count(), allocs_before);

                // 3. Zero-length request must not evict the retained buffer.
                {
                    let z = ScratchBuf::take(ScratchSlot::Source, 0);
                    assert!(z.is_empty());
                }
                {
                    let s = ScratchBuf::take(ScratchSlot::Source, 48 << 10);
                    assert_eq!(s.as_ptr(), ptr_64k);
                }

                // 4. Growth near SCRATCH_RETAIN_CAP (2.5 MiB -> 3.5 MiB) stays within cap and reuses buffer.
                let ptr_4m = {
                    let s = ScratchBuf::take(ScratchSlot::Source, 2_560 << 10);
                    assert_eq!(s.len(), 2_560 << 10);
                    assert!(s.buf.capacity() <= SCRATCH_RETAIN_CAP);
                    s.as_ptr()
                };
                {
                    let allocs_before_4m = thread_scratch_alloc_count();
                    let s = ScratchBuf::take(ScratchSlot::Source, 3_584 << 10);
                    assert_eq!(s.len(), 3_584 << 10);
                    assert_eq!(s.as_ptr(), ptr_4m);
                    assert_eq!(thread_scratch_alloc_count(), allocs_before_4m);
                }

                // 5. Outlier above SCRATCH_RETAIN_CAP allocates independently and leaves warm buffer intact.
                {
                    let big = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP + (1 << 20));
                    assert_eq!(big.len(), SCRATCH_RETAIN_CAP + (1 << 20));
                    assert_ne!(big.as_ptr(), ptr_4m);
                }
                {
                    let allocs_before_reuse = thread_scratch_alloc_count();
                    let s = ScratchBuf::take(ScratchSlot::Source, 2 << 20);
                    assert_eq!(s.as_ptr(), ptr_4m);
                    assert_eq!(thread_scratch_alloc_count(), allocs_before_reuse);
                }

                // 6. Source and Intermediate slots can be held simultaneously.
                let ptr_mid = {
                    let src = ScratchBuf::take(ScratchSlot::Source, 128 << 10);
                    let mut mid = ScratchBuf::take(ScratchSlot::Intermediate, 256 << 10);
                    assert_eq!(src.as_ptr(), ptr_4m);
                    assert_ne!(src.as_ptr(), mid.as_ptr());
                    mid.as_mut_slice()[0] = 0x55;
                    mid.truncate(100);
                    assert_eq!(mid.len(), 100);
                    mid.as_ptr()
                };

                // 7. Plain `read_file_bytes` and two-stage `unpacked_source` reuse warm slots with 0 allocs.
                let req = Request {
                    options: ZLIB | (2 << 1),
                    destination: std::ptr::null_mut(),
                    _page_offset: 0,
                    destination_size: raw_payload.len() as u32,
                    source: file_addr as *const c_void,
                    offset: 0,
                    source_size: comp_len,
                    intermediate_size: raw_payload.len() as u32,
                    tag: 0,
                    name: std::ptr::null(),
                };
                let allocs_before_io = thread_scratch_alloc_count();
                let plain = read_file_bytes(&req).unwrap();
                assert_eq!(plain.as_ptr(), ptr_4m);
                drop(plain);
                let unpacked = unpacked_source(&req, 2, None).unwrap();
                assert_eq!(&*unpacked, &raw_payload[..]);
                assert_eq!(unpacked.as_ptr(), ptr_mid);
                drop(unpacked);
                assert_eq!(thread_scratch_alloc_count(), allocs_before_io);
            }
        })
        .join()
        .unwrap();

        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn failed_read_returns_scratch_safely_and_process_budget_caps_retention() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();

        // 1. A failed read returning Err mid-use returns the scratch buffer safely via Drop,
        // oversized requests never retain, and worker exit releases its slot.
        let worker_id = std::thread::spawn(|| {
            fn simulated_read(fail: bool, size: usize) -> Result<(*const u8, usize), ()> {
                let mut scratch = ScratchBuf::take(ScratchSlot::Source, size);
                let ptr = scratch.as_ptr();
                let cap = scratch.buf.capacity();
                scratch.as_mut_slice().fill(if fail { 0xCC } else { 0x42 });
                if fail {
                    return Err(());
                }
                Ok((ptr, cap))
            }

            let (ptr1, cap1) = simulated_read(false, 256 << 10).unwrap();
            assert_eq!(thread_scratch_caps().0, cap1);
            assert!(simulated_read(true, 256 << 10).is_err());
            let (ptr2, _) = simulated_read(false, 256 << 10).unwrap();
            assert_eq!(ptr2, ptr1, "failed read must return the scratch buffer safely for reuse");

            assert!(simulated_read(true, SCRATCH_RETAIN_CAP + (512 << 10)).is_err());
            assert!(simulated_read(false, SCRATCH_RETAIN_CAP + (512 << 10)).is_ok());
            assert_eq!(thread_scratch_caps().0, cap1);
            assert_eq!(thread_scratch_active_bytes(), 0);
            current_scratch_worker_id().unwrap()
        })
        .join()
        .unwrap();
        assert!(!scratch_worker_exists(worker_id), "thread exit must drop its scratch slot");

        // 2. Process-wide byte budget caps total retained + active memory across many worker threads
        // even when workers * 2 * SCRATCH_RETAIN_CAP (20 * 8 MiB = 160 MiB) exceeds the 64 MiB budget.
        let threads = 20usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let b = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                {
                    let mut src = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP);
                    src.as_mut_slice()[0] = 1;
                }
                {
                    let mut mid = ScratchBuf::take(ScratchSlot::Intermediate, SCRATCH_RETAIN_CAP);
                    mid.as_mut_slice()[0] = 2;
                }
                assert!(scratch_active_bytes() + scratch_retained_bytes() <= PROCESS_SCRATCH_BUDGET);
                b.wait();
                assert!(
                    scratch_retained_bytes() <= PROCESS_SCRATCH_BUDGET,
                    "retained bytes {} exceeded process budget {}",
                    scratch_retained_bytes(),
                    PROCESS_SCRATCH_BUDGET
                );
                b.wait();
                current_scratch_worker_id().unwrap()
            }));
        }
        for h in handles {
            let id = h.join().unwrap();
            assert!(!scratch_worker_exists(id));
        }
        assert_scratch_pool_consistent();
    }

    struct HoldGroup {
        signal: std::sync::Arc<(Mutex<bool>, Condvar)>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl HoldGroup {
        fn new() -> Self {
            Self {
                signal: std::sync::Arc::new((Mutex::new(false), Condvar::new())),
                handles: Vec::new(),
            }
        }

        fn spawn(&mut self, f: impl FnOnce(std::sync::Arc<(Mutex<bool>, Condvar)>) + Send + 'static) {
            let sig = std::sync::Arc::clone(&self.signal);
            self.handles.push(std::thread::spawn(move || f(sig)));
        }

        fn wait_gate(sig: &(Mutex<bool>, Condvar)) {
            let mut done = sig.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                done = sig.1.wait(done).unwrap_or_else(|e| e.into_inner());
            }
        }

        fn release_all(&mut self) {
            *self.signal.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.signal.1.notify_all();
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    impl Drop for HoldGroup {
        fn drop(&mut self) {
            self.release_all();
        }
    }

    #[test]
    fn process_scratch_budget_caps_concurrent_oversized_and_retained_peak() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();

        // Warm 8 idle threads with 4 MiB each (32 MiB retained) and keep them parked
        // so oversized active allocations must evict idle buffers to respect 64 MiB.
        let idle_threads = 8usize;
        let mut idle_group = HoldGroup::new();
        let idle_ready = std::sync::Arc::new(std::sync::Barrier::new(idle_threads + 1));
        for _ in 0..idle_threads {
            let ready = std::sync::Arc::clone(&idle_ready);
            idle_group.spawn(move |sig| {
                {
                    let mut s = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP);
                    s.as_mut_slice()[0] = 1;
                }
                ready.wait();
                HoldGroup::wait_gate(&sig);
            });
        }
        idle_ready.wait();
        assert!(scratch_retained_bytes() >= 32 << 20);

        // Hold 8 x 8 MiB (> SCRATCH_RETAIN_CAP) = 64 MiB active simultaneously.
        let active_threads = 8usize;
        let active_size = 8 << 20;
        let active_held = std::sync::Arc::new(AtomicUsize::new(0));
        let mut active_group = HoldGroup::new();
        for idx in 0..active_threads {
            let held = std::sync::Arc::clone(&active_held);
            active_group.spawn(move |sig| {
                let mut big = ScratchBuf::take(ScratchSlot::Source, active_size);
                big.as_mut_slice()[0] = idx as u8;
                held.fetch_add(1, Ordering::AcqRel);
                HoldGroup::wait_gate(&sig);
            });
        }
        assert!(
            wait_until(std::time::Duration::from_secs(5), || active_held.load(Ordering::Acquire) == active_threads),
            "8 oversized workers failed to acquire 64 MiB active budget"
        );
        assert!(
            scratch_active_bytes() + scratch_retained_bytes() <= PROCESS_SCRATCH_BUDGET,
            "combined active {} + retained {} exceeded budget {}",
            scratch_active_bytes(),
            scratch_retained_bytes(),
            PROCESS_SCRATCH_BUDGET
        );

        // A 9th oversized request must block while 64 MiB is active, never bypassing the budget.
        let ninth_acquired = std::sync::Arc::new(AtomicBool::new(false));
        let ninth_handle = std::thread::spawn({
            let acquired = std::sync::Arc::clone(&ninth_acquired);
            move || {
                let mut extra = ScratchBuf::take(ScratchSlot::Source, active_size);
                extra.as_mut_slice()[0] = 9;
                acquired.store(true, Ordering::Release);
            }
        });
        assert!(
            wait_until(std::time::Duration::from_secs(5), || scratch_has_waiter_for(active_size)),
            "9th oversized request bypassed PROCESS_SCRATCH_BUDGET instead of waiting"
        );
        assert!(!ninth_acquired.load(Ordering::Acquire));

        // Release all active holders and verify the 9th worker completes cleanly.
        active_group.release_all();
        ninth_handle.join().unwrap();
        assert!(ninth_acquired.load(Ordering::Acquire));
        idle_group.release_all();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn post_checkout_growth_and_warm_buffer_drop_respect_process_budget() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();

        // 1. Post-checkout growth of a smaller warm TLS buffer (256 KiB -> 4 MiB)
        // must account for the grown capacity against PROCESS_SCRATCH_BUDGET.
        let mut holders = HoldGroup::new();
        let holder_held = std::sync::Arc::new(AtomicUsize::new(0));
        for size in [31 << 20, 31 << 20] {
            let held = std::sync::Arc::clone(&holder_held);
            holders.spawn(move |sig| {
                let _buf = ScratchBuf::take(ScratchSlot::Source, size);
                held.fetch_add(1, Ordering::AcqRel);
                HoldGroup::wait_gate(&sig);
            });
        }
        assert!(wait_until(std::time::Duration::from_secs(5), || holder_held.load(Ordering::Acquire) == 2));

        let grower_done = std::sync::Arc::new(AtomicBool::new(false));
        let grower_warmed = std::sync::Arc::new(std::sync::Barrier::new(2));
        let grower = std::thread::spawn({
            let done = std::sync::Arc::clone(&grower_done);
            let warmed = std::sync::Arc::clone(&grower_warmed);
            move || {
                {
                    let _small = ScratchBuf::take(ScratchSlot::Source, 256 << 10);
                }
                warmed.wait();
                // Growing 256 KiB -> 4 MiB while 62 MiB is active must block under 64 MiB cap.
                let _big = ScratchBuf::take(ScratchSlot::Source, 4 << 20);
                done.store(true, Ordering::Release);
            }
        });
        grower_warmed.wait();
        assert!(
            wait_until(std::time::Duration::from_secs(5), || scratch_has_waiter_for(4 << 20)),
            "post-checkout growth bypassed PROCESS_SCRATCH_BUDGET"
        );
        assert!(!grower_done.load(Ordering::Acquire));

        holders.release_all();
        grower.join().unwrap();
        assert!(grower_done.load(Ordering::Acquire));

        // 2. Dropping a checked-out warm TLS buffer when the rest of PROCESS_SCRATCH_BUDGET
        // is full must preserve the warm TLS buffer rather than discarding it.
        drain_idle_scratch_for_test();
        std::thread::spawn(|| {
            let ptr_1m = {
                let s = ScratchBuf::take(ScratchSlot::Source, 1 << 20);
                s.as_ptr()
            };
            let checked_out = ScratchBuf::take(ScratchSlot::Source, 1 << 20);
            assert_eq!(checked_out.as_ptr(), ptr_1m);

            // Fill remaining 63 MiB of budget while `checked_out` is held.
            let mut helper = HoldGroup::new();
            let full_held = std::sync::Arc::new(AtomicBool::new(false));
            let held = std::sync::Arc::clone(&full_held);
            helper.spawn(move |sig| {
                let _fill = ScratchBuf::take(ScratchSlot::Source, 63 << 20);
                held.store(true, Ordering::Release);
                HoldGroup::wait_gate(&sig);
            });
            assert!(wait_until(std::time::Duration::from_secs(5), || full_held.load(Ordering::Acquire)));

            // Drop while budget is completely full (64 MiB): warm 1 MiB TLS buffer must survive.
            drop(checked_out);
            let allocs_before = thread_scratch_alloc_count();
            let reused = ScratchBuf::take(ScratchSlot::Source, 1 << 20);
            assert_eq!(reused.as_ptr(), ptr_1m, "warm TLS buffer must not be lost when budget is full");
            assert_eq!(thread_scratch_alloc_count(), allocs_before);
            drop(reused);
            helper.release_all();
        })
        .join()
        .unwrap();

        assert_scratch_pool_consistent();
    }

    #[test]
    fn concurrent_two_stage_reads_do_not_deadlock_or_exceed_budget() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();

        let path = std::env::temp_dir().join(format!("larp-dstorage-twostage-{}.bin", std::process::id()));
        let mut raw = vec![0u8; 4 << 20];
        let mut state_rng = 0x9e37_79b9_7f4a_7c15u64;
        for chunk in raw.chunks_exact_mut(8) {
            state_rng = state_rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            chunk.copy_from_slice(&state_rng.to_le_bytes());
        }
        let mut comp_buf = vec![0u8; zlib_rs::compress_bound(raw.len())];
        let (comp_slice, rc) = zlib_rs::compress_slice(&mut comp_buf, &raw, zlib_rs::DeflateConfig::new(1));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let comp_len = comp_slice.len() as u32;
        std::fs::write(&path, &*comp_slice).unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), Some(false), None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);

        // 16 concurrent threads x (4 MiB source + 4 MiB intermediate) = 128 MiB attempted;
        // atomic two-stage reservation prevents deadlock and caps live scratch at 64 MiB.
        let threads = 16usize;
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(threads);
        let raw_len = raw.len() as u32;
        for _ in 0..threads {
            let file_addr = file as usize;
            let peak = std::sync::Arc::clone(&peak);
            handles.push(std::thread::spawn(move || {
                let req = Request {
                    options: ZLIB | (2 << 1),
                    destination: std::ptr::null_mut(),
                    _page_offset: 0,
                    destination_size: raw_len,
                    source: file_addr as *const c_void,
                    offset: 0,
                    source_size: comp_len,
                    intermediate_size: raw_len,
                    tag: 0,
                    name: std::ptr::null(),
                };
                for _ in 0..2 {
                    let got = unpacked_source(&req, 2, None).unwrap();
                    let cur = scratch_active_bytes() + scratch_retained_bytes() + scratch_evicting_bytes();
                    peak.fetch_max(cur, Ordering::AcqRel);
                    assert!(cur <= PROCESS_SCRATCH_BUDGET, "live scratch {cur} exceeded {PROCESS_SCRATCH_BUDGET}");
                    assert_eq!(got.len(), raw_len as usize);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(peak.load(Ordering::Acquire) <= PROCESS_SCRATCH_BUDGET);

        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn single_request_above_process_budget_drains_and_runs_alone() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();

        let big_len = PROCESS_SCRATCH_BUDGET + (4 << 20);
        let mut buf = ScratchBuf::take(ScratchSlot::Source, big_len);
        assert_eq!(buf.len(), big_len);
        buf.as_mut_slice()[0] = 0x11;
        buf.as_mut_slice()[big_len - 1] = 0x22;
        assert_eq!(thread_scratch_active_bytes(), big_len);
        drop(buf);
        assert_eq!(thread_scratch_active_bytes(), 0);
        assert_scratch_pool_consistent();
    }

    #[test]
    fn scratch_guards_are_not_send_or_sync() {
        assert_scratch_guards_not_send_or_sync();
    }

    struct EvictDropProbe {
        worker_id: usize,
        paused: mpsc::Sender<usize>,
        resume: mpsc::Receiver<()>,
    }

    static EVICT_DROP_PROBE: Mutex<Option<EvictDropProbe>> = Mutex::new(None);

    struct ClearEvictDropProbe;

    impl Drop for ClearEvictDropProbe {
        fn drop(&mut self) {
            *EVICT_DROP_PROBE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    pub(super) fn pause_before_eviction_drop(evicted: &[Vec<u8>], worker_id: Option<usize>) {
        let probe = {
            let mut guard = EVICT_DROP_PROBE.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|p| Some(p.worker_id) == worker_id) {
                guard.take()
            } else {
                None
            }
        };
        let Some(probe) = probe else {
            return;
        };
        let live_cap: usize = evicted.iter().map(Vec::capacity).sum();
        let _ = probe.paused.send(live_cap);
        // Bound the wait so a thread paused inside ThreadSlot::drop
        // (LdrShutdownThread holding the Windows/Wine loader lock) can never
        // wedge the process if the test thread unwinds.
        let _ = probe.resume.recv_timeout(std::time::Duration::from_secs(10));
    }

    fn install_evict_drop_probe(
        worker_id: usize,
    ) -> (mpsc::Receiver<usize>, mpsc::Sender<()>, ClearEvictDropProbe) {
        let (paused_tx, paused_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        *EVICT_DROP_PROBE.lock().unwrap_or_else(|e| e.into_inner()) = Some(EvictDropProbe {
            worker_id,
            paused: paused_tx,
            resume: resume_rx,
        });
        (paused_rx, resume_tx, ClearEvictDropProbe)
    }

    #[derive(Clone, Copy)]
    struct ScratchSample {
        active: usize,
        retained: usize,
        evicting: usize,
    }

    impl ScratchSample {
        fn now() -> Self {
            let pool = SCRATCH.pool.lock().unwrap_or_else(|e| e.into_inner());
            Self {
                active: pool.active_bytes,
                retained: pool.retained_bytes,
                evicting: pool.evicting_bytes,
            }
        }

        fn total(self) -> usize {
            self.active + self.retained + self.evicting
        }
    }

    struct EvictionWaiter {
        go_tx: Option<mpsc::Sender<()>>,
        acquired: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<Option<ScratchSample>>>,
    }

    impl EvictionWaiter {
        fn spawn(timeout: std::time::Duration) -> Self {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel();
            let acquired = Arc::new(AtomicBool::new(false));
            let handle = std::thread::spawn({
                let acquired = Arc::clone(&acquired);
                move || {
                    // Initialize WORKER_SLOT TLS before any probe pauses inside
                    // ThreadSlot::drop, where Wine LdrShutdownThread holds loader_section
                    // and blocks new thread creation/startup.
                    let _ = current_scratch_worker_id();
                    let _ = ready_tx.send(());
                    if go_rx.recv_timeout(timeout).is_err() {
                        return None;
                    }
                    let buf = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP);
                    let sample = ScratchSample::now();
                    acquired.store(true, Ordering::Release);
                    drop(buf);
                    Some(sample)
                }
            });
            let mut waiter = Self {
                go_tx: Some(go_tx),
                acquired,
                handle: Some(handle),
            };
            if let Err(err) = ready_rx.recv_timeout(timeout) {
                waiter.cancel();
                panic!("eviction waiter failed to initialize TLS slot: {err}");
            }
            waiter
        }

        fn go(&mut self) {
            if let Some(tx) = self.go_tx.take() {
                let _ = tx.send(());
            }
        }

        fn cancel(&mut self) {
            drop(self.go_tx.take());
        }

        fn acquired(&self) -> bool {
            self.acquired.load(Ordering::Acquire)
        }

        fn join(&mut self) -> std::thread::Result<Option<ScratchSample>> {
            self.cancel();
            match self.handle.take() {
                Some(h) => h.join(),
                None => Ok(None),
            }
        }
    }

    impl Drop for EvictionWaiter {
        fn drop(&mut self) {
            self.cancel();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct PausedEviction<T> {
        armed_ok: bool,
        paused_res: Result<usize, mpsc::RecvTimeoutError>,
        while_paused: ScratchSample,
        saw_waiter: bool,
        bypassed: bool,
        probe_join: std::thread::Result<T>,
        waiter_join: std::thread::Result<Option<ScratchSample>>,
        waiter_acquired_after: bool,
        end_evicting: usize,
    }

    struct ProbeDoneGuard(Arc<AtomicBool>);

    impl Drop for ProbeDoneGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn observe_paused_eviction<T>(
        timeout: std::time::Duration,
        probe_worker: std::thread::JoinHandle<T>,
        probe_done: &AtomicBool,
        armed_tx: mpsc::Sender<()>,
        paused_rx: mpsc::Receiver<usize>,
        resume_tx: mpsc::Sender<()>,
        clear: ClearEvictDropProbe,
        waiter: &mut EvictionWaiter,
        mut release_holders: impl FnMut(),
    ) -> PausedEviction<T> {
        let armed_ok = armed_tx.send(()).is_ok();
        let paused_res = paused_rx.recv_timeout(timeout);
        let while_paused = ScratchSample::now();
        let (saw_waiter, bypassed, probe_join, waiter_join, waiter_acquired_after, end_evicting) =
            if paused_res.is_ok() {
                waiter.go();
                let settled = wait_until(timeout, || {
                    scratch_has_waiter_for(SCRATCH_RETAIN_CAP) || waiter.acquired()
                });
                let bypassed = waiter.acquired();
                let _ = resume_tx.send(());
                drop(clear);
                let settled_after = wait_until(timeout, || {
                    probe_done.load(Ordering::Acquire)
                        && waiter.acquired()
                        && scratch_evicting_bytes() == 0
                });
                let (probe_join, waiter_join, waiter_acquired_after, end_evicting) =
                    if settled_after {
                        // Once settled, neither worker can block on `holders`:
                        // ScratchBuf::drop and ThreadSlot::drop never wait on
                        // SCRATCH.avail. Join before sampling so TLS teardown
                        // cannot race with `end_evicting`.
                        let probe_join = probe_worker.join();
                        let waiter_join = waiter.join();
                        let waiter_acquired_after = waiter.acquired();
                        let end_evicting = scratch_evicting_bytes();
                        release_holders();
                        (probe_join, waiter_join, waiter_acquired_after, end_evicting)
                    } else {
                        let waiter_acquired_after = waiter.acquired();
                        let end_evicting = scratch_evicting_bytes();
                        release_holders();
                        let probe_join = probe_worker.join();
                        let waiter_join = waiter.join();
                        (probe_join, waiter_join, waiter_acquired_after, end_evicting)
                    };
                (
                    settled && !bypassed,
                    bypassed,
                    probe_join,
                    waiter_join,
                    waiter_acquired_after,
                    end_evicting,
                )
            } else {
                waiter.cancel();
                let _ = resume_tx.send(());
                drop(clear);
                let end_evicting = scratch_evicting_bytes();
                release_holders();
                let probe_join = probe_worker.join();
                let waiter_join = waiter.join();
                (false, false, probe_join, waiter_join, false, end_evicting)
            };
        PausedEviction {
            armed_ok,
            paused_res,
            while_paused,
            saw_waiter,
            bypassed,
            probe_join,
            waiter_join,
            waiter_acquired_after,
            end_evicting,
        }
    }

    #[test]
    fn paused_eviction_timeout_releases_holders_before_joining_workers() {
        use std::time::Duration;

        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let timeout = Duration::from_millis(100);
        let setup_timeout = Duration::from_secs(5);
        drain_idle_scratch_for_test();

        let mut holders = HoldGroup::new();
        let active_held = Arc::new(AtomicBool::new(false));
        holders.spawn({
            let held = Arc::clone(&active_held);
            move |sig| {
                let _buf = ScratchBuf::take(ScratchSlot::Source, PROCESS_SCRATCH_BUDGET);
                held.store(true, Ordering::Release);
                HoldGroup::wait_gate(&sig);
            }
        });
        assert!(wait_until(setup_timeout, || active_held.load(Ordering::Acquire)));
        assert_eq!(scratch_active_bytes(), PROCESS_SCRATCH_BUDGET);
        assert_eq!(scratch_retained_bytes(), 0);

        let mut waiter = EvictionWaiter::spawn(setup_timeout);
        let (probe_id_tx, probe_id_rx) = mpsc::channel();
        let probe_done = Arc::new(AtomicBool::new(false));
        let probe_worker = {
            let done = Arc::clone(&probe_done);
            std::thread::spawn(move || {
                let _done = ProbeDoneGuard(done);
                let id = current_scratch_worker_id().unwrap();
                let _ = probe_id_tx.send(id);
                drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
            })
        };
        let probe_id = probe_id_rx
            .recv_timeout(setup_timeout)
            .expect("probe worker started");
        let (paused_rx, resume_tx, clear) = install_evict_drop_probe(probe_id);
        let (armed_tx, _armed_rx) = mpsc::channel();
        assert!(wait_until(setup_timeout, || scratch_has_waiter_for(SCRATCH_RETAIN_CAP)));

        let obs = observe_paused_eviction(
            timeout,
            probe_worker,
            probe_done.as_ref(),
            armed_tx,
            paused_rx,
            resume_tx,
            clear,
            &mut waiter,
            || holders.release_all(),
        );
        assert!(obs.armed_ok);
        assert!(matches!(
            obs.paused_res,
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(obs.while_paused.total(), PROCESS_SCRATCH_BUDGET);
        assert!(obs.probe_join.is_ok());
        assert!(obs.waiter_join.unwrap().is_none());
        assert!(!obs.waiter_acquired_after);
        assert_eq!(obs.end_evicting, 0);
        assert_scratch_pool_consistent();
    }

    #[test]
    fn concurrent_eviction_holds_budget_until_physical_drop() {
        use std::time::Duration;

        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let timeout = Duration::from_secs(5);

        // 1. `evict_idle`: a second worker requesting 4 MiB stays blocked while
        // the evicted 4 MiB allocation is still live outside the pool lock.
        drain_idle_scratch_for_test();
        {
            let mut holders = HoldGroup::new();
            let active_held = Arc::new(AtomicBool::new(false));
            holders.spawn({
                let held = Arc::clone(&active_held);
                move |sig| {
                    let _buf = ScratchBuf::take(ScratchSlot::Source, 60 << 20);
                    held.store(true, Ordering::Release);
                    HoldGroup::wait_gate(&sig);
                }
            });
            assert!(wait_until(timeout, || active_held.load(Ordering::Acquire)));

            let mut idle = HoldGroup::new();
            let idle_ready = Arc::new(std::sync::Barrier::new(2));
            idle.spawn({
                let ready = Arc::clone(&idle_ready);
                move |sig| {
                    drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
                    ready.wait();
                    HoldGroup::wait_gate(&sig);
                }
            });
            idle_ready.wait();
            assert_eq!(scratch_active_bytes(), 60 << 20);
            assert_eq!(scratch_retained_bytes(), SCRATCH_RETAIN_CAP);

            let mut waiter = EvictionWaiter::spawn(timeout);
            let (id_tx, id_rx) = mpsc::channel();
            let (armed_tx, armed_rx) = mpsc::channel();
            let evictor_done = Arc::new(AtomicBool::new(false));
            let evictor = std::thread::spawn({
                let done = Arc::clone(&evictor_done);
                move || {
                    let _done = ProbeDoneGuard(done);
                    let id = current_scratch_worker_id().unwrap();
                    let _ = id_tx.send(id);
                    if armed_rx.recv_timeout(timeout * 2).is_err() {
                        return None;
                    }
                    let buf = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP);
                    let sample = ScratchSample::now();
                    drop(buf);
                    Some(sample)
                }
            });
            let evictor_id = id_rx.recv_timeout(timeout).unwrap();
            let (paused_rx, resume_tx, clear) = install_evict_drop_probe(evictor_id);
            let obs = observe_paused_eviction(
                timeout,
                evictor,
                &evictor_done,
                armed_tx,
                paused_rx,
                resume_tx,
                clear,
                &mut waiter,
                || {
                    idle.release_all();
                    holders.release_all();
                },
            );

            assert!(obs.armed_ok);
            assert_eq!(obs.paused_res.unwrap(), SCRATCH_RETAIN_CAP);
            assert_eq!(obs.while_paused.active, 60 << 20);
            assert_eq!(obs.while_paused.retained, 0);
            assert_eq!(obs.while_paused.evicting, SCRATCH_RETAIN_CAP);
            assert_eq!(obs.while_paused.total(), PROCESS_SCRATCH_BUDGET);
            assert!(!obs.bypassed, "second worker bypassed evicting_bytes during evict_idle");
            assert!(obs.saw_waiter, "second worker did not wait on evicting_bytes during evict_idle");
            let evictor_sample = obs.probe_join.unwrap().expect("evictor ran");
            assert_eq!(evictor_sample.evicting, 0);
            assert!(evictor_sample.total() <= PROCESS_SCRATCH_BUDGET);
            let waiter_sample = obs.waiter_join.unwrap().expect("waiter ran");
            assert_eq!(waiter_sample.evicting, 0);
            assert!(waiter_sample.total() <= PROCESS_SCRATCH_BUDGET);
            assert!(obs.waiter_acquired_after);
            assert_eq!(obs.end_evicting, 0);
        }
        assert_scratch_pool_consistent();

        // 2. `ThreadSlot::drop`: exiting worker's retained buffer stays charged
        // to `evicting_bytes` until physical drop completes.
        drain_idle_scratch_for_test();
        {
            let mut holders = HoldGroup::new();
            let active_held = Arc::new(AtomicBool::new(false));
            holders.spawn({
                let held = Arc::clone(&active_held);
                move |sig| {
                    let _buf = ScratchBuf::take(ScratchSlot::Source, 60 << 20);
                    held.store(true, Ordering::Release);
                    HoldGroup::wait_gate(&sig);
                }
            });
            assert!(wait_until(timeout, || active_held.load(Ordering::Acquire)));

            let mut waiter = EvictionWaiter::spawn(timeout);
            let (id_tx, id_rx) = mpsc::channel();
            let (armed_tx, armed_rx) = mpsc::channel();
            let exiting_done = Arc::new(AtomicBool::new(false));
            let exiting = std::thread::spawn({
                let done = Arc::clone(&exiting_done);
                move || {
                    let _done = ProbeDoneGuard(done);
                    drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
                    let id = current_scratch_worker_id().unwrap();
                    let _ = id_tx.send(id);
                    let _ = armed_rx.recv_timeout(timeout * 2);
                }
            });
            let exiting_id = id_rx.recv_timeout(timeout).unwrap();
            let (paused_rx, resume_tx, clear) = install_evict_drop_probe(exiting_id);
            let obs = observe_paused_eviction(
                timeout,
                exiting,
                &exiting_done,
                armed_tx,
                paused_rx,
                resume_tx,
                clear,
                &mut waiter,
                || holders.release_all(),
            );

            assert!(obs.armed_ok);
            assert_eq!(obs.paused_res.unwrap(), SCRATCH_RETAIN_CAP);
            assert_eq!(obs.while_paused.active, 60 << 20);
            assert_eq!(obs.while_paused.retained, 0);
            assert_eq!(obs.while_paused.evicting, SCRATCH_RETAIN_CAP);
            assert!(!obs.bypassed, "second worker bypassed evicting_bytes during ThreadSlot::drop");
            assert!(obs.saw_waiter, "second worker did not wait on evicting_bytes during ThreadSlot::drop");
            obs.probe_join.unwrap();
            let waiter_sample = obs.waiter_join.unwrap().expect("waiter ran");
            assert_eq!(waiter_sample.evicting, 0);
            assert!(waiter_sample.total() <= PROCESS_SCRATCH_BUDGET);
            assert!(obs.waiter_acquired_after);
            assert_eq!(obs.end_evicting, 0);
        }
        assert_scratch_pool_consistent();

        // 3. `undersized` replacement: a 2 MiB warm slot being dropped before
        // a 4 MiB growth stays charged until physical drop finishes.
        drain_idle_scratch_for_test();
        {
            let mut waiter = EvictionWaiter::spawn(timeout);
            let (id_tx, id_rx) = mpsc::channel();
            let (armed_tx, armed_rx) = mpsc::channel();
            let grower_done = Arc::new(AtomicBool::new(false));
            let grower = std::thread::spawn({
                let done = Arc::clone(&grower_done);
                move || {
                    let _done = ProbeDoneGuard(done);
                    drop(ScratchBuf::take(ScratchSlot::Source, 2 << 20));
                    let id = current_scratch_worker_id().unwrap();
                    let _ = id_tx.send(id);
                    if armed_rx.recv_timeout(timeout * 2).is_err() {
                        return None;
                    }
                    let buf = ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP);
                    let sample = ScratchSample::now();
                    drop(buf);
                    Some(sample)
                }
            });
            let grower_id = id_rx.recv_timeout(timeout).unwrap();

            let mut holders = HoldGroup::new();
            let active_held = Arc::new(AtomicBool::new(false));
            holders.spawn({
                let held = Arc::clone(&active_held);
                move |sig| {
                    let _buf = ScratchBuf::take(ScratchSlot::Source, 60 << 20);
                    held.store(true, Ordering::Release);
                    HoldGroup::wait_gate(&sig);
                }
            });
            assert!(wait_until(timeout, || active_held.load(Ordering::Acquire)));
            assert_eq!(scratch_active_bytes(), 60 << 20);
            assert_eq!(scratch_retained_bytes(), 2 << 20);

            let (paused_rx, resume_tx, clear) = install_evict_drop_probe(grower_id);
            let obs = observe_paused_eviction(
                timeout,
                grower,
                &grower_done,
                armed_tx,
                paused_rx,
                resume_tx,
                clear,
                &mut waiter,
                || holders.release_all(),
            );

            assert!(obs.armed_ok);
            assert_eq!(obs.paused_res.unwrap(), 2 << 20);
            assert_eq!(obs.while_paused.active, 60 << 20);
            assert_eq!(obs.while_paused.retained, 0);
            assert_eq!(obs.while_paused.evicting, 2 << 20);
            assert!(
                !obs.bypassed,
                "second worker bypassed evicting_bytes during undersized replacement"
            );
            assert!(
                obs.saw_waiter,
                "second worker did not wait on evicting_bytes during undersized replacement"
            );
            let grower_sample = obs.probe_join.unwrap().expect("grower ran");
            assert_eq!(grower_sample.evicting, 0);
            assert!(grower_sample.total() <= PROCESS_SCRATCH_BUDGET);
            let waiter_sample = obs.waiter_join.unwrap().expect("waiter ran");
            assert_eq!(waiter_sample.evicting, 0);
            assert!(waiter_sample.total() <= PROCESS_SCRATCH_BUDGET);
            assert!(obs.waiter_acquired_after);
            assert_eq!(obs.end_evicting, 0);
        }
        assert_scratch_pool_consistent();
    }

    #[test]
    fn oversized_warm_source_slot_is_evicted_instead_of_exceeding_budget() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let timeout = std::time::Duration::from_secs(5);
        let expected_peak = target_capacity(1 << 20) + target_capacity(61 << 20);
        assert_eq!(expected_peak, 62 << 20);
        assert!(expected_peak <= PROCESS_SCRATCH_BUDGET);

        fn check_one_and_sixty_one(expected_peak: usize, expect_allocs: usize) {
            let allocs_before = thread_scratch_alloc_count();
            let (src, res) = ScratchBuf::take_with_reservation(
                ScratchSlot::Source,
                1 << 20,
                ScratchSlot::Intermediate,
                61 << 20,
            );
            let checkout = ScratchSample::now();
            assert!(checkout.total() <= PROCESS_SCRATCH_BUDGET);
            assert_eq!(checkout.active, expected_peak);
            assert_eq!(checkout.retained, 0);
            assert_eq!(checkout.evicting, 0);
            assert_eq!(checkout.total(), expected_peak);
            assert_eq!(src.buf.capacity(), target_capacity(1 << 20));
            drop(src);

            let mid = ScratchBuf::from_reservation(61 << 20, res);
            let inflate = ScratchSample::now();
            assert_eq!(mid.len(), 61 << 20);
            assert_eq!(inflate.active, 61 << 20);
            assert_eq!(inflate.retained, 1 << 20);
            assert_eq!(inflate.total(), expected_peak);
            assert_eq!(thread_scratch_alloc_count(), allocs_before + expect_allocs);
            drop(mid);

            assert_eq!(thread_scratch_active_bytes(), 0);
            assert_eq!(thread_scratch_caps(), (1 << 20, 0));
        }

        // 1. Cold idle worker requesting (1 MiB source, 61 MiB intermediate) checks out 62 MiB.
        drain_idle_scratch_for_test();
        std::thread::spawn(move || {
            assert_eq!(ScratchSample::now().total(), 0);
            check_one_and_sixty_one(expected_peak, 2);
        })
        .join()
        .unwrap();
        assert_scratch_pool_consistent();

        // 2. Idle worker holding a warm 4 MiB source slot must evict and shrink it to 1 MiB
        //    rather than hitting the run-alone escape and checking out 65 MiB.
        drain_idle_scratch_for_test();
        std::thread::spawn(move || {
            drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
            assert_eq!(thread_scratch_caps(), (SCRATCH_RETAIN_CAP, 0));
            assert_eq!(ScratchSample::now().retained, SCRATCH_RETAIN_CAP);
            check_one_and_sixty_one(expected_peak, 2);
        })
        .join()
        .unwrap();
        assert_scratch_pool_consistent();

        // 3. Symmetric case for a warm 4 MiB intermediate slot with (61 MiB source, 1 MiB intermediate).
        drain_idle_scratch_for_test();
        std::thread::spawn(move || {
            drop(ScratchBuf::take(ScratchSlot::Intermediate, SCRATCH_RETAIN_CAP));
            assert_eq!(thread_scratch_caps(), (0, SCRATCH_RETAIN_CAP));
            let (src, res) = ScratchBuf::take_with_reservation(
                ScratchSlot::Source,
                61 << 20,
                ScratchSlot::Intermediate,
                1 << 20,
            );
            let checkout = ScratchSample::now();
            assert_eq!(checkout.active, expected_peak);
            assert_eq!(checkout.retained, 0);
            assert_eq!(checkout.total(), expected_peak);
            drop(src);
            let mid = ScratchBuf::from_reservation(1 << 20, res);
            assert_eq!(mid.buf.capacity(), target_capacity(1 << 20));
            assert_eq!(ScratchSample::now().total(), target_capacity(1 << 20));
            drop(mid);
            assert_eq!(thread_scratch_caps(), (0, 1 << 20));
        })
        .join()
        .unwrap();
        assert_scratch_pool_consistent();

        // 4. When another worker holds 2 MiB active, evicting the 4 MiB warm slot saves 3 MiB
        //    and covers the 3 MiB overflow, letting the worker proceed immediately at 64 MiB.
        drain_idle_scratch_for_test();
        {
            let mut holders = HoldGroup::new();
            let held = Arc::new(AtomicBool::new(false));
            holders.spawn({
                let held = Arc::clone(&held);
                move |sig| {
                    let _buf = ScratchBuf::take(ScratchSlot::Source, 2 << 20);
                    held.store(true, Ordering::Release);
                    HoldGroup::wait_gate(&sig);
                }
            });
            assert!(wait_until(timeout, || held.load(Ordering::Acquire)));

            std::thread::spawn(move || {
                drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
                let (src, res) = ScratchBuf::take_with_reservation(
                    ScratchSlot::Source,
                    1 << 20,
                    ScratchSlot::Intermediate,
                    61 << 20,
                );
                let sample = ScratchSample::now();
                assert_eq!(src.buf.capacity(), target_capacity(1 << 20));
                assert_eq!(sample.active, PROCESS_SCRATCH_BUDGET);
                assert_eq!(sample.total(), PROCESS_SCRATCH_BUDGET);
                drop((src, res));
            })
            .join()
            .unwrap();

            holders.release_all();
        }
        assert_scratch_pool_consistent();

        // 5. When another worker holds 3 MiB active, shrinking 4 MiB -> 1 MiB cannot cover the
        //    4 MiB overflow, so the worker waits instead of bypassing the 64 MiB budget.
        drain_idle_scratch_for_test();
        {
            let mut holders = HoldGroup::new();
            let held = Arc::new(AtomicBool::new(false));
            holders.spawn({
                let held = Arc::clone(&held);
                move |sig| {
                    let _buf = ScratchBuf::take(ScratchSlot::Source, 3 << 20);
                    held.store(true, Ordering::Release);
                    HoldGroup::wait_gate(&sig);
                }
            });
            assert!(wait_until(timeout, || held.load(Ordering::Acquire)));

            let acquired = Arc::new(AtomicBool::new(false));
            let worker = std::thread::spawn({
                let acquired = Arc::clone(&acquired);
                move || {
                    drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
                    let (src, res) = ScratchBuf::take_with_reservation(
                        ScratchSlot::Source,
                        1 << 20,
                        ScratchSlot::Intermediate,
                        61 << 20,
                    );
                    let sample = ScratchSample::now();
                    acquired.store(true, Ordering::Release);
                    drop((src, res));
                    sample
                }
            });
            assert!(
                wait_until(timeout, || scratch_has_waiter_for(61 << 20)),
                "worker did not wait when overflow exceeded oversized savings"
            );
            assert!(!acquired.load(Ordering::Acquire));

            holders.release_all();
            let sample = worker.join().unwrap();
            assert!(acquired.load(Ordering::Acquire));
            assert_eq!(sample.total(), expected_peak);
            assert!(sample.total() <= PROCESS_SCRATCH_BUDGET);
        }
        assert_scratch_pool_consistent();

        // 6. Single-slot take with need == 0 keeps the warm 4 MiB slot with zero allocations.
        drain_idle_scratch_for_test();
        std::thread::spawn(|| {
            drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
            let allocs_before = thread_scratch_alloc_count();
            let buf = ScratchBuf::take(ScratchSlot::Source, 1 << 20);
            assert_eq!(buf.buf.capacity(), SCRATCH_RETAIN_CAP);
            assert_eq!(thread_scratch_alloc_count(), allocs_before);
        })
        .join()
        .unwrap();
        assert_scratch_pool_consistent();
    }

    #[test]
    fn scratch_reservations_release_budget_after_unwind() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let timeout = std::time::Duration::from_secs(10);
        let source_len = PROCESS_SCRATCH_BUDGET - SCRATCH_RETAIN_CAP;
        let waiter_len = SCRATCH_RETAIN_CAP;
        drain_idle_scratch_for_test();

        // Both reservations are charged before the first allocation. A panic
        // must drop both guards and wake a worker blocked on the full budget.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let panicker = std::thread::spawn(move || {
            SCRATCH_ALLOC_PANIC_PROBE.with(|probe| {
                *probe.borrow_mut() = Some(ScratchAllocPanicProbe {
                    reached: started_tx,
                    resume: resume_rx,
                });
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = ScratchBuf::take_with_reservation(
                    ScratchSlot::Source,
                    source_len,
                    ScratchSlot::Intermediate,
                    waiter_len,
                );
            }));
            assert!(result.is_err(), "allocation panic was not injected");
        });
        started_rx
            .recv_timeout(timeout)
            .expect("take_with_reservation did not reach the allocation hook");
        assert_eq!(scratch_active_bytes(), PROCESS_SCRATCH_BUDGET);

        let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acquired_thread = std::sync::Arc::clone(&acquired);
        let waiter = std::thread::spawn(move || {
            let _buf = ScratchBuf::take(ScratchSlot::Source, waiter_len);
            acquired_thread.store(true, std::sync::atomic::Ordering::Release);
        });
        assert!(
            wait_until(timeout, || scratch_has_waiter_for(waiter_len)),
            "waiter did not block behind checked-out reservations"
        );
        assert!(!acquired.load(std::sync::atomic::Ordering::Acquire));
        resume_tx.send(()).expect("allocation panic hook resume failed");
        panicker.join().unwrap();
        waiter.join().unwrap();
        assert!(acquired.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(scratch_active_bytes(), 0);
        assert_eq!(scratch_retained_bytes(), 0);
        assert_eq!(scratch_evicting_bytes(), 0);
        assert_scratch_pool_consistent();

        // A reservation that must grow keeps its accounting guard through
        // the allocation too; unwinding releases it and wakes the waiter.
        drain_idle_scratch_for_test();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (src, res) = ScratchBuf::take_with_reservation(
                ScratchSlot::Source,
                source_len,
                ScratchSlot::Intermediate,
                waiter_len,
            );
            SCRATCH_ALLOC_PANIC_PROBE.with(|probe| {
                *probe.borrow_mut() = Some(ScratchAllocPanicProbe {
                    reached: started_tx,
                    resume: resume_rx,
                });
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = ScratchBuf::from_reservation(waiter_len * 2, res);
            }));
            assert!(result.is_err(), "reservation-growth panic was not injected");
            drop(src);
        });
        started_rx
            .recv_timeout(timeout)
            .expect("from_reservation did not reach the allocation hook");
        assert_eq!(scratch_active_bytes(), PROCESS_SCRATCH_BUDGET);

        let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acquired_thread = std::sync::Arc::clone(&acquired);
        let waiter = std::thread::spawn(move || {
            let _buf = ScratchBuf::take(ScratchSlot::Source, waiter_len);
            acquired_thread.store(true, std::sync::atomic::Ordering::Release);
        });
        assert!(
            wait_until(timeout, || scratch_has_waiter_for(waiter_len)),
            "waiter did not block behind source and intermediate reservation"
        );
        assert!(!acquired.load(std::sync::atomic::Ordering::Acquire));
        resume_tx.send(()).expect("reservation-growth panic hook resume failed");
        worker.join().unwrap();
        waiter.join().unwrap();
        assert!(acquired.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(scratch_active_bytes(), 0);
        assert_eq!(scratch_retained_bytes(), 0);
        assert_eq!(scratch_evicting_bytes(), 0);
        assert_scratch_pool_consistent();
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn scratch_diagnostics_count_reuses_allocs_evictions_and_waits() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drain_idle_scratch_for_test();
        let before = stats::scratch_snapshot();

        std::thread::spawn(|| {
            drop(ScratchBuf::take(ScratchSlot::Source, 64 << 10));
            drop(ScratchBuf::take(ScratchSlot::Source, 32 << 10));
            drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP + (1 << 20)));
        })
        .join()
        .unwrap();

        let mut idle = HoldGroup::new();
        let idle_ready = Arc::new(std::sync::Barrier::new(2));
        idle.spawn({
            let ready = Arc::clone(&idle_ready);
            move |sig| {
                drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
                ready.wait();
                HoldGroup::wait_gate(&sig);
            }
        });
        idle_ready.wait();

        let mut holders = HoldGroup::new();
        let held = Arc::new(AtomicBool::new(false));
        holders.spawn({
            let held = Arc::clone(&held);
            move |sig| {
                let _big = ScratchBuf::take(ScratchSlot::Source, PROCESS_SCRATCH_BUDGET);
                held.store(true, Ordering::Release);
                HoldGroup::wait_gate(&sig);
            }
        });
        assert!(wait_until(std::time::Duration::from_secs(5), || held.load(Ordering::Acquire)));

        let waiter = std::thread::spawn(|| {
            drop(ScratchBuf::take(ScratchSlot::Source, SCRATCH_RETAIN_CAP));
        });
        assert!(wait_until(std::time::Duration::from_secs(5), || {
            scratch_has_waiter_for(SCRATCH_RETAIN_CAP)
        }));
        holders.release_all();
        waiter.join().unwrap();
        idle.release_all();

        let after = stats::scratch_snapshot();
        assert!(after.0 >= before.0 + 1, "expected reuse increment: {before:?} -> {after:?}");
        assert!(after.1 >= before.1 + 3, "expected alloc increments: {before:?} -> {after:?}");
        assert!(after.2 >= before.2 + 2, "expected one-shot increments: {before:?} -> {after:?}");
        assert!(after.3 >= before.3 + 1, "expected eviction increment: {before:?} -> {after:?}");
        assert!(after.4 >= before.4 + 1, "expected wait increment: {before:?} -> {after:?}");
        assert!(after.5 >= PROCESS_SCRATCH_BUDGET as u64, "expected peak >= budget: {after:?}");
        assert_scratch_pool_consistent();
    }

    /// Compares fresh `vec![0; size]` allocations against TLS `ScratchBuf` reuse
    /// across both raw buffer churn and synthetic plain/zlib file reads:
    /// `cargo test --release -p larp-hle dstorage::queue_tests::benchmark_worker_scratch_vs_fresh_alloc -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn benchmark_worker_scratch_vs_fresh_alloc() {
        use std::time::Instant;

        let sizes = [512 << 10, 1 << 20, 2 << 20, 768 << 10];
        let threads = 8usize;
        let iters = 250usize;

        let t0 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let mut sum = 0u64;
                    for i in 0..iters {
                        let size = sizes[i & 3];
                        let mut buf = vec![0u8; size];
                        buf[0] = i as u8;
                        buf[size - 1] = (i >> 2) as u8;
                        sum = sum.wrapping_add(u64::from(buf[0]) + u64::from(buf[size - 1]));
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let old_buf_dt = t0.elapsed();

        let t1 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let mut sum = 0u64;
                    for i in 0..iters {
                        let size = sizes[i & 3];
                        let mut buf = ScratchBuf::take(ScratchSlot::Source, size);
                        let slice = buf.as_mut_slice();
                        slice[0] = i as u8;
                        slice[size - 1] = (i >> 2) as u8;
                        sum = sum.wrapping_add(u64::from(slice[0]) + u64::from(slice[size - 1]));
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let new_buf_dt = t1.elapsed();

        // Synthetic end-to-end file read + zlib inflate comparison (8T x 64 reads of ~1 MiB).
        let path = std::env::temp_dir().join(format!("larp-dstorage-bench-{}.bin", std::process::id()));
        let mut raw = vec![0u8; 2 << 20];
        let mut rng = 0x1234_5678_9abc_def0u64;
        for chunk in raw.chunks_exact_mut(8) {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            chunk.copy_from_slice(&rng.to_le_bytes());
        }
        let mut comp_buf = vec![0u8; zlib_rs::compress_bound(raw.len())];
        let (comp_slice, rc) = zlib_rs::compress_slice(&mut comp_buf, &raw, zlib_rs::DeflateConfig::new(1));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let comp_len = comp_slice.len() as u32;
        std::fs::write(&path, &*comp_slice).unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), Some(false), None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let raw_len = raw.len() as u32;
        let file_addr = file as usize;
        let io_iters = 64usize;

        let t2 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let req = Request {
                        options: ZLIB | (2 << 1),
                        destination: std::ptr::null_mut(),
                        _page_offset: 0,
                        destination_size: raw_len,
                        source: file_addr as *const c_void,
                        offset: 0,
                        source_size: comp_len,
                        intermediate_size: raw_len,
                        tag: 0,
                        name: std::ptr::null(),
                    };
                    let mut sum = 0u64;
                    for _ in 0..io_iters {
                        check_file_range(&req).unwrap();
                        let mut src = vec![0u8; comp_len as usize];
                        read_into(&req, &mut src).unwrap();
                        let mut mid = vec![0u8; raw_len as usize];
                        let n = inflate(&src, &mut mid).unwrap();
                        mid.truncate(n);
                        sum = sum.wrapping_add(u64::from(mid[0]));
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let old_io_dt = t2.elapsed();

        let t3 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let req = Request {
                        options: ZLIB | (2 << 1),
                        destination: std::ptr::null_mut(),
                        _page_offset: 0,
                        destination_size: raw_len,
                        source: file_addr as *const c_void,
                        offset: 0,
                        source_size: comp_len,
                        intermediate_size: raw_len,
                        tag: 0,
                        name: std::ptr::null(),
                    };
                    let mut sum = 0u64;
                    for _ in 0..io_iters {
                        let got = unpacked_source(&req, 2, None).unwrap();
                        sum = sum.wrapping_add(u64::from(got[0]));
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let new_io_dt = t3.elapsed();

        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();

        eprintln!(
            "8T x {iters} scratch buffers (512 KiB–2 MiB): old(vec![0; size])={:.2} ms -> new(ScratchBuf TLS)={:.2} ms, speedup={:.2}x",
            old_buf_dt.as_secs_f64() * 1e3,
            new_buf_dt.as_secs_f64() * 1e3,
            old_buf_dt.as_secs_f64() / new_buf_dt.as_secs_f64(),
        );
        eprintln!(
            "8T x {io_iters} two-stage file+inflate (2 MiB): old(fresh Vec)={:.2} ms -> new(ScratchBuf TLS)={:.2} ms, speedup={:.2}x",
            old_io_dt.as_secs_f64() * 1e3,
            new_io_dt.as_secs_f64() * 1e3,
            old_io_dt.as_secs_f64() / new_io_dt.as_secs_f64(),
        );
    }

    // --- #6477: scheduler-level staging-budget coverage. ---
    // The probe pauses a plain read after `read_file_bytes` has cached the
    // file length and allocated its bounce buffer, so a test can inspect
    // the scheduler (and, for the truncation case, cut the file) while the
    // payload is genuinely live.
    use std::cell::Cell;
    use std::sync::{Arc, mpsc};

    struct PayloadProbe {
        live: Arc<AtomicUsize>,
        hold: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    thread_local! {
        static PAYLOAD_PROBE: Cell<Option<PayloadProbe>> = const { Cell::new(None) };
        // Keep the accounting guard alive until execute has finished using
        // the returned bounce-buffer Vec, not merely until read_file_bytes returns.
        static LIVE_PAYLOAD: Cell<Option<LivePayload>> = const { Cell::new(None) };
    }

    struct LivePayload {
        live: Arc<AtomicUsize>,
        len: usize,
    }

    impl Drop for LivePayload {
        fn drop(&mut self) {
            self.live.fetch_sub(self.len, Ordering::Relaxed);
        }
    }

    pub(super) fn observe_plain_payload(len: usize) {
        let Some(probe) = PAYLOAD_PROBE.take() else { return; };
        let payload = LivePayload { live: Arc::clone(&probe.live), len };
        payload.live.fetch_add(len, Ordering::Relaxed);
        if let Some((allocated, resume)) = probe.hold {
            // Dropping the controller on a failed assertion also releases
            // the worker: `resume.recv()` then errs instead of blocking.
            let _ = allocated.send(());
            let _ = resume.recv();
        }
        LIVE_PAYLOAD.set(Some(payload));
    }

    fn run_with_probe(job: Job, probe: PayloadProbe) -> (Job, Result<(), HRESULT>) {
        LIVE_PAYLOAD.set(None);
        PAYLOAD_PROBE.set(Some(probe));
        let result = execute(&job.request, job.into.as_ref()).map(drop);
        PAYLOAD_PROBE.set(None);
        LIVE_PAYLOAD.set(None);
        (job, result)
    }

    fn patterned_file(sizes: &[usize], patterns: &[u8]) -> (*mut Instance<File>, std::path::PathBuf) {
        static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("larp-dstorage-6477-{}-{id}", std::process::id()));
        let mut content = Vec::new();
        for (&size, &pattern) in sizes.iter().zip(patterns) {
            content.extend(std::iter::repeat_n(pattern, size));
        }
        std::fs::write(&path, &content).unwrap();
        let handle = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        // `Some(true)`: this drive is taken to seek, so reads go through the
        // one handle (no reopened readers) -- the truncation test relies on it.
        let state = File::new(handle, Some(true), None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        (file.cast::<Instance<File>>(), path)
    }

    fn staging_request(source: *const c_void, offset: u64, destination: &mut [u8], options: u64) -> Request {
        let size = u32::try_from(destination.len()).unwrap();
        Request {
            options,
            destination: destination.as_mut_ptr().cast(),
            _page_offset: 0,
            destination_size: size,
            source,
            offset,
            source_size: size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn submit_staging_read(lanes: &mut Lanes, id: u64, array: Array, index: u32, request: Request) {
        lanes.lanes.insert(id, Lane::new(0, 8));
        let lane = lanes.lanes.get_mut(&id).unwrap();
        lane.unsubmitted.push(Command::Read(QueuedRequest::new(request), Some(Destination::Title)));
        lane.unsubmitted.push(test_status(array, index));
        lanes.submit(id);
    }

    fn check_file_batch(sizes: &[usize], scenario: &str) {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let patterns = [0x13u8, 0xa9, 0x53];
        let (file, path) = patterned_file(sizes, &patterns);
        let source = file.cast_const().cast::<c_void>();
        let mut destinations: Vec<Vec<u8>> = sizes.iter().map(|&size| vec![0xcc; size]).collect();
        let array = status_array_for_test(sizes.len() as u32);
        let mut lanes = test_lanes(8 << 20);
        let mut offset = 0u64;
        for (index, bytes) in destinations.iter_mut().enumerate() {
            let request = staging_request(source, offset, bytes, 0);
            offset += u64::from(request.source_size);
            submit_staging_read(&mut lanes, index as u64 + 1, array, index as u32, request);
        }

        let live = Arc::new(AtomicUsize::new(0));
        let (job, result) = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for _ in sizes {
                let Some(job) = lanes.start() else { break };
                let (allocated, observed) = mpsc::channel();
                let (release, resume) = mpsc::channel();
                let probe = PayloadProbe { live: Arc::clone(&live), hold: Some((allocated, resume)) };
                let worker = scope.spawn(move || run_with_probe(job, probe));
                observed
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap_or_else(|e| panic!("{scenario}: the worker allocated its file bounce buffer: {e}"));
                workers.push((release, worker));
            }
            let running: usize = lanes.lanes.values().map(|lane| lane.running.len()).sum();
            let waiting: usize = lanes.lanes.values().map(|lane| lane.reads.len()).sum();
            assert_eq!(
                (running, waiting, lanes.staged, live.load(Ordering::Relaxed)),
                (1, sizes.len() - 1, sizes[0] as u64, sizes[0]),
                "{scenario}: one plain read holds its live bounce buffer and staging reservation while later reads wait"
            );
            for index in 0..sizes.len() as u32 {
                assert_eq!(status_result(array, index), E_PENDING, "{scenario}: status {index} still pending");
            }
            let (release, worker) = workers.pop().expect("the first worker");
            release.send(()).expect("resume the first worker");
            let (job, result) = worker.join().expect("the first worker panicked");
            (job, result)
        });
        assert_eq!(result, Ok(()), "{scenario}: the first plain read succeeds");
        assert_eq!(live.load(Ordering::Relaxed), 0, "{scenario}: live payload released");
        assert_eq!(lanes.staged, sizes[0] as u64, "{scenario}: reservation held until finish");
        lanes.finish(&job, result);
        drop(job);
        assert_eq!(lanes.staged, 0, "{scenario}: reservation returned by finish");

        for index in 1..sizes.len() {
            let job = lanes
                .start()
                .unwrap_or_else(|| panic!("{scenario}: read {index} starts once staging is returned"));
            assert_eq!(job.staging, sizes[index] as u64, "{scenario}: read {index} staging charge");
            let (job, result) = run_with_probe(job, PayloadProbe { live: Arc::clone(&live), hold: None });
            assert_eq!(result, Ok(()), "{scenario}: read {index} succeeds");
            assert_eq!(live.load(Ordering::Relaxed), 0, "{scenario}: read {index} payload released");
            lanes.finish(&job, result);
            drop(job);
            assert_eq!(lanes.staged, 0, "{scenario}: read {index} reservation returned");
        }
        for (index, bytes) in destinations.iter().enumerate() {
            assert_eq!(status_result(array, index as u32), S_OK, "{scenario}: status {index}");
            assert!(bytes.iter().all(|&b| b == patterns[index]), "{scenario}: destination {index} pattern");
        }
        release(array);
        release::<File>(file);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn plain_file_bounce_buffer_holds_staging_while_later_reads_wait() {
        check_file_batch(&[6 << 20, 6 << 20, 6 << 20], "plain-file-bounce-buffer");
    }

    #[test]
    fn one_oversized_plain_file_read_is_admitted_from_idle_and_blocks_later_reads() {
        check_file_batch(&[9 << 20, 6 << 20], "oversized-plain-file");
    }

    #[test]
    fn a_plain_read_truncated_after_its_bounce_buffer_is_allocated_releases_payload_and_staging() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let scenario = "truncated-after-bounce-allocation";
        let (file, path) = patterned_file(&[6 << 20, 6 << 20], &[0x13, 0xa9]);
        let source = file.cast_const().cast::<c_void>();
        let mut destinations = vec![vec![0xcc; 6 << 20], vec![0xcc; 6 << 20]];
        let array = status_array_for_test(2);
        let mut lanes = test_lanes(8 << 20);
        // Read 0 takes the second half; read 1 takes the first half, which
        // survives the truncation below and so can still succeed afterwards.
        let first = staging_request(source, 6 << 20, &mut destinations[0], 0);
        let second = staging_request(source, 0, &mut destinations[1], 0);
        submit_staging_read(&mut lanes, 1, array, 0, first);
        submit_staging_read(&mut lanes, 2, array, 1, second);

        let live = Arc::new(AtomicUsize::new(0));
        let (job, result) = std::thread::scope(|scope| {
            let job = lanes.start().expect("{scenario}: the first read starts");
            let (allocated, observed) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let probe = PayloadProbe { live: Arc::clone(&live), hold: Some((allocated, resume)) };
            let worker = scope.spawn(move || run_with_probe(job, probe));
            observed
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("{scenario}: the worker allocated its bounce buffer: {e}"));
            // Length already cached (that is what let the 6 MiB range past
            // the coming truncation pass the up-front check) and bounce
            // buffer already allocated (the payload is live).
            // SAFETY: the file created above, still held by this test.
            let state = &unsafe { &*file }.state;
            assert_eq!(state.len.get(), Some(&(12u64 << 20)), "{scenario}: length cached");
            assert_eq!(
                (lanes.lanes.values().map(|l| l.running.len()).sum::<usize>(),
                 lanes.lanes.values().map(|l| l.reads.len()).sum::<usize>(),
                 lanes.staged,
                 live.load(Ordering::Relaxed)),
                (1, 1, 6u64 << 20, 6 << 20),
                "{scenario}: running, waiting, staged, live payload"
            );
            state.file.set_len(6u64 << 20).expect("truncate the second half away");
            release.send(()).expect("resume the worker");
            worker.join().expect("the worker panicked")
        });
        assert_eq!(result, Err(END_OF_FILE), "{scenario}: the truncated read fails with END_OF_FILE");
        assert_eq!(live.load(Ordering::Relaxed), 0, "{scenario}: live payload released on the error path");
        assert_eq!(lanes.staged, 6u64 << 20, "{scenario}: reservation held until finish");
        lanes.finish(&job, result);
        drop(job);
        assert_eq!(lanes.staged, 0, "{scenario}: staged reservation released");
        assert_eq!(status_result(array, 0), END_OF_FILE, "{scenario}: status reports END_OF_FILE");
        assert!(destinations[0].iter().all(|&b| b == 0xcc), "{scenario}: destination unchanged");

        let job = lanes.start().expect("{scenario}: the surviving read starts after the release");
        let (job, result) = run_with_probe(job, PayloadProbe { live: Arc::clone(&live), hold: None });
        assert_eq!(result, Ok(()), "{scenario}: the surviving read succeeds");
        lanes.finish(&job, result);
        drop(job);
        assert_eq!(lanes.staged, 0, "{scenario}: no staging held at the end");
        assert_eq!(status_result(array, 1), S_OK, "{scenario}: surviving status");
        assert!(destinations[1].iter().all(|&b| b == 0x13), "{scenario}: surviving destination pattern");
        release(array);
        release::<File>(file);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_memory_source_read_is_not_charged_against_file_staging() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let scenario = "memory-source-uncharged";
        let (file, path) = patterned_file(&[6 << 20, 6 << 20], &[0x13, 0xa9]);
        let source = file.cast_const().cast::<c_void>();
        let mut destinations = vec![vec![0xcc; 6 << 20], vec![0xcc; 6 << 20]];
        let memory_source = vec![0x5au8; 6 << 20];
        let mut memory_destination = vec![0u8; 6 << 20];
        let array = status_array_for_test(3);
        let mut lanes = test_lanes(8 << 20);
        let first = staging_request(source, 0, &mut destinations[0], 0);
        let second = staging_request(source, 6 << 20, &mut destinations[1], 0);
        let memory = staging_request(memory_source.as_ptr().cast(), 0, &mut memory_destination, MEMORY_SOURCE);
        submit_staging_read(&mut lanes, 1, array, 0, first);
        submit_staging_read(&mut lanes, 2, array, 1, second);
        submit_staging_read(&mut lanes, 3, array, 2, memory);

        let live = Arc::new(AtomicUsize::new(0));
        let (job, result) = std::thread::scope(|scope| {
            let job = lanes.start().expect("{scenario}: the first file read starts");
            let (allocated, observed) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let probe = PayloadProbe { live: Arc::clone(&live), hold: Some((allocated, resume)) };
            let worker = scope.spawn(move || run_with_probe(job, probe));
            observed
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("{scenario}: the worker allocated its bounce buffer: {e}"));
            assert_eq!(lanes.staged, 6u64 << 20, "{scenario}: file read holds staging");

            // The waiting second file read (6 MiB into a 2 MiB remainder)
            // cannot start, but the memory read is charged nothing for file
            // staging, so it starts ahead of it.
            let memory_job = lanes.start().expect("{scenario}: the memory read starts while the file read waits");
            assert_eq!(memory_job.lane, 3, "{scenario}: the memory lane bypasses the waiting file lane");
            assert_eq!(memory_job.staging, 0, "{scenario}: memory source charged no staging");
            assert_eq!(lanes.staged, 6u64 << 20, "{scenario}: starting it charges nothing");
            let memory_result = execute(&memory_job.request, memory_job.into.as_ref()).map(drop);
            assert_eq!(memory_result, Ok(()), "{scenario}: the memory copy succeeds");
            lanes.finish(&memory_job, memory_result);
            drop(memory_job);
            assert_eq!(lanes.staged, 6u64 << 20, "{scenario}: the file reservation is untouched");
            assert_eq!(status_result(array, 2), S_OK, "{scenario}: memory status");
            assert_eq!(status_result(array, 0), E_PENDING, "{scenario}: first file status pending");
            assert_eq!(status_result(array, 1), E_PENDING, "{scenario}: second file status pending");
            assert!(memory_destination.iter().all(|&b| b == 0x5a), "{scenario}: memory destination copied");

            release.send(()).expect("resume the file worker");
            worker.join().expect("the file worker panicked")
        });
        assert_eq!(result, Ok(()), "{scenario}: the first file read succeeds");
        assert_eq!(live.load(Ordering::Relaxed), 0, "{scenario}: file payload released");
        lanes.finish(&job, result);
        drop(job);
        assert_eq!(lanes.staged, 0, "{scenario}: staging returned");
        assert_eq!(status_result(array, 0), S_OK, "{scenario}: first file status");
        assert!(destinations[0].iter().all(|&b| b == 0x13), "{scenario}: first file destination");

        let job = lanes.start().expect("{scenario}: the second file read starts afterwards");
        let (job, result) = run_with_probe(job, PayloadProbe { live: Arc::clone(&live), hold: None });
        assert_eq!(result, Ok(()), "{scenario}: the second file read succeeds");
        lanes.finish(&job, result);
        drop(job);
        assert_eq!(lanes.staged, 0, "{scenario}: no staging held at the end");
        assert_eq!(status_result(array, 1), S_OK, "{scenario}: second file status");
        assert!(destinations[1].iter().all(|&b| b == 0xa9), "{scenario}: second file destination");
        release(array);
        release::<File>(file);
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
mod failure_tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    use super::*;

    /// Every WARN (and above) event, with its fields formatted.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<(tracing::Level, Vec<(String, String)>)>>>);

    impl Subscriber for Lines {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            struct Fields(Vec<(String, String)>);
            impl Visit for Fields {
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    self.0.push((field.name().to_owned(), format!("{value:?}")));
                }
            }
            let mut fields = Fields(Vec::new());
            event.record(&mut fields);
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), fields.0));
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    impl Lines {
        fn events(&self) -> Vec<(tracing::Level, Vec<(String, String)>)> {
            self.0.lock().unwrap().clone()
        }

        fn field(&self, event: usize, name: &str) -> Option<String> {
            self.events()[event]
                .1
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// Runs one request with `lines` as the subscriber.
    fn run(lines: &Lines, request: &Request) -> Result<Served, HRESULT> {
        tracing::subscriber::with_default(lines.clone(), || {
            execute(request, Some(&Destination::Title))
        })
    }

    /// A dstorage file over a temp file of `bytes`, known as `path`.
    fn file_at(bytes: &[u8], path: &str) -> (*mut c_void, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let at = std::env::temp_dir().join(format!(
            "larp-dstorage-diag-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            bytes.len()
        ));
        std::fs::write(&at, bytes).unwrap();
        let file = std::fs::File::open(&at).unwrap();
        let id = store::FileId::of(path, &file);
        let state = File::new(file, Some(false), id);
        (
            Instance::create(Object::new("dstorage file", &FILE_VTABLE), state),
            at,
        )
    }

    fn read_request(
        source: *const c_void,
        options: u64,
        offset: u64,
        source_size: u32,
        destination: *mut c_void,
        destination_size: u32,
    ) -> Request {
        Request {
            options,
            destination,
            _page_offset: 0,
            destination_size,
            source,
            offset,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    /// A zlib stream of `b"hello world "` x20, from CPython's zlib (zlib-ng),
    /// not from zlib-rs.
    const HELLO: &[u8] = &[
        0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x51, 0xc8,
        0x18, 0x01, 0x6c, 0x00, 0x55, 0x76, 0x59, 0xb1,
    ];
    /// A valid empty stream.
    const EMPTY: &[u8] = &[0x78, 0xda, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];

    #[test]
    fn reference_streams_still_decode() {
        let hello = b"hello world ".repeat(20);
        let mut out = vec![0u8; hello.len()];
        assert_eq!(inflate_into(HELLO, &mut out), Ok(hello.len()));
        assert_eq!(out, hello);
        let mut none = [];
        assert_eq!(inflate_into(EMPTY, &mut none), Ok(0));
        // A destination one byte short is refused, as before.
        let mut short = vec![0u8; hello.len() - 1];
        assert_eq!(inflate_into(HELLO, &mut short), Err(INVALID_DATA));
    }

    #[test]
    fn a_failed_inflate_names_the_file_and_its_size_without_directories() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (file, at) = file_at(&[0u8; 4096], r"C:\Users\alice\games\anim.rpf");
        let mut out = [0u8; 64];
        let r = read_request(
            file.cast_const(),
            ZLIB,
            1234,
            64,
            out.as_mut_ptr().cast(),
            64,
        );
        let lines = Lines::default();
        let result = run(&lines, &r);
        assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        let events = lines.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, tracing::Level::WARN);
        assert_eq!(lines.field(0, "file").as_deref(), Some("\"anim.rpf\""));
        assert_eq!(lines.field(0, "file_size").as_deref(), Some("4096"));
        assert_eq!(lines.field(0, "offset").as_deref(), Some("1234"));
        assert_eq!(lines.field(0, "source_size").as_deref(), Some("64"));
        assert_eq!(lines.field(0, "destination_size").as_deref(), Some("64"));
        assert_eq!(lines.field(0, "options").as_deref(), Some("0x1"));
        assert_eq!(lines.field(0, "hr").as_deref(), Some("0x8007000d"));
        assert!(
            lines
                .field(0, "hint")
                .unwrap()
                .contains("verify its game files")
        );
        for (_, value) in &events[0].1 {
            assert!(!value.contains("alice"), "{value}");
            assert!(!value.contains("Users"), "{value}");
            assert!(!value.contains('\\') && !value.contains('/'), "{value}");
        }
        release::<File>(file.cast());
        std::fs::remove_file(&at).unwrap();
    }

    #[test]
    fn a_failure_names_the_requests_file_not_another_open_one() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (first, at_first) = file_at(&[0u8; 4096], "g:\\data\\anim.rpf");
        let (second, at_second) = file_at(&[0u8; 2048], "g:\\data\\levels.rpf");
        let mut out = [0u8; 64];
        let r = read_request(
            second.cast_const(),
            ZLIB,
            0,
            64,
            out.as_mut_ptr().cast(),
            64,
        );
        let lines = Lines::default();
        let result = run(&lines, &r);
        assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        assert_eq!(lines.field(0, "file").as_deref(), Some("\"levels.rpf\""));
        assert_eq!(lines.field(0, "file_size").as_deref(), Some("2048"));
        release::<File>(first.cast());
        release::<File>(second.cast());
        std::fs::remove_file(&at_first).unwrap();
        std::fs::remove_file(&at_second).unwrap();
    }

    #[test]
    fn a_memory_source_failure_has_no_file_fields() {
        let source = [0u8; 64];
        let mut out = [0u8; 64];
        let r = read_request(
            source.as_ptr().cast(),
            ZLIB | MEMORY_SOURCE,
            0,
            64,
            out.as_mut_ptr().cast(),
            64,
        );
        let lines = Lines::default();
        let result = run(&lines, &r);
        assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        let events = lines.events();
        assert_eq!(events.len(), 1);
        let fields: Vec<&str> = events[0].1.iter().map(|(name, _)| name.as_str()).collect();
        assert!(!fields.contains(&"file"), "{fields:?}");
        assert!(!fields.contains(&"file_size"), "{fields:?}");
        // #4668's hint stays on a line that has no file identity.
        assert!(
            lines
                .field(0, "hint")
                .unwrap()
                .contains("verify its game files")
        );
    }

    #[test]
    fn each_failed_request_logs_exactly_once() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (file, at) = file_at(&[0u8; 4096], "g:\\data\\anim.rpf");
        let lines = Lines::default();
        for _ in 0..3 {
            let mut out = [0u8; 64];
            let r = read_request(file.cast_const(), ZLIB, 0, 64, out.as_mut_ptr().cast(), 64);
            let result = run(&lines, &r);
            assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        }
        assert_eq!(lines.events().len(), 3);
        release::<File>(file.cast());
        std::fs::remove_file(&at).unwrap();
    }

    #[test]
    fn a_successful_request_logs_nothing() {
        let hello = b"hello world ".repeat(20);
        let mut out = vec![0u8; hello.len()];
        let r = read_request(
            HELLO.as_ptr().cast(),
            ZLIB | MEMORY_SOURCE,
            0,
            HELLO.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
        );
        let lines = Lines::default();
        let result = run(&lines, &r);
        assert!(result.is_ok());
        assert_eq!(out, hello);
        assert!(lines.events().is_empty());
    }

    #[test]
    fn a_failed_inflate_fails_its_status_entry_with_invalid_data() {
        let mut raw = std::ptr::null_mut();
        assert_eq!(
            create_status_array(
                std::ptr::null(),
                1,
                std::ptr::null(),
                std::ptr::null(),
                &mut raw
            ),
            S_OK
        );
        let array: Array = raw.cast();
        let source = [0u8; 64]; // not a zlib stream
        let mut dest = [0u8; 64];
        let r = read_request(
            source.as_ptr().cast(),
            ZLIB | MEMORY_SOURCE,
            0,
            64,
            dest.as_mut_ptr().cast(),
            64,
        );
        let mut lanes = Lanes {
            lanes: HashMap::new(),
            destinations: Default::default(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging: 32 << 20,
            starved: false,
            blocked: None,
            clock: [0; PRIORITY_CLASSES],
            now: 0,
            lane_now: [0; PRIORITY_CLASSES],
        };
        lanes.lanes.insert(1, Lane::new(0, 8));
        add_ref_instance(array);
        // SAFETY: an array created above, held by this test and the status.
        unsafe { &*array }.state.entries[0].store(E_PENDING, Ordering::Release);
        let lane = lanes.lanes.get_mut(&1).unwrap();
        lane.unsubmitted.push(Command::Read(QueuedRequest::new(r), None));
        lane.unsubmitted.push(Command::Status(Status {
            array,
            index: 0,
            submitted: Stamp::now(),
        }));
        lanes.submit(1);
        let job = lanes.start().expect("the submitted read");
        // Under a subscriber like the tests that read the line: `tracing` can
        // otherwise cache the line as disabled while one of them sets its own.
        let result = run(&Lines::default(), &job.request);
        assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        lanes.finish(&job, result.map(drop));
        assert_eq!(status_result(array, 0), INVALID_DATA);
        release(array);
    }

    #[test]
    fn a_file_name_drops_every_directory_form() {
        for (path, name) in [
            ("anim.rpf", "anim.rpf"),
            (r"C:\Users\alice\anim.rpf", "anim.rpf"),
            ("C:/Users/alice/anim.rpf", "anim.rpf"),
            (r"C:\Users\alice/sub\anim.rpf", "anim.rpf"),
            (r"C:\Users\alice\", "alice"),
            ("X:name.rpf", "name.rpf"),
            ("C:anim.rpf", "anim.rpf"),
            ("x:", ""),
            // A colon in the last component is not a drive prefix.
            (r"C:\dir\a:stream", "a:stream"),
            (r"C:\dir\a:b\c.rpf", "c.rpf"),
            (r"\\?\C:\dir\file.rpf", "file.rpf"),
            // Only a one-letter drive prefix is a drive: this keeps its text.
            ("data:file.rpf", "data:file.rpf"),
            ("", ""),
            ("动画.rpf", "动画.rpf"),
        ] {
            assert_eq!(file_name(path), name, "{path}");
        }
    }

    #[test]
    fn a_control_character_in_a_name_cannot_add_a_log_line() {
        let _guard = SCRATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (file, at) = file_at(&[0u8; 4096], "g:\\tmp\\bad\nna\"me.rpf");
        let mut out = [0u8; 64];
        let r = read_request(file.cast_const(), ZLIB, 0, 64, out.as_mut_ptr().cast(), 64);
        let lines = Lines::default();
        let result = run(&lines, &r);
        assert!(matches!(result, Err(hr) if hr == INVALID_DATA));
        let value = lines.field(0, "file").unwrap();
        assert!(!value.contains('\n'), "{value}");
        assert!(value.contains("\\n"), "{value}");
        assert!(value.contains("\\\""), "{value}");
        release::<File>(file.cast());
        std::fs::remove_file(&at).unwrap();
    }
}
