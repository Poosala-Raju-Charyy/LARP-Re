//! The host's command allocators, shared by the lists a thread records one
//! after another in a frame.
//!
//! D3D12's rules: an allocator backs any number of lists, but only one of
//! them may be recording at a time; it may be reset only once the card
//! runs no list recorded from it; a list may be reset onto any allocator of
//! its type once it is closed, its earlier submission still running or
//! not. Its memory grows with what is recorded and is reused, not given
//! back, at its reset.
//!
//! So an allocator is taken by a thread for the frame (`crate::queue`'s
//! presents) it is taken in, and every list that thread opens in that frame
//! records from it while no other list is recording from it (a second list
//! the thread has open at the same time takes a second allocator). Each
//! list opened on it holds a [`Lease`] until its recording is done with:
//! the list is opened again (its submission has finished by then), given
//! back once its flight has landed, or dropped. When the frame has moved on
//! and every lease is back, the allocator is reset and returned to the
//! thread that created it (or dropped if that thread has ended). Keeping
//! reset allocators affine to their thread prevents a thread that records
//! dozens of lists a frame from rotating its allocators into lighter
//! threads' pools and inflating every pool's command-buffer high-water
//! mark. The lists the card may still run hold their
//! leases, and only those: that is what keeps an allocator from being reset
//! under them, whichever thread recorded, submitted or landed them.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;

/// Whether each opened host list takes its own dedicated allocator instead of
/// sharing one per thread/frame (`LARP_ALLOCATOR_PER_LIST`; on by default on an Intel
/// card under Windows, `crate::host::is_intel`, off on every other host, whose lists
/// take their allocators as before). From MaxiMaster3557's cnf-larp-arc-b580
/// (`ed0a635e`, #2246).
///
/// On Intel Arc Battlemage (`32.0.101.9175`), sharing one allocator across many
/// lists grows its command memory past the first 64 KiB piece (`0x8000_xxxx_f000`),
/// triggering `DXGI_ERROR_DEVICE_HUNG` GPU page faults; paired with
/// `LARP_LIST_CUT`, one allocator per list keeps every allocator within its
/// first piece and `FREE` keeps all allocators alive for reuse.
/// [`per_list`] from `LARP_ALLOCATOR_PER_LIST` and the host: a set value wins; else on on a
/// native-Windows Intel card that is not Alchemist. On an A750 one allocator a list made the
/// driver make and free memory in each list's `Reset`, half the title's render and recording
/// threads' time: shared, 96 -> 83 ms a frame with ray tracing, 80 -> 55 ms without (Arc VI's
/// larp-on-arc `34bdc9b`, no device loss).
fn per_list_for(env: Option<&str>, intel: bool, xe_hpg: bool) -> bool {
    match env.map(str::trim) {
        Some("0" | "off" | "false") => false,
        Some("1" | "on" | "true") => true,
        _ => intel && !xe_hpg,
    }
}

#[cfg(test)]
#[test]
fn alchemist_shares_allocators_battlemage_does_not_and_the_switch_wins() {
    assert!(!per_list_for(None, true, true), "Alchemist: shared");
    assert!(per_list_for(None, true, false), "other Intel (Battlemage): one a list");
    assert!(!per_list_for(None, false, false), "not Intel: shared");
    assert!(per_list_for(Some("1"), true, true));
    assert!(!per_list_for(Some(" 0 "), true, false));
}

fn per_list() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = per_list_for(
            std::env::var("LARP_ALLOCATOR_PER_LIST").ok().as_deref(),
            crate::host::is_intel(),
            crate::host::is_intel_xe_hpg(),
        );
        if on {
            tracing::info!(
                "command allocators: one allocator per host list (LARP_ALLOCATOR_PER_LIST=0: share per thread/frame)"
            );
        }
        on
    })
}

/// The kinds of allocator: for direct lists (both host queues run them,
/// `crate::queues::COMPUTE_TYPE`) and for the copy queue's.
pub(crate) const DIRECT: usize = 0;
pub(crate) const COPY: usize = 1;
const KINDS: [D3D12_COMMAND_LIST_TYPE; 2] = [D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_LIST_TYPE_COPY];

/// One thread's reset-and-free allocators, by kind (LIFO for hot reuse).
struct Home<T> {
    by_kind: Mutex<[Vec<T>; 2]>,
}

impl<T> Home<T> {
    fn new() -> Self {
        Self { by_kind: Mutex::new([Vec::new(), Vec::new()]) }
    }

    fn push(&self, kind: usize, item: T, free_count: &AtomicUsize) {
        self.by_kind.lock().unwrap_or_else(|e| e.into_inner())[kind].push(item);
        free_count.fetch_add(1, Relaxed);
    }

    fn pop(&self, kind: usize, free_count: &AtomicUsize) -> Option<T> {
        let item = self.by_kind.lock().unwrap_or_else(|e| e.into_inner())[kind].pop();
        if item.is_some() {
            free_count.fetch_sub(1, Relaxed);
        }
        item
    }

