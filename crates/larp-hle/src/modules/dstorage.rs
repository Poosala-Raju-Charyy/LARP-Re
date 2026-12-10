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

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::fs::OpenOptions;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};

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
    let flags = if hdd_policy() == HddPolicy::On {
        HDD_OPEN_FLAGS
    } else {
        0
    };
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        flags,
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
    let (rotational, overlapped) = configure_hdd_on_open(&file, &name);
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(
        Object::new("dstorage file", &FILE_VTABLE),
        File::new(file, seeks, id).with_hdd(rotational, overlapped),
    );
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
    /// Whether this file is on the opt-in HDD path (`LARP_DSTORAGE_HDD`):
    /// per-volume classification, so files on an SSD/NVMe stay on the
    /// default path even when another open archive is on an HDD.
    rotational: bool,
    /// Separate overlapped handle opened only for rotational files so the NCQ
    /// dispatcher can keep multiple offset-sorted disk reads in flight.
    overlapped: Option<std::fs::File>,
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
            rotational: false,
            overlapped: None,
            id,
            len: std::sync::OnceLock::new(),
        }
    }

    /// Puts the file on the opt-in HDD path. Its reads then go through the
    /// elevator, the HDD permit and `overlapped`, so no per-worker handles
    /// are reopened for it.
    fn with_hdd(mut self, rotational: bool, overlapped: Option<std::fs::File>) -> Self {
        if rotational {
            *self.no_readers.get_mut() = true;
        }
        self.rotational = rotational;
        self.overlapped = overlapped;
        self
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

// Rotational-storage (HDD) optimizations are opt-in by default (`HddPolicy::Off`)
// until full SSD/HDD A/B soak data is collected. Set `LARP_DSTORAGE_HDD=auto` for
// per-volume `IOCTL_STORAGE_QUERY_PROPERTY` seek-penalty detection, or
// `LARP_DSTORAGE_HDD=1` to force on. Unset or `0` leaves every file on the
// untouched default path.
const HDD_CONCURRENCY: usize = 4;
const HDD_MERGE_GAP_BYTES: u64 = 256 << 10;
const HDD_MERGE_MAX_SPAN: u64 = 8 << 20;
const HDD_OVERLAPPED_QD: usize = 16;
const HDD_URGENT_STREAK_MAX: u8 = 6;
/// The lowest class the HDD path treats as urgent: high and real-time.
const HDD_URGENT_CLASS: usize = 2;
const HDD_STAGING: u64 = 64 << 20;
const HDD_OPEN_FLAGS: u32 = 0x0800_0000; // FILE_FLAG_SEQUENTIAL_SCAN
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HddPolicy {
    Off,
    Auto,
    On,
}

fn parse_hdd_policy(raw: Option<&str>) -> HddPolicy {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return HddPolicy::Off;
    };
    if trimmed.eq_ignore_ascii_case("auto") {
        return HddPolicy::Auto;
    }
    if matches!(trimmed.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on") {
        return HddPolicy::On;
    }
    if matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off") {
        return HddPolicy::Off;
    }
    HddPolicy::Off
}

fn hdd_policy() -> HddPolicy {
    static POLICY: OnceLock<HddPolicy> = OnceLock::new();
    *POLICY.get_or_init(|| parse_hdd_policy(std::env::var("LARP_DSTORAGE_HDD").ok().as_deref()))
}

fn request_is_rotational(request: &Request) -> bool {
    if request.options & (MEMORY_SOURCE | PAGE_DESTINATION) != 0 || request.source.is_null() {
        return false;
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .rotational
}

fn volume_device_path_from_file_path(path: &str) -> Option<String> {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!(r"\\.\{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

#[cfg(windows)]
fn final_path_from_handle(file: &std::fs::File) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let handle = file.as_raw_handle();
    // SAFETY: `handle` is an open handle owned by `file`.
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    // SAFETY: `buf` holds `needed` UTF-16 code units as queried above.
    let written = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), needed, 0) };
    if written == 0 || written as usize >= buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..written as usize]))
}

#[cfg(windows)]
fn query_volume_seek_penalty(volume_device: &str) -> Option<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
    };

    let wide: Vec<u16> = volume_device.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated; access `0` opens a metadata-only device handle.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut desc = DEVICE_SEEK_PENALTY_DESCRIPTOR {
        Version: 0,
        Size: 0,
        IncursSeekPenalty: false,
    };
    let mut returned = 0u32;
    // SAFETY: `handle` is open and both query and output structs are stack-pinned and sized.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            std::ptr::from_ref(&query).cast(),
            size_of_val(&query) as u32,
            std::ptr::from_mut(&mut desc).cast(),
            size_of_val(&desc) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: `handle` was returned by `CreateFileW` above.
    unsafe {
        CloseHandle(handle);
    }
    (ok != 0 && returned as usize >= size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>())
        .then_some(desc.IncursSeekPenalty)
}

fn volume_incurs_seek_penalty(volume_device: &str) -> Option<bool> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<bool>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(volume_device)
    {
        return cached;
    }
    let result = query_volume_seek_penalty(volume_device);
    if result == Some(true) {
        tracing::info!(
            volume = volume_device,
            "dstorage: rotational volume detected, enabling per-file HDD scheduling"
        );
    }
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(volume_device.to_string(), result);
    result
}

fn classify_path_rotational(
    final_path: Option<&str>,
    policy: HddPolicy,
    probe: impl FnOnce(&str) -> Option<bool>,
) -> bool {
    match policy {
        HddPolicy::Off => false,
        HddPolicy::On => true,
        HddPolicy::Auto => final_path
            .and_then(volume_device_path_from_file_path)
            .and_then(|vol| probe(&vol))
            .unwrap_or(false),
    }
}

fn open_overlapped_file(path: &str) -> Option<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .share_mode(1 | 2 | 4)
        .custom_flags(FILE_FLAG_OVERLAPPED | HDD_OPEN_FLAGS)
        .open(path)
        .ok()
}

fn configure_hdd_on_open(file: &std::fs::File, name: &str) -> (bool, Option<std::fs::File>) {
    let policy = hdd_policy();
    if policy == HddPolicy::Off {
        return (false, None);
    }
    let final_path = final_path_from_handle(file);
    let rotational = classify_path_rotational(
        final_path.as_deref(),
        policy,
        volume_incurs_seek_penalty,
    );
    if !rotational {
        return (false, None);
    }
    let overlapped = final_path.as_deref().and_then(open_overlapped_file);
    tracing::debug!(
        file = name,
        overlapped = overlapped.is_some(),
        "dstorage: rotational file configured"
    );
    (true, overlapped)
}

struct HddIoPermit;

impl HddIoPermit {
    fn gate() -> &'static (Mutex<usize>, Condvar) {
        static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
        GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
    }

    fn acquire() -> Self {
        let (lock, cv) = Self::gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= HDD_CONCURRENCY {
            active = cv.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        Self
    }
}

