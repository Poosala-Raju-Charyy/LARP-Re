//! Host copies of memory the GPU owns outside the title's alias pool
//! (`crate::shadow`'s owned copies), placed in heaps shared by many.
//!
//! Each such copy was a committed buffer of its own. Making one is a call
//! into the kernel, 1 to 3 ms on an RTX 5060, on the title's render thread
//! that binds the view asking for it. A frame reset made about 210 of them
//! in one frame (190 to 370 ms of the reset's stall), and the world's entry
//! 2,320 (640 ms). Placing a buffer in a heap made already takes
//! microseconds.
//!
//! A copy is placed at the next free offset of the heap made last, and a
//! range is never placed twice: a heap is zeroed when it is made, so a copy
//! starts with zeroed bytes, as a committed buffer did. When a copy does not
//! fit, a new heap is made and the last one is let go here: each placed copy
//! holds its heap (`crate::poolheap::hold`), so a heap goes with the last
//! copy in it, after the card is done with that copy. A copy larger than
//! [`LARGEST`] is committed as before, and so is one whose heap or placement
//! the host refuses.
//!
//! **What heaps keep.** A copy that lives on keeps its whole heap, with the
//! ranges of copies gone before it. So the bytes of the copies alive
//! (`Counts::live`) and of the heaps they keep (`Counts::kept`) are
//! counted, and a heap is made only while the heaps kept, with it, stay
//! within twice the copies alive and [`SLACK`] ([`may_grow`]). Past that a
//! copy is committed on its own until copies are let go. So the heaps
//! kept never pass twice the most bytes of copies alive at once, the slack
//! and the heap being filled; a committed buffer each kept the bytes alive.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, ID3D12Heap,
};

/// The bytes of a heap.
const HEAP: u64 = 16 << 20;
/// The largest copy placed: one heap holds 16 of them at least.
const LARGEST: u64 = 1 << 20;
/// A buffer's placement alignment.
const ALIGN: u64 = 1 << 16;
/// What the heaps kept may hold past twice the copies alive.
const SLACK: u64 = 64 << 20;

/// The bytes of copies placed and alive, and of the heaps that hold them
/// (with the one placed in now).
#[derive(Default)]
struct Counts {
    live: AtomicU64,
    kept: AtomicU64,
}

static DEFAULT_COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

static SHARED_COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

/// A heap's share of `Counts::kept`, given back when the last copy in it
/// and the heap's turn as the one placed in are over.
struct Book {
    counts: &'static Counts,
}

impl Drop for Book {
    fn drop(&mut self) {
        self.counts.kept.fetch_sub(HEAP, Relaxed);
    }
}

/// A copy's place: kept with the copy, it counts the copy's bytes as alive
/// and its heap as kept until the copy is let go.
pub(crate) struct Placed {
    book: Arc<Book>,
    bytes: u64,
}

impl Drop for Placed {
    fn drop(&mut self) {
        self.book.counts.live.fetch_sub(self.bytes, Relaxed);
    }
}

/// Where in a heap whose next free offset is `next` a buffer of `size`
/// bytes goes (the offset, and the next free one after it); `None` if it
/// does not fit.
fn fit(next: u64, size: u64) -> Option<(u64, u64)> {
    let at = next.checked_next_multiple_of(ALIGN)?;
    let end = at.checked_add(size.checked_next_multiple_of(ALIGN)?)?;
    (end <= HEAP).then_some((at, end))
}

/// Whether one more heap may be made for a copy of `size` bytes, with
/// `live` bytes of copies alive and `kept` bytes of heaps kept.
fn may_grow(live: u64, kept: u64, size: u64) -> bool {
    kept.saturating_add(HEAP)
        <= live
            .saturating_add(size)
            .saturating_mul(2)
            .saturating_add(SLACK)
}

/// The heap placed in now, and its next free offset.
struct Now<H> {
    heap: H,
    next: u64,
    book: Arc<Book>,
}

/// The heaps copies are placed in, of `H` (a host heap; a stand-in in the
/// tests).
struct Slabs<H> {
    counts: &'static Counts,
    now: Option<Now<H>>,
    /// True while one thread is creating a new heap outside the lock.
    growing: bool,
}

/// One pool's serialized heap state and wakeup for threads waiting on an
/// in-flight heap creation.
struct Pool<H> {
    slabs: Mutex<Slabs<H>>,
    grown: Condvar,
}

impl<H> Pool<H> {
    const fn new(counts: &'static Counts) -> Self {
        Self {
            slabs: Mutex::new(Slabs {
                counts,
                now: None,
                growing: false,
            }),
            grown: Condvar::new(),
        }
    }
}

/// Outcome of checking whether a new heap may be made after `self.now` could
/// not fit the copy.
enum GrowPlan<H> {
    /// The kept-heap bound forbids another heap; drop any detached heap
    /// outside the lock.
    Capped(Option<H>),
    /// Caller may create a new heap outside the lock after dropping any
    /// detached heap.
    Grow(Option<H>),
}

/// Outcome of installing a newly created heap under lock; every returned heap
/// must be dropped after releasing the lock.
struct Installed<H> {
    placed: Option<(H, u64, Placed)>,
    unused: Option<H>,
    old_now: Option<H>,
    retired: Option<H>,
}

/// What a placement gave: the heap, the offset and the place to keep with
/// the copy (`None`: commit it on its own), and the heap placed in before,
/// if it was let go, to drop once the lock is let go: it may be the last
/// reference to the heap, and its release waits in the driver.
#[cfg(test)]
struct Placing<H> {
    placed: Option<(H, u64, Placed)>,
    gone: Option<H>,
}

impl<H: Clone> Slabs<H> {
    /// Places `bytes` (already aligned to `ALIGN`) in `self.now` if it fits.
    fn try_place_in_now(&mut self, bytes: u64) -> Option<(H, u64, Placed)> {
        let counts = self.counts;
        let n = self.now.as_mut()?;
        let (at, end) = fit(n.next, bytes)?;
        n.next = end;
        counts.live.fetch_add(bytes, Relaxed);
        let placed = Placed {
            book: n.book.clone(),
            bytes,
        };
        Some((n.heap.clone(), at, placed))
    }