    fn drain_all(&self, free_count: &AtomicUsize) -> Vec<T> {
        let mut by_kind = self.by_kind.lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = Vec::with_capacity(by_kind[DIRECT].len() + by_kind[COPY].len());
        for q in &mut *by_kind {
            free_count.fetch_sub(q.len(), Relaxed);
            drained.append(q);
        }
        drained
    }

    /// Takes the first items of `kind` out, as many as `count` says of
    /// them, in the order they were pushed.
    fn drain_front(&self, kind: usize, count: impl FnOnce(&[T]) -> usize, free_count: &AtomicUsize) -> Vec<T> {
        let mut by_kind = self.by_kind.lock().unwrap_or_else(|e| e.into_inner());
        let n = count(&by_kind[kind]).min(by_kind[kind].len());
        free_count.fetch_sub(n, Relaxed);
        by_kind[kind].drain(..n).collect()
    }
}

/// Reset allocators currently held across all threads' [`Home`] pools.
static FREE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// A reset allocator kept in a [`Home`], with the time it was kept.
type Kept = (Arc<Pooled>, Instant);

/// One allocator and what it is used for.
struct Pooled {
    allocator: ID3D12CommandAllocator,
    kind: usize,
    home: Weak<Home<Kept>>,
    state: Mutex<State>,
    /// When it was made ([`retire`]).
    born: Instant,
}

// SAFETY: D3D12 allocators may be used from any thread; every use of this
// one (a list opened on it, its reset) is claimed under `state` first, so
// two threads never use it at once.
unsafe impl Send for Pooled {}
// SAFETY: as above.
unsafe impl Sync for Pooled {}

#[derive(Default)]
struct State {
    /// Leases out: lists recorded from it since its reset whose recording
    /// is not done with.
    leases: u32,
    /// One of those lists is recording.
    recording: bool,
    /// In a thread's allocators for the frame ([`Taken`]): lists may still
    /// be opened on it.
    taken: bool,
    /// The last frame a list was opened on it, for the counts.
    frame: u64,
}

impl Drop for Pooled {
    fn drop(&mut self) {
        COUNTS[ALIVE].fetch_sub(1, Relaxed);
    }
}

/// What a list holds of the allocator it was opened on, until its recording
/// is done with: dropped, it gives the allocator back.
pub(crate) struct Lease {
    /// `None` only while it is dropped: the last lease of an allocator no
    /// thread takes hands it to [`free`] as it is, so that a thread letting
    /// it go ([`let_go`]) holds its last reference.
    pooled: Option<Arc<Pooled>>,
    /// The list is recording (opened and not closed yet).
    recording: AtomicBool,
}

impl Lease {
    fn held(&self) -> &Pooled {
        self.pooled.as_deref().expect("a lease holds its allocator until it is dropped")
    }

    /// The list was closed: the allocator may take another list.
    pub(crate) fn closed(&self) {
        if self.recording.swap(false, Relaxed) {
            lock(self.held()).recording = false;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(pooled) = self.pooled.take() else { return };
        let mut state = lock(&pooled);
        if *self.recording.get_mut() {
            state.recording = false;
        }
        state.leases -= 1;
        let unheld = state.leases == 0 && !state.taken;
        drop(state);
        if unheld {
            free(pooled);
        }
    }
}

fn lock(pooled: &Pooled) -> std::sync::MutexGuard<'_, State> {
    pooled.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Every thread's [`Home`] while allocators may go ([`retire`]), so that
/// allocators kept idle go from a thread that records no more lists too. A
/// home keeps its allocators in the order they were kept ([`take`] takes
/// the last): the first ones waited longest.
///
/// Lock order: `HOMES`, then a home's `by_kind` ([`idle_ones`]); nothing
/// takes `HOMES` while it holds a `by_kind`.
static HOMES: Mutex<Vec<Weak<Home<Kept>>>> = Mutex::new(Vec::new());

/// A new home for this thread's allocators, known to [`idle_ones`] when
/// allocators may go ([`retire`]); with them kept nothing would drain it.
fn new_home() -> Arc<Home<Kept>> {
    new_home_in(&HOMES, retire())
}

/// [`new_home`] with the homes and [`retire`] given.
fn new_home_in<T>(homes: &Mutex<Vec<Weak<Home<T>>>>, retire: bool) -> Arc<Home<T>> {
    let home = Arc::new(Home::new());
    if retire {
        register(&mut homes.lock().unwrap_or_else(|e| e.into_inner()), &home);
    }
    home
}

/// Adds `home` to `homes`, first dropping the homes of threads that have
/// ended: however many threads come and go, `homes` holds no more than
/// the live ones and this one, whether or not the card is ever short of
/// memory.
fn register<T>(homes: &mut Vec<Weak<Home<T>>>, home: &Arc<Home<T>>) {
    homes.retain(|h| h.strong_count() > 0);
    homes.push(Arc::downgrade(home));
}

/// When [`idle_ones`] last looked.
static IDLE_LOOKED: Mutex<Option<Instant>> = Mutex::new(None);

/// The allocators kept [`IDLE`] or longer at `now` in every thread's home,
/// taken out; looked for at most once a second. Takes `HOMES`, then each
/// home's `by_kind` ([`Home::drain_front`]), in that order.
fn idle_ones(now: Instant) -> Vec<Arc<Pooled>> {
    {
        let mut looked = IDLE_LOOKED.lock().unwrap_or_else(|e| e.into_inner());
        if looked.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1)) {
            return Vec::new();
        }
        *looked = Some(now);
    }
    let mut gone = Vec::new();
    HOMES.lock().unwrap_or_else(|e| e.into_inner()).retain(|home| {
        let Some(home) = home.upgrade() else { return false };
        for kind in [DIRECT, COPY] {
            let kept = home.drain_front(
                kind,
                |kept| waited_too_long(kept.iter().map(|&(_, at)| at), now, IDLE),
                &FREE_COUNT,
            );
            gone.extend(kept.into_iter().map(|(p, _)| p));
        }
        true
    });
    gone
}

