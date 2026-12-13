static STAGING_TEST_FILE_ID: AtomicUsize = AtomicUsize::new(0);

fn staging_test_file_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "larp-dstorage-staging-{}-{}",
        std::process::id(),
        STAGING_TEST_FILE_ID.fetch_add(1, Ordering::Relaxed),
    ))
}

fn create_staging_test_file(path: &std::path::Path, size: usize) {
    let file = std::fs::File::create(path).unwrap();
    file.set_len(size as u64).unwrap();
}

fn staging_file_instance(path: &std::path::Path, size: usize) -> *mut Instance<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .unwrap();
    let state = File::new(file, Some(true), None);
    assert_eq!(
        state.len().unwrap(),
        size as u64,
        "cache the original file length"
    );
    Instance::create(Object::new("dstorage file", &FILE_VTABLE), state).cast()
}

fn staging_file_request(
    file: *mut Instance<File>,
    source_size: u32,
    destination_size: u32,
    destination: *mut std::ffi::c_void,
) -> Request {
    Request {
        options: 0,
        destination,
        _page_offset: 0,
        destination_size,
        source: file.cast(),
        offset: 0,
        source_size,
        intermediate_size: 0,
        tag: 0,
        name: std::ptr::null(),
    }
}

fn push_staging_file_read(
    lanes: &mut Lanes,
    file: *mut Instance<File>,
    source_size: u32,
    destination_size: u32,
    destination: *mut std::ffi::c_void,
    into: Option<Destination>,
) {
    let request = staging_file_request(file, source_size, destination_size, destination);
    lanes
        .lanes
        .get_mut(&1)
        .expect("staging test lane")
        .unsubmitted
        .push(Command::Read(QueuedRequest::new(request), into));
}

fn staging_scheduler(lanes: Lanes) -> std::sync::Arc<Scheduler> {
    std::sync::Arc::new(Scheduler {
        lanes: Mutex::new(lanes),
        work: Condvar::new(),
        finished: Condvar::new(),
        workers_started: AtomicUsize::new(1),
    })
}

struct ResumeOnDrop(Option<std::sync::mpsc::Sender<()>>);

