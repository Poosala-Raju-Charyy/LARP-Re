use std::cell::RefCell;
use std::fs;

use windows::Win32::Foundation::{E_ABORT, E_INVALIDARG};

use super::*;

const PSO: &str = "0123456789abcdef0123456789abcdef";
const A: WindowsIdentity = WindowsIdentity {
    adapter: [0xA1; 32],
    driver: 10,
    pix: false,
};
const BLOB_A: &[u8] = b"driver blob made by A";
const BLOB_B: &[u8] = b"driver blob made by B";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // The clock alone is not enough: tests that start on other threads
        // in the same tick got one folder, and the first to end deleted it
        // under the others (a blob read back as compiled). The count makes
        // each name this process's own.
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("larp-pso-test-{}-{nonce}-{seq}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Tests run on many threads, and each `Scratch` has to be its own: two
/// tests that start in the same clock tick must not share (and then delete)
/// one folder.
#[test]
fn scratch_folders_made_at_once_on_many_threads_are_all_different() {
    const THREADS: usize = 16;
    for _ in 0..50 {
        let start = std::sync::Barrier::new(THREADS);
        let paths: Vec<PathBuf> = std::thread::scope(|s| {
            let made: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        let scratch = Scratch::new();
                        let path = scratch.0.clone();
                        std::mem::forget(scratch);
                        path
                    })
                })
                .collect();
            made.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        for path in &unique {
            let _ = fs::remove_dir_all(path);
        }
        assert_eq!(unique.len(), paths.len(), "two scratch folders got one name");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call<T> {
    Accepted(T),
    Rejected(T),
    Compiled,
}

#[derive(Default)]
struct Driver(RefCell<Vec<Call<Vec<u8>>>>);

impl Driver {
    fn request(&self, store: &Store, own: &[u8], warmup: bool) -> bool {
        let (result, skipped) = unless_on_disk(warmup, || {
            pipeline_in(
                Some(store),
                PSO,
                "graphics",
                |cached| {
                    let mut calls = self.0.borrow_mut();
                    match cached {
                        Some(cached) if cached == own => {
                            calls.push(Call::Accepted(cached.to_vec()))
                        }
                        Some(cached) => {
                            calls.push(Call::Rejected(cached.to_vec()));
                            return Err(E_INVALIDARG.into());
                        }
                        None => calls.push(Call::Compiled),
                    }
                    Ok(Arc::<[u8]>::from(own))
                },
                |pso| Ok(pso.clone()),
            )
        });
        if skipped {
            assert_eq!(result.unwrap_err().code(), E_ABORT);
        } else {
            assert_eq!(&*result.unwrap(), own);
        }
        skipped
    }

    fn assert_calls(&self, expected: &[Call<&[u8]>]) {
        let calls = self.0.take();
        let actual: Vec<_> = calls
            .iter()
            .map(|call| match call {
                Call::Accepted(blob) => Call::Accepted(blob.as_slice()),
                Call::Rejected(blob) => Call::Rejected(blob.as_slice()),
                Call::Compiled => Call::Compiled,
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

/// The in-process retention cap tests give their stores: the default's,
/// whatever `LARP_PIPELINE_BLOBS_MEMORY_MB` says in the environment.
const CAP: u64 = RETAINED_MB_DEFAULT << 20;

fn disk(root: &Path, identity: WindowsIdentity) -> Store {
    Store::new(root, Scope::NativeWindows(Some(identity)), CAP)
}

fn entry(store: &Store) -> PathBuf {
    path_of(store.entries.as_deref().unwrap(), PSO)
}

/// How long the writer may take to finish a store's entries before the
/// test calls it hung. Only a guard against a hang: the writer is one
/// thread below normal priority behind every test's entries, which a
/// loaded runner has taken more than 5 s to reach, so no test asserts how
/// soon an entry is written.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Waits until the writer has finished with every entry `store` gave it
/// (it takes each off `store.pending` once written, or once its write
/// failed), then asserts that the entry on disk is `blob`.
fn await_pending_empty(store: &Store) {
    let began = Instant::now();
    while !store.pending.lock().unwrap().is_empty() {
        assert!(
            began.elapsed() < HANG_GUARD,
            "the writer still had pending entries after {HANG_GUARD:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn await_persistence(store: &Store, blob: &[u8]) {
    let path = entry(store);
    await_pending_empty(store);
    let bytes = [header(blob).as_slice(), blob].concat();
    assert!(
        fs::read(&path).is_ok_and(|actual| actual == bytes),
        "entry did not reach disk: {path:?}"
    );
}

#[test]
fn resident_warmup_materializes_a_graphics_blob_that_default_warmup_skips() {
    use super::super::make::Pending;

    let scratch = Scratch::new();
    let driver = Driver::default();
    let first_run = disk(&scratch.0, A);
    assert!(!driver.request(&first_run, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&first_run, BLOB_A);
    drop(first_run);

    let store = disk(&scratch.0, A);
    let default = Pending::new(Vec::new(), None);
    assert!(driver.request(&store, BLOB_A, default.needs_blob_only(false)));
    driver.assert_calls(&[]);
    assert!(default.release_if_unasked(false));

    let resident = Pending::new(Vec::new(), None);
    assert!(!driver.request(&store, BLOB_A, resident.needs_blob_only(true)));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert!(!resident.release_if_unasked(true));
}

fn a_b_a(identity_b: WindowsIdentity) {
    let scratch = Scratch::new();
    let driver = Driver::default();

    let a = disk(&scratch.0, A);
    assert!(
        !driver.request(&a, BLOB_A, true),
        "A's initial warmup must miss"
    );
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let b = disk(&scratch.0, identity_b);
    assert!(
        !b.on_disk(PSO),
        "A's on-disk blob must not be a warmup hit for B"
    );
    assert!(!driver.request(&b, BLOB_B, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&b, BLOB_B);
    drop(b);

    // Reopen with empty in-memory queues. Both entries must survive on disk.
    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    for (store, blob) in [(&a, BLOB_A), (&b, BLOB_B)] {
        assert!(
            driver.request(store, blob, true),
            "warmup must find this configuration's file"
        );
        driver.assert_calls(&[]);
        assert!(!driver.request(store, blob, false));
        driver.assert_calls(&[Call::Accepted(blob)]);
    }
}

#[test]
fn adapter_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity {
        adapter: [0xB2; 32],
        ..A
    });
}

#[test]
fn driver_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { driver: 20, ..A });
}

#[test]
fn pix_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { pix: true, ..A });
}

#[test]
fn legacy_windows_blobs_are_ignored_and_incomplete_identity_reuses_only_memory() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let legacy_blobs = [
        ("blobs", b"legacy default blob".as_slice()),
        ("blobs-pix", b"legacy PIX blob".as_slice()),
    ];
    for (folder, blob) in legacy_blobs {
        write(&scratch.0.join(folder), PSO, blob, false);
    }

    let memory = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(memory.entries.is_none());
    assert!(!driver.request(&memory, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(driver.request(&memory, BLOB_A, true));
    assert!(!driver.request(&memory, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    drop(memory);

    let next_process = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(!next_process.on_disk(PSO));
    assert_eq!(
        fs::read_dir(&scratch.0).unwrap().count(),
        legacy_blobs.len()
    );
    assert!(!driver.request(&next_process, BLOB_B, false));
    driver.assert_calls(&[Call::Compiled]);

    for pix in [false, true] {
        let store = disk(&scratch.0, WindowsIdentity { pix, ..A });
        assert!(!driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, BLOB_A);
    }
    for (folder, blob) in legacy_blobs {
        assert_eq!(
            fs::read(path_of(&scratch.0.join(folder), PSO)).unwrap(),
            [header(blob).as_slice(), blob].concat()
        );
    }
}

#[test]
fn creation_failure_preserves_healthy_errors_and_recognizes_confirmed_removal() {
    use windows::Win32::Foundation::E_FAIL;

    let healthy = creation_failure(E_INVALIDARG.into(), || Ok(()));
    assert_eq!(healthy.code(), E_INVALIDARG);
    assert!(!device_lost(healthy.code()));

    let hung = creation_failure(E_FAIL.into(), || Err(DXGI_ERROR_DEVICE_HUNG.into()));
    assert_eq!(hung.code(), DXGI_ERROR_DEVICE_HUNG);

    let generic = creation_failure(E_INVALIDARG.into(), || Err(E_FAIL.into()));
    assert_eq!(generic.code(), E_INVALIDARG);
    assert!(!device_lost(generic.code()));

    let removed = creation_failure(DXGI_ERROR_DEVICE_REMOVED.into(), || {
        panic!("explicit device removal needs no follow-up query")
    });
    assert_eq!(removed.code(), DXGI_ERROR_DEVICE_REMOVED);
}

#[test]
fn device_loss_does_not_retry_a_cached_pso() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    write(store.entries.as_deref().unwrap(), PSO, BLOB_A, false);
    let bytes = fs::read(entry(&store)).unwrap();
    for code in [
        DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_DEVICE_HUNG,
        DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    ] {
        let calls = RefCell::new(Vec::new());
        let result = pipeline_in(
            Some(&store),
            PSO,
            "graphics",
            |cached| -> windows::core::Result<()> {
                calls.borrow_mut().push(cached.is_some());
                Err(code.into())
            },
            |_| panic!("a failed PSO has no blob to persist"),
        );
        assert_eq!(result.unwrap_err().code(), code);
        assert_eq!(fs::read(entry(&store)).unwrap(), bytes);
        assert_eq!(calls.into_inner(), [true], "cached vs fresh attempts for {code:?}");
    }
}

pub(in crate::pipeline) fn reset_after_cached_creation() -> windows::core::Result<()> {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    write(store.entries.as_deref().unwrap(), PSO, BLOB_A, false);
    let bytes = fs::read(entry(&store)).unwrap();
    let result = pipeline_in(
        Some(&store),
        PSO,
        "graphics",
        |cached| -> windows::core::Result<()> {
            assert_eq!(cached, Some(BLOB_A), "must not retry on the reset device");
            Err(creation_failure(E_INVALIDARG.into(), || Err(DXGI_ERROR_DEVICE_RESET.into())))
        },
        |_| panic!("a failed PSO has no blob to persist"),
    );
    assert_eq!(fs::read(entry(&store)).unwrap(), bytes);
    result
}

#[test]
fn cached_oom_on_a_healthy_device_retries_without_the_blob() {
    use windows::Win32::Foundation::E_OUTOFMEMORY;

    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    write(store.entries.as_deref().unwrap(), PSO, BLOB_A, false);
    let calls = RefCell::new(Vec::new());
    let result = pipeline_in(
        Some(&store),
        PSO,
        "graphics",
        |cached| {
            calls.borrow_mut().push(cached.is_some());
            if cached.is_some() {
                return Err(creation_failure(E_OUTOFMEMORY.into(), || Ok(())));
            }
            Ok(7)
        },
        |_| Ok(Arc::from(BLOB_B)),
    );
    assert_eq!(calls.into_inner(), [true, false]);
    assert_eq!(result.unwrap(), 7);
    await_persistence(&store, BLOB_B);
}

#[test]
fn corrupt_or_refused_blob_is_repaired_once_and_other_scope_stays_warm() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let identity_b = WindowsIdentity { driver: 20, ..A };
    for (identity, blob) in [(A, BLOB_A), (identity_b, BLOB_B)] {
        let store = disk(&scratch.0, identity);
        driver.request(&store, blob, false);
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, blob);
    }

    let a = disk(&scratch.0, A);
    let path = entry(&a);
    let mut broken = fs::read(&path).unwrap();
    broken[HEADER] ^= 1;
    fs::write(&path, broken).unwrap();
    assert!(
        a.on_disk(PSO),
        "prewarm stat still sees a file of the expected size"
    );
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Compiled]); // The failed checksum stopped the driver call.
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);

    let incompatible = b"intact blob the test driver will reject";
    write(a.entries.as_deref().unwrap(), PSO, incompatible, true);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Rejected(incompatible), Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    driver.request(&a, BLOB_A, false);
    driver.request(&b, BLOB_B, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A), Call::Accepted(BLOB_B)]);
}