    /// Detaches `self.now` when every copy placed in it has already been
    /// dropped (`Arc::strong_count(&n.book) == 1`) or it is 100% full
    /// (`fit(n.next, ALIGN).is_none()`). Drops `book` under lock so
    /// `counts.kept` reflects an empty freed heap before `may_grow` runs, while
    /// returning `heap` to be dropped outside the lock. Partially-filled
    /// non-empty slabs stay intact so smaller copies still fit.
    fn take_empty_or_full_now(&mut self) -> Option<H> {
        let detach = self.now.as_ref().is_some_and(|n| {
            Arc::strong_count(&n.book) == 1 || fit(n.next, ALIGN).is_none()
        });
        if !detach {
            return None;
        }
        let Now { heap, book, .. } = self.now.take()?;
        drop(book);
        Some(heap)
    }

    /// Called after `try_place_in_now` misses: detaches any empty or 100%-full
    /// `self.now` before checking `may_grow`.
    fn prepare_grow(&mut self, bytes: u64) -> GrowPlan<H> {
        let counts = self.counts;
        let retired = self.take_empty_or_full_now();
        if !may_grow(counts.live.load(Relaxed), counts.kept.load(Relaxed), bytes) {
            return GrowPlan::Capped(retired);
        }
        GrowPlan::Grow(retired)
    }

    /// Re-checks `self.now` and `may_grow` under lock after an unlocked `make()`,
    /// installing `heap` only if still needed and within the bound. Returns any
    /// discarded, replaced, or retired heap for drop outside the lock.
    fn install_and_place(&mut self, bytes: u64, heap: H) -> Installed<H> {
        if let Some(hit) = self.try_place_in_now(bytes) {
            return Installed {
                placed: Some(hit),
                unused: Some(heap),
                old_now: None,
                retired: None,
            };
        }
        let counts = self.counts;
        let retired = self.take_empty_or_full_now();
        if !may_grow(counts.live.load(Relaxed), counts.kept.load(Relaxed), bytes) {
            return Installed {
                placed: None,
                unused: Some(heap),
                old_now: None,
                retired,
            };
        }
        let Some((at, end)) = fit(0, bytes) else {
            return Installed {
                placed: None,
                unused: Some(heap),
                old_now: None,
                retired,
            };
        };
        // The last heap is let go here: the copies in it hold it. Its book
        // goes now (an atomic); the heap after the lock.
        let old_now = self.now.take().map(|Now { heap, book, .. }| {
            drop(book);
            heap
        });
        counts.kept.fetch_add(HEAP, Relaxed);
        let book = Arc::new(Book { counts });
        counts.live.fetch_add(bytes, Relaxed);
        let placed = Placed {
            book: book.clone(),
            bytes,
        };
        self.now = Some(Now {
            heap: heap.clone(),
            next: end,
            book,
        });
        Installed {
            placed: Some((heap, at, placed)),
            unused: None,
            old_now,
            retired,
        }
    }

    #[cfg(test)]
    fn place(&mut self, size: u64, make: impl FnOnce() -> Option<H>) -> Placing<H> {
        let mut out = Placing { placed: None, gone: None };
        if size == 0 || size > LARGEST {
            return out;
        }
        let bytes = size.next_multiple_of(ALIGN);
        if let Some(hit) = self.try_place_in_now(bytes) {
            out.placed = Some(hit);
            return out;
        }
        match self.prepare_grow(bytes) {
            GrowPlan::Capped(retired) => {
                out.gone = retired;
                out
            }
            GrowPlan::Grow(retired) => {
                out.gone = retired;
                let Some(heap) = make() else {
                    out.placed = self.try_place_in_now(bytes);
                    if out.placed.is_none() {
                        out.gone = out.gone.or_else(|| self.take_empty_or_full_now());
                    }
                    return out;
                };
                let installed = self.install_and_place(bytes, heap);
                out.placed = installed.placed;
                out.gone = out.gone.or(installed.old_now).or(installed.retired);
                out
            }
        }
    }
}

/// Clears `Slabs::growing` and wakes all waiters if the grower exits early
/// (including a panic inside `make()` or while dropping a retired heap).
struct GrowGuard<'a, H> {
    pool: &'a Pool<H>,
    active: bool,
}

impl<'a, H> GrowGuard<'a, H> {
    fn new(pool: &'a Pool<H>) -> Self {
        Self { pool, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl<H> Drop for GrowGuard<'_, H> {
    fn drop(&mut self) {
        if self.active {
            {
                let mut guard = self.pool.slabs.lock().unwrap_or_else(|e| e.into_inner());
                guard.growing = false;
            }
            self.pool.grown.notify_all();
        }
    }
}

fn place_unlocked<H: Clone>(
    pool: &Pool<H>,
    size: u64,
    make: impl FnOnce() -> Option<H>,
) -> Option<(H, u64, Placed)> {
    if size == 0 || size > LARGEST {
        return None;
    }
    let bytes = size.next_multiple_of(ALIGN);
    let retired = {
        let mut guard = pool.slabs.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // Copies that fit in a partially-filled `now` proceed immediately
            // even while another thread is creating a new heap.
            if let Some(hit) = guard.try_place_in_now(bytes) {
                return Some(hit);
            }
            if guard.growing {
                guard = pool.grown.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            match guard.prepare_grow(bytes) {
                GrowPlan::Capped(retired) => {
                    drop(guard);
                    drop(retired);
                    return None;
                }
                GrowPlan::Grow(retired) => {
                    guard.growing = true;
                    break retired;
                }
            }
        }
    };
    let mut grow = GrowGuard::new(pool);
    drop(retired);
    // Create the 16 MiB heap outside the lock so concurrent placers never
    // stall on WDDM CreateHeap, then re-check both `now` and `may_grow`.
    let Some(heap) = make() else {
        let (hit, retired_after) = {
            let mut guard = pool.slabs.lock().unwrap_or_else(|e| e.into_inner());
            let hit = guard.try_place_in_now(bytes);
            let retired_after = if hit.is_none() {
                guard.take_empty_or_full_now()
            } else {
                None
            };
            guard.growing = false;
            grow.disarm();
            (hit, retired_after)
        };
        pool.grown.notify_all();
        drop(retired_after);
        return hit;
    };
    let installed = {
        let mut guard = pool.slabs.lock().unwrap_or_else(|e| e.into_inner());
        let installed = guard.install_and_place(bytes, heap);
        guard.growing = false;
        grow.disarm();
        installed
    };
    pool.grown.notify_all();
    drop(installed.unused);
    drop(installed.old_now);
    drop(installed.retired);
    installed.placed
}

static DEFAULT_SLABS: Pool<ID3D12Heap> = Pool::new(&DEFAULT_COUNTS);

static SHARED_SLABS: Pool<ID3D12Heap> = Pool::new(&SHARED_COUNTS);

/// A device-local heap and offset in it, never placed before, for a buffer of
/// `size` bytes, and the place to keep with the copy; `None` for a copy to
/// commit on its own.
pub(crate) fn place(size: u64) -> Option<(ID3D12Heap, u64, Placed)> {
    place_unlocked(&DEFAULT_SLABS, size, make_default)
}

/// A CPU-visible `WRITE_BACK` L0 heap and offset in it, never placed before,
/// for a mirrored buffer of `size` bytes; `None` to commit on its own.
pub(crate) fn place_shared(size: u64) -> Option<(ID3D12Heap, u64, Placed)> {
    place_unlocked(&SHARED_SLABS, size, make_shared)
}

fn make_default() -> Option<ID3D12Heap> {
    make_heap(
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        crate::residency::Priority::Elevated,
        &DEFAULT_COUNTS,
        &DEFAULT_SAID,
        "host copies of memory the GPU owns",
    )
}

fn make_shared() -> Option<ID3D12Heap> {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0,
    };
    make_heap(
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        crate::residency::Priority::Low,
        &SHARED_COUNTS,
        &SHARED_SAID,
        "host copies of mirrored buffers (shared)",
    )
}

/// Per pool: whether a refused heap was logged already, so each pool says so
/// once.
static DEFAULT_SAID: std::sync::Once = std::sync::Once::new();
static SHARED_SAID: std::sync::Once = std::sync::Once::new();

fn make_heap(
    properties: D3D12_HEAP_PROPERTIES,
    priority: crate::residency::Priority,
    counts: &Counts,
    said: &'static std::sync::Once,
    label: &'static str,
) -> Option<ID3D12Heap> {
    let host = crate::host::host()?;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: properties,
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        said.call_once(|| {
            tracing::warn!(error = ?made.err(), "host copies: no heap to place them in ({label}): each is made on its own (said once)")
        });
        return None;
    };
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    crate::residency::set_heap(&host.device, &heap, priority);
    crate::host::name(&heap, || label.to_owned());
    tracing::debug!(
        live_mb = counts.live.load(Relaxed) >> 20,
        kept_mb = (counts.kept.load(Relaxed) + HEAP) >> 20,
        "host copies: a heap made ({label})"
    );
    Some(heap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts() -> &'static Counts {
        Box::leak(Box::default())
    }