impl Drop for HddIoPermit {
    fn drop(&mut self) {
        let (lock, cv) = HddIoPermit::gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cv.notify_one();
    }
}

enum MergedState {
    Ready(Arc<[u8]>),
    Failed(HRESULT),
}

struct MergedRead {
    file_obj: usize,
    offset: u64,
    len: usize,
    data: OnceLock<MergedState>,
}

// SAFETY: `file_obj` points to `Instance<File>`, which stays alive until all requests referencing it finish.
unsafe impl Send for MergedRead {}
// SAFETY: `MergedRead` only reads through shared references and synchronizes via `OnceLock`.
unsafe impl Sync for MergedRead {}

impl MergedRead {
    fn new(file_obj: usize, offset: u64, len: usize) -> Self {
        Self {
            file_obj,
            offset,
            len,
            data: OnceLock::new(),
        }
    }

    fn slice(&self, offset: u64, len: usize, urgent: bool) -> Result<&[u8], HRESULT> {
        let state = self.data.get_or_init(|| {
            let _zone = larp_tracy::zone!("dstorage: merged hdd read", "{} B", self.len);
            // SAFETY: at least one live request holding `self` is currently executing, so its file object is alive.
            let file_state = &unsafe { &*(self.file_obj as *const Instance<File>) }.state;
            let mut buf = vec![0u8; self.len];
            match stats::timed(Phase::Read, || {
                read_raw_range(
                    &file_state.file,
                    file_state.overlapped.as_ref(),
                    file_state.rotational,
                    self.offset,
                    &mut buf,
                    urgent,
                )
            }) {
                Ok(()) => MergedState::Ready(Arc::from(buf)),
                Err(hr) => MergedState::Failed(hr),
            }
        });
        match state {
            MergedState::Ready(bytes) => {
                let rel = offset
                    .checked_sub(self.offset)
                    .and_then(|d| usize::try_from(d).ok())
                    .ok_or(E_INVALIDARG)?;
                let end = rel.checked_add(len).ok_or(E_INVALIDARG)?;
                bytes.get(rel..end).ok_or(E_INVALIDARG)
            }
            MergedState::Failed(hr) => Err(*hr),
        }
    }
}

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
    hdd_urgent_streak: u8,
}