#[test]
fn wine_preserves_existing_blob_paths_and_reads() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let build = "0123456789abcdef";
    for (pix, vkd3d, folder) in [
        (false, None, "blobs"),
        (false, Some(build), "blobs-0123456789abcdef"),
        (true, Some(build), "blobs-pix"),
    ] {
        let legacy = scratch.0.join(folder);
        write(&legacy, PSO, BLOB_A, false);
        let store = Store::new(&scratch.0, Scope::Wine { pix, vkd3d }, CAP);
        assert_eq!(store.entries.as_deref(), Some(legacy.as_path()));
        assert!(driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[]);
        driver.request(&store, BLOB_A, false);
        driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    }
}

fn retained_names(retained: &Retained) -> Vec<&str> {
    retained.order.iter().map(|(name, _)| name.as_str()).collect()
}

/// The ledger matches the map: the same names, and bytes the sum of both.
fn assert_ledger(map: &HashMap<String, Arc<[u8]>>, retained: &Retained) {
    let mut names = retained_names(retained);
    names.sort_unstable();
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(names, keys);
    let ledger: u64 = retained.order.iter().map(|(_, len)| *len as u64).sum();
    let held: u64 = map.values().map(|blob| blob.len() as u64).sum();
    assert_eq!(retained.bytes, ledger);
    assert_eq!(retained.bytes, held);
}