    #[test]
    fn copies_are_placed_one_after_another_on_64_kib() {
        assert_eq!(fit(0, 1), Some((0, ALIGN)));
        assert_eq!(fit(ALIGN, 3 * ALIGN), Some((ALIGN, 4 * ALIGN)));
        assert_eq!(fit(ALIGN + 1, ALIGN), Some((2 * ALIGN, 3 * ALIGN)));
    }

    #[test]
    fn a_copy_that_does_not_fit_asks_for_a_new_heap() {
        assert_eq!(fit(HEAP - ALIGN, ALIGN), Some((HEAP - ALIGN, HEAP)));
        assert_eq!(fit(HEAP - ALIGN, ALIGN + 1), None);
        assert_eq!(fit(HEAP, 1), None);
        assert_eq!(fit(u64::MAX - 1, ALIGN), None);
    }

    #[test]
    fn the_largest_copy_fits_a_fresh_heap_many_times() {
        const { assert!(LARGEST <= HEAP / 16) };
        assert_eq!(fit(0, LARGEST), Some((0, LARGEST)));
    }

    #[test]
    fn copies_and_heaps_are_counted_until_let_go() {
        let c = counts();
        let mut slabs = Slabs::<u32> {
            counts: c,
            now: None,
            growing: false,
        };
        let a = slabs.place(1, || Some(1)).placed.unwrap();
        let b = slabs.place(ALIGN + 1, || unreachable!()).placed.unwrap();
        assert_eq!((a.0, a.1, b.0, b.1), (1, 0, 1, ALIGN));
        assert_eq!(
            (c.live.load(Relaxed), c.kept.load(Relaxed)),
            (3 * ALIGN, HEAP)
        );
        assert!(slabs.place(LARGEST + 1, || unreachable!()).placed.is_none());
        drop((a, b));
        assert_eq!(c.live.load(Relaxed), 0);
        // The heap placed in now is still kept.
        assert_eq!(c.kept.load(Relaxed), HEAP);
        slabs.now = None;
        assert_eq!(c.kept.load(Relaxed), 0);
    }

    /// The heap let go for a new one comes back to the caller (to be
    /// dropped after the lock), also when no new heap may be made; its
    /// share of the heaps kept goes at once.
    #[test]
    fn the_heap_let_go_is_handed_back() {
        let c = counts();
        let mut slabs = Slabs::<u32> {
            counts: c,
            now: None,
            growing: false,
        };
        let first = slabs.place(LARGEST, || Some(1));
        assert!(first.gone.is_none());
        let (_, _, keep) = first.placed.unwrap();
        // Fill heap 1, then one more: heap 2 is made and heap 1 handed back.
        let mut alive = vec![keep];
        while slabs.now.as_ref().is_some_and(|n| fit(n.next, LARGEST).is_some()) {
            alive.push(slabs.place(LARGEST, || unreachable!()).placed.unwrap().2);
        }
        let second = slabs.place(LARGEST, || Some(2));
        assert_eq!(second.gone, Some(1));
        assert_eq!(second.placed.as_ref().map(|p| (p.0, p.1)), Some((2, 0)));
        drop(alive);
        drop(second);
        // No new heap may be made (nothing alive, the bound reached): the
        // heap let go still comes back.
        c.kept.store(4 * HEAP + SLACK, Relaxed);
        while slabs.now.as_ref().is_some_and(|n| fit(n.next, LARGEST).is_some()) {
            drop(slabs.place(LARGEST, || unreachable!()));
        }
        let refused = slabs.place(LARGEST, || unreachable!());
        assert!(refused.placed.is_none());
        assert_eq!(refused.gone, Some(2));
    }