/// While the card is short of memory ([`short_of_memory`]), an allocator
/// older than this is let go at its reset instead of kept.
const MAX_AGE: Duration = Duration::from_secs(120);
/// While the card is short of memory, an allocator kept reset this long
/// with no thread taking it is let go.
const IDLE: Duration = Duration::from_secs(30);

/// Whether allocators are let go after [`MAX_AGE`] / [`IDLE`] while the
/// card is short of memory: under Wine by default, `LARP_ALLOCATOR_RETIRE=0`
/// keeps them, `=1` lets them go on native Windows too.
///
/// An allocator's memory is reused, never given back, at its reset. Under
/// vkd3d-proton it keeps up to 256 Vulkan command buffers
/// (`d3d12_command_allocator_reset_command_pool`, no `RELEASE_RESOURCES`),
/// and RADV keeps each command buffer's last command memory, the largest it
/// grew to, in VRAM with resizable BAR (`radv_amdgpu_cs_bo_create`,
/// `radv_amdgpu_cs_reset`). An allocator gathers as many command buffers as
/// its thread recorded lists on it in a frame, each as long as the longest
/// list it held: on an RX 9070 XT the card's use outside the layer's pools
/// grew 0.7 -> 2.0 GB in 20 minutes with 28-40 allocators alive. An
/// allocator let go gives all of it back; the one made in its place starts
/// small.
///
/// Letting one go is not free: on an RX 9070 XT under RADV the title's next
/// frame came 5-15 ms late after most releases (the hitch went with the
/// drop, not with the allocator made in its place), however far apart the
/// releases were. Standing still for 19 minutes, 120 s let 224 go with 68
/// frames of 25 ms or more; 600 s let 39 go, too late for an 8 GB card,
/// whose memory ran full before the first. So they go only while the card
/// needs the memory ([`short_of_memory`]); a card with room keeps them, as
/// before.
fn retire() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var_os("LARP_ALLOCATOR_RETIRE");
        let on = retire_from(value.as_deref(), crate::host::on_wine);
        tracing::info!(
            on,
            "command allocators: while the card's use is within its reserve of the target, let go at \
             their reset after {} s, and after {} s kept with no thread taking them \
             (LARP_ALLOCATOR_RETIRE; default on under Wine)",
            MAX_AGE.as_secs(),
            IDLE.as_secs()
        );
        on
    })
}

/// [`retire`] from the variable's value: an on or off switch word decides
/// (`larp_core::switch::asked_in`), anything else leaves it to `wine`.
fn retire_from(value: Option<&std::ffi::OsStr>, wine: impl FnOnce() -> bool) -> bool {
    larp_core::switch::asked_in("LARP_ALLOCATOR_RETIRE", value).unwrap_or_else(wine)
}

/// The card is short of memory for the allocators ([`short_of_memory`]),
/// as last decided.
static SHORT: AtomicBool = AtomicBool::new(false);
/// How often the card became short of memory since the start.
static SHORT_STARTS: AtomicU64 = AtomicU64::new(0);

/// Whether the card is short of memory now ([`short_of_memory`] on this
/// frame's figures, `crate::cardmem::figures`); `None`: the system reports
/// no figures.
fn short_now() -> Option<bool> {
    let f = crate::cardmem::figures()?;
    let was = SHORT.load(Relaxed);
    let short = short_of_memory(&f, was);
    if short != was && SHORT.compare_exchange(was, short, Relaxed, Relaxed).is_ok() {
        if short {
            SHORT_STARTS.fetch_add(1, Relaxed);
        }
        // Info: release builds write no debug lines, and the state changes
        // seldom (a reserve of hysteresis).
        tracing::info!(
            "command allocators: the card is {} short of memory ({} MB in use, target {} MB, reserve {} MB)",
            if short { "now" } else { "no longer" },
            f.used >> 20,
            f.target() >> 20,
            f.reserve() >> 20
        );
    }
    Some(short)
}