fn blob(len: usize) -> Arc<[u8]> {
    vec![0xAB; len].into()
}

#[test]
fn retained_blobs_evict_oldest_first_within_the_cap() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "b"]);
    assert_eq!(retained.bytes, 8);
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["b", "c"]);
    assert!(!map.contains_key("a"));
    assert_ledger(&map, &retained);
    // Exactly at the cap stays.
    retain(&mut map, &mut retained, "d", blob(2), 10);
    assert_eq!(retained_names(&retained), ["b", "c", "d"]);
    assert_eq!(retained.bytes, 10);
    // One that needs two evicted.
    retain(&mut map, &mut retained, "e", blob(7), 10);
    assert_eq!(retained_names(&retained), ["d", "e"]);
    assert_eq!(retained.bytes, 9);
    assert_ledger(&map, &retained);
}

#[test]
fn a_retained_blob_replaced_is_counted_once_and_as_the_newest() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    let replacement = blob(3);
    retain(&mut map, &mut retained, "a", replacement.clone(), 10);
    assert_eq!(retained_names(&retained), ["b", "a"]);
    assert_eq!(retained.bytes, 7);
    assert!(Arc::ptr_eq(&map["a"], &replacement));
    assert_ledger(&map, &retained);
    // The oldest is now "b", not the replaced "a".
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_ledger(&map, &retained);
    // The same name again and again never drifts.
    for len in [1, 5, 2, 6] {
        retain(&mut map, &mut retained, "c", blob(len), 10);
        assert_ledger(&map, &retained);
    }
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_eq!(retained.bytes, 9);
}