struct QueuedRead {
    seq: u64,
    request: QueuedRequest,
    queued: Stamp,
    into: Option<Destination>,
    merged: Option<Arc<MergedRead>>,
    rotational: bool,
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
    /// were submitted, their destination: [`Command::Read`], and any
    /// coalesced HDD read batch), status entries not written, reads running,
    /// and failures not yet reported.
    reads: VecDeque<QueuedRead>,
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
    class: usize,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    merged: Option<Arc<MergedRead>>,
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
                    hdd_urgent_streak: 0,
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
    execute: fn(&Request, Option<&Destination>, Option<&MergedRead>, bool) -> Result<Served, HRESULT>,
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
    execute: fn(&Request, Option<&Destination>, Option<&MergedRead>, bool) -> Result<Served, HRESULT>,
) -> Result<Served, HRESULT> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(
            &job.request,
            job.into.as_ref(),
            job.merged.as_deref(),
            job.class >= HDD_URGENT_CLASS,
        )
    })) {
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
        let id = self.pick_lane_id()?;
        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let QueuedRead {
            seq,
            request,
            queued,
            into,
            merged,
            rotational,
        } = lane.reads.pop_front()?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        if rotational {
            self.hdd_urgent_streak = if class >= HDD_URGENT_CLASS {
                self.hdd_urgent_streak.saturating_add(1)
            } else {
                0
            };
        }
        Some(Job {
            lane: id,
            seq,
            class,
            request,
            into,
            merged,
            staging,
            queued,
        })
    }

    fn effective_staging_limit(&self, rotational: bool) -> u64 {
        if rotational && staging_override().is_none() {
            self.staging.max(HDD_STAGING)
        } else {
            self.staging
        }
    }

    fn pick_lane_id(&mut self) -> Option<u64> {
        if let Some(blocked) = self.blocked {
            let still_front = self
                .lanes
                .get(&blocked.lane)
                .and_then(|l| l.reads.front())
                .is_some_and(|r| r.seq == blocked.seq);
            if !still_front {
                self.blocked = None;
            }
        }

        let clock = self.clock;
        let staged = self.staged;
        let ssd_staging = self.effective_staging_limit(false);
        let hdd_staging = self.effective_staging_limit(true);
        let key = |l: &Lane, seq: u64| (clock[l.class], l.class, l.clock, seq);
        let fits = |bytes: u64, rotational: bool| {
            let limit = if rotational { hdd_staging } else { ssd_staging };
            staged == 0 || staged.saturating_add(bytes) <= limit
        };

        let (_, winner_id, winner_seq, winner_class, winner_staging, winner_rotational) = self
            .lanes
            .iter()
            .filter_map(|(&id, l)| {
                let r = l.reads.front()?;
                Some((
                    key(l, r.seq),
                    id,
                    r.seq,
                    l.class,
                    staging_bytes(&r.request),
                    r.rotational,
                ))
            })
            .min_by_key(|&(k, ..)| k)?;

        if fits(winner_staging, winner_rotational) {
            if self.blocked.is_some_and(|b| b.seq == winner_seq) {
                self.blocked = None;
            }
            if winner_rotational
                && winner_class >= HDD_URGENT_CLASS
                && self.hdd_urgent_streak >= HDD_URGENT_STREAK_MAX
                && let Some(other_id) = self
                    .lanes
                    .iter()
                    .filter_map(|(&id, l)| {
                        if l.class >= HDD_URGENT_CLASS {
                            return None;
                        }
                        let r = l.reads.front()?;
                        fits(staging_bytes(&r.request), r.rotational)
                            .then_some((key(l, r.seq), id))
                    })
                    .min_by_key(|&(k, _)| k)
                    .map(|(_, id)| id)
            {
                return Some(other_id);
            }
            return Some(winner_id);
        }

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
                let r = l.reads.front()?;
                fits(staging_bytes(&r.request), r.rotational).then_some((key(l, r.seq), id))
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
        Some(bypass_id)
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
        let mut saw_rotational = false;
        for command in lane.unsubmitted.drain(..) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => {
                    let rotational = request_is_rotational(&request);
                    saw_rotational |= rotational;
                    lane.reads.push_back(QueuedRead {
                        seq,
                        request,
                        queued: now,
                        into,
                        merged: None,
                        rotational,
                    });
                }
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
            }
        }
        if saw_rotational {
            sort_and_merge_hdd_batches(lane);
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
            let waiting = self.reads.front().map(|r| r.seq);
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

fn has_destination_overlap(segment: &[Option<QueuedRead>]) -> bool {
    let mut ranges: Vec<(usize, usize)> = segment
        .iter()
        .flatten()
        .filter_map(|r| r.request.address_destination())
        .filter(|&(_, len)| len > 0)
        .filter_map(|(start, len)| start.checked_add(len).map(|end| (start, end)))
        .collect();
    if ranges.len() < 2 {
        return false;
    }
    ranges.sort_unstable();
    ranges.windows(2).any(|w| w[1].0 < w[0].1)
}

fn is_coalesceable_file_read(req: &Request) -> bool {
    req.options & (MEMORY_SOURCE | PAGE_DESTINATION) == 0
        && !req.source.is_null()
        && req.source_size > 0
}

fn sort_and_merge_hdd_segment(segment: &mut [Option<QueuedRead>]) {
    if segment.len() < 2 || has_destination_overlap(segment) {
        return;
    }
    // Leave any previously submitted & merged prefix intact if another submit()
    // appends to the same status-free tail before earlier reads start.
    let first_unmerged = segment
        .iter()
        .rposition(|r| r.as_ref().is_some_and(|r| r.merged.is_some()))
        .map_or(0, |idx| idx + 1);
    let tail = &mut segment[first_unmerged..];
    // Only rotational file reads participate in C-SCAN sorting and coalescing;
    // SSD/NVMe and memory reads keep their exact slot order with `merged = None`.
    let rot_indices: Vec<usize> = tail
        .iter()
        .enumerate()
        .filter_map(|(idx, slot)| {
            let r = slot.as_ref()?;
            (r.rotational
                && r.request.options & (MEMORY_SOURCE | PAGE_DESTINATION) == 0
                && !r.request.source.is_null())
            .then_some(idx)
        })
        .collect();
    if rot_indices.len() < 2 {
        return;
    }

    let mut rot_reads: Vec<QueuedRead> = rot_indices
        .iter()
        .filter_map(|&idx| tail[idx].take())
        .collect();
    rot_reads.sort_by_key(|r| (r.request.source as usize, r.request.offset, r.seq));

    let mut i = 0;
    while i < rot_reads.len() {
        let req_i = &rot_reads[i].request;
        if !is_coalesceable_file_read(req_i) {
            i += 1;
            continue;
        }
        let file_ptr = req_i.source as usize;
        let run_start = req_i.offset;
        let mut run_end = req_i.offset.saturating_add(u64::from(req_i.source_size));
        let mut j = i + 1;
        while j < rot_reads.len() {
            let req_j = &rot_reads[j].request;
            if !is_coalesceable_file_read(req_j) || req_j.source as usize != file_ptr {
                break;
            }
            let gap = req_j.offset.saturating_sub(run_end);
            if gap > HDD_MERGE_GAP_BYTES {
                break;
            }
            let next_end = req_j.offset.saturating_add(u64::from(req_j.source_size));
            let candidate_end = run_end.max(next_end);
            let span = candidate_end.saturating_sub(run_start);
            if span > HDD_MERGE_MAX_SPAN || usize::try_from(span).is_err() {
                break;
            }
            run_end = candidate_end;
            j += 1;
        }
        if j - i >= 2 {
            let span = (run_end - run_start) as usize;
            let merged = Arc::new(MergedRead::new(file_ptr, run_start, span));
            for slot in &mut rot_reads[i..j] {
                slot.merged = Some(Arc::clone(&merged));
            }
        }
        i = j;
    }

    for (idx, item) in rot_indices.into_iter().zip(rot_reads) {
        tail[idx] = Some(item);
    }
}

/// Sorts submitted rotational reads by `(file, offset)` within each
/// status-fence segment and coalesces close-by rotational file reads into
/// bounded spans. Non-rotational (SSD/NVMe) reads stay in strict FIFO order.
fn sort_and_merge_hdd_batches(lane: &mut Lane) {
    if lane.reads.len() < 2 || !lane.reads.iter().any(|r| r.rotational) {
        return;
    }
    let mut items: Vec<Option<QueuedRead>> = lane.reads.drain(..).map(Some).collect();
    let fence_seqs: Vec<u64> = lane.statuses.iter().map(|(seq, _)| *seq).collect();
    let mut start = 0usize;
    for fence_seq in fence_seqs.into_iter().chain(std::iter::once(u64::MAX)) {
        let end = start
            + items[start..]
                .partition_point(|slot| slot.as_ref().is_some_and(|r| r.seq < fence_seq));
        if end - start >= 2 {
            sort_and_merge_hdd_segment(&mut items[start..end]);
        }
        start = end;
        if start >= items.len() {
            break;
        }
    }
    lane.reads.extend(items.into_iter().flatten());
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
    for read in lane.reads.drain(..) {
        destinations.remove(read.request.address_destination());
        dropped_requests.push(read.request);
        if let Some(into) = read.into {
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
fn execute(
    request: &Request,
    into: Option<&Destination>,
    merged: Option<&MergedRead>,
    urgent: bool,
) -> Result<Served, HRESULT> {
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
            Some(
                read_file_bytes(request, merged, urgent)
                    .map_err(|hr| fail(hr, "reading the plain source"))?,
            )
        } else { None };
        return stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                if let Some(data) = &bytes { out.copy_from_slice(data); }
                else { read_into(request, merged, urgent, out)?; }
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
            let n = unpacked_source(request, bc, merged, urgent, file)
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
    let source = unpacked_source(request, bc, merged, urgent, file)?;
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
    merged: Option<&MergedRead>,
    urgent: bool,
    file: Option<&store::FileId>,
) -> Result<Cow<'static, [u8]>, HRESULT> {
    let source = read_source(request, merged, urgent)
        .map_err(|hr| fail(request, file, hr, "reading the source"))?;
    if bc != 0 && request.options & ZLIB != 0 {
        let mut packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).map_err(|hr| fail(request, file, hr, "zlib"))?;
        packed.truncate(n);
        return Ok(Cow::Owned(packed));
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

/// Reads `request.source`'s file for `source_size` bytes at `offset`.
///
/// The range is checked against the file's length first: a request past the
/// end fails with [`END_OF_FILE`] instead of allocating the size it asked for
/// (a title ask can be `u32::MAX`, 4 GiB) on the way to failing.
fn read_file_bytes(
    request: &Request,
    merged: Option<&MergedRead>,
    urgent: bool,
) -> Result<Vec<u8>, HRESULT> {
    let size = request.source_size as usize;
    if size == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let file_len = state.len().map_err(|error| from_win32(&error))?;
    if request
        .offset
        .checked_add(u64::from(request.source_size))
        .is_none_or(|end| end > file_len)
    {
        return Err(END_OF_FILE);
    }
    let mut bytes = vec![0; size];
    read_into(request, merged, urgent, &mut bytes)?;
    Ok(bytes)
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(
    request: &Request,
    merged: Option<&MergedRead>,
    urgent: bool,
) -> Result<Cow<'static, [u8]>, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Cow::Borrowed(bytes));
    }
    Ok(Cow::Owned(read_file_bytes(request, merged, urgent)?))
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(
    request: &Request,
    merged: Option<&MergedRead>,
    urgent: bool,
    out: &mut [u8],
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    if request.options & MEMORY_SOURCE == 0
        && let Some(merged) = merged
        && let Ok(slice) = merged.slice(request.offset, out.len(), urgent)
    {
        out.copy_from_slice(slice);
        return Ok(());
    }
    stats::timed(Phase::Read, || read_from(request, urgent, out))
}

fn read_from(request: &Request, urgent: bool, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    if state.rotational {
        return read_raw_range(&state.file, state.overlapped.as_ref(), true, request.offset, out, urgent);
    }
    // Off the HDD path: a handle of its own where the drive allows it.
    let reader = state.reader();
    let read = read_raw_range(reader.as_ref().unwrap_or(&state.file), None, false, request.offset, out, urgent);
    if let Some(reader) = reader {
        state.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    read
}

fn read_raw_range(
    file: &std::fs::File,
    overlapped: Option<&std::fs::File>,
    rotational: bool,
    offset: u64,
    out: &mut [u8],
    urgent: bool,
) -> Result<(), HRESULT> {
    if out.is_empty() {
        return Ok(());
    }
    let _permit = rotational.then(HddIoPermit::acquire);
    if rotational
        && let Some(ov_file) = overlapped
        && let Some(res) = ncq_read(ov_file.as_raw_handle() as isize, offset, out, urgent)
    {
        return res;
    }
    let mut done = 0;
    while done < out.len() {
        match file.seek_read(&mut out[done..], offset + done as u64) {
            Ok(0) => return Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => return Err(from_win32(&error)),
        }
    }
    Ok(())
}

struct NcqJob {
    file: isize,
    offset: u64,
    buf: usize,
    len: usize,
    urgent: bool,
    done: mpsc::SyncSender<Result<(), HRESULT>>,
}

/// Picks the next job index from `backlog` in strict urgent-first, same-file
/// C-SCAN offset order.
fn ncq_pick_index<T>(
    backlog: &VecDeque<T>,
    last: Option<(isize, u64)>,
    meta: impl Fn(&T) -> (isize, u64, bool),
) -> Option<usize> {
    let mut best_urgent: Option<(usize, (u8, isize, u64))> = None;
    let mut best_norm: Option<(usize, (u8, isize, u64))> = None;
    for (idx, item) in backlog.iter().enumerate() {
        let (file, offset, urgent) = meta(item);
        let wrap = match last {
            Some((last_file, last_end)) if file == last_file && offset >= last_end => 0u8,
            _ => 1u8,
        };
        let key = (wrap, file, offset);
        let slot = if urgent {
            &mut best_urgent
        } else {
            &mut best_norm
        };
        if slot.is_none_or(|(_, k)| key < k) {
            *slot = Some((idx, key));
        }
    }
    best_urgent.or(best_norm).map(|(idx, _)| idx)
}

#[cfg(windows)]
struct NcqDispatcher {
    backlog: Mutex<VecDeque<NcqJob>>,
    wake_event: usize,
}

#[cfg(windows)]
fn ncq_dispatcher() -> Option<&'static NcqDispatcher> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::CreateEventW;

    static DISPATCHER: OnceLock<Option<&'static NcqDispatcher>> = OnceLock::new();
    *DISPATCHER.get_or_init(|| {
        // SAFETY: unnamed manual-reset event.
        let wake_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if wake_event.is_null() {
            return None;
        }
        let state: &'static NcqDispatcher = Box::leak(Box::new(NcqDispatcher {
            backlog: Mutex::new(VecDeque::with_capacity(HDD_OVERLAPPED_QD * 2)),
            wake_event: wake_event as usize,
        }));
        if std::thread::Builder::new()
            .name("dstorage ncq".into())
            .spawn(move || ncq_dispatcher_loop(state))
            .is_err()
        {
            // SAFETY: thread failed to spawn so no consumer owns `wake_event`.
            unsafe {
                CloseHandle(wake_event);
            }
            return None;
        }
        Some(state)
    })
}

