//! Translated shaders kept in memory, bounded in bytes and leased by their
//! users.
//!
//! A translation is made on first use and kept as an `Arc<Translated>`: the
//! cache holds one reference, and every user holds a [`Lease`] (an owned
//! `Arc` clone) for as long as it needs the bytes. A host pipeline's stage
//! holds one for the pipeline's life (`super::host::Stage`), so a draw never
//! makes or evicts a translation. A pipeline being made holds them until the
//! host object is created. Nothing borrows a translation from the cache: a
//! lease keeps the value valid even if the cache evicts its entry.
//!
//! The cache lets an entry go only when nothing but the cache holds it
//! (`Arc::strong_count == 1`), oldest use first. A later request makes the
//! translation again, or reads it from the disk cache (`crate::shader_cache`).
//! Correctness never depends on residency. The containers themselves stay in
//! [`SHADERS`](super::SHADERS) for the run in this slice; see the commit
//! message for what a full container-ownership change would need.
//!
//! `LARP_TRANSLATION_CACHE_MB` is opt-in. Unset (or `0`) keeps every
//! translation made in the run, as on main, and a positive value bounds the
//! cache in MiB. The bound has not been measured in a game run yet, so it is
//! not the default.
//!
//! Locks: the cache's lock is never held while a translation runs or reads
//! the disk. Translation is serialized per shader by the `making` locks in
//! [`Shader`](super::Shader), and the cache lock is taken alone, after them.
//! [`reclaim_unleased`] takes only the cache lock and drops the leases it
//! removes after the lock is let go. The commit-failure path may call it
//! while `larp-hle`'s `xmem` holds its physical-pages table; no path in this
//! module takes that table, so there is no inversion.
//!
//! `get`, `insert`, budget eviction and [`reclaim_unleased`] all take that one
//! mutex, so they cannot race each other's map or LRU. `get_or_make_in` lets
//! the lock go while `make` runs; a reclaim in that window can let go other
//! unleased entries but not the key being made (it is not inserted yet) nor
//! any entry a [`Lease`] holds (`Arc::strong_count > 1`). The lease returned
//! by `insert` makes the new entry un-evictable before the lock is released.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Translated;

/// The default in-memory budget for translations, in MiB: `0`, no budget, so
/// every translation made in the run is kept as on main. The bounded cache is
/// opt-in with a positive `LARP_TRANSLATION_CACHE_MB`.
const DEFAULT_MB: u64 = 0;

/// The most entries one insert looks at while it looks for room.
const EVICT_SCAN: usize = 256;
/// The most evicted keys remembered to count reloads. Past this the set is
/// cleared: it is only a gauge, and must not grow for the run.
const EVICTED_MOST: usize = 4096;

/// What identifies a cached translation: its container's full BLAKE3, and
/// whether it is the translation or the pixel program's quad mask variant.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) shader: [u8; 32],
    pub(crate) variant: Variant,
}

/// Which translation of a container [`Key`] names.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Variant {
    /// The container's translation (`larp_shader::emit::translate`).
    Base,
    /// A pixel program's quad mask variant
    /// (`larp_shader::emit::translate_quad_masked`).
    Quad,
}

impl Variant {
    /// Its index in a shader's `making` locks and failure bits.
    pub(crate) const fn index(self) -> usize {
        match self {
            Variant::Base => 0,
            Variant::Quad => 1,
        }
    }

    /// Its bit in a shader's failure byte.
    pub(crate) const fn bit(self) -> u8 {
        1 << self.index()
    }
}

/// An owned lease on a cached value: the cache may evict its entry, but the
/// value stays alive and unchanged while this exists.
pub(crate) struct Lease<V>(Arc<V>);

impl<V> Lease<V> {
    pub(crate) fn new(value: Arc<V>) -> Lease<V> {
        Lease(value)
    }
}

impl<V> Clone for Lease<V> {
    fn clone(&self) -> Lease<V> {
        Lease(Arc::clone(&self.0))
    }
}

impl<V> Deref for Lease<V> {
    type Target = V;

    fn deref(&self) -> &V {
        &self.0
    }
}