#[test]
fn a_blob_over_the_cap_is_not_retained_and_drops_the_one_it_replaces() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "big", blob(11), 10);
    assert_eq!(retained_names(&retained), ["a"]);
    assert!(!map.contains_key("big"));
    // A refused blob's replacement too large: the refused one goes as well.
    retain(&mut map, &mut retained, "a", blob(11), 10);
    assert!(map.is_empty());
    assert_eq!(retained.bytes, 0);
    assert_ledger(&map, &retained);
}

#[test]
fn a_cap_of_zero_retains_nothing() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 0);
    retain(&mut map, &mut retained, "empty", blob(0), 0);
    assert!(map.is_empty());
    assert!(retained.order.is_empty());
    assert_eq!(retained.bytes, 0);
}

/// The cap a store is given is the one it keeps to, whatever the
/// environment says (`retained_cap_now` is read only for the run's store):
/// with 0, a store without a folder reuses nothing, and with room, the same
/// store reuses its blob.
#[test]
fn a_process_store_keeps_to_the_cap_it_is_given() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let none = Store::new(&scratch.0, Scope::NativeWindows(None), 0);
    assert!(none.entries.is_none());
    for _ in 0..2 {
        assert!(!driver.request(&none, BLOB_A, true), "nothing retained to pass over for");
        driver.assert_calls(&[Call::Compiled]);
        assert!(!none.on_disk(PSO));
    }
    assert!(none.pending.lock().unwrap().is_empty());

    let room = Store::new(&scratch.0, Scope::NativeWindows(None), BLOB_A.len() as u64);
    assert!(!driver.request(&room, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(room.on_disk(PSO));
    assert!(driver.request(&room, BLOB_A, true), "retained: passed over");
    assert!(!driver.request(&room, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
}

#[test]
fn retained_cap_reads_megabytes_with_a_default() {
    assert_eq!(retained_cap(None), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some("not a number")), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some(" 16 ")), 16 << 20);
    assert_eq!(retained_cap(Some("0")), 0);
    assert_eq!(retained_cap(Some(&u64::MAX.to_string())), u64::MAX);
    // Past `u64` megabytes: saturates to `u64::MAX` like the valid huge
    // value above (effectively unbounded), not the default a failed
    // `u64` parse gave.
    let over_u64_mb = (u128::from(u64::MAX) + 1).to_string();
    assert_eq!(retained_cap(Some(&over_u64_mb)), u64::MAX);
    // Past `u128::MAX`: still a positive overflow, so it saturates to
    // `u64::MAX` bytes instead of reading as the default (`u128::MAX + 1`).
    assert_eq!(retained_cap(Some(&u128::MAX.to_string())), u64::MAX);
    assert_eq!(
        retained_cap(Some("340282366920938463463374607431768211456")),
        u64::MAX
    );
    assert_eq!(retained_cap(Some("-1")), RETAINED_MB_DEFAULT << 20);
}

#[test]
fn pipeline_blobs_switch_turns_off_only_on_zero_or_off() {
    assert!(blobs_switch(None));
    assert!(blobs_switch(Some("1")));
    assert!(blobs_switch(Some("")));
    assert!(!blobs_switch(Some("0")));
    assert!(!blobs_switch(Some(" 0 ")));
    assert!(!blobs_switch(Some("OFF")));
}

#[test]
fn writer_count_bounds() {
    assert_eq!(writer_count(1), 2);
    assert_eq!(writer_count(4), 2);
    assert_eq!(writer_count(8), 2);
    assert_eq!(writer_count(12), 3);
    assert_eq!(writer_count(16), 4);
    assert_eq!(writer_count(32), 4);
}

#[test]
fn parallel_writes_across_buckets_and_same_key_never_corrupt() {
    let scratch = Scratch::new();
    let store = Arc::new(disk(&scratch.0, A));
    let entries_dir = store.entries.as_ref().unwrap().clone();
    let entries: Vec<(String, Vec<u8>)> = (0u8..64)
        .map(|i| {
            let name = format!(
                "{i:02x}{:030x}",
                (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            );
            let blob = vec![i.wrapping_mul(31).wrapping_add(7); 64 + usize::from(i) * 17];
            (name, blob)
        })
        .collect();
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let store = Arc::clone(&store);
            let entries = &entries;
            scope.spawn(move || {
                for (name, blob) in entries.iter().skip(worker % 2) {
                    keep(&store, name, Arc::from(blob.as_slice()), false);
                }
            });
        }
    });
    // Wait until every sharded duplicate write for `store` has finished `write` + `forget`
    // before reading files, scanning for `.tmp`, and dropping `Scratch`.
    await_pending_empty(&store);
    for (name, blob) in &entries {
        let path = path_of(&entries_dir, name);
        let expected = [header(blob).as_slice(), blob.as_slice()].concat();
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
    for entry in fs::read_dir(&entries_dir).unwrap() {
        let bucket = entry.unwrap().path();
        if bucket.is_dir() {
            for file in fs::read_dir(&bucket).unwrap() {
                let p = file.unwrap().path();
                assert_ne!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("tmp"),
                    "leftover temp file in bucket: {p:?}"
                );
            }
        }
    }
}