    /// Places 200,000 copies of 64 KiB, the `n`th let go `life(n)` copies
    /// later (never for `None`), and checks after each that the heaps kept
    /// stay within twice the most copies alive so far, the slack and the
    /// heap being filled. Returns the copies placed, those left to commit,
    /// and the bytes of copies alive and of heaps kept at the end.
    fn churn(life: impl Fn(u32) -> Option<u32>) -> (u32, u32, u64, u64) {
        let c = counts();
        let mut slabs = Slabs::<u32> {
            counts: c,
            now: None,
            growing: false,
        };
        let mut alive: std::collections::BTreeMap<u32, Vec<Placed>> = Default::default();
        let mut forever = Vec::new();
        let (mut placed, mut committed, mut most) = (0, 0, 0);
        for n in 0..200_000u32 {
            alive.remove(&n);
            match slabs.place(ALIGN, || Some(n)).placed {
                Some((_, _, p)) => {
                    placed += 1;
                    match life(n) {
                        Some(l) => alive.entry(n + l.max(1)).or_default().push(p),
                        None => forever.push(p),
                    }
                }
                None => committed += 1,
            }
            let (live, kept) = (c.live.load(Relaxed), c.kept.load(Relaxed));
            most = most.max(live);
            assert!(
                kept <= 2 * most + SLACK + HEAP,
                "kept {kept} most alive {most} at {n}"
            );
        }
        (
            placed,
            committed,
            c.live.load(Relaxed),
            c.kept.load(Relaxed),
        )
    }

    /// Copies let go after a few hundred others, as a frame's are: all are
    /// placed.
    #[test]
    fn short_lived_copies_are_all_placed() {
        let (placed, committed, _, kept) = churn(|n| Some(200 + n % 300));
        assert_eq!((placed, committed), (200_000, 0));
        // The copies of about two heaps alive at the end.
        assert!(kept <= 3 * HEAP, "kept {kept}");
    }

    /// Lifetimes from one copy to about 100,000, spread: the heaps kept stay
    /// within the bound, and every copy is placed or committed.
    #[test]
    fn staggered_lifetimes_stay_within_the_bound() {
        let (placed, committed, _, _) = churn(|n| Some(n.wrapping_mul(2_654_435_761) % 100_000));
        assert_eq!(placed + committed, 200_000);
    }

    /// One copy in seven kept for good pins every heap: past the bound the
    /// rest are committed on their own, and the heaps kept stay within it.
    #[test]
    fn copies_kept_for_good_fall_back_to_their_own_buffers() {
        let (placed, committed, _, _) = churn(|n| (n % 7 != 0).then_some(300));
        assert!(
            placed > 0 && committed > 0,
            "placed {placed} committed {committed}"
        );
    }

