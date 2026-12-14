//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). An arena made by a thread that another
//! thread's arena overtook meanwhile is a spare. Idle spares go back
//! after the load ([`Staging::trim`]).
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 32 << 20;
/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 16 << 20;
const IDLE_MS: u64 = 5_000;

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// One arena of upload memory.
struct Arena {
    buffer: ID3D12Resource,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    usage: Usage,
}

#[derive(Default)]
struct Usage {
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
    idle_since: Option<u64>,
}

impl Usage {
    fn reusable(&self, finished: u64) -> bool {
        self.waiting == 0 && self.sent_in <= finished
    }

    fn expired(&mut self, finished: u64, now: u64) -> bool {
        self.reusable(finished) && now.saturating_sub(*self.idle_since.get_or_insert(now)) >= IDLE_MS
    }
}

/// A user's arenas.
pub(crate) struct Staging {
    // Keep indices stable while queued pieces still refer to them.
    arenas: Vec<Option<Arena>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl Send for Staging {}

impl Staging {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Staging {
        Staging { arenas: Vec::new(), current: None, name, made }
    }

    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            let finished = crate::host::finished();
            let free = self
                .arenas
                .iter()
                .position(|a| a.as_ref().is_some_and(|a| a.usage.reusable(finished)));
            let Some(i) = free else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().unwrap().used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(Piece { buffer: made.buffer, offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        let arena = Some(Arena { buffer: made.buffer, data: made.data, used: 0, usage: Usage::default() });
        let i = self.arenas.iter().position(Option::is_none).unwrap_or(self.arenas.len());
        if i == self.arenas.len() {
            self.arenas.push(arena);
        } else {
            self.arenas[i] = arena;
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    fn has_room(&self, piece: u64) -> bool {
        self.current.is_some_and(|i| self.arenas[i].as_ref().unwrap().used + piece <= ARENA)
    }

    /// A piece of `piece` bytes (on 16) from the current arena, which has
    /// room for it.
    fn cut_current(&mut self, piece: u64) -> Piece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().unwrap();
        let at = a.used;
        a.used += piece;
        a.usage.waiting += 1;
        a.usage.idle_since = None;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        Piece { buffer: a.buffer.clone(), offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// A piece cut from arena `arena` (a [`Piece`]'s) is taken by
    /// submission `number`: the arena is used again once that one has
    /// finished. Nothing for a buffer of its own.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        if let Some(i) = arena {
            let usage = &mut self.arenas[i].as_mut().unwrap().usage;
            usage.waiting = usage.waiting.saturating_sub(1);
            usage.sent_in = usage.sent_in.max(number);
        }
    }

    /// Takes spare arenas no upload has used for a while. Keep the current
    /// arena ready for the next cut. The caller drops the returned buffers
    /// outside its lock.
    pub(crate) fn trim(&mut self, finished: u64, now: u64) -> Vec<ID3D12Resource> {
        let mut released = Vec::new();
        for (i, slot) in self.arenas.iter_mut().enumerate() {
            if Some(i) != self.current && slot.as_mut().is_some_and(|a| a.usage.expired(finished, now)) {
                released.push(slot.take().unwrap().buffer);
            }
        }
        if !released.is_empty() {
            tracing::debug!(
                arenas = released.len(),
                name = self.name,
                "staging: trimmed idle upload arenas"
            );
        }
        released
    }

    /// Takes every spare arena whose last submission has finished, whatever
    /// the idle wait: for a failed host commit. Keep the current arena for
    /// the next cut. The caller drops the returned buffers outside its lock
    /// and adds the bytes of the arenas taken.
    pub(crate) fn reclaim(&mut self, finished: u64) -> (Vec<ID3D12Resource>, u64) {
        let mut released = Vec::new();
        let mut bytes = 0;
        for (i, slot) in self.arenas.iter_mut().enumerate() {
            if Some(i) != self.current && slot.as_ref().is_some_and(|a| a.usage.reusable(finished)) {
                released.push(slot.take().unwrap().buffer);
                bytes += ARENA;
            }
        }
        (released, bytes)
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

impl Want {
    /// Bytes of the allocation this request will make.
    fn bytes(&self) -> u64 {
        if self.own { self.len } else { ARENA }
    }
}

/// Where a [`Want::make`] upload allocation was placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
enum Placement {
    CardMapped = 0,
    UploadFallback = 1,
    UploadOverBudget = 2,
}

#[repr(align(64))]
struct PaddedCounter(AtomicU64);

static PLACEMENTS: [PaddedCounter; 3] = [const { PaddedCounter(AtomicU64::new(0)) }; 3];
static PLACEMENT_LOGGED: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];

/// Records `placement` in `counts`.
fn record_placement(counts: &[PaddedCounter; 3], placement: Placement) {
    counts[placement as usize].0.fetch_add(1, Relaxed);
}

/// Returns `true` only the first time `placement` is observed in `flags`.
fn should_log_once(flags: &[AtomicBool; 3], placement: Placement) -> bool {
    let flag = &flags[placement as usize];
    !flag.load(Relaxed) && !flag.swap(true, Relaxed)
}

fn drain_placements(counts: &[PaddedCounter; 3]) -> [u64; 3] {
    [
        counts[Placement::CardMapped as usize].0.swap(0, Relaxed),
        counts[Placement::UploadFallback as usize]
            .0
            .swap(0, Relaxed),
        counts[Placement::UploadOverBudget as usize]
            .0
            .swap(0, Relaxed),
    ]
}

/// Drains per-placement staging allocation counters since the last report:
/// `[card_mapped, upload_fallback, upload_over_budget]`.
pub(crate) fn take_placement_counts() -> [u64; 3] {
    drain_placements(&PLACEMENTS)
}

/// Allocates CPU-written (write-combined), GPU-read staging memory across
/// native Windows and Wine/Proton.
///
/// While local card memory stays within the placeable budget
/// (`reserve_budget()` returns `Some(token)`, i.e. `cardmem::reserve_place`,
/// `<= 80%` of the active local VRAM budget), prefers a card-mapped buffer
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD` / ReBAR or NVAPI CVV, matching
/// `host::scratch_buffer` and `descriptor::host`). If card-mapped allocation
/// returns `None`, `release_budget(token)` refunds the unused reservation
/// before falling back to a standard `UPLOAD` buffer. Under vkd3d-proton
/// (`libs/vkd3d/memory.c`), once any buffer is allocated on `GPU_UPLOAD_HEAP`,
/// automatic `UPLOAD -> ReBAR` promotion is disabled (`has_used_gpu_upload_heap = 1`)
/// and subsequent `UPLOAD` allocations lose `VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT`;
/// requesting `card_mapped_buffer` directly keeps write-only staging arenas in
/// ReBAR VRAM instead of stranding upload reads across PCIe on both native
/// Windows and Wine/Proton, while the `cardmem` reservation guard keeps
/// VRAM-constrained (e.g. 8 GiB) adapters on host `UPLOAD` memory once local
/// usage nears budget without leaking failed reservations.
fn allocate_staging<T, R>(
    reserve_budget: impl FnOnce() -> Option<R>,
    release_budget: impl FnOnce(R),
    try_card: impl FnOnce() -> Option<T>,
    try_upload: impl FnOnce() -> Option<T>,
) -> Option<(T, Placement)> {
    if let Some(reservation) = reserve_budget() {
        if let Some(buf) = try_card() {
            Some((buf, Placement::CardMapped))
        } else {
            release_budget(reservation);
            try_upload().map(|buf| (buf, Placement::UploadFallback))
        }
    } else {
        try_upload().map(|buf| (buf, Placement::UploadOverBudget))
    }
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = self.bytes();
        let ((buffer, data), placement) = allocate_staging(
            || crate::cardmem::reserve_place(bytes),
            crate::cardmem::release_place,
            || host.card_mapped_buffer(crate::hostmem::Pool::Upload, bytes),
            || host.upload_buffer(crate::hostmem::Pool::Upload, bytes),
        )?;
        record_placement(&PLACEMENTS, placement);
        if should_log_once(&PLACEMENT_LOGGED, placement) {
            match placement {
                Placement::CardMapped => {
                    tracing::info!(
                        bytes,
                        "staging: upload arenas placed in card-mapped memory (said once)"
                    );
                }
                Placement::UploadFallback => {
                    tracing::info!(
                        bytes,
                        "staging: card-mapped upload allocation unavailable; fell back to host UPLOAD memory (said once)"
                    );
                }
                Placement::UploadOverBudget => {
                    tracing::info!(
                        bytes,
                        "staging: local card memory near budget; routing upload allocation to host UPLOAD memory (said once)"
                    );
                }
            }
        }
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spare_waits_for_every_piece_and_its_last_submission() {
        let mut usage = Usage { waiting: 1, sent_in: 12, idle_since: None };
        assert!(!usage.expired(12, 0));
        assert!(!usage.expired(12, IDLE_MS));
        usage.waiting = 0;
        usage.sent_in = 14;
        assert!(!usage.expired(13, 2 * IDLE_MS));
        let idle_since = 3 * IDLE_MS;
        assert!(!usage.expired(14, idle_since));
        assert!(!usage.expired(14, idle_since + IDLE_MS - 1));
        assert!(usage.expired(14, idle_since + IDLE_MS));
    }

    #[test]
    fn allocate_staging_prefers_card_mapped_within_budget_and_falls_back_to_upload() {
        let mut fallback_called = false;
        let mut released = None;
        let got = allocate_staging(
            || Some(42u32),
            |token| released = Some(token),
            || Some("card_mapped"),
            || {
                fallback_called = true;
                Some("upload")
            },
        );
        assert_eq!(got, Some(("card_mapped", Placement::CardMapped)));
        assert!(
            !fallback_called,
            "fallback must not run when card-mapped allocation succeeds"
        );
        assert_eq!(
            released, None,
            "successful card-mapped allocation must keep its budget reservation"
        );

        let mut released = None;
        let got = allocate_staging(
            || Some(7u32),
            |token| released = Some(token),
            || None,
            || Some("upload"),
        );
        assert_eq!(got, Some(("upload", Placement::UploadFallback)));
        assert_eq!(
            released,
            Some(7),
            "card-mapped fallback must release its budget reservation"
        );

        let mut released = None;
        let got: Option<(&str, Placement)> = allocate_staging(
            || Some(9u32),
            |token| released = Some(token),
            || None,
            || None,
        );
        assert_eq!(got, None);
        assert_eq!(
            released,
            Some(9),
            "oom after card-mapped failure must still release its reservation"
        );

        // Over local VRAM budget: must skip card-mapped and stay on host UPLOAD.
        let mut card_called = false;
        let mut released_over = false;
        let got = allocate_staging(
            || None::<u32>,
            |_| released_over = true,
            || {
                card_called = true;
                Some("card_mapped")
            },
            || Some("upload"),
        );
        assert_eq!(got, Some(("upload", Placement::UploadOverBudget)));
        assert!(
            !card_called,
            "over-budget path must not try card-mapped allocation"
        );
        assert!(
            !released_over,
            "skipped card-mapped path holds no reservation to release"
        );
    }

    #[test]
    fn staging_cut_requests_32mib_arenas_and_16mib_piece_threshold() {
        assert_eq!(ARENA, 32 << 20);
        assert_eq!(ARENA_PIECE_MOST, 16 << 20);
        let mut staging = Staging::new("test upload", |_, _| {});

        let Err(arena_edge) = staging.cut(ARENA_PIECE_MOST) else {
            panic!("empty staging must request an arena at ARENA_PIECE_MOST");
        };
        assert!(!arena_edge.own, "16 MiB must fit inside an arena");
        assert_eq!(arena_edge.bytes(), ARENA);

        let Err(own_edge) = staging.cut(ARENA_PIECE_MOST + 1) else {
            panic!("staging must request its own buffer above ARENA_PIECE_MOST");
        };
        assert!(own_edge.own, "16 MiB + 1 must allocate its own buffer");
        assert_eq!(own_edge.bytes(), ARENA_PIECE_MOST + 1);
    }

    #[test]
    fn record_placement_counts_and_drains_each_variant() {
        assert!(std::mem::align_of::<PaddedCounter>() >= 64);
        assert!(std::mem::size_of::<PaddedCounter>() >= 64);
        let counts: [PaddedCounter; 3] = [const { PaddedCounter(AtomicU64::new(0)) }; 3];
        record_placement(&counts, Placement::CardMapped);
        record_placement(&counts, Placement::CardMapped);
        record_placement(&counts, Placement::UploadFallback);
        record_placement(&counts, Placement::UploadOverBudget);
        assert_eq!(counts[Placement::CardMapped as usize].0.load(Relaxed), 2);
        assert_eq!(
            counts[Placement::UploadFallback as usize].0.load(Relaxed),
            1
        );
        assert_eq!(
            counts[Placement::UploadOverBudget as usize].0.load(Relaxed),
            1
        );
        assert_eq!(drain_placements(&counts), [2, 1, 1]);
        assert_eq!(drain_placements(&counts), [0, 0, 0]);
    }

    #[test]
    fn should_log_once_stays_latched_after_drain() {
        let counts: [PaddedCounter; 3] = [const { PaddedCounter(AtomicU64::new(0)) }; 3];
        let logged: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];

        record_placement(&counts, Placement::CardMapped);
        assert!(should_log_once(&logged, Placement::CardMapped));
        assert!(!should_log_once(&logged, Placement::CardMapped));
        assert_eq!(drain_placements(&counts), [1, 0, 0]);

        record_placement(&counts, Placement::CardMapped);
        assert!(!should_log_once(&logged, Placement::CardMapped));
        assert!(should_log_once(&logged, Placement::UploadFallback));
        assert!(!should_log_once(&logged, Placement::UploadFallback));
        assert!(should_log_once(&logged, Placement::UploadOverBudget));
    }

    #[test]
    #[ignore = "requires D3D12 upload buffers"]
    fn trimming_a_spare_preserves_the_indices_of_queued_uploads() {
        let mut staging = Staging::new("test upload", |_, _| {});
        let make = || Want { len: ARENA_PIECE_MOST, own: false, name: "test upload", made: |_, _| {} }.make().unwrap();
        let first = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        for _ in 1..ARENA / ARENA_PIECE_MOST {
            let piece = staging.cut(ARENA_PIECE_MOST).ok().unwrap();
            staging.taken(piece.arena, 7);
        }
        let active = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        assert_eq!(first.arena, Some(0));
        assert_eq!(active.arena, Some(1));

        assert!(staging.trim(7, IDLE_MS).is_empty());
        staging.taken(first.arena, 8);
        assert!(staging.trim(7, IDLE_MS * 2).is_empty());
        assert!(staging.trim(8, IDLE_MS * 3).is_empty());
        let released = staging.trim(8, IDLE_MS * 4);
        assert_eq!(released.as_slice(), &[first.buffer]);
        assert!(staging.arenas[0].is_none());
        staging.taken(active.arena, 9);
        let _ = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        assert_eq!(staging.arenas.len(), 2);
        assert_eq!(staging.arenas[1].as_ref().unwrap().usage.sent_in, 9);
    }
}