#[test]
fn raw_blob_bytes_handles_null_empty_oversize_and_valid_slices() {
    let payload = b"vkd3d-cached-pso";
    // SAFETY: null, zero and oversize inputs return `&[]` without dereferencing `ptr`; the
    // last call reads `payload`, a static of `payload.len()` bytes.
    unsafe {
        assert!(raw_blob_bytes(std::ptr::null(), 0).is_empty());
        assert!(raw_blob_bytes(std::ptr::null(), 64).is_empty());
        assert!(raw_blob_bytes(payload.as_ptr(), 0).is_empty());
        assert!(raw_blob_bytes(payload.as_ptr(), usize::MAX).is_empty());
        // The first length over the bound: the bound is `isize::MAX`, not anything above it.
        assert!(raw_blob_bytes(payload.as_ptr(), isize::MAX as usize + 1).is_empty());
        assert_eq!(raw_blob_bytes(payload.as_ptr(), payload.len()), payload);
    }
}

#[test]
fn dir_cache_recovers_after_external_bucket_removal() {
    let scratch = Scratch::new();
    let root = scratch.0.join("blobs-dir-recovery");
    write(&root, PSO, BLOB_A, false);
    let bucket = path_of(&root, PSO).parent().unwrap().to_path_buf();
    assert!(bucket.is_dir());
    fs::remove_dir_all(&bucket).unwrap();
    assert!(!bucket.exists());

    write(&root, PSO, BLOB_B, true);
    assert_eq!(
        fs::read(path_of(&root, PSO)).unwrap(),
        [header(BLOB_B).as_slice(), BLOB_B].concat()
    );
}