/// Whether the card is short of memory for the allocators: its use came
/// within the layer's reserve of its target (`crate::cardmem::Figures`; as
/// `crate::shadow` lets its windows go then), and, once short (`was`),
/// until it is below that by another reserve, so that the state does not
/// flip with every frame. Below the target the streamed textures still
/// grow; the allocators give way before the textures are trimmed for room.
fn short_of_memory(f: &crate::cardmem::Figures, was: bool) -> bool {
    let reserve = f.reserve();
    let start = f.target().saturating_sub(reserve);
    let stop = start.saturating_sub(reserve);
    if was { f.used >= stop } else { f.used >= start }
}

/// Whether allocators go now: `retire` on, and the card short of memory
/// (`short`, asked only then); with no figures to tell (`None`), by age and
/// idling alone.
fn may_go(retire: bool, short: impl FnOnce() -> Option<bool>) -> bool {
    retire && short().unwrap_or(true)
}

/// How many of `kept` (times, in the order they were kept) waited `idle`
/// or longer at `now`: the first that many.
fn waited_too_long(kept: impl IntoIterator<Item = Instant>, now: Instant, idle: Duration) -> usize {
    kept.into_iter().take_while(|&at| now.saturating_duration_since(at) >= idle).count()
}

/// Lets allocators go on a thread of their own: vkd3d-proton frees the
/// command pool and its command buffers there, and RADV their memory, a few
/// milliseconds for a full one that the thread that recorded or landed the
/// last list should not wait for.
fn let_go(gone: Vec<Arc<Pooled>>) {
    static RELEASE: OnceLock<Release<Arc<Pooled>>> = OnceLock::new();
    if !gone.is_empty() {
        RELEASE.get_or_init(|| Release::new("larp-allocators-let-go", &RELEASED)).send(gone);
    }
}

/// What [`let_go`] was given, and what its thread let go so far.
static RELEASED: Released = Released::new();

/// Counts of a [`Release`].
struct Released {
    /// Handed over since the start.
    queued: AtomicU64,
    /// Dropped since the start, counted once dropped: a thread behind shows
    /// as `queued - done`.
    done: AtomicU64,
    /// Time spent dropping since the start, in nanoseconds.
    nanos: AtomicU64,
}

impl Released {
    const fn new() -> Self {
        Self { queued: AtomicU64::new(0), done: AtomicU64::new(0), nanos: AtomicU64::new(0) }
    }

    /// Drops `gone` here and counts it as done.
    fn drop_now<T>(&self, gone: Vec<T>) {
        let n = gone.len() as u64;
        let start = Instant::now();
        drop(gone);
        self.nanos.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        self.done.fetch_add(n, Relaxed);
    }

    /// Handed over and not dropped yet.
    fn behind(&self) -> u64 {
        // `done` first: `queued`, read after it, is never below it.
        let done = self.done.load(Relaxed);
        self.queued.load(Relaxed).saturating_sub(done)
    }
}

/// Drops what it is given on a thread of its own, or where it is given if
/// that thread could not be made.
struct Release<T> {
    to: Mutex<Option<std::sync::mpsc::Sender<Vec<T>>>>,
    counts: &'static Released,
}

impl<T: Send + 'static> Release<T> {
    fn new(name: &str, counts: &'static Released) -> Self {
        let (send, receive) = std::sync::mpsc::channel::<Vec<T>>();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            for gone in receive {
                counts.drop_now(gone);
            }
        });
        Self { to: Mutex::new(spawned.ok().map(|_| send)), counts }
    }

    fn send(&self, gone: Vec<T>) {
        self.counts.queued.fetch_add(gone.len() as u64, Relaxed);
        let sent = match &*self.to.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(send) => send.send(gone).map_err(|e| e.0),
            None => Err(gone),
        };
        // No thread: they go here.
        if let Err(gone) = sent {
            self.counts.drop_now(gone);
        }
    }
}

/// Time spent resetting allocators since the start, in nanoseconds.
static RESET_NANOS: AtomicU64 = AtomicU64::new(0);

/// What allocators cost since the start, for the report: let go, waiting to
/// go, and the time spent resetting them and letting them go.
fn since_start() -> String {
    format!(
        "card short of memory {} ({} times since the start); since the start {} let go, {} waiting to go, \
         {:.0} ms resetting, {:.0} ms letting go",
        if SHORT.load(Relaxed) { "now" } else { "not now" },
        SHORT_STARTS.load(Relaxed),
        RELEASED.done.load(Relaxed),
        RELEASED.behind(),
        RESET_NANOS.load(Relaxed) as f64 / 1e6,
        RELEASED.nanos.load(Relaxed) as f64 / 1e6
    )
}