/// What the translation cache holds now and has done since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranslationCacheStats {
    /// Translations kept (the base translation and the quad mask variant each
    /// count once), leased ones included.
    pub entries: u64,
    /// Their bytes: the host code of each, as `HostShader::dxil`. Leased
    /// entries are included and can take this past [`Self::capacity_bytes`],
    /// which bounds only eviction of unleased entries.
    pub bytes: u64,
    /// The budget for unleased entries; `0` keeps every translation for the
    /// run. `0` is the default: the bounded cache is opt-in.
    pub capacity_bytes: u64,
    /// Requests that found a translation.
    pub hits: u64,
    /// Requests that did not: a translation is made (or attempted).
    pub misses: u64,
    /// Unleased entries let go to stay within the budget or for a failed
    /// commit.
    pub evictions: u64,
    /// Requests for a translation that had been evicted, and had to be made
    /// again.
    pub reloads: u64,
    /// Bytes held by entries a user currently leases. They can take [`Self::bytes`]
    /// past [`Self::capacity_bytes`]: the budget bounds eviction, not live users.
    pub leased_bytes: u64,
    /// The highest [`Self::leased_bytes`] seen at a stats sample since the start.
    pub leased_high_water_bytes: u64,
    /// Milliseconds, sampled at each stats call, during which [`Self::bytes`]
    /// was above a positive [`Self::capacity_bytes`] (leased entries included).
    pub over_budget_ms: u64,
}

struct Entry<V> {
    value: Arc<V>,
    /// Its bytes, as counted when it was inserted.
    bytes: u64,
    /// Its place in [`Cache::lru`].
    stamp: u64,
}

/// Values kept in memory, bounded in bytes, oldest use evicted first.
///
/// Generic so the lease and eviction rules can be tested without a shader or
/// a host.
pub(crate) struct Cache<K, V> {
    entries: HashMap<K, Entry<V>>,
    /// Keys by last use, oldest first.
    lru: BTreeMap<u64, K>,
    bytes: u64,
    capacity: u64,
    clock: u64,
    /// Keys whose entries were let go while unleased: a later insert of one
    /// is a reload. Bounded to [`EVICTED_MOST`] (cleared when full), so this
    /// gauge cannot grow for the run.
    evicted: HashSet<K>,
    hits: u64,
    misses: u64,
    evictions: u64,
    reloads: u64,
    /// Highest leased bytes seen at a stats sample.
    leased_high_water: u64,
    /// When the bytes first went above a positive capacity, for the sampled
    /// over-budget duration.
    over_budget_since: Option<std::time::Instant>,
    over_budget_ms: u64,
}

impl<K: Copy + Eq + Hash, V> Cache<K, V> {
    pub(crate) fn new(capacity: u64) -> Cache<K, V> {
        Cache {
            entries: HashMap::new(),
            lru: BTreeMap::new(),
            bytes: 0,
            capacity,
            clock: 0,
            evicted: HashSet::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
            reloads: 0,
            leased_high_water: 0,
            over_budget_since: None,
            over_budget_ms: 0,
        }
    }