#[test]
fn key_sharding_is_deterministic_and_in_bounds() {
    for count in 1..=4 {
        let first = shard(PSO, count);
        assert!(first < count);
        assert_eq!(shard(PSO, count), first);
        for i in 0u8..32 {
            let key = format!(
                "{i:02x}{:030x}",
                (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            );
            let idx = shard(&key, count);
            assert!(idx < count);
            assert_eq!(shard(&key, count), idx);
        }
    }
}

#[test]
fn same_key_writes_preserve_fifo_order_and_end_flushes() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let entries_dir = store.entries.as_deref().unwrap();
    let blob_a = vec![0x41u8; 64 * 1024];
    let expected_b = [header(BLOB_B).as_slice(), BLOB_B].concat();
    let mut keys = vec![PSO.to_owned()];
    for i in 0u8..8 {
        keys.push(format!(
            "{i:02x}{:030x}",
            (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ));
    }

    for key in &keys {
        keep(&store, key, Arc::from(blob_a.as_slice()), false);
        keep(&store, key, Arc::from(BLOB_B), true);
    }
    end();
    await_pending_empty(&store);

    for key in &keys {
        assert_eq!(fs::read(path_of(entries_dir, key)).unwrap(), expected_b);
    }
}

#[test]
fn trim_write_buf_caps_retained_capacity_after_large_blob() {
    let mut small = Vec::with_capacity(64 * 1024);
    small.extend_from_slice(BLOB_A);
    let small_cap = small.capacity();
    trim_write_buf(&mut small);
    assert!(small.is_empty());
    assert_eq!(small.capacity(), small_cap);

    let mut buf = Vec::new();
    let large = vec![0x5Au8; (4 << 20) + 1024];
    buf.reserve(HEADER + large.len());
    buf.extend_from_slice(&header(&large));
    buf.extend_from_slice(&large);
    assert!(buf.capacity() > (4 << 20));

    trim_write_buf(&mut buf);
    assert!(buf.is_empty());
    assert!(
        buf.capacity() <= (1 << 20),
        "retained capacity {} exceeded 1 MiB cap",
        buf.capacity()
    );
}

#[test]
fn failed_rename_removes_temp_file() {
    let scratch = Scratch::new();
    let root = scratch.0.join("blobs-failed-rename");
    let target = path_of(&root, PSO);
    fs::create_dir_all(&target).unwrap();

    write(&root, PSO, BLOB_A, true);

    assert!(target.is_dir());
    let bucket = target.parent().unwrap();
    for entry in fs::read_dir(bucket).unwrap() {
        let path = entry.unwrap().path();
        assert_ne!(
            path.extension().and_then(|e| e.to_str()),
            Some("tmp"),
            "leftover temp file after failed write: {path:?}"
        );
    }
}

#[test]
fn prepare_host_skips_vkd3d_app_cache_when_blobs_are_off() {
    assert_eq!(vkd3d_app_cache_config(true, true, false, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, false, "no_descriptor_heap"), None);
    assert_eq!(vkd3d_app_cache_config(false, true, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, false, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, true, ""), Some(APP_CACHE.to_owned()));
    assert_eq!(
        vkd3d_app_cache_config(true, true, true, "no_descriptor_heap"),
        Some(format!("no_descriptor_heap,{APP_CACHE}"))
    );
    assert_eq!(vkd3d_app_cache_config(true, true, true, "no_descriptor_heap,pipeline_library_app_cache"), None);
}

/// The only user of [`in_play`] among the tests, so no other test writes
/// these counters.
#[test]
fn in_play_splits_creations_from_their_blob_and_compiled() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let driver = Driver::default();
    let (before_from_blob, before_compiled) = in_play_counts();

    // No entry yet: compiled without one, its blob kept for the next.
    in_play(|| true, || driver.request(&store, BLOB_A, false));
    // The kept blob: created from it.
    in_play(|| true, || driver.request(&store, BLOB_A, false));
    driver.assert_calls(&[Call::Compiled, Call::Accepted(BLOB_A)]);

    let (from_blob, compiled) = in_play_counts();
    assert_eq!(compiled.n, before_compiled.n + 1);
    assert_eq!(from_blob.n, before_from_blob.n + 1);
    assert!(compiled.total_ms >= before_compiled.total_ms);
    assert!(from_blob.total_ms >= before_from_blob.total_ms);

    // Nobody waited for it: not counted, inside `in_play` or outside.
    in_play(|| false, || driver.request(&store, BLOB_A, false));
    driver.request(&store, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A), Call::Accepted(BLOB_A)]);
    assert_eq!(in_play_counts(), (from_blob, compiled));

    // A title thread started waiting while the creation was under way (a
    // worker in the driver's call): asked after it, so counted.
    let waited = std::cell::Cell::new(false);
    in_play(
        || waited.get(),
        || {
            let made = driver.request(&store, BLOB_A, false);
            waited.set(true);
            made
        },
    );
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    let (after_from_blob, after_compiled) = in_play_counts();
    assert_eq!(after_from_blob.n, from_blob.n + 1);
    assert_eq!(after_compiled.n, compiled.n);
}