impl ResumeOnDrop {
    fn release(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for ResumeOnDrop {
    fn drop(&mut self) {
        self.release();
    }
}

fn staging_file_read_probe() -> (
    std::sync::Arc<dyn Fn(super::staging_probe::Event) + Send + Sync>,
    std::sync::mpsc::Receiver<super::staging_probe::Event>,
    std::sync::mpsc::Sender<()>,
    std::sync::Arc<AtomicUsize>,
) {
    use super::staging_probe::Event;
    use std::sync::mpsc;
    use std::time::Duration;

    let (events_tx, events_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = std::sync::Arc::new(Mutex::new(resume_rx));
    let live_bytes = std::sync::Arc::new(AtomicUsize::new(0));
    let live_for_hook = std::sync::Arc::clone(&live_bytes);
    let hook: std::sync::Arc<dyn Fn(Event) + Send + Sync> =
        std::sync::Arc::new(move |event| match event {
            Event::Allocated(bytes) => {
                live_for_hook.fetch_add(bytes, Ordering::Relaxed);
                let _ = events_tx.send(event);
                resume_rx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(Duration::from_secs(30))
                    .expect("test must release the paused file read");
            }
            Event::Dropped(bytes) => {
                live_for_hook.fetch_sub(bytes, Ordering::Relaxed);
                let _ = events_tx.send(event);
            }
        });
    (hook, events_rx, resume_tx, live_bytes)
}

fn spawn_paused_staging_job(
    scheduler: std::sync::Arc<Scheduler>,
    job: Job,
    execute: fn(&Request, Option<&Destination>) -> Result<Served, HRESULT>,
) -> (
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Receiver<super::staging_probe::Event>,
    std::sync::mpsc::Sender<()>,
    std::sync::Arc<AtomicUsize>,
) {
    let (hook, events, resume, live_bytes) = staging_file_read_probe();
    let worker_scheduler = std::sync::Arc::clone(&scheduler);
    let worker = std::thread::spawn(move || {
        super::staging_probe::install(hook);
        drop(run_job(&worker_scheduler, job, execute, quiet_landed));
    });
    (worker, events, resume, live_bytes)
}

fn read_file_bytes_and_drop(
    request: &Request,
    _into: Option<&Destination>,
) -> Result<Served, HRESULT> {
    let bytes = read_file_bytes(request)?;
    assert_eq!(bytes.len(), request.source_size as usize);
    let size = bytes.len();
    drop(bytes);
    super::staging_probe::buffer_dropped(size);
    Ok(Served::Plain)
}

fn wait_for_staging_allocation(
    events: &std::sync::mpsc::Receiver<super::staging_probe::Event>,
    expected: usize,
) {
    let event = events
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the file-backed bounce buffer must be allocated before the scheduler check");
    assert_eq!(event, super::staging_probe::Event::Allocated(expected));
}

#[test]
fn plain_file_bounce_buffers_hold_staging_until_the_payload_is_dropped() {
    use super::staging_probe::Event;

    const SOURCE: usize = 6 << 20;
    const DESTINATION: usize = 16 << 20;
    const STAGING: u64 = 8 << 20;

    let path = staging_test_file_path();
    create_staging_test_file(&path, SOURCE);
    let file = staging_file_instance(&path, SOURCE);
    let mut lanes = test_lanes(STAGING);
    lanes.lanes.insert(1, Lane::new(0, 8));
    let status = status_array_for_test(1);

    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    lanes
        .lanes
        .get_mut(&1)
        .unwrap()
        .unsubmitted
        .push(test_status(status, 0));
    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    lanes.submit(1);

    let scheduler = staging_scheduler(lanes);
    let first = scheduler.lock().start().expect("first 6 MiB read starts");
    assert_eq!(first.staging, SOURCE as u64);
    assert_eq!(scheduler.lock().staged, SOURCE as u64);
    assert_eq!(
        release::<File>(file),
        3,
        "the three queued requests keep the file alive"
    );

    let (worker, events, resume, live_bytes) = spawn_paused_staging_job(
        std::sync::Arc::clone(&scheduler),
        first,
        read_file_bytes_and_drop,
    );
    let mut resume = ResumeOnDrop(Some(resume));
    wait_for_staging_allocation(&events, SOURCE);
    assert_eq!(live_bytes.load(Ordering::Relaxed), SOURCE);
    {
        let mut lanes = scheduler.lock();
        assert!(
            lanes.start().is_none(),
            "a second 6 MiB file read must wait behind the live 6 MiB payload"
        );
        assert_eq!(lanes.staged, SOURCE as u64);
        assert_eq!(lanes.lanes[&1].reads.len(), 2);
    }

    resume.release();
    worker.join().unwrap();
    let event = events
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the read drops its payload");
    assert_eq!(event, Event::Dropped(SOURCE));
    assert_eq!(
        live_bytes.load(Ordering::Relaxed),
        0,
        "the bounce buffer is gone before staging is released"
    );
    assert_eq!(status_result(status, 0), S_OK);
    assert_eq!(scheduler.lock().staged, 0);

    for _ in 0..2 {
        let next = scheduler
            .lock()
            .start()
            .expect("queued read starts after the prior payload is dropped");
        assert_eq!(next.staging, SOURCE as u64);
        scheduler.lock().finish(&next, Ok(()));
        drop(next);
    }
    assert_eq!(scheduler.lock().staged, 0);
    release(status);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn oversized_file_read_is_admitted_only_when_staging_is_idle() {
    const OVERSIZED: usize = 9 << 20;
    const SMALL: usize = 6 << 20;
    const DESTINATION: usize = 16 << 20;
    const STAGING: u64 = 8 << 20;

    let path = staging_test_file_path();
    create_staging_test_file(&path, OVERSIZED);
    let file = staging_file_instance(&path, OVERSIZED);
    let mut lanes = test_lanes(STAGING);
    lanes.lanes.insert(1, Lane::new(0, 8));
    let status = status_array_for_test(1);

    push_staging_file_read(
        &mut lanes,
        file,
        OVERSIZED as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    lanes
        .lanes
        .get_mut(&1)
        .unwrap()
        .unsubmitted
        .push(test_status(status, 0));
    push_staging_file_read(
        &mut lanes,
        file,
        SMALL as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    lanes.submit(1);

    let scheduler = staging_scheduler(lanes);
    let first = scheduler
        .lock()
        .start()
        .expect("one oversized request is admitted while idle");
    assert_eq!(first.staging, OVERSIZED as u64);
    assert_eq!(scheduler.lock().staged, OVERSIZED as u64);
    assert_eq!(release::<File>(file), 2);

    let (worker, events, resume, live_bytes) = spawn_paused_staging_job(
        std::sync::Arc::clone(&scheduler),
        first,
        read_file_bytes_and_drop,
    );
    let mut resume = ResumeOnDrop(Some(resume));
    wait_for_staging_allocation(&events, OVERSIZED);
    assert_eq!(live_bytes.load(Ordering::Relaxed), OVERSIZED);
    assert!(
        scheduler.lock().start().is_none(),
        "even a smaller request waits while the oversized payload is live",
    );
    resume.release();
    worker.join().unwrap();
    let event = events
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the completed oversized read drops its payload");
    assert_eq!(event, super::staging_probe::Event::Dropped(OVERSIZED));
    assert_eq!(live_bytes.load(Ordering::Relaxed), 0);
    assert_eq!(status_result(status, 0), S_OK);

    let next = scheduler
        .lock()
        .start()
        .expect("small request starts after the oversized payload is dropped");
    assert_eq!(next.staging, SMALL as u64);
    scheduler.lock().finish(&next, Ok(()));
    drop(next);
    assert_eq!(scheduler.lock().staged, 0);
    release(status);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn memory_source_reads_do_not_consume_file_staging_budget() {
    const SIZE: u32 = 6 << 20;
    let mut lanes = test_lanes(8 << 20);
    lanes.lanes.insert(1, Lane::new(0, 8));
    lanes.lanes.insert(2, Lane::new(0, 8));
    push_read(&mut lanes, 1, SIZE);
    lanes
        .lanes
        .get_mut(&2)
        .unwrap()
        .unsubmitted
        .push(Command::Read(
            QueuedRequest::new(test_req(SIZE, MEMORY_SOURCE)),
            None,
        ));
    lanes.submit(2);

    let file = lanes.start().expect("first submitted file read starts");
    assert_eq!(file.lane, 1);
    assert_eq!(file.staging, u64::from(SIZE));
    let memory = lanes
        .start()
        .expect("memory source is not charged against file staging");
    assert_eq!(memory.lane, 2);
    assert_eq!(memory.staging, 0);
    assert_eq!(lanes.staged, u64::from(SIZE));

    lanes.finish(&memory, Ok(()));
    drop(memory);
    lanes.finish(&file, Ok(()));
    drop(file);
    assert_eq!(lanes.staged, 0);
}

#[test]
fn successful_file_read_copies_bounce_payload_to_title_destination() {
    use super::staging_probe::Event;

    const SOURCE: usize = 6 << 20;
    const DESTINATION: usize = 16 << 20;
    const STAGING: u64 = 8 << 20;

    let path = staging_test_file_path();
    std::fs::write(&path, vec![0x5A; SOURCE]).unwrap();
    let file = staging_file_instance(&path, SOURCE);
    let mut destination = vec![0xA5; DESTINATION];
    let mut lanes = test_lanes(STAGING);
    lanes.lanes.insert(1, Lane::new(0, 8));
    let status = status_array_for_test(1);

    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        destination.as_mut_ptr().cast(),
        Some(Destination::Title),
    );
    lanes
        .lanes
        .get_mut(&1)
        .unwrap()
        .unsubmitted
        .push(test_status(status, 0));
    lanes.submit(1);

    let scheduler = staging_scheduler(lanes);
    let first = scheduler.lock().start().expect("file read starts");
    assert_eq!(first.staging, SOURCE as u64);
    assert_eq!(release::<File>(file), 1);

    let (worker, events, resume, live_bytes) =
        spawn_paused_staging_job(std::sync::Arc::clone(&scheduler), first, execute);
    let mut resume = ResumeOnDrop(Some(resume));
    wait_for_staging_allocation(&events, SOURCE);
    assert_eq!(live_bytes.load(Ordering::Relaxed), SOURCE);
    resume.release();
    worker.join().unwrap();

    let event = events
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the successful read drops its payload");
    assert_eq!(event, Event::Dropped(SOURCE));
    assert_eq!(live_bytes.load(Ordering::Relaxed), 0);
    assert_eq!(status_result(status, 0), S_OK);
    assert!(
        destination[..SOURCE].iter().all(|byte| *byte == 0x5A),
        "successful execution copies the source bytes into the title destination"
    );
    assert!(
        destination[SOURCE..].iter().all(|byte| *byte == 0xA5),
        "the destination tail remains untouched"
    );
    assert_eq!(scheduler.lock().staged, 0);
    release(status);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn truncated_file_after_cached_length_drops_payload_and_releases_staging() {
    use super::staging_probe::Event;
    use std::os::windows::fs::OpenOptionsExt;

    const SOURCE: usize = 6 << 20;
    const DESTINATION: usize = 16 << 20;
    const STAGING: u64 = 8 << 20;

    let path = staging_test_file_path();
    create_staging_test_file(&path, SOURCE);
    let file = staging_file_instance(&path, SOURCE);
    let mut destination = vec![0xA5; DESTINATION];
    let mut lanes = test_lanes(STAGING);
    lanes.lanes.insert(1, Lane::new(0, 8));
    let status = status_array_for_test(1);

    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        destination.as_mut_ptr().cast(),
        Some(Destination::Title),
    );
    lanes
        .lanes
        .get_mut(&1)
        .unwrap()
        .unsubmitted
        .push(test_status(status, 0));
    push_staging_file_read(
        &mut lanes,
        file,
        SOURCE as u32,
        DESTINATION as u32,
        std::ptr::null_mut(),
        None,
    );
    lanes.submit(1);

    let scheduler = staging_scheduler(lanes);
    let first = scheduler.lock().start().expect("first file read starts");
    assert_eq!(first.staging, SOURCE as u64);
    assert_eq!(release::<File>(file), 2);

    let (worker, events, resume, live_bytes) =
        spawn_paused_staging_job(std::sync::Arc::clone(&scheduler), first, execute);
    let mut resume = ResumeOnDrop(Some(resume));
    wait_for_staging_allocation(&events, SOURCE);
    assert_eq!(live_bytes.load(Ordering::Relaxed), SOURCE);

    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(
            windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ
                | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE,
        )
        .open(&path)
        .unwrap();
    writer.set_len(0).unwrap();
    drop(writer);
    resume.release();
    worker.join().unwrap();

    let event = events
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the failed read drops its payload");
    assert_eq!(event, Event::Dropped(SOURCE));
    assert_eq!(
        live_bytes.load(Ordering::Relaxed),
        0,
        "the failed read releases its allocated payload"
    );
    assert!(
        destination.iter().all(|byte| *byte == 0xA5),
        "the destination remains untouched on EOF"
    );
    assert_eq!(status_result(status, 0), END_OF_FILE);
    assert_eq!(scheduler.lock().staged, 0);
    assert!(scheduler.lock().lanes[&1].running.is_empty());

    let next = scheduler
        .lock()
        .start()
        .expect("the next request starts after EOF releases staging");
    assert_eq!(next.staging, SOURCE as u64);
    scheduler.lock().finish(&next, Ok(()));
    drop(next);
    assert_eq!(scheduler.lock().staged, 0);
    release(status);
    std::fs::remove_file(&path).unwrap();
}