#[cfg(windows)]
fn ncq_read(file: isize, offset: u64, out: &mut [u8], urgent: bool) -> Option<Result<(), HRESULT>> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::SetEvent;

    if u32::try_from(out.len()).is_err() {
        return None;
    }
    let dispatcher = ncq_dispatcher()?;
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let job = NcqJob {
        file,
        offset,
        buf: out.as_mut_ptr() as usize,
        len: out.len(),
        urgent,
        done: done_tx,
    };
    {
        let mut backlog = dispatcher.backlog.lock().unwrap_or_else(|e| e.into_inner());
        backlog.push_back(job);
        // SAFETY: `wake_event` is kept alive in `NcqDispatcher` for process lifetime.
        unsafe {
            SetEvent(dispatcher.wake_event as HANDLE);
        }
    }
    done_rx.recv().ok()
}

#[cfg(windows)]
fn ncq_dispatcher_loop(dispatcher: &'static NcqDispatcher) {
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLE_EOF, ERROR_IO_PENDING, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentThread, INFINITE, ResetEvent, SetThreadPriority,
        THREAD_PRIORITY_BELOW_NORMAL, WaitForMultipleObjects,
    };

    struct InFlight {
        job: NcqJob,
        done: usize,
        // Boxed so `OVERLAPPED` keeps a stable heap address while the kernel holds it.
        ov: Box<OVERLAPPED>,
    }

    fn issue_next_chunk(slot: &mut InFlight, event: HANDLE) -> Option<Result<(), HRESULT>> {
        loop {
            if slot.done == slot.job.len {
                return Some(Ok(()));
            }
            let remaining = slot.job.len - slot.done;
            let chunk = u32::try_from(remaining).unwrap_or(u32::MAX);
            let abs_off = slot.job.offset + slot.done as u64;
            *slot.ov = OVERLAPPED::default();
            slot.ov.Anonymous.Anonymous.Offset = abs_off as u32;
            slot.ov.Anonymous.Anonymous.OffsetHigh = (abs_off >> 32) as u32;
            slot.ov.hEvent = event;
            // SAFETY: `event` is a valid manual-reset event created for this slot.
            unsafe {
                ResetEvent(event);
            }
            let dst = (slot.job.buf + slot.done) as *mut u8;
            let mut transferred = 0u32;
            // SAFETY: caller blocks on `slot.job.done` until this slot completes, keeping
            // `slot.job.file` and `dst..dst+chunk` valid; `slot.ov` is pinned in `Box`.
            let ok = unsafe {
                ReadFile(
                    slot.job.file as HANDLE,
                    dst,
                    chunk,
                    &mut transferred,
                    std::ptr::from_mut(&mut *slot.ov),
                )
            };
            if ok != 0 {
                let mut got = transferred;
                // SAFETY: `slot.ov` was used in the completed `ReadFile` call above.
                let res_ok = unsafe {
                    GetOverlappedResult(
                        slot.job.file as HANDLE,
                        std::ptr::from_ref(&*slot.ov),
                        &mut got,
                        1,
                    )
                };
                if res_ok == 0 {
                    // SAFETY: reads thread-local last error from `GetOverlappedResult`.
                    let err = unsafe { GetLastError() };
                    return Some(Err(if err == ERROR_HANDLE_EOF {
                        END_OF_FILE
                    } else {
                        from_win32(&std::io::Error::from_raw_os_error(err as i32))
                    }));
                }
                if got == 0 {
                    return Some(Err(END_OF_FILE));
                }
                slot.done += got as usize;
                continue;
            }
            // SAFETY: reads thread-local last error from `ReadFile`.
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                return None;
            }
            return Some(Err(if err == ERROR_HANDLE_EOF {
                END_OF_FILE
            } else {
                from_win32(&std::io::Error::from_raw_os_error(err as i32))
            }));
        }
    }

    // SAFETY: pseudo-handle for current dispatcher thread.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let mut events = Vec::with_capacity(HDD_OVERLAPPED_QD);
    for _ in 0..HDD_OVERLAPPED_QD {
        // SAFETY: unnamed manual-reset event owned by this permanent dispatcher thread.
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if !ev.is_null() {
            events.push(ev);
        }
    }
    let qd = events.len();
    if qd == 0 {
        loop {
            let job = {
                let mut backlog = dispatcher.backlog.lock().unwrap_or_else(|e| e.into_inner());
                backlog.pop_front()
            };
            if let Some(job) = job {
                let _ = job.done.send(Err(E_OUTOFMEMORY));
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    let mut slots: Vec<Option<InFlight>> = (0..qd).map(|_| None).collect();
    let mut last: Option<(isize, u64)> = None;
    let mut wait_handles: Vec<HANDLE> = Vec::with_capacity(qd + 1);
    let mut wait_slots: Vec<usize> = Vec::with_capacity(qd);

    loop {
        // 1. Fill free slots from backlog in urgent-first C-SCAN order.
        for (slot_idx, slot) in slots.iter_mut().enumerate() {
            if slot.is_some() {
                continue;
            }
            let next = {
                let mut backlog = dispatcher.backlog.lock().unwrap_or_else(|e| e.into_inner());
                let picked = ncq_pick_index(&backlog, last, |j| (j.file, j.offset, j.urgent))
                    .and_then(|idx| backlog.remove(idx));
                if backlog.is_empty() {
                    // SAFETY: reset manual wake event inside backlog lock once drained.
                    unsafe {
                        ResetEvent(dispatcher.wake_event as HANDLE);
                    }
                }
                picked
            };
            let Some(job) = next else {
                break;
            };
            last = Some((job.file, job.offset.saturating_add(job.len as u64)));
            let mut flight = InFlight {
                job,
                done: 0,
                ov: Box::new(OVERLAPPED::default()),
            };
            if let Some(res) = issue_next_chunk(&mut flight, events[slot_idx]) {
                let _ = flight.job.done.send(res);
            } else {
                *slot = Some(flight);
            }
        }

        // 2. Wait for any active I/O slot completion or new backlog arrival.
        wait_handles.clear();
        wait_slots.clear();
        wait_handles.push(dispatcher.wake_event as HANDLE);
        for (idx, slot) in slots.iter().enumerate() {
            if slot.is_some() {
                wait_handles.push(events[idx]);
                wait_slots.push(idx);
            }
        }
        // SAFETY: all handles in `wait_handles` are valid and count <= HDD_OVERLAPPED_QD + 1.
        let signaled = unsafe {
            WaitForMultipleObjects(wait_handles.len() as u32, wait_handles.as_ptr(), 0, INFINITE)
        };
        if signaled == WAIT_OBJECT_0 {
            continue;
        }
        let wait_idx = signaled.checked_sub(WAIT_OBJECT_0).map(|i| i as usize);
        let Some(pos) = wait_idx.and_then(|i| i.checked_sub(1)) else {
            continue;
        };
        let Some(&slot_idx) = wait_slots.get(pos) else {
            continue;
        };
        if let Some(mut flight) = slots[slot_idx].take() {
            let mut transferred = 0u32;
            // SAFETY: `events[slot_idx]` signaled completion of `flight.ov`.
            let res_ok = unsafe {
                GetOverlappedResult(
                    flight.job.file as HANDLE,
                    std::ptr::from_ref(&*flight.ov),
                    &mut transferred,
                    1,
                )
            };
            let outcome = if res_ok == 0 {
                // SAFETY: reads thread-local error from `GetOverlappedResult`.
                let err = unsafe { GetLastError() };
                Some(Err(if err == ERROR_HANDLE_EOF {
                    END_OF_FILE
                } else {
                    from_win32(&std::io::Error::from_raw_os_error(err as i32))
                }))
            } else if transferred == 0 {
                Some(Err(END_OF_FILE))
            } else {
                flight.done += transferred as usize;
                issue_next_chunk(&mut flight, events[slot_idx])
            };
            if let Some(res) = outcome {
                let _ = flight.job.done.send(res);
            } else {
                slots[slot_idx] = Some(flight);
            }
        }
    }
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
            rotational: false,
            overlapped: None,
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
        assert_eq!(read_from(&request, false, &mut out), Ok(()));
        assert_eq!(out[..], bytes[40..56]);
        let mut past = [0u8; 32];
        assert_eq!(read_from(&request, false, &mut past), Err(END_OF_FILE));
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
            assert_eq!(read_from(&request, false, &mut out), Ok(()));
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
            rotational: false,
            overlapped: None,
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
            assert_eq!(read_from(&request(48), false, &mut out), Ok(()));
            assert_eq!(out[..], bytes[48..64]);
            assert_eq!(read_from(&request(56), false, &mut out), Err(END_OF_FILE));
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
            hdd_urgent_streak: 0,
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
            lane.reads.iter().map(|qr| (qr.seq, qr.request.tag))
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

    fn panicking_execute(
        _request: &Request,
        _into: Option<&Destination>,
        _merged: Option<&MergedRead>,
        _urgent: bool,
    ) -> Result<Served, HRESULT> {
        panic!("injected execute panic");
    }

    fn succeeding_execute(
        _request: &Request,
        _into: Option<&Destination>,
        _merged: Option<&MergedRead>,
        _urgent: bool,
    ) -> Result<Served, HRESULT> {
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
        assert_eq!(read_file_bytes(&request, None, false), Err(END_OF_FILE));
        assert_eq!(read_source(&request, None, false).unwrap_err(), END_OF_FILE);
        // A range that fits is still read, and its bytes still come back.
        let in_range = Request { offset: 1, source_size: 4, ..request };
        assert_eq!(read_file_bytes(&in_range, None, false).unwrap(), b"ello");
        // The length was asked once and kept for the reads after.
        // SAFETY: the file object made above, still alive.
        assert_eq!(unsafe { &*file.cast_const().cast::<Instance<File>>() }.state.len.get(), Some(&5));
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    fn file_req_with_dest(file: usize, offset: u64, size: u32, dest: *mut u8) -> Request {
        Request {
            options: 0,
            destination: dest.cast(),
            _page_offset: 0,
            destination_size: size,
            source: file as *const c_void,
            offset,
            source_size: size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn parse_hdd_policy_defaults_off_and_supports_auto_and_on() {
        assert_eq!(parse_hdd_policy(None), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("")), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("0")), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("false")), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("off")), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("garbage")), HddPolicy::Off);
        assert_eq!(parse_hdd_policy(Some("auto")), HddPolicy::Auto);
        assert_eq!(parse_hdd_policy(Some("AUTO")), HddPolicy::Auto);
        assert_eq!(parse_hdd_policy(Some("1")), HddPolicy::On);
        assert_eq!(parse_hdd_policy(Some("true")), HddPolicy::On);
        assert_eq!(parse_hdd_policy(Some("yes")), HddPolicy::On);
        assert_eq!(parse_hdd_policy(Some("on")), HddPolicy::On);
        assert!(!classify_path_rotational(
            Some(r"\\?\F:\pack.rpf"),
            HddPolicy::Off,
            |_| panic!("probe must not run when policy is Off"),
        ));
    }

    #[test]
    fn volume_device_path_extracts_drive_root_and_skips_non_drive_paths() {
        assert_eq!(
            volume_device_path_from_file_path(r"\\?\F:\Games\data\archive.rpf").as_deref(),
            Some(r"\\.\F:")
        );
        assert_eq!(
            volume_device_path_from_file_path(r"c:\content\pack.rpf").as_deref(),
            Some(r"\\.\C:")
        );
        assert_eq!(
            volume_device_path_from_file_path(r"\\?\UNC\server\share\pack.rpf"),
            None
        );
        assert_eq!(
            volume_device_path_from_file_path(r"\\server\share\pack.rpf"),
            None
        );
    }

    /// Two real file objects for the HDD sort tests, lower address first.
    /// `QueuedRequest` takes a reference on its file source, so these tests
    /// cannot use made-up file pointers.
    fn hdd_test_files() -> (usize, usize) {
        let open = || {
            let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
            Instance::create(
                Object::new("dstorage file", &FILE_VTABLE),
                File {
                    file,
                    readers: Mutex::new(Vec::new()),
                    no_readers: AtomicBool::new(true),
                    rotational: true,
                    overlapped: None,
                    id: None,
                    len: std::sync::OnceLock::new(),
                },
            ) as usize
        };
        let (a, b) = (open(), open());
        (a.min(b), a.max(b))
    }

    fn release_test_file(file: usize) {
        release(file as *mut Instance<File>);
    }

    fn queued_read(seq: u64, request: Request, stamp: Stamp, rotational: bool) -> QueuedRead {
        QueuedRead {
            seq,
            request: QueuedRequest::new(request),
            queued: stamp,
            into: None,
            merged: None,
            rotational,
        }
    }

    #[test]
    fn hdd_elevator_sort_orders_reads_per_status_segment_and_skips_overlaps() {
        let mut lane = Lane::new(0, 32);
        let stamp = Stamp::now();
        let (lo, hi) = hdd_test_files();
        // Segment 0: before status fence seq = 10 -> reordered by (file, offset).
        lane.reads.push_back(queued_read(
            1,
            file_req_with_dest(hi, 800, 64, 0x10_0000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            2,
            file_req_with_dest(lo, 900, 64, 0x10_1000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            3,
            file_req_with_dest(lo, 100, 64, 0x10_2000 as *mut u8),
            stamp,
            true,
        ));

        let mut arr_raw = std::ptr::null_mut();
        assert_eq!(
            create_status_array(std::ptr::null(), 1, std::ptr::null(), std::ptr::null(), &mut arr_raw),
            S_OK
        );
        let arr: Array = arr_raw.cast();
        lane.statuses.push_back((10, Status { array: arr, index: 0, submitted: stamp }));

        // Segment 1: overlapping destination [0x20_0000..0x20_0040) vs [0x20_0020..0x20_0060)
        // must stay in strict FIFO order.
        lane.reads.push_back(queued_read(
            11,
            file_req_with_dest(lo, 5000, 64, 0x20_0000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            12,
            file_req_with_dest(lo, 1000, 64, 0x20_0020 as *mut u8),
            stamp,
            true,
        ));

        sort_and_merge_hdd_batches(&mut lane);

        let seqs: Vec<u64> = lane.reads.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, vec![3, 2, 1, 11, 12]);
        assert!(lane.reads[0].merged.is_some());
        assert!(Arc::ptr_eq(
            lane.reads[0].merged.as_ref().unwrap(),
            lane.reads[1].merged.as_ref().unwrap()
        ));
        assert!(lane.reads[2].merged.is_none());
        assert!(lane.reads[3].merged.is_none());
        assert!(lane.reads[4].merged.is_none());
        drop(lane);
        release_test_file(lo);
        release_test_file(hi);
    }

    #[test]
    fn hdd_merge_boundaries_and_fallback_work() {
        let mut lane = Lane::new(0, 16);
        let stamp = Stamp::now();
        let (lo, hi) = hdd_test_files();
        // Gap <= 256 KiB merges; gap > 256 KiB splits; single oversized span (> 8 MiB) splits.
        lane.reads.push_back(queued_read(
            0,
            file_req_with_dest(lo, 0, 1024, 0x10_0000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            1,
            file_req_with_dest(lo, 1024 + HDD_MERGE_GAP_BYTES, 1024, 0x20_0000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            2,
            file_req_with_dest(
                lo,
                1024 + HDD_MERGE_GAP_BYTES + 1024 + HDD_MERGE_GAP_BYTES + 1,
                1024,
                0x30_0000 as *mut u8,
            ),
            stamp,
            true,
        ));
        // Span cap check: 5 MiB + 4 MiB exceeds HDD_MERGE_MAX_SPAN (8 MiB).
        lane.reads.push_back(queued_read(
            3,
            file_req_with_dest(hi, 0, 5 << 20, 0x100_0000 as *mut u8),
            stamp,
            true,
        ));
        lane.reads.push_back(queued_read(
            4,
            file_req_with_dest(hi, 5 << 20, 4 << 20, 0x200_0000 as *mut u8),
            stamp,
            true,
        ));

        sort_and_merge_hdd_batches(&mut lane);
        assert!(lane.reads[0].merged.is_some());
        assert!(Arc::ptr_eq(
            lane.reads[0].merged.as_ref().unwrap(),
            lane.reads[1].merged.as_ref().unwrap()
        ));
        assert!(lane.reads[2].merged.is_none(), "gap > 256 KiB must split batch");
        assert!(lane.reads[3].merged.is_none(), "span > 8 MiB must not coalesce");
        assert!(lane.reads[4].merged.is_none());
        drop(lane);
        release_test_file(lo);
        release_test_file(hi);


        // MergedRead slice extraction + bad slice error fallback check using a real temp file.
        let dir = std::env::temp_dir().join(format!("larp_dstorage_hdd_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("blob.bin");
        let payload: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        std::fs::write(&path, &payload).unwrap();
        let opened = std::fs::File::open(&path).unwrap();
        let file_obj = Instance::create(
            Object::new("dstorage file", &FILE_VTABLE),
            File {
                file: opened,
                readers: Mutex::new(Vec::new()),
                no_readers: AtomicBool::new(true),
                rotational: true,
                overlapped: None,
                id: None,
                len: std::sync::OnceLock::new(),
            },
        );
        let merged = MergedRead::new(file_obj as usize, 100, 1500);
        let a = merged.slice(100, 64, false).expect("leading slice");
        let b = merged.slice(1000, 128, false).expect("trailing slice");
        assert_eq!(a, &payload[100..164]);
        assert_eq!(b, &payload[1000..1128]);
        assert!(merged.slice(50, 64, false).is_err(), "out-of-range slice must error");

        release(file_obj.cast::<Instance<File>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hdd_urgent_priority_favors_high_priority_and_caps_starvation() {
        let mut lanes = test_lanes(64 << 20);
        // Normal's class clock starts far enough ahead that high would keep
        // winning on virtual time alone; only the streak cap lets normal in.
        lanes.clock = [0, 10_000, 0, 0];
        lanes.lanes.insert(1, Lane::new(1, 32)); // class 2 (urgent / high, COST = 10)
        lanes.lanes.insert(2, Lane::new(0, 32)); // class 1 (normal, COST = 100)

        let stamp = Stamp::now();
        for seq in 0..8 {
            lanes.lanes.get_mut(&1).unwrap().reads.push_back(queued_read(
                seq,
                test_req(64, 0),
                stamp,
                true,
            ));
        }
        lanes.lanes.get_mut(&2).unwrap().reads.push_back(queued_read(
            8,
            test_req(64, 0),
            stamp,
            true,
        ));

        let mut picked = Vec::new();
        for _ in 0..7 {
            let job = lanes.start().expect("lane available");
            picked.push(job.lane);
            lanes.finish(&job, Ok(()));
        }
        assert_eq!(
            picked,
            vec![1; HDD_URGENT_STREAK_MAX as usize]
                .into_iter()
                .chain(std::iter::once(2))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn mixed_volume_isolation_preserves_ssd_policy_in_both_open_orders() {
        let dir = std::env::temp_dir().join(format!(
            "larp_dstorage_mixed_vol_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let ssd_path = dir.join("ssd_archive.bin");
        let hdd_path = dir.join("hdd_archive.bin");
        std::fs::write(&ssd_path, [1u8; 4096]).unwrap();
        std::fs::write(&hdd_path, [2u8; 4096]).unwrap();

        let probe_volume = |vol: &str| match vol {
            r"\\.\C:" => Some(false),
            r"\\.\F:" => Some(true),
            _ => None,
        };

        let open_classified = |real_path: &std::path::Path, virtual_final_path: &str| {
            let file = std::fs::File::open(real_path).unwrap();
            let rotational = classify_path_rotational(Some(virtual_final_path), HddPolicy::Auto, probe_volume);
            let overlapped = rotational
                .then(|| open_overlapped_file(real_path.to_str().unwrap()))
                .flatten();
            Instance::create(
                Object::new("dstorage file", &FILE_VTABLE),
                File {
                    file,
                    readers: Mutex::new(Vec::new()),
                    no_readers: AtomicBool::new(true),
                    rotational,
                    overlapped,
                    id: None,
                    len: std::sync::OnceLock::new(),
                },
            )
        };

        for hdd_first in [false, true] {
            let (ssd_obj, hdd_obj) = if hdd_first {
                let h = open_classified(&hdd_path, r"\\?\F:\data\hdd_archive.bin");
                let s = open_classified(&ssd_path, r"\\?\C:\data\ssd_archive.bin");
                (s, h)
            } else {
                let s = open_classified(&ssd_path, r"\\?\C:\data\ssd_archive.bin");
                let h = open_classified(&hdd_path, r"\\?\F:\data\hdd_archive.bin");
                (s, h)
            };

            // SAFETY: both instances were created above and stay alive until released below.
            unsafe {
                let ssd_state = &(*ssd_obj.cast::<Instance<File>>()).state;
                let hdd_state = &(*hdd_obj.cast::<Instance<File>>()).state;
                assert!(!ssd_state.rotational, "SSD file must stay non-rotational (hdd_first={hdd_first})");
                assert!(ssd_state.overlapped.is_none(), "SSD file must not open an overlapped handle");
                assert!(hdd_state.rotational, "HDD file must be classified rotational (hdd_first={hdd_first})");
                assert!(hdd_state.overlapped.is_some(), "HDD file must open an overlapped handle");
            }

            // 1. Mixed queue batch: SSD reads keep exact FIFO order and `merged = None`,
            //    while HDD reads are C-SCAN sorted and coalesced.
            let mut lanes = test_lanes(STAGING);
            lanes.lanes.insert(1, Lane::new(0, 32));
            {
                let lane = lanes.lanes.get_mut(&1).unwrap();
                lane.unsubmitted.push(Command::Read(
                    QueuedRequest::new(file_req_with_dest(ssd_obj as usize, 900, 64, 0x10_0000 as *mut u8)),
                    None,
                ));
                lane.unsubmitted.push(Command::Read(
                    QueuedRequest::new(file_req_with_dest(hdd_obj as usize, 800, 64, 0x10_1000 as *mut u8)),
                    None,
                ));
                lane.unsubmitted.push(Command::Read(
                    QueuedRequest::new(file_req_with_dest(ssd_obj as usize, 100, 64, 0x10_2000 as *mut u8)),
                    None,
                ));
                lane.unsubmitted.push(Command::Read(
                    QueuedRequest::new(file_req_with_dest(hdd_obj as usize, 200, 64, 0x10_3000 as *mut u8)),
                    None,
                ));
            }
            lanes.submit(1);
            let lane = &lanes.lanes[&1];
            let seqs: Vec<u64> = lane.reads.iter().map(|r| r.seq).collect();
            // SSD reads stay at indices 0 (seq 0, off 900) and 2 (seq 2, off 100);
            // HDD reads swap into ascending offset order at indices 1 (seq 3, off 200) and 3 (seq 1, off 800).
            assert_eq!(seqs, vec![0, 3, 2, 1]);
            assert!(!lane.reads[0].rotational && lane.reads[0].merged.is_none());
            assert!(!lane.reads[2].rotational && lane.reads[2].merged.is_none());
            assert!(lane.reads[1].rotational && lane.reads[1].merged.is_some());
            assert!(lane.reads[3].rotational && lane.reads[3].merged.is_some());
            assert!(Arc::ptr_eq(
                lane.reads[1].merged.as_ref().unwrap(),
                lane.reads[3].merged.as_ref().unwrap()
            ));

            // 2. Per-request staging policy: base staging = 32 MiB, hold 10 MiB in flight.
            //    A 30 MiB SSD read (10 + 30 > 32 MiB) must be refused, while a 30 MiB HDD
            //    read (10 + 30 <= 64 MiB) is allowed under the HDD staging ceiling.
            let mut staging_lanes = test_lanes(STAGING);
            staging_lanes.lanes.insert(1, Lane::new(0, 16));
            staging_lanes.lanes.insert(2, Lane::new(0, 16));
            staging_lanes.staged = 10 << 20;

            staging_lanes.lanes.get_mut(&1).unwrap().unsubmitted.push(Command::Read(
                QueuedRequest::new(file_req_with_dest(ssd_obj as usize, 0, 30 << 20, 0x20_0000 as *mut u8)),
                None,
            ));
            staging_lanes.submit(1);
            assert!(
                staging_lanes.start().is_none(),
                "SSD read exceeding 32 MiB base staging must not inherit 64 MiB HDD ceiling"
            );
            assert!(staging_lanes.starved);

            staging_lanes.lanes.get_mut(&2).unwrap().unsubmitted.push(Command::Read(
                QueuedRequest::new(file_req_with_dest(hdd_obj as usize, 0, 30 << 20, 0x500_0000 as *mut u8)),
                None,
            ));
            staging_lanes.submit(2);
            let hdd_job = staging_lanes
                .start()
                .expect("HDD read within 64 MiB rotational staging ceiling should start");
            assert_eq!(hdd_job.lane, 2);
            staging_lanes.finish(&hdd_job, Ok(()));

            release(ssd_obj.cast::<Instance<File>>());
            release(hdd_obj.cast::<Instance<File>>());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ncq_backlog_pops_urgent_jobs_first_and_orders_offsets_ascending() {
        let mut q = VecDeque::from([
            (1isize, 500u64, false),
            (1isize, 100u64, false),
            (1isize, 900u64, true),
            (1isize, 300u64, false),
            (2isize, 50u64, false),
        ]);
        let mut last = Some((1isize, 200u64));
        let mut order = Vec::new();
        while let Some(idx) = ncq_pick_index(&q, last, |&x| x) {
            let item = q.remove(idx).unwrap();
            last = Some((item.0, item.1 + 10));
            order.push(item);
        }
        // Urgent job pops first (updating `last` to file 1 @ 910), then normal reads
        // wrap ascending: file 1 @ 100 -> 300 -> 500 -> file 2 @ 50.
        assert_eq!(
            order,
            vec![
                (1, 900, true),
                (1, 100, false),
                (1, 300, false),
                (1, 500, false),
                (2, 50, false),
            ]
        );
    }

    #[test]
    fn ncq_overlapped_read_roundtrips_real_file_and_handles_eof() {
        let dir = std::env::temp_dir().join(format!(
            "larp_dstorage_ncq_io_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ncq_fixture.bin");
        let payload: Vec<u8> = (0usize..(512 << 10))
            .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();

        let sync_file = std::fs::File::open(&path).unwrap();
        let ov_file = open_overlapped_file(path.to_str().unwrap())
            .expect("overlapped file handle must open for real test fixture");

        // Concurrent out-of-order overlapped reads with mixed urgent/non-urgent flags.
        let jobs = [
            (384usize << 10, 64usize << 10, false),
            (4096, 32 << 10, true),
            (256 << 10, 48 << 10, false),
            (64 << 10, 16 << 10, true),
            (192 << 10, 24 << 10, false),
            (512, 8192, true),
        ];
        std::thread::scope(|s| {
            for &(offset, len, urgent) in &jobs {
                let sync_ref = &sync_file;
                let ov_ref = &ov_file;
                let expected = &payload[offset..offset + len];
                s.spawn(move || {
                    let mut buf = vec![0u8; len];
                    read_raw_range(sync_ref, Some(ov_ref), true, offset as u64, &mut buf, urgent)
                        .expect("overlapped NCQ read must succeed");
                    assert_eq!(buf, expected, "mismatch at offset={offset} len={len}");
                });
            }
        });

        // MergedRead backed by a real overlapped File instance.
        let file_obj = Instance::create(
            Object::new("dstorage file", &FILE_VTABLE),
            File {
                file: std::fs::File::open(&path).unwrap(),
                readers: Mutex::new(Vec::new()),
                no_readers: AtomicBool::new(true),
                rotational: true,
                overlapped: Some(
                    open_overlapped_file(path.to_str().unwrap())
                        .expect("second overlapped handle must open"),
                ),
                id: None,
                len: std::sync::OnceLock::new(),
            },
        );
        let merged = MergedRead::new(file_obj as usize, 1024, 96 << 10);
        let slice_a = merged.slice(1024, 4096, true).expect("leading merged slice");
        let slice_b = merged
            .slice((1024 + (64 << 10)) as u64, 8192, false)
            .expect("trailing merged slice");
        assert_eq!(slice_a, &payload[1024..1024 + 4096]);
        assert_eq!(slice_b, &payload[(1024 + (64 << 10))..(1024 + (64 << 10) + 8192)]);

        // Out-of-bounds read past EOF must return END_OF_FILE via the overlapped path.
        let mut eof_buf = [0u8; 64];
        assert_eq!(
            read_raw_range(
                &sync_file,
                Some(&ov_file),
                true,
                (payload.len() + 64) as u64,
                &mut eof_buf,
                false,
            ),
            Err(END_OF_FILE)
        );

        // Non-rotational read uses sync path directly without overlapped handle.
        let mut non_rot_buf = vec![0u8; 4096];
        read_raw_range(&sync_file, None, false, 1234, &mut non_rot_buf, false)
            .expect("non-rotational sync read must succeed");
        assert_eq!(non_rot_buf, payload[1234..1234 + 4096]);

        release(file_obj.cast::<Instance<File>>());
        drop(ov_file);
        drop(sync_file);
        let _ = std::fs::remove_dir_all(&dir);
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
            execute(request, Some(&Destination::Title), None, false)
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
            hdd_urgent_streak: 0,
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