#[test]
fn failed_send_transitions_last_queued_write_and_notifies_waiter() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let flush = FlushQueue::new();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    flush.on_wait(move || waiting_tx.send(()).unwrap());

    std::thread::scope(|scope| {
        let flush_ref = &flush;
        let waiter = scope.spawn(move || {
            assert!(
                flush_ref.wait_timeout(HANG_GUARD),
                "the flush waiter timed out instead of being notified"
            );
        });

        keep_with(&store, PSO, Arc::from(BLOB_A), false, &flush, |_job| {
            assert_eq!(flush.len.load(Acquire), 1);
            // Wait until the waiter holds the condvar lock immediately before
            // sleeping; finish must then acquire it and notify without a race.
            waiting_rx.recv().unwrap();
            false
        });

        waiter.join().unwrap();
    });

    assert_eq!(flush.len.load(Acquire), 0);
    assert_eq!(flush.peak.load(Relaxed), 1);
    assert!(!store.on_disk(PSO));
    assert!(
        !store
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(PSO)
    );
}

/// Run with `cargo test -p larp-gpu --lib pipeline::blobs::tests::benchmark_parallel_blob_drain --release -- --ignored --nocapture`.
#[test]
#[ignore = "isolated release benchmark; run alone with --release --ignored --nocapture"]
fn benchmark_parallel_blob_drain() {
    const COUNT: usize = 1024;
    const BLOB_BYTES: usize = 32 * 1024;
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let entries_dir = store.entries.as_ref().unwrap().clone();
    let entries: Vec<(String, Arc<[u8]>)> = (0..COUNT)
        .map(|i| {
            let bucket = (i & 0xff) as u8;
            let name = format!(
                "{bucket:02x}{:030x}",
                (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            );
            let mut payload = vec![0u8; BLOB_BYTES];
            for (j, b) in payload.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(31).wrapping_add(j)) & 0xff) as u8;
            }
            (name, Arc::from(payload))
        })
        .collect();

    let began = Instant::now();
    for (name, blob) in &entries {
        keep(&store, name, Arc::clone(blob), false);
    }
    let enqueue = began.elapsed();
    end();
    let deadline = Instant::now() + HANG_GUARD;
    while queued_writes() > 0 || !store.pending.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "blob drain benchmark timed out with {} queued",
            queued_writes()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let total = began.elapsed();

    for (name, blob) in &entries {
        let path = path_of(&entries_dir, name);
        let expected = [header(blob).as_slice(), blob.as_ref()].concat();
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
    for bucket_entry in fs::read_dir(&entries_dir).unwrap() {
        let bucket = bucket_entry.unwrap().path();
        if bucket.is_dir() {
            for file in fs::read_dir(&bucket).unwrap() {
                let p = file.unwrap().path();
                assert_ne!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("tmp"),
                    "leftover temp file in bucket: {p:?}"
                );
            }
        }
    }

    println!(
        "blob_drain count={COUNT} blob_bytes={BLOB_BYTES} total_bytes={} enqueue_ms={:.3} total_ms={:.3} drain_ms={:.3} queue_peak={}",
        COUNT * BLOB_BYTES,
        enqueue.as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0,
        (total.saturating_sub(enqueue)).as_secs_f64() * 1000.0,
        queue_peak(),
    );
}

/// Pins a blob's name on disk, root signature and static sampler places
/// included: a change renames every cached pipeline, compiled once more.
#[test]
fn a_blob_name_is_its_parts_hashed() {
    let root = b"serialized root signature";
    let places = [
        b"sampler places".as_slice(),
        &3u32.to_le_bytes(),
        &0u32.to_le_bytes(),
    ]
    .concat();
    let places = super::super::samplers::Places::of(places);
    let name = name("compute", root, &places, &[b"dxil"], "state");
    assert_eq!(name, "d614f05c94c4ccf8a59f1f9ebd83b4e8");
}