/// Resets an allocator no lease and no thread holds and returns it to its
/// owning thread's [`Home`] pool, or drops it if that thread has ended, or
/// lets it go ([`retire`], [`short_of_memory`]).
/// (Nothing else can reach it: no thread takes it, no list is on it.)
fn free(pooled: Arc<Pooled>) {
    let Some(home) = pooled.home.upgrade() else {
        return;
    };
    let start = Instant::now();
    // SAFETY: every list recorded from it since its reset gave its lease
    // back: none is recording, and none the card may still run.
    if let Err(e) = unsafe { pooled.allocator.Reset() } {
        crate::host::fail(format_args!("a command allocator did not reset ({e})"));
    }
    let now = Instant::now();
    RESET_NANOS.fetch_add(now.saturating_duration_since(start).as_nanos() as u64, Relaxed);
    COUNTS[RESET].fetch_add(1, Relaxed);
    let retire = may_go(retire(), short_now);
    if retire && now.saturating_duration_since(pooled.born) >= MAX_AGE {
        let_go(vec![pooled]);
        return;
    }
    let kind = pooled.kind;
    home.push(kind, (pooled, now), &FREE_COUNT);
    if retire {
        let_go(idle_ones(now));
    }
}

/// A thread's allocators for the frame, by kind, and its affine free pool.
struct Taken {
    frame: u64,
    by_kind: [Vec<Arc<Pooled>>; 2],
    home: Option<Arc<Home<Kept>>>,
}