    /// The value for `key`, counted as a hit or a miss. A hit is now the most
    /// recently used.
    pub(crate) fn get(&mut self, key: K) -> Option<Lease<V>> {
        match self.touch(key) {
            Some(value) => {
                self.hits += 1;
                Some(value)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// [`Cache::get`] without counting a hit or miss: for a second look after
    /// waiting for another thread's translation.
    fn peek(&mut self, key: K) -> Option<Lease<V>> {
        self.touch(key)
    }

    /// Keeps `value` for `key` after a miss. The returned lease keeps it alive
    /// whatever the budget; several may be held.
    fn insert(&mut self, key: K, value: Arc<V>, bytes: u64) -> Lease<V> {
        if self.evicted.remove(&key) {
            self.reloads += 1;
        }
        if let Some(old) = self.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        let stamp = self.next_stamp();
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            Entry {
                value: Arc::clone(&value),
                bytes,
                stamp,
            },
        );
        self.lru.insert(stamp, key);
        self.evict_to_fit(Some(key));
        Lease::new(value)
    }

    /// Lets go of unleased entries, oldest use first, until `target` bytes are
    /// let go (`0` lets go of every unleased entry), whatever the budget:
    /// what a failed host commit asks for. Returns the bytes let go and the
    /// leases removed, to be dropped after the caller lets the cache's lock
    /// go.
    pub(crate) fn reclaim_unleased(&mut self, target: u64) -> (u64, Vec<Arc<V>>) {
        if self.capacity == 0 {
            return (0, Vec::new());
        }
        let target = if target == 0 { u64::MAX } else { target };
        // The oldest unleased entries, enough to meet the target. (A leased
        // one is skipped; its user keeps it alive and it cannot be evicted.)
        let mut keys = Vec::new();
        let mut wanted: u64 = 0;
        for key in self.lru.values().copied() {
            if let Some(entry) = self.entries.get(&key)
                && Arc::strong_count(&entry.value) == 1
            {
                wanted = wanted.saturating_add(entry.bytes);
                keys.push(key);
                if wanted >= target {
                    break;
                }
            }
        }
        let mut bytes = 0;
        let mut removed = Vec::new();
        for key in keys {
            if let Some(entry) = self.remove(key) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
                self.evictions += 1;
                self.note_evicted(key);
                bytes += entry.bytes;
                removed.push(entry.value);
            }
        }
        (bytes, removed)
    }

    pub(crate) fn stats(&mut self) -> TranslationCacheStats {
        self.stats_at(Instant::now())
    }

    fn stats_at(&mut self, now: Instant) -> TranslationCacheStats {
        // A lease is a second strong reference; the entry's own Arc is the
        // first. Sample under the same lock as the map, so the count is a
        // consistent snapshot.
        let leased_bytes = self
            .entries
            .values()
            .filter(|entry| Arc::strong_count(&entry.value) > 1)
            .map(|entry| entry.bytes)
            .sum::<u64>();
        self.leased_high_water = self.leased_high_water.max(leased_bytes);
        // Sampled duration above a positive budget: the memory line calls this
        // on an interval, so this is a gauge, not an exact clock.
        if self.capacity > 0 && self.bytes > self.capacity {
            if let Some(since) = self.over_budget_since {
                self.over_budget_ms +=
                    u64::try_from(now.duration_since(since).as_millis()).unwrap_or(u64::MAX);
            }
            self.over_budget_since = Some(now);
        } else if let Some(since) = self.over_budget_since.take() {
            self.over_budget_ms +=
                u64::try_from(now.duration_since(since).as_millis()).unwrap_or(u64::MAX);
        }
        TranslationCacheStats {
            entries: self.entries.len() as u64,
            bytes: self.bytes,
            capacity_bytes: self.capacity,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            reloads: self.reloads,
            leased_bytes,
            leased_high_water_bytes: self.leased_high_water,
            over_budget_ms: self.over_budget_ms,
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: K) -> bool {
        self.entries.contains_key(&key)
    }

    /// `key`'s value, made the most recently used; a lease on it.
    fn touch(&mut self, key: K) -> Option<Lease<V>> {
        let entry = self.entries.get(&key)?;
        let value = Arc::clone(&entry.value);
        let old = entry.stamp;
        let now = self.next_stamp();
        self.lru.remove(&old);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.stamp = now;
        }
        self.lru.insert(now, key);
        Some(Lease::new(value))
    }

    /// Removes `key`, leaving its bytes to the caller to subtract.
    fn remove(&mut self, key: K) -> Option<Entry<V>> {
        let entry = self.entries.remove(&key)?;
        self.lru.remove(&entry.stamp);
        Some(entry)
    }

    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Evicts unleased entries, oldest first, until the cache fits; `protect`
    /// is the entry just inserted or grown, which its caller holds.
    fn evict_to_fit(&mut self, protect: Option<K>) {
        if self.capacity == 0 {
            return;
        }
        // Walk each entry at most once. Leased and protected entries are
        // rotated to the MRU end but do not consume the eviction budget: they
        // must not hide an eligible victim after wraparound. EVICT_SCAN
        // caps actual evictions, while the snapshot bounds this walk even as
        // entries are removed.
        let scan_limit = self.entries.len();
        let mut scanned = 0;
        let mut evicted = 0;
        while self.bytes > self.capacity && scanned < scan_limit && evicted < EVICT_SCAN {
            let Some((stamp, key)) = self.lru.pop_first() else {
                break;
            };
            scanned += 1;
            let leased = self
                .entries
                .get(&key)
                .is_some_and(|entry| Arc::strong_count(&entry.value) > 1);
            if Some(key) == protect || leased {
                // A live user holds it, or it is the entry just added: it
                // stays, at the most-recently-used end, and the search goes on
                // with the entries after it.
                let now = self.next_stamp();
                if let Some(entry) = self.entries.get_mut(&key) {
                    debug_assert_eq!(entry.stamp, stamp);
                    entry.stamp = now;
                }
                self.lru.insert(now, key);
                continue;
            }
            let Some(entry) = self.remove(key) else {
                continue;
            };
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            self.evictions += 1;
            evicted += 1;
            self.note_evicted(key);
        }
    }

    fn note_evicted(&mut self, key: K) {
        if self.evicted.len() >= EVICTED_MOST {
            self.evicted.clear();
        }
        self.evicted.insert(key);
    }
}

/// The translations kept in memory.
static CACHE: Mutex<Option<Cache<Key, Translated>>> = Mutex::new(None);

fn cache() -> std::sync::MutexGuard<'static, Option<Cache<Key, Translated>>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// How a request for a translation was satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum How {
    /// Found in the cache: no translation ran.
    Found,
    /// Another thread's attempt finished while this call waited for the
    /// `making` lock.
    Waited,
    /// This call ran `make` (or attempted to and failed).
    Made,
}