    #[test]
    fn install_and_place_reuses_winning_heap_and_capped_detaches_full_only() {
        let c = counts();
        let pool = Pool::<u32>::new(c);

        let mut g = pool.slabs.lock().unwrap();
        assert!(matches!(g.prepare_grow(ALIGN), GrowPlan::Grow(None)));
        drop(g);

        let mut g = pool.slabs.lock().unwrap();
        let first = g.install_and_place(ALIGN, 101);
        let placed1 = first.placed.unwrap();
        assert_eq!((placed1.0, placed1.1), (101, 0));
        assert!(first.unused.is_none());

        // Second arrival finds `101` already installed and places there without
        // replacing `101`; `202` is returned to drop outside the lock.
        let second = g.install_and_place(ALIGN, 202);
        let placed2 = second.placed.unwrap();
        assert_eq!((placed2.0, placed2.1), (101, ALIGN));
        assert_eq!(second.unused, Some(202));
        assert_eq!(c.kept.load(Relaxed), HEAP);
        drop(g);
        drop((placed1, placed2));
        drop(pool);
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));

        // When capped: a partially-filled non-empty `self.now` stays intact so
        // smaller copies still fit, while a 100%-full `self.now` is detached
        // (dropping `book` under lock and returning its `heap` to drop unlocked).
        let c2 = counts();
        c2.kept.fetch_add(4 * HEAP + SLACK, Relaxed);
        let book_partial = Arc::new(Book { counts: c2 });
        let _pin_partial = book_partial.clone();
        let mut partial_slabs = Slabs::<u32> {
            counts: c2,
            now: Some(Now {
                heap: 303,
                next: HEAP - ALIGN,
                book: book_partial,
            }),
            growing: false,
        };
        assert!(matches!(
            partial_slabs.prepare_grow(LARGEST),
            GrowPlan::Capped(None)
        ));
        assert_eq!(partial_slabs.now.as_ref().unwrap().heap, 303);

        let capped_partial = partial_slabs.install_and_place(LARGEST, 404);
        assert!(capped_partial.placed.is_none());
        assert_eq!(capped_partial.unused, Some(404));
        assert!(capped_partial.old_now.is_none());
        assert!(capped_partial.retired.is_none());
        assert_eq!(partial_slabs.now.as_ref().unwrap().heap, 303);

        // Smaller copy still fits into the preserved partially-filled slab,
        // filling it to 100%.
        let fill_last = partial_slabs.try_place_in_now(ALIGN).unwrap();
        assert_eq!((fill_last.0, fill_last.1), (303, HEAP - ALIGN));

        // Now 100% full (`fit(n.next, ALIGN).is_none()`): capped check must
        // detach `self.now` and hand back `303` instead of pinning it.
        assert!(matches!(
            partial_slabs.prepare_grow(ALIGN),
            GrowPlan::Capped(Some(303))
        ));
        assert!(partial_slabs.now.is_none());

        // Same contract in `install_and_place` if `self.now` became 100% full
        // before `install_and_place` ran under cap.
        let book_full = Arc::new(Book { counts: c2 });
        let _pin_full = book_full.clone();
        let mut full_slabs = Slabs::<u32> {
            counts: c2,
            now: Some(Now {
                heap: 505,
                next: HEAP,
                book: book_full,
            }),
            growing: false,
        };
        let capped_full = full_slabs.install_and_place(ALIGN, 606);
        assert!(capped_full.placed.is_none());
        assert_eq!(capped_full.unused, Some(606));
        assert!(capped_full.old_now.is_none());
        assert_eq!(capped_full.retired, Some(505));
        assert!(full_slabs.now.is_none());
    }

    #[test]
    fn default_and_shared_pools_keep_independent_counts() {
        let default_before = (
            DEFAULT_COUNTS.live.load(Relaxed),
            DEFAULT_COUNTS.kept.load(Relaxed),
        );
        let shared_before = (
            SHARED_COUNTS.live.load(Relaxed),
            SHARED_COUNTS.kept.load(Relaxed),
        );
        let shared_pool = Pool::<u32>::new(&SHARED_COUNTS);
        let got = place_unlocked(&shared_pool, ALIGN, || Some(77)).unwrap();
        assert_eq!(got.0, 77);
        assert_eq!(
            (
                DEFAULT_COUNTS.live.load(Relaxed),
                DEFAULT_COUNTS.kept.load(Relaxed),
            ),
            default_before
        );
        assert_eq!(SHARED_COUNTS.live.load(Relaxed), shared_before.0 + ALIGN);
        assert_eq!(SHARED_COUNTS.kept.load(Relaxed), shared_before.1 + HEAP);
        drop(got);
        drop(shared_pool);
        assert_eq!(SHARED_COUNTS.live.load(Relaxed), shared_before.0);
        assert_eq!(SHARED_COUNTS.kept.load(Relaxed), shared_before.1);
    }

    /// The debug layer's stored messages of severity warning or worse, as
    /// text; the queue is emptied.
    fn warnings_or_worse(queue: &windows::Win32::Graphics::Direct3D12::ID3D12InfoQueue) -> Vec<String> {
        use windows::Win32::Graphics::Direct3D12::{D3D12_MESSAGE, D3D12_MESSAGE_SEVERITY_WARNING};
        let mut said = Vec::new();
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                        let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                        said.push(format!("{}: {}", m.Severity.0, String::from_utf8_lossy(text).trim_end_matches('\0')));
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        said
    }

    /// Copies placed in both pools, as `crate::shadow` places them
    /// (`owned_copy`: a device-local unordered-access buffer;
    /// `mirrored`: a mapped `WRITE_BACK` L0 buffer), held by their heaps,
    /// past more than one heap each, then let go out of order: the debug
    /// layer says nothing. Run alone: the host is made with the debug layer
    /// on, and the pools' counts are the process's.
    #[test]
    #[ignore = "requires D3D12 with the debug layer (Graphics Tools); run alone"]
    fn placed_copies_of_both_pools_draw_no_debug_layer_message() {
        use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
        use windows::core::Interface;
        // SAFETY: set before the host is made, on the one test thread that uses it.
        unsafe { std::env::set_var("LARP_D3D12_DEBUG", "1") };
        let Some(host) = crate::host::host() else {
            eprintln!("skipping placed_copies_of_both_pools_draw_no_debug_layer_message: no D3D12 host available");
            return;
        };
        let Ok(queue) = host.device.cast::<windows::Win32::Graphics::Direct3D12::ID3D12InfoQueue>() else {
            eprintln!(
                "skipping placed_copies_of_both_pools_draw_no_debug_layer_message: ID3D12InfoQueue unavailable (D3D12 Debug Layer / Graphics Tools not enabled)"
            );
            return;
        };
        let _ = warnings_or_worse(&queue);
        let sizes = [ALIGN, 300 << 10, LARGEST, 5 << 10, 700 << 10];
        let (mut default_heaps, mut shared_heaps) = (Vec::new(), Vec::new());
        let mut copies: Vec<(ID3D12Resource, Placed)> = Vec::new();
        for i in 0..48 {
            let size = sizes[i % sizes.len()];
            let (heap, offset, placed) = place(size).expect("a default heap");
            let buffer = host.uav_buffer_from(&heap, offset, size).expect("a placed buffer");
            assert!(crate::poolheap::hold(&buffer, &heap));
            if !default_heaps.iter().any(|h: &ID3D12Heap| h.as_raw() == heap.as_raw()) {
                default_heaps.push(heap.clone());
            }
            copies.push((buffer, placed));

            let (heap, offset, placed) = place_shared(size).expect("a shared heap");
            let (buffer, data) = host.shared_buffer_from(&heap, offset, size).expect("a placed mapped buffer");
            assert!(crate::poolheap::hold(&buffer, &heap));
            // SAFETY: the mapping covers `size` bytes; a heap's range is
            // zeroed when made and never placed twice.
            unsafe {
                assert_eq!(*data, 0, "a fresh range starts zeroed");
                std::ptr::write_bytes(data, i as u8 + 1, size as usize);
                assert_eq!(*data.add(size as usize - 1), i as u8 + 1);
            }
            if !shared_heaps.iter().any(|h: &ID3D12Heap| h.as_raw() == heap.as_raw()) {
                shared_heaps.push(heap.clone());
            }
            copies.push((buffer, placed));
        }
        assert!(default_heaps.len() > 1, "the copies did not pass one default heap");
        assert!(shared_heaps.len() > 1, "the copies did not pass one shared heap");
        // The heaps live on only in the copies that hold them.
        drop(default_heaps);
        drop(shared_heaps);
        assert_eq!(warnings_or_worse(&queue), Vec::<String>::new(), "placing");
        // Out of order: every third, then the rest from the back.
        let mut rest = Vec::new();
        for (i, copy) in copies.into_iter().enumerate() {
            if i % 3 == 0 {
                drop(copy);
            } else {
                rest.push(copy);
            }
        }
        while let Some(copy) = rest.pop() {
            drop(copy);
        }
        assert_eq!(warnings_or_worse(&queue), Vec::<String>::new(), "letting go");
        // Small mirrored buffers allocated before and after an older copy retires
        // must each receive a fresh zeroed range and never alias or contaminate.
        let (heap_a, off_a, placed_a) = place_shared(ALIGN).expect("mirrored A");
        let (buf_a, ptr_a) = host.shared_buffer_from(&heap_a, off_a, ALIGN).expect("mapped A");
        assert!(crate::poolheap::hold(&buf_a, &heap_a));
        // SAFETY: `ptr_a` maps `ALIGN` bytes of a newly placed range.
        let slice_a = unsafe { std::slice::from_raw_parts_mut(ptr_a, ALIGN as usize) };
        assert!(slice_a.iter().all(|&b| b == 0), "mirrored A must start zeroed");
        slice_a.fill(0xA5);

        // Allocate B while A is still live (simulating before GPU retirement).
        let (heap_b, off_b, placed_b) = place_shared(ALIGN).expect("mirrored B");
        let (buf_b, ptr_b) = host.shared_buffer_from(&heap_b, off_b, ALIGN).expect("mapped B");
        assert!(crate::poolheap::hold(&buf_b, &heap_b));
        if heap_a.as_raw() == heap_b.as_raw() {
            assert_ne!(off_a, off_b, "concurrent mirrored buffers must not share an offset");
        }
        // SAFETY: `ptr_b` maps `ALIGN` bytes of a distinct range.
        let slice_b = unsafe { std::slice::from_raw_parts_mut(ptr_b, ALIGN as usize) };
        assert!(slice_b.iter().all(|&b| b == 0), "mirrored B must start zeroed");
        slice_b.fill(0x5A);
        assert!(slice_a.iter().all(|&b| b == 0xA5), "writing B must not affect A");

        // Retire A, then allocate C and verify fresh zeroed memory and B intact.
        drop((buf_a, placed_a, heap_a));
        assert!(slice_b.iter().all(|&b| b == 0x5A), "retiring A must not affect B");

        let (heap_c, off_c, placed_c) = place_shared(ALIGN).expect("mirrored C");
        let (buf_c, ptr_c) = host.shared_buffer_from(&heap_c, off_c, ALIGN).expect("mapped C");
        assert!(crate::poolheap::hold(&buf_c, &heap_c));
        if heap_b.as_raw() == heap_c.as_raw() {
            assert_ne!(off_b, off_c, "post-retire mirrored C must not share B's offset");
        }
        // SAFETY: `ptr_c` maps `ALIGN` bytes of a fresh range.
        let slice_c = unsafe { std::slice::from_raw_parts_mut(ptr_c, ALIGN as usize) };
        assert!(slice_c.iter().all(|&b| b == 0), "mirrored C must start zeroed");
        slice_c.fill(0x3C);
        assert!(slice_b.iter().all(|&b| b == 0x5A), "writing C must not affect B");
        assert!(slice_c.iter().all(|&b| b == 0x3C));

        drop((buf_b, placed_b, heap_b));
        drop((buf_c, placed_c, heap_c));
        assert_eq!(warnings_or_worse(&queue), Vec::<String>::new(), "mirrored lifecycle");
        // SAFETY: the device made above.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        // The control, last: a placement off 64 KiB, which the layer reports.
        let (heap, offset, _placed) = place(ALIGN).expect("a default heap");
        assert!(host.uav_buffer_from(&heap, offset + 256, ALIGN).is_none());
        assert!(!warnings_or_worse(&queue).is_empty(), "the debug layer is not on: the test told nothing");
    }

    #[test]
    fn empty_full_now_heap_is_retired_before_may_grow_check() {
        let c = counts();
        let pool = Pool::<u32>::new(c);
        let next_id = AtomicU64::new(1);
        let make = || Some(next_id.fetch_add(1, Relaxed) as u32);

        // Pin 3 older heaps with 1 small copy each (live = 192 KiB, kept = 48 MiB).
        let mut pinned = Vec::new();
        for _ in 0..3 {
            let keep = place_unlocked(&pool, ALIGN, make).unwrap();
            pinned.push(keep);
            drop(place_unlocked(&pool, LARGEST - ALIGN, make).unwrap());
            for _ in 0..((HEAP / LARGEST) - 1) {
                drop(place_unlocked(&pool, LARGEST, make).unwrap());
            }
        }
        assert_eq!(c.kept.load(Relaxed), 3 * HEAP);
        assert_eq!(c.live.load(Relaxed), 3 * ALIGN);

        // Fill a 4th heap (`self.now`) to capacity, then drop all its copies.
        // Without retiring the empty `self.now`, `kept = 64 MiB` would fail
        // `may_grow` (`64 + 16 = 80 MiB > 2*(192 KiB + 1 MiB) + 64 MiB`).
        for _ in 0..(HEAP / LARGEST) {
            drop(place_unlocked(&pool, LARGEST, make).unwrap());
        }
        assert_eq!(c.kept.load(Relaxed), 4 * HEAP);
        assert_eq!(c.live.load(Relaxed), 3 * ALIGN);

        // Next placement must detach the empty 4th heap first so `kept` drops
        // to 48 MiB and the 5th heap is allowed.
        let fifth = place_unlocked(&pool, LARGEST, make)
            .expect("empty full now heap should be retired before may_grow");
        assert_eq!(fifth.0, 5);
        assert_eq!(fifth.1, 0);
        assert_eq!(c.kept.load(Relaxed), 4 * HEAP);
        assert_eq!(c.live.load(Relaxed), 3 * ALIGN + LARGEST);
        drop(fifth);
        drop(pinned);
        drop(pool);
        assert_eq!(c.kept.load(Relaxed), 0);
        assert_eq!(c.live.load(Relaxed), 0);
    }

    #[derive(Clone)]
    struct ProbeHeap {
        id: u32,
        pool: std::sync::Weak<Pool<ProbeHeap>>,
        unlocked_drops: Arc<AtomicU64>,
        locked_drops: Arc<AtomicU64>,
    }

    impl Drop for ProbeHeap {
        fn drop(&mut self) {
            if let Some(pool) = self.pool.upgrade() {
                if pool.slabs.try_lock().is_ok() {
                    self.unlocked_drops.fetch_add(1, Relaxed);
                } else {
                    self.locked_drops.fetch_add(1, Relaxed);
                }
            }
        }
    }

    #[test]
    fn place_unlocked_runs_make_and_heap_drops_without_holding_lock() {
        let c = counts();
        let pool = Arc::new(Pool::<ProbeHeap>::new(c));
        let unlocked_drops = Arc::new(AtomicU64::new(0));
        let locked_drops = Arc::new(AtomicU64::new(0));
        let next_id = AtomicU64::new(1);

        let make_probe = || {
            assert!(
                pool.slabs.try_lock().is_ok(),
                "pool mutex must not be held inside make()"
            );
            Some(ProbeHeap {
                id: next_id.fetch_add(1, Relaxed) as u32,
                pool: Arc::downgrade(&pool),
                unlocked_drops: unlocked_drops.clone(),
                locked_drops: locked_drops.clone(),
            })
        };

        // 1. Fill heap 1 to 100%, then roll over to heap 2 (retired full `now` drop).
        let mut live = Vec::new();
        for _ in 0..(HEAP / LARGEST) {
            live.push(place_unlocked(&pool, LARGEST, make_probe).unwrap());
        }
        assert_eq!(live[0].0.id, 1);
        let drops_before = unlocked_drops.load(Relaxed);
        let h2_first = place_unlocked(&pool, LARGEST, make_probe).unwrap();
        assert_eq!(h2_first.0.id, 2);
        assert!(
            unlocked_drops.load(Relaxed) > drops_before,
            "retired full heap 1 must drop outside the lock"
        );
        assert_eq!(locked_drops.load(Relaxed), 0);

        // 2. Partially fill heap 2 (`HEAP - ALIGN`), then request `LARGEST`
        //    to trigger rollover (replaced partial `old_now` drop).
        let mut h2_live = vec![h2_first];
        for _ in 1..((HEAP / LARGEST) - 1) {
            h2_live.push(place_unlocked(&pool, LARGEST, make_probe).unwrap());
        }
        for _ in 0..((LARGEST / ALIGN) - 1) {
            h2_live.push(place_unlocked(&pool, ALIGN, make_probe).unwrap());
        }
        let drops_before = unlocked_drops.load(Relaxed);
        let h3_first = place_unlocked(&pool, LARGEST, make_probe).unwrap();
        assert_eq!(h3_first.0.id, 3);
        assert!(
            unlocked_drops.load(Relaxed) > drops_before,
            "replaced partial heap 2 must drop outside the lock"
        );
        assert_eq!(locked_drops.load(Relaxed), 0);

        // 3. Unused newly-created heap drop: fill heap 3 to 100%, then during
        //    `make()` install a winning heap 99 into `pool.slabs` so the heap
        //    returned by `make()` is discarded as `unused` outside the lock.
        let mut h3_live = vec![h3_first];
        for _ in 1..(HEAP / LARGEST) {
            h3_live.push(place_unlocked(&pool, LARGEST, make_probe).unwrap());
        }
        let drops_before = unlocked_drops.load(Relaxed);
        let racer_placed = place_unlocked(&pool, LARGEST, || {
            let mut g = pool
                .slabs
                .try_lock()
                .expect("pool mutex must be free inside make()");
            c.kept.fetch_add(HEAP, Relaxed);
            let book = Arc::new(Book { counts: c });
            g.now = Some(Now {
                heap: ProbeHeap {
                    id: 99,
                    pool: Arc::downgrade(&pool),
                    unlocked_drops: unlocked_drops.clone(),
                    locked_drops: locked_drops.clone(),
                },
                next: 0,
                book,
            });
            drop(g);
            Some(ProbeHeap {
                id: 100,
                pool: Arc::downgrade(&pool),
                unlocked_drops: unlocked_drops.clone(),
                locked_drops: locked_drops.clone(),
            })
        })
        .unwrap();
        assert_eq!(racer_placed.0.id, 99);
        assert_eq!(racer_placed.1, 0);
        assert!(
            unlocked_drops.load(Relaxed) > drops_before,
            "unused heap 100 must drop outside the lock"
        );
        assert_eq!(locked_drops.load(Relaxed), 0);

        // 4. Capped pool: keep partially-filled non-empty `self.now` intact so
        //    smaller copies fit, then detach 100%-full `self.now` and drop its
        //    heap outside the lock.
        drop(live);
        drop(h2_live);
        drop(h3_live);
        // Pin 4 heaps (only 1 `ALIGN` copy each) + heap 99 already in `now`.
        let mut h99_live = vec![racer_placed];
        for _ in 1..((HEAP / LARGEST) - 1) {
            drop(place_unlocked(&pool, LARGEST, make_probe).unwrap());
        }
        for _ in 0..((LARGEST / ALIGN) - 1) {
            drop(place_unlocked(&pool, ALIGN, make_probe).unwrap());
        }
        // Now heap 99 is at `HEAP - ALIGN` with 1 live copy; add 4 pinned heaps'
        // worth of kept budget so `may_grow` is false.
        let extra_kept = 4 * HEAP + SLACK;
        c.kept.fetch_add(extra_kept, Relaxed);
        assert!(place_unlocked(&pool, LARGEST, || unreachable!("capped")).is_none());
        assert_eq!(
            pool.slabs.lock().unwrap().now.as_ref().unwrap().heap.id,
            99,
            "partially-filled non-empty slab must remain intact when capped"
        );
        // Smaller copy still fits into heap 99, filling it to 100%.
        let last_slot = place_unlocked(&pool, ALIGN, || unreachable!("fits in partial now")).unwrap();
        assert_eq!((last_slot.0.id, last_slot.1), (99, HEAP - ALIGN));
        h99_live.push(last_slot);

        // Now heap 99 is 100% full and still capped: must detach and drop unlocked.
        let drops_before = unlocked_drops.load(Relaxed);
        assert!(place_unlocked(&pool, ALIGN, || unreachable!("capped")).is_none());
        assert!(
            pool.slabs.lock().unwrap().now.is_none(),
            "100%-full slab must be detached when capped"
        );
        assert!(
            unlocked_drops.load(Relaxed) > drops_before,
            "detached full slab handle must drop outside the lock"
        );
        assert_eq!(locked_drops.load(Relaxed), 0);

        drop(h99_live);
        c.kept.fetch_sub(extra_kept, Relaxed);
        drop(pool);
        assert_eq!(locked_drops.load(Relaxed), 0);
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    #[test]
    fn place_unlocked_barrier_burst_serializes_growth_and_yields_disjoint_ranges() {
        use std::collections::BTreeSet;
        use std::sync::Barrier;

        const THREADS: usize = 16;
        const { assert!(THREADS as u64 * LARGEST == HEAP) };

        let c = counts();
        let pool = Pool::<u32>::new(c);
        let made = AtomicU64::new(0);
        let start_empty = Barrier::new(THREADS);
        let start_rollover = Barrier::new(THREADS);

        let all_placed = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                handles.push(s.spawn(|| {
                    start_empty.wait();
                    let first = place_unlocked(&pool, LARGEST, || {
                        // Other threads may momentarily hold the mutex to check
                        // `growing`; locking here proves this grower released it.
                        drop(pool.slabs.lock().unwrap());
                        let id = made.fetch_add(1, Relaxed) + 1;
                        Some(id as u32)
                    })
                    .expect("initial burst must place");

                    start_rollover.wait();
                    let second = place_unlocked(&pool, LARGEST, || {
                        drop(pool.slabs.lock().unwrap());
                        let id = made.fetch_add(1, Relaxed) + 1;
                        Some(id as u32)
                    })
                    .expect("rollover burst must place");

                    (first, second)
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });

        assert_eq!(
            made.load(Relaxed),
            2,
            "single-grower serialization must invoke make() at most once per rollover"
        );

        let mut seen = BTreeSet::new();
        for ((h1, o1, _), (h2, o2, _)) in &all_placed {
            assert_eq!(*h1, 1);
            assert_eq!(*h2, 2);
            assert!(seen.insert((*h1, *o1)), "duplicate range ({h1}, {o1})");
            assert!(seen.insert((*h2, *o2)), "duplicate range ({h2}, {o2})");
        }
        assert_eq!(seen.len(), 2 * THREADS);
        assert_eq!(c.live.load(Relaxed), 2 * HEAP);
        assert_eq!(c.kept.load(Relaxed), 2 * HEAP);

        drop(all_placed);
        drop(pool);
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    #[test]
    fn place_unlocked_partial_slab_hits_proceed_while_grower_is_in_make() {
        use std::sync::mpsc;

        let c = counts();
        let pool = Pool::<u32>::new(c);
        // Fill heap 1 to `HEAP - ALIGN`, leaving one `ALIGN` slot free.
        let mut keep = Vec::new();
        for _ in 0..((HEAP / LARGEST) - 1) {
            keep.push(place_unlocked(&pool, LARGEST, || Some(1)).unwrap());
        }
        for _ in 0..((LARGEST / ALIGN) - 1) {
            keep.push(place_unlocked(&pool, ALIGN, || unreachable!()).unwrap());
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let (fast_hit, grown) = std::thread::scope(|s| {
            let pool = &pool;
            let grower = s.spawn(move || {
                place_unlocked(pool, LARGEST, || {
                    assert!(pool.slabs.try_lock().is_ok());
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Some(2)
                })
                .expect("grower must install heap 2")
            });

            // Wait until grower is actively inside `make()` with `growing == true`.
            entered_rx.recv().unwrap();

            // A copy that fits in partially-filled `self.now` must succeed
            // immediately without waiting for `grower` to finish `make()`.
            let fast_hit = place_unlocked(&pool, ALIGN, || unreachable!())
                .expect("fitting copy must bypass in-flight growth");

            release_tx.send(()).unwrap();
            let grown = grower.join().unwrap();
            (fast_hit, grown)
        });

        assert_eq!((fast_hit.0, fast_hit.1), (1, HEAP - ALIGN));
        assert_eq!((grown.0, grown.1), (2, 0));

        drop((fast_hit, grown, keep, pool));
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    #[test]
    fn place_unlocked_failed_make_rechecks_now_and_wakes_waiters_and_panic_recovers() {
        use std::collections::BTreeSet;
        use std::sync::{Barrier, mpsc};

        // (a) `make()` returns `None`, but a usable heap was installed in `self.now`
        // while `make()` ran: grower re-checks `self.now`, succeeds without dropping
        // valid state, and wakes waiting threads.
        let c1 = counts();
        let pool1 = Pool::<u32>::new(c1);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let (p_grower, p_waiter) = std::thread::scope(|s| {
            let pool1 = &pool1;
            let grower = s.spawn(move || {
                place_unlocked(pool1, ALIGN, || {
                    assert!(pool1.slabs.try_lock().is_ok());
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    None
                })
                .expect("failed make() must re-check self.now and place")
            });

            entered_rx.recv().unwrap();

            let waiter = s.spawn(move || {
                place_unlocked(pool1, ALIGN, || {
                    unreachable!("waiter must use the heap installed in self.now")
                })
                .expect("waiter must wake and place in self.now")
            });

            {
                let mut g = pool1.slabs.lock().unwrap();
                c1.kept.fetch_add(HEAP, Relaxed);
                let book = Arc::new(Book { counts: c1 });
                g.now = Some(Now {
                    heap: 88,
                    next: 0,
                    book,
                });
            }
            release_tx.send(()).unwrap();

            (grower.join().unwrap(), waiter.join().unwrap())
        });

        assert_eq!(p_grower.0, 88);
        assert_eq!(p_waiter.0, 88);
        assert_ne!(p_grower.1, p_waiter.1);
        drop((p_grower, p_waiter, pool1));
        assert_eq!((c1.live.load(Relaxed), c1.kept.load(Relaxed)), (0, 0));

        // (b) Burst where first `make()` fails (`None`) and second succeeds (`Some(2)`):
        // waiting threads wake cleanly, retry succeeds once, and no thread deadlocks.
        const THREADS: usize = 8;
        let c2 = counts();
        let pool2 = Pool::<u32>::new(c2);
        let calls = AtomicU64::new(0);
        let barrier = Barrier::new(THREADS);

        let results = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                handles.push(s.spawn(|| {
                    barrier.wait();
                    place_unlocked(&pool2, ALIGN, || {
                        let n = calls.fetch_add(1, Relaxed);
                        if n == 0 { None } else { Some((n + 1) as u32) }
                    })
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });

        assert_eq!(calls.load(Relaxed), 2);
        let mut offsets = BTreeSet::new();
        let mut none_count = 0usize;
        for r in &results {
            match r {
                None => none_count += 1,
                Some((heap, off, _)) => {
                    assert_eq!(*heap, 2);
                    assert!(offsets.insert(*off), "duplicate offset {off}");
                }
            }
        }
        assert_eq!(none_count, 1);
        assert_eq!(offsets.len(), THREADS - 1);
        drop(results);
        drop(pool2);
        assert_eq!((c2.live.load(Relaxed), c2.kept.load(Relaxed)), (0, 0));

        // (c) Burst where every `make()` returns `None`: all waiters wake and exit cleanly.
        let c3 = counts();
        let pool3 = Pool::<u32>::new(c3);
        let barrier3 = Barrier::new(THREADS);
        let all_none = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                handles.push(s.spawn(|| {
                    barrier3.wait();
                    place_unlocked(&pool3, ALIGN, || None)
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(all_none.iter().all(Option::is_none));
        drop(pool3);
        assert_eq!((c3.live.load(Relaxed), c3.kept.load(Relaxed)), (0, 0));

        // (d) Panic inside `make()` clears `growing` via RAII guard and wakes waiters.
        let c4 = counts();
        let pool4 = Pool::<u32>::new(c4);
        let (panic_entered_tx, panic_entered_rx) = mpsc::channel();
        let (panic_release_tx, panic_release_rx) = mpsc::channel();

        let (panicked, recovered) = std::thread::scope(|s| {
            let pool4 = &pool4;
            let panicker = s.spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    place_unlocked(pool4, ALIGN, || {
                        panic_entered_tx.send(()).unwrap();
                        panic_release_rx.recv().unwrap();
                        panic!("simulated make() panic");
                    })
                }))
                .is_err()
            });

            panic_entered_rx.recv().unwrap();
            let waiter = s.spawn(move || {
                place_unlocked(pool4, ALIGN, || Some(55))
                    .expect("waiter must recover after grower panic")
            });
            panic_release_tx.send(()).unwrap();

            (panicker.join().unwrap(), waiter.join().unwrap())
        });

        assert!(panicked);
        assert_eq!((recovered.0, recovered.1), (55, 0));
        drop((recovered, pool4));
        assert_eq!((c4.live.load(Relaxed), c4.kept.load(Relaxed)), (0, 0));
    }
}