fn drain_preserving_capacity<T>(items: &mut Vec<T>, mut consume: impl FnMut(T)) {
    for item in items.drain(..) {
        consume(item);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        drain_preserving_capacity, may_go, new_home_in, retire_from, short_of_memory, waited_too_long, Home, Release,
        Released, COPY, DIRECT,
    };
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::{Duration, Instant};

    #[test]
    fn allocators_go_by_default_only_under_wine() {
        assert!(retire_from(None, || true));
        assert!(!retire_from(None, || false));
        assert!(!retire_from(Some(OsStr::new("")), || false));
        for off in ["0", " 0 ", "off", "FALSE", "no"] {
            assert!(!retire_from(Some(OsStr::new(off)), || true), "{off:?}");
        }
        for on in ["1", "on", " Yes ", "true"] {
            assert!(retire_from(Some(OsStr::new(on)), || false), "{on:?}");
        }
        // As cmd's `set LARP_ALLOCATOR_RETIRE="0"` stores it.
        for off in ["\"0\"", "\"off\"", " \"No\" "] {
            assert!(!retire_from(Some(OsStr::new(off)), || true), "{off:?}");
        }
        assert!(retire_from(Some(OsStr::new("\"1\"")), || false));
        assert!(!retire_from(Some(OsStr::new("\"\"")), || false));
        // Not a switch word: the platform's default.
        assert!(retire_from(Some(OsStr::new("maybe")), || true));
        assert!(!retire_from(Some(OsStr::new("maybe")), || false));
    }

    /// [`short_of_memory`] for a budget and a use, in MB, with the layer's
    /// own target and reserve for that budget (`crate::cardmem::Figures`).
    fn short_at(budget: u64, used: u64, was: bool) -> bool {
        let f = crate::cardmem::Figures { budget: budget << 20, system: budget << 20, used: used << 20 };
        short_of_memory(&f, was)
    }

    #[test]
    fn allocators_go_only_while_the_card_is_short_of_memory() {
        // (budget, first use that is short, the last use still short once short), MB:
        // a 6 GB card, 8 GB ones (`--card-budget 8192` too), this RX 9070 XT's
        // 16 GB, and 24 GB. Target = budget less max(budget / 32, 160 MB),
        // reserve = budget / 16 within 256 MB..1 GB.
        for (budget, start, stop) in [
            (5_600, 5_075, 4_725),
            (7_400, 6_707, 6_244),
            (8_000, 7_250, 6_750),
            (8_192, 7_424, 6_912),
            (14_610, 13_241, 12_328),
            (22_528, 20_800, 19_776),
        ] {
            assert!(!short_at(budget, start - 1, false), "{budget}");
            assert!(short_at(budget, start, false), "{budget}");
            // Once short, it stays so down to one reserve lower.
            assert!(short_at(budget, start - 1, true), "{budget}");
            assert!(short_at(budget, stop, true), "{budget}");
            assert!(!short_at(budget, stop - 1, true), "{budget}");
            // Not short, it does not become so in between.
            assert!(!short_at(budget, stop, false), "{budget}");
        }
        // Standing still on this RX 9070 XT (some 11.2 GB of 14.6): kept.
        assert!(!short_at(14_610, 11_200, false));
        // An 8 GB card (RX 7600 XT) at 7.4 GB while driving: short.
        assert!(short_at(7_400, 7_384, false));
        // Over the budget: short whatever it was.
        assert!(short_at(7_400, 8_200, false) && short_at(7_400, 8_200, true));
    }

    #[test]
    fn with_no_figures_allocators_go_by_age_alone() {
        assert!(may_go(true, || Some(true)));
        assert!(!may_go(true, || Some(false)));
        assert!(may_go(true, || None));
        // Off: never, and the card is not asked.
        assert!(!may_go(false, || unreachable!("asked with allocators kept")));
    }

    #[test]
    fn only_the_allocators_kept_longest_go() {
        let now = Instant::now();
        let at = |ago: u64| now - Duration::from_secs(ago);
        let idle = Duration::from_secs(30);
        assert_eq!(waited_too_long([at(90), at(31), at(30), at(29), at(1)], now, idle), 3);
        assert_eq!(waited_too_long([at(29), at(1)], now, idle), 0);
        assert_eq!(waited_too_long(Vec::new(), now, idle), 0);
        // Only from the front: one kept later that waited long does not count.
        assert_eq!(waited_too_long([at(5), at(40)], now, idle), 0);
    }

    /// Counts its drop, once `gate` can be read.
    struct Held {
        gate: Arc<RwLock<()>>,
        dropped: Arc<AtomicU64>,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            drop(self.gate.read());
            self.dropped.fetch_add(1, Relaxed);
        }
    }

    fn held(n: usize, gate: &Arc<RwLock<()>>, dropped: &Arc<AtomicU64>) -> Vec<Held> {
        (0..n).map(|_| Held { gate: gate.clone(), dropped: dropped.clone() }).collect()
    }

    #[test]
    fn a_release_thread_behind_counts_only_what_it_let_go() {
        let counts: &'static Released = Box::leak(Box::new(Released::new()));
        let release = Release::new("test-let-go", counts);
        let (gate, dropped) = (Arc::new(RwLock::new(())), Arc::new(AtomicU64::new(0)));
        let shut = gate.write().unwrap();
        release.send(held(3, &gate, &dropped));
        release.send(held(2, &gate, &dropped));
        // The thread waits at the first drop: all five are behind, none counted as gone.
        assert_eq!((counts.queued.load(Relaxed), counts.done.load(Relaxed), counts.behind()), (5, 0, 5));
        assert_eq!(dropped.load(Relaxed), 0);
        drop(shut);
        let start = Instant::now();
        while counts.done.load(Relaxed) < 5 && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((counts.queued.load(Relaxed), counts.done.load(Relaxed), counts.behind()), (5, 5, 0));
        assert_eq!(dropped.load(Relaxed), 5);
    }

    #[test]
    fn without_a_release_thread_they_go_where_given() {
        let counts: &'static Released = Box::leak(Box::new(Released::new()));
        let release = Release::<Held> { to: Mutex::new(None), counts };
        let (gate, dropped) = (Arc::new(RwLock::new(())), Arc::new(AtomicU64::new(0)));
        release.send(held(2, &gate, &dropped));
        assert_eq!(dropped.load(Relaxed), 2);
        assert_eq!((counts.queued.load(Relaxed), counts.done.load(Relaxed), counts.behind()), (2, 2, 0));
    }

    #[test]
    fn homes_of_ended_threads_do_not_pile_up() {
        let homes = Mutex::new(Vec::new());
        let kept = new_home_in::<u32>(&homes, true);
        for _ in 0..500 {
            std::thread::scope(|scope| scope.spawn(|| drop(new_home_in::<u32>(&homes, true))).join().unwrap());
        }
        // (Entries, live ones), read under one lock.
        let counts = |homes: &Mutex<Vec<std::sync::Weak<Home<u32>>>>| {
            let homes = homes.lock().unwrap();
            (homes.len(), homes.iter().filter(|h| h.strong_count() > 0).count())
        };
        // The live home and the last thread's, gone since: each new one drops the ended ones.
        assert_eq!(counts(&homes), (2, 1));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        drop(new_home_in::<u32>(&homes, true));
                    }
                });
            }
        });
        // At most one ended home per thread that registered last, and the live one.
        let (listed, live) = counts(&homes);
        assert!(listed <= 1 + 8 && live == 1, "{listed} listed, {live} live");
        let still = homes.lock().unwrap().iter().any(|h| h.upgrade().is_some_and(|h| Arc::ptr_eq(&h, &kept)));
        assert!(still);
    }

    #[test]
    fn with_allocators_kept_no_home_is_listed() {
        let homes = Mutex::new(Vec::new());
        let held: Vec<_> = (0..100).map(|_| new_home_in::<u32>(&homes, false)).collect();
        assert_eq!(held.len(), 100);
        assert!(homes.lock().unwrap().is_empty());
    }

    #[test]
    fn home_keeps_allocators_affine_per_thread_and_tracks_free_count() {
        let free_count = AtomicUsize::new(0);
        let heavy = Arc::new(Home::new());
        let light = Arc::new(Home::new());

        heavy.push(DIRECT, "heavy-1", &free_count);
        heavy.push(DIRECT, "heavy-2", &free_count);
        light.push(DIRECT, "light-1", &free_count);
        light.push(COPY, "light-copy", &free_count);
        assert_eq!(free_count.load(Relaxed), 4);

        assert_eq!(light.pop(DIRECT, &free_count), Some("light-1"));
        assert_eq!(light.pop(DIRECT, &free_count), None);
        assert_eq!(heavy.pop(DIRECT, &free_count), Some("heavy-2"));
        assert_eq!(heavy.pop(DIRECT, &free_count), Some("heavy-1"));
        assert_eq!(light.pop(COPY, &free_count), Some("light-copy"));
        assert_eq!(free_count.load(Relaxed), 0);
    }

    #[test]
    fn dropping_home_drains_buffered_items_and_invalidates_weak_return() {
        let free_count = AtomicUsize::new(0);
        let home = Arc::new(Home::new());
        let weak = Arc::downgrade(&home);

        home.push(DIRECT, 10u32, &free_count);
        home.push(COPY, 20u32, &free_count);
        assert_eq!(free_count.load(Relaxed), 2);

        let drained = home.drain_all(&free_count);
        assert_eq!(drained, [10, 20]);
        assert_eq!(free_count.load(Relaxed), 0);

        drop(home);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn a_home_gives_its_longest_kept_first_and_counts_them() {
        let free_count = AtomicUsize::new(0);
        let home = Home::new();
        for (kept, at) in [("first", 90), ("second", 40), ("third", 5)] {
            home.push(DIRECT, (kept, at), &free_count);
        }
        home.push(COPY, ("copy", 90), &free_count);
        let gone = home.drain_front(DIRECT, |kept| kept.iter().take_while(|&&(_, at)| at >= 30).count(), &free_count);
        assert_eq!(gone, [("first", 90), ("second", 40)]);
        assert_eq!(free_count.load(Relaxed), 2);
        // Never more than it holds; the other kind is left alone.
        assert_eq!(home.drain_front(DIRECT, |_| 9, &free_count), [("third", 5)]);
        assert_eq!(home.pop(COPY, &free_count), Some(("copy", 90)));
        assert_eq!(free_count.load(Relaxed), 0);
    }

    #[test]
    fn draining_allocators_keeps_the_per_kind_vector_allocation() {
        let mut allocators = Vec::with_capacity(8);
        allocators.extend([1, 2, 3]);
        let allocation = allocators.as_ptr();
        let capacity = allocators.capacity();
        let mut released = Vec::new();

        drain_preserving_capacity(&mut allocators, |allocator| released.push(allocator));

        assert_eq!(released, [1, 2, 3]);
        assert!(allocators.is_empty());
        assert_eq!(allocators.as_ptr(), allocation);
        assert_eq!(allocators.capacity(), capacity);
    }
}