/// The translation for `key`, made by `make` if absent. One `make` runs at a
/// time per `making` (a shader's variant), and never with the cache's lock
/// held. Returns how the request was satisfied and, for [`How::Waited`] and
/// [`How::Made`], the time it took; a [`How::Found`] hit takes no clock.
pub(crate) fn get_or_make(
    key: Key,
    making: &Mutex<()>,
    make: impl FnOnce() -> Option<(Arc<Translated>, u64)>,
) -> (Option<Lease<Translated>>, How, Duration) {
    get_or_make_in(&CACHE, capacity(), key, making, make)
}

fn get_or_make_in<K: Copy + Eq + Hash, V>(
    cache: &Mutex<Option<Cache<K, V>>>,
    capacity: u64,
    key: K,
    making: &Mutex<()>,
    make: impl FnOnce() -> Option<(Arc<V>, u64)>,
) -> (Option<Lease<V>>, How, Duration) {
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(value) = held.get_or_insert_with(|| Cache::new(capacity)).get(key) {
        return (Some(value), How::Found, Duration::ZERO);
    }
    drop(held);
    // The miss path: the clock starts here and covers the wait for another
    // thread's translation and this one's make. A hit never reads the clock,
    // so it cannot be counted as waiting for a translation.
    let began = Instant::now();
    // Single flight: another thread waits here rather than making the same
    // translation beside this one.
    let _making = making.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        let store = held.get_or_insert_with(|| Cache::new(capacity));
        if let Some(value) = store.peek(key) {
            // Made while this thread waited for the lock.
            return (Some(value), How::Waited, began.elapsed());
        }
    }
    let Some((value, bytes)) = make() else {
        return (None, How::Made, began.elapsed());
    };
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    let store = held.get_or_insert_with(|| Cache::new(capacity));
    (
        Some(store.insert(key, value, bytes)),
        How::Made,
        began.elapsed(),
    )
}

/// Lets go of unleased translations, oldest use first, up to `target` bytes
/// (`0` for every unleased one), for a failed host commit. Only the cache's
/// lock is taken; the translations removed are freed after it is let go.
/// Returns the bytes let go; 0 when the cache is unbounded (the default, with
/// `LARP_TRANSLATION_CACHE_MB` unset or `0`).
pub(crate) fn reclaim_unleased(target: u64) -> u64 {
    let (bytes, removed) = {
        let mut cache = cache();
        match cache.as_mut() {
            Some(cache) => cache.reclaim_unleased(target),
            None => (0, Vec::new()),
        }
    };
    drop(removed);
    bytes
}

/// What the cache holds now and has done since the start.
pub(crate) fn stats() -> TranslationCacheStats {
    let mut cache = cache();
    match cache.as_mut() {
        Some(cache) => cache.stats(),
        None => TranslationCacheStats {
            capacity_bytes: capacity(),
            ..Default::default()
        },
    }
}

/// The cache's budget in bytes, from `LARP_TRANSLATION_CACHE_MB`. Unset or `0`
/// is no budget (every translation is kept, as on main); a positive value is
/// the bound in MiB. The bounded mode is opt-in and has not been measured in a
/// game run yet.
fn capacity() -> u64 {
    static CAPACITY: OnceLock<u64> = OnceLock::new();
    *CAPACITY.get_or_init(|| {
        let mb = mb_from_os(std::env::var_os("LARP_TRANSLATION_CACHE_MB"));
        if mb == 0 {
            tracing::info!(
                budget_mb = "none",
                "shader translations: no byte budget (LARP_TRANSLATION_CACHE_MB unset or 0); every translation made in the run is kept, as on main"
            );
        } else {
            tracing::info!(
                mb,
                "shader translations: bounded in memory by LARP_TRANSLATION_CACHE_MB (opt-in, not measured in a game run yet); unleased translations are let go and made again when next needed"
            );
        }
        mb.saturating_mul(1 << 20)
    })
}

/// Whether the opt-in budget is enabled; the unbounded default needs no
/// commit-failure reclaim sweep.
pub(crate) fn enabled() -> bool {
    capacity() > 0
}

/// Reads the OS value without silently treating a non-UTF-8 value as unset.
/// `capacity()` is a `OnceLock`, so either warning below is emitted once.
fn mb_from_os(value: Option<std::ffi::OsString>) -> u64 {
    let Some(value) = value else {
        return DEFAULT_MB;
    };
    match value.into_string() {
        Ok(value) => mb_from(Some(&value)),
        Err(value) => {
            tracing::warn!(
                value = ?value,
                default_mb = DEFAULT_MB,
                "shader translations: LARP_TRANSLATION_CACHE_MB is not valid UTF-8, the unbounded default is used"
            );
            DEFAULT_MB
        }
    }
}

/// The megabyte count in `LARP_TRANSLATION_CACHE_MB`; junk keeps the unbounded
/// default.
fn mb_from(value: Option<&str>) -> u64 {
    let Some(value) = value else {
        return DEFAULT_MB;
    };
    match value.trim().parse::<u64>() {
        Ok(mb) => mb,
        Err(_) => {
            tracing::warn!(
                value,
                default_mb = DEFAULT_MB,
                "shader translations: LARP_TRANSLATION_CACHE_MB is not a megabyte count, the unbounded default is used"
            );
            DEFAULT_MB
        }
    }
}

#[cfg(test)]
pub(crate) fn put_for_test(key: Key, value: Arc<Translated>, bytes: u64) -> Lease<Translated> {
    let mut cache = cache();
    cache
        .get_or_insert_with(|| Cache::new(capacity()))
        .insert(key, value, bytes)
}

#[cfg(test)]
pub(crate) fn contains_for_test(key: Key) -> bool {
    cache().as_ref().is_some_and(|cache| cache.contains(key))
}

#[cfg(test)]
pub(crate) fn remove_for_test(key: Key) -> bool {
    let mut cache = cache();
    cache.as_mut().and_then(|cache| cache.remove(key)).is_some()
}