impl Taken {
    /// The frame moved on (or the thread ends): its allocators take no
    /// more lists, and those with no lease out are reset.
    fn let_go(&mut self) {
        for kind in &mut self.by_kind {
            drain_preserving_capacity(kind, |pooled| {
                let mut state = lock(&pooled);
                state.taken = false;
                if state.leases == 0 {
                    drop(state);
                    free(pooled);
                }
            });
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.let_go();
        if let Some(home) = self.home.take() {
            drop(home.drain_all(&FREE_COUNT));
        }
    }
}

thread_local! {
    static TAKEN: RefCell<Taken> = const {
        RefCell::new(Taken { frame: 0, by_kind: [Vec::new(), Vec::new()], home: None })
    };
}

/// Opens a list on an allocator of `kind` of this thread's (`with` resets a
/// list onto it, or makes one on it): the lease it holds, and what `with`
/// gave.
fn open_with<T>(
    kind: usize,
    with: impl FnOnce(&ID3D12CommandAllocator) -> windows::core::Result<T>,
) -> windows::core::Result<(Lease, T)> {
    let frame = crate::queue::presented();
    let pooled = if per_list() {
        let p = take(kind, false, None)?;
        claim(&p, frame);
        p
    } else {
        TAKEN
            .try_with(|taken| -> windows::core::Result<Arc<Pooled>> {
                let mut taken = taken.borrow_mut();
                if taken.frame != frame {
                    taken.let_go();
                    taken.frame = frame;
                }
                let found = taken.by_kind[kind].iter().find(|p| claim(p, frame)).cloned();
                match found {
                    Some(p) => Ok(p),
                    None => {
                        let home = taken.home.get_or_insert_with(new_home).clone();
                        let p = take(kind, true, Some(&home))?;
                        claim(&p, frame);
                        taken.by_kind[kind].push(p.clone());
                        Ok(p)
                    }
                }
            })
            .unwrap_or_else(|_| {
                // The thread is ending: one allocator for this list alone.
                let p = take(kind, false, None)?;
                claim(&p, frame);
                Ok(p)
            })?
    };
    let lease = Lease { pooled: Some(pooled), recording: AtomicBool::new(true) };
    COUNTS[LISTS].fetch_add(1, Relaxed);
    let made = with(&lease.held().allocator)?;
    Ok((lease, made))
}

/// Claims `pooled` for a list to record on, if none is recording on it.
fn claim(pooled: &Pooled, frame: u64) -> bool {
    let mut state = lock(pooled);
    if state.recording {
        return false;
    }
    state.recording = true;
    state.leases += 1;
    if state.frame != frame {
        state.frame = frame;
        COUNTS[USED].fetch_add(1, Relaxed);
    }
    true
}

/// A reset allocator of `kind`, kept in this thread's [`Home`] pool or made,
/// taken by a thread (`taken`) or by one list alone.
fn take(kind: usize, taken: bool, home: Option<&Arc<Home<Kept>>>) -> windows::core::Result<Arc<Pooled>> {
    let kept = home.and_then(|h| h.pop(kind, &FREE_COUNT)).map(|(p, _)| p);
    let pooled = match kept {
        Some(p) => p,
        None => {
            let Some(host) = crate::host::host() else {
                return Err(windows::core::Error::empty());
            };
            crate::made::at(if kind == COPY { "copy command allocator" } else { "command allocator" }, 0);
            // SAFETY: plain object creation.
            let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(KINDS[kind]) }?;
            COUNTS[ALIVE].fetch_add(1, Relaxed);
            Arc::new(Pooled {
                allocator,
                kind,
                home: home.map(Arc::downgrade).unwrap_or_default(),
                state: Mutex::default(),
                born: Instant::now(),
            })
        }
    };
    lock(&pooled).taken = taken;
    Ok(pooled)
}

/// Opens the closed list `list`, of `kind`, for recording on one of this
/// thread's allocators: the lease it holds until its recording is done
/// with. The list's earlier submission need not have finished.
pub(crate) fn open(kind: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<Lease> {
    // SAFETY: a closed list of ours, onto an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { list.Reset(allocator, None) }).map(|(lease, ())| lease)
}

/// A new list of `kind`, open for recording on one of this thread's
/// allocators, and its lease.
pub(crate) fn create(kind: usize, device: &ID3D12Device) -> windows::core::Result<(Lease, ID3D12GraphicsCommandList)> {
    // SAFETY: plain object creation, on an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { device.CreateCommandList(0, KINDS[kind], allocator, None) })
}

/// A new list of `kind`, closed, on no allocator ([`open`] opens it).
pub(crate) fn closed_list(kind: usize, device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList> {
    use windows::core::Interface;
    // SAFETY: plain object creation.
    unsafe { device.cast::<ID3D12Device4>()?.CreateCommandList1(0, KINDS[kind], D3D12_COMMAND_LIST_FLAG_NONE) }
}

const USED: usize = 0;
const RESET: usize = 1;
const LISTS: usize = 2;
const SKIPPED: usize = 3;
const ALIVE: usize = 4;
/// Since the last report: allocators a list was opened on in a frame
/// (counted once a frame each), allocator resets, lists opened on them,
/// host lists a submission did not send as they held nothing
/// ([`skipped`]); and allocators alive.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A submission did not send a host list: it was given back with nothing
/// recorded since (a title list submitted again with no reset).
pub(crate) fn skipped() {
    COUNTS[SKIPPED].fetch_add(1, Relaxed);
}

/// Since the last report (diagnostics): untouched host lists skipped without
/// submission (`crate::host::HostList::untouched`: no draw, dispatch, copy,
/// clear, texture state, barrier, or bottom-of-pipe write).
#[cfg(feature = "diagnostics")]
static UNTOUCHED: AtomicU64 = AtomicU64::new(0);

/// An untouched host list with no work was skipped without submission (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn skipped_untouched() {
    UNTOUCHED.fetch_add(1, Relaxed);
}

/// The report's line, per frame (every build, beside the host objects
/// made).
pub(crate) fn log(frames: f64) {
    let [used, reset, lists, skipped] = [USED, RESET, LISTS, SKIPPED].map(|i| COUNTS[i].swap(0, Relaxed));
    let free = FREE_COUNT.load(Relaxed);
    #[cfg(feature = "diagnostics")]
    let untouched = format!(
        "; host lists skipped as untouched (no work or barriers) {:.1}",
        UNTOUCHED.swap(0, Relaxed) as f64 / frames
    );
    #[cfg(not(feature = "diagnostics"))]
    let untouched = "";
    tracing::debug!(
        "command allocators a frame: {:.1} recorded into, {:.1} lists opened on them ({:.1} an allocator), {:.1} reset; \
         {} alive, {free} of them reset and free; host lists not sent as they held nothing {:.1}{untouched}; {}",
        used as f64 / frames,
        lists as f64 / frames,
        lists as f64 / used.max(1) as f64,
        reset as f64 / frames,
        COUNTS[ALIVE].load(Relaxed),
        skipped as f64 / frames,
        since_start(),
    );
}