/// For `super::kept`: translations kept and their bytes. Leased entries are
/// included: the budget bounds eviction of unleased ones, not live use.
pub(crate) fn resident() -> (u64, u64) {
    let cache = cache();
    cache.as_ref().map_or((0, 0), |cache| {
        (cache.entries.len() as u64, cache.bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(byte: u8, bytes: usize) -> Arc<Vec<u8>> {
        Arc::new(vec![byte; bytes])
    }

    #[test]
    fn a_lease_held_while_another_thread_evicts_keeps_its_value() {
        let cache = Arc::new(Mutex::new(Cache::new(100)));
        let lease = cache
            .lock()
            .unwrap()
            .insert(1u32, value(1, 60), 60);
        let held_by_the_caller = lease.clone();
        let evictor = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                let mut cache = cache.lock().unwrap();
                cache.insert(2, value(2, 60), 60);
                cache.insert(3, value(3, 60), 60);
                let (_, removed) = cache.reclaim_unleased(0);
                drop(removed);
            })
        };
        evictor.join().unwrap();
        // The leased translation is still exactly what it was; it was never
        // evicted, so no later request had to make it again.
        assert_eq!(lease.len(), 60);
        assert!(lease.iter().all(|&b| b == 1));
        assert_eq!(held_by_the_caller.len(), 60);
        let cache = cache.lock().unwrap();
        assert!(cache.contains(1));
        // The unleased entries were let go.
        assert!(!cache.contains(2));
        assert!(!cache.contains(3));
    }

    #[test]
    fn an_unleased_entry_is_evicted_and_a_later_request_reloads_it() {
        let mut cache = Cache::new(100);
        let first = cache.insert(1u32, value(1, 60), 60);
        drop(first);
        let second = cache.insert(2u32, value(2, 60), 60);
        assert!(!cache.contains(1), "the unleased oldest entry is evicted");
        assert!(cache.contains(2));
        drop(second);
        // A later request misses (counted by `get`) and inserts again.
        assert!(cache.get(1).is_none());
        let reloaded = cache.insert(1u32, value(1, 60), 60);
        assert_eq!(reloaded.len(), 60);
        let stats = cache.stats();
        assert_eq!(stats.reloads, 1);
        assert_eq!(stats.misses, 1);
        // 1 was evicted for 2, then 2 for the reloaded 1.
        assert_eq!(stats.evictions, 2);
    }

    #[test]
    fn the_eviction_scan_limit_is_snapshotted_before_the_loop() {
        // 100 unleased 1-byte entries fill a 100-byte budget exactly. The
        // protected 100-byte entry pushes it over; eviction must keep going
        // until the budget fits, not stop when `scanned` catches up with the
        // shrinking `entries.len()`. The old loop compared `scanned` against
        // the shrinking length and stopped at 50 entries / 149 bytes.
        let mut cache = Cache::new(100);
        for key in 1u32..=100 {
            let lease = cache.insert(key, value(key as u8, 1), 1);
            drop(lease);
        }
        let protected = cache.insert(101u32, value(0, 100), 100);
        // The protected entry stays (its caller holds the lease) and every
        // unleased entry is gone: 1 entry, exactly the budget.
        let stats = cache.stats();
        assert_eq!(stats.entries, 1, "{stats:?}");
        assert_eq!(stats.bytes, 100, "{stats:?}");
        assert_eq!(stats.evictions, 100, "{stats:?}");
        assert!(cache.contains(101));
        assert!(!cache.contains(1));
        assert!(!cache.contains(100));
        assert_eq!(protected.len(), 100);
        drop(protected);
    }

    #[test]
    fn leased_entries_do_not_consume_the_eviction_budget() {
        let mut cache = Cache::new(257);
        let held: Vec<_> = (0u32..256)
            .map(|key| cache.insert(key, value(key as u8, 1), 1))
            .collect();
        let eligible = cache.insert(256u32, value(0, 1), 1);
        drop(eligible);

        let protected = cache.insert(257u32, value(1, 1), 1);
        let stats = cache.stats();

        assert_eq!(stats.entries, 257, "{stats:?}");
        assert_eq!(stats.bytes, 257, "{stats:?}");
        assert_eq!(stats.evictions, 1, "{stats:?}");
        for key in 0u32..256 {
            assert!(cache.contains(key), "leased entry {key} must remain");
        }
        assert!(
            !cache.contains(256),
            "the eligible entry behind the cursor is evicted"
        );
        assert!(cache.contains(257), "the newly inserted entry is protected");
        assert_eq!(held.len(), 256);
        assert_eq!(protected.len(), 1);
        drop((held, protected));
    }

    #[test]
    fn a_permanent_cache_keeps_everything_and_reclaims_nothing() {
        let mut cache = Cache::new(0);
        let first = cache.insert(1u32, value(1, 64), 64);
        let second = cache.insert(2u32, value(2, 64), 64);
        assert!(cache.contains(1));
        assert!(cache.contains(2));
        assert_eq!(cache.reclaim_unleased(0).0, 0);
        assert_eq!(cache.stats().evictions, 0);
        drop((first, second));
    }

    #[test]
    fn stats_count_entries_bytes_hits_misses_evictions_and_reloads() {
        let mut cache = Cache::new(100);
        let first = cache.get(1); // miss
        assert!(first.is_none());
        cache.insert(1u32, value(1, 40), 40);
        assert!(cache.get(1).is_some()); // hit
        assert!(cache.get(2).is_none()); // miss
        cache.insert(2u32, value(2, 40), 40);
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.bytes, 80);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 2);
    }

    #[test]
    fn a_live_lease_is_not_counted_as_evictable() {
        let mut cache = Cache::new(1000);
        let lease = cache.insert(1u32, value(1, 40), 40);
        let _held = lease.clone();
        assert_eq!(cache.reclaim_unleased(0).0, 0);
        assert!(cache.contains(1));
    }

    #[test]
    fn stats_report_leased_bytes_high_water_and_over_budget_time() {
        let mut cache = Cache::new(100);
        let start = Instant::now();
        let first = cache.insert(1u32, value(1, 60), 60);
        let stats = cache.stats_at(start);
        assert_eq!(stats.leased_bytes, 60);
        assert_eq!(stats.leased_high_water_bytes, 60);
        // Both entries are leased, so the budget cannot evict either and the
        // cache is over it with live bytes.
        let second = cache.insert(2u32, value(2, 60), 60);
        let stats = cache.stats_at(start);
        assert_eq!(stats.bytes, 120);
        assert_eq!(stats.leased_bytes, 120);
        assert_eq!(stats.leased_high_water_bytes, 120);
        let stats = cache.stats_at(start + Duration::from_millis(5));
        assert!(
            stats.over_budget_ms >= 5,
            "sampled over-budget time: {}",
            stats.over_budget_ms
        );
        drop((first, second));
        // With the leases gone the cache can evict back under the budget.
        let stats = cache.stats_at(start + Duration::from_millis(10));
        assert_eq!(stats.leased_bytes, 0);
    }

    #[test]
    fn the_budget_is_read_from_megabytes() {
        assert_eq!(mb_from(None), 0, "unset is unbounded, as on main");
        assert_eq!(mb_from(Some("0")), 0, "0 is unbounded too");
        assert_eq!(mb_from(Some(" 128 ")), 128);
        assert_eq!(
            mb_from(Some("not a number")),
            0,
            "junk keeps the unbounded default"
        );
        assert_eq!(mb_from_os(Some(std::ffi::OsString::from("32"))), 32);
        assert_eq!(mb_from_os(None), DEFAULT_MB);
    }

    #[cfg(windows)]
    #[test]
    fn a_non_utf8_os_value_warns_and_keeps_the_unbounded_default() {
        use std::os::windows::ffi::OsStringExt;
        let invalid = std::ffi::OsString::from_wide(&[0xD800]);
        assert_eq!(mb_from_os(Some(invalid)), DEFAULT_MB);
    }

    #[test]
    fn the_unbounded_default_keeps_translations_past_the_old_512_mib_cap() {
        for setting in [None, Some("0")] {
            let budget = mb_from(setting).saturating_mul(1 << 20);
            assert_eq!(budget, 0, "unset and 0 both mean no budget");
            let mut cache = Cache::new(budget);
            // 600 MiB is past the old 512 MiB default threshold; both stay
            // because an unbounded cache never evicts.
            let first = cache.insert(1u32, value(1, 1), 300 << 20);
            let second = cache.insert(2u32, value(2, 1), 300 << 20);
            assert!(cache.contains(1));
            assert!(cache.contains(2));
            let stats = cache.stats();
            assert_eq!(stats.bytes, 600 << 20);
            assert_eq!(stats.evictions, 0);
            assert_eq!(stats.reloads, 0);
            drop((first, second));
        }
    }

    #[test]
    fn a_positive_megabyte_budget_evicts_and_a_later_request_reloads() {
        let budget = mb_from(Some("1")).saturating_mul(1 << 20);
        let mut cache = Cache::new(budget);
        let mib = 1u64 << 20;
        let first = cache.insert(1u32, value(1, 1), mib);
        drop(first);
        let second = cache.insert(2u32, value(2, 1), mib);
        assert!(!cache.contains(1), "the unleased oldest is evicted");
        assert!(cache.contains(2));
        drop(second);
        assert!(cache.get(1).is_none(), "it was evicted, so this is a miss");
        cache.insert(1u32, value(1, 1), mib);
        let stats = cache.stats();
        assert_eq!(stats.reloads, 1);
        assert_eq!(stats.evictions, 2);
    }

    #[test]
    fn insert_eviction_and_reclaim_keep_a_held_lease() {
        let cache = Arc::new(Mutex::new(Cache::new(80)));
        let lease = cache.lock().unwrap().insert(1u32, value(1, 40), 40);
        let worker = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                for n in 0..100u32 {
                    let mut cache = cache.lock().unwrap();
                    let key = 100 + n;
                    let just_made = cache.insert(key, value((n % 255) as u8, 40), 40);
                    drop(just_made);
                    let (_, removed) = cache.reclaim_unleased(0);
                    drop(removed);
                }
            })
        };
        worker.join().unwrap();
        // Insertion, budget eviction and reclaim all took the same lock; the
        // lease holder's value is still valid and still cached.
        assert_eq!(lease.len(), 40);
        assert!(lease.iter().all(|&b| b == 1));
        assert!(cache.lock().unwrap().contains(1));
    }

    #[test]
    fn reclaim_takes_the_oldest_unleased_entries_first() {
        let mut cache = Cache::new(1000);
        for (key, byte) in [(1u32, 1), (2, 2), (3, 3)] {
            let lease = cache.insert(key, value(byte, 40), 40);
            drop(lease);
        }
        let (bytes, removed) = cache.reclaim_unleased(40);
        drop(removed);
        assert_eq!(bytes, 40);
        assert!(!cache.contains(1), "the oldest is let go first");
        assert!(cache.contains(2));
        assert!(cache.contains(3));
    }

    fn translation(byte: u8) -> Arc<Translated> {
        Arc::new(Translated {
            host: larp_shader::emit::HostShader {
                stage: larp_shader::HwStage::Ps,
                dxil: vec![byte; 8],
                user_data: Vec::new(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                root_indexed_views: Vec::new(),
                half_views: Vec::new(),
                half_accesses: 0,
                lds_meetings: [0; 2],
                constant_reads: Vec::new(),
                slot_views: Vec::new(),
            },
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            depth_first: false,
            diag: None,
            replaced: false,
        })
    }

    #[test]
    fn a_translation_lease_keeps_its_dxil_even_after_eviction_pressure() {
        let mut cache = Cache::new(100);
        let key = Key {
            shader: [7; 32],
            variant: Variant::Base,
        };
        let lease = cache.insert(key, translation(7), 8);
        // Other translations fill the cache; the leased one cannot go.
        for byte in 1..=4 {
            let other = Key {
                shader: [byte; 32],
                variant: Variant::Base,
            };
            let held = cache.insert(other, translation(byte), 40);
            drop(held);
        }
        let (_, removed) = cache.reclaim_unleased(0);
        drop(removed);
        assert!(cache.contains(key));
        assert_eq!(lease.host.dxil, vec![7; 8]);
    }

    #[test]
    fn concurrent_requests_of_a_key_make_one_translation() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicU64, Ordering};

        let cache = Arc::new(Mutex::new(None::<Cache<u32, usize>>));
        let making = Arc::new(Mutex::new(()));
        let made = Arc::new(AtomicU64::new(0));
        let start = Arc::new(Barrier::new(3));
        let release = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for byte in [1usize, 2] {
            let cache = Arc::clone(&cache);
            let making = Arc::clone(&making);
            let made = Arc::clone(&made);
            let start = Arc::clone(&start);
            let release = Arc::clone(&release);
            threads.push(std::thread::spawn(move || {
                start.wait();
                let (lease, how, _) = get_or_make_in(&cache, 100, 1u32, &making, || {
                    made.fetch_add(1, Ordering::SeqCst);
                    release.wait();
                    Some((Arc::new(byte), 8))
                });
                (lease.expect("made or found"), how)
            }));
        }
        // Release both callers together; the first maker waits here rather
        // than relying on a sleep to make the second caller contend.
        start.wait();
        release.wait();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(made.load(Ordering::SeqCst), 1, "only one make runs");
        assert_eq!(
            results.iter().filter(|(_, how)| *how == How::Made).count(),
            1
        );
        assert_eq!(
            results.iter().filter(|(_, how)| *how != How::Made).count(),
            1,
            "the other call waited or observed the published value"
        );
        assert_eq!(
            *results[0].0, *results[1].0,
            "both callers see the made value"
        );
    }

    #[test]
    fn a_cache_hit_is_found_takes_no_clock_and_makes_nothing() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let cache = Arc::new(Mutex::new(None::<Cache<Key, Translated>>));
        let making = Mutex::new(());
        let key = Key {
            shader: [3; 32],
            variant: Variant::Base,
        };
        let made = AtomicU64::new(0);
        fn make(made: &AtomicU64) -> Option<(Arc<Translated>, u64)> {
            made.fetch_add(1, Ordering::SeqCst);
            Some((translation(3), 8))
        }
        let (first, how, _) = get_or_make_in(&cache, 100, key, &making, || make(&made));
        assert_eq!(how, How::Made);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        drop(first);
        let (again, how, elapsed) = get_or_make_in(&cache, 100, key, &making, || make(&made));
        assert_eq!(how, How::Found);
        assert_eq!(elapsed, Duration::ZERO, "a hit takes no clock");
        assert_eq!(made.load(Ordering::SeqCst), 1, "a hit makes nothing");
        assert!(again.is_some());
    }

    #[test]
    fn a_translation_made_again_after_eviction_has_the_same_dxil() {
        // The blob a pipeline is found by is named from its translation's
        // host code (`blobs::name`): a translation let go and made again must
        // give exactly the same bytes, or a remade pipeline would miss it.
        let cache = Arc::new(Mutex::new(None::<Cache<Key, Translated>>));
        let making = Mutex::new(());
        let key = Key {
            shader: [5; 32],
            variant: Variant::Base,
        };
        let (first, how, _) = get_or_make_in(&cache, 100, key, &making, || Some((translation(5), 8)));
        assert_eq!(how, How::Made);
        let first = first.expect("made");
        let dxil = first.host.dxil.clone();
        drop(first);
        let (_, removed) = {
            let mut held = cache.lock().unwrap();
            held.as_mut().expect("cache").reclaim_unleased(0)
        };
        drop(removed);
        let (again, how, _) = get_or_make_in(&cache, 100, key, &making, || Some((translation(5), 8)));
        assert_eq!(how, How::Made, "it had been let go, so this is a remake");
        assert_eq!(again.expect("remade").host.dxil, dxil);
    }
}
