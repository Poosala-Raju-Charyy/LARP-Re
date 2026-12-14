//! WDDM video-memory residency priorities (`ID3D12Device1::SetResidencyPriority`).
//!
//! By default every D3D12 heap and committed resource receives
//! `D3D12_RESIDENCY_PRIORITY_NORMAL`. On discrete GPUs with sufficient
//! effective local-memory budget under pressure, WDDM's video memory manager
//! (`VidMm`) treats render targets, depth-stencil buffers, frame-generation
//! surfaces, and GPU work heaps the same as cold streamed textures or
//! system-memory staging buffers, causing eviction stalls when hot frame
//! resources are paged out across PCIe.
//!
//! This module assigns a four-tier priority hierarchy strictly within D3D12's
//! guaranteed non-privileged range (`LOW`..=`HIGH`; `MAXIMUM` is avoided per
//! Microsoft's D3D12 guidance because it is not guaranteed on all systems):
//!
//! - [`Priority::Critical`] (`D3D12_RESIDENCY_PRIORITY_HIGH`, `0xA001_0000`):
//!   committed render targets, depth-stencil textures and depth twins, frame
//!   generation and sharpening surfaces, and card-local buffer heaps (`heaps::Kind::Card`).
//! - [`Priority::Elevated`] (`0x9000_0000`, midpoint between `NORMAL` and `HIGH`):
//!   committed unordered-access textures, shader-writable card buffers, and
//!   CPU-visible VRAM (`GPU_UPLOAD` / NVAPI CVV) allocations.
//! - *(Untouched WDDM default `NORMAL`, `0x7800_0000`)*: read-only streamed and
//!   sampled textures, so WDDM trims cold streamed textures before hot targets.
//! - [`Priority::Low`] (`D3D12_RESIDENCY_PRIORITY_LOW`, `0x5000_0000`):
//!   system-memory upload, read-back, and shared staging heaps/buffers.
//!
//! Note: D3D12 requires `SetResidencyPriority` to be called on committed
//! resources or on the owning `ID3D12Heap` (never on placed resources).
//!
//! By default, discrete adapters enable this at an effective local-memory
//! budget of 7.25 GiB and disable it below 7 GiB; UMA adapters stay off.
//! The budget is rechecked at most once per second, with 256 MiB hysteresis
//! to avoid flapping. `LARP_RESIDENCY_PRIORITY` on/off words explicitly
//! override the default (including the UMA guard); unknown values warn and
//! leave the conservative budget policy in effect.

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESIDENCY_PRIORITY, D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
    ID3D12Device, ID3D12Device1, ID3D12Heap, ID3D12Pageable, ID3D12Resource,
};
use windows::core::Interface;

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: D3D12_RESIDENCY_PRIORITY = D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// Residency tier for a committed resource or `ID3D12Heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// Render targets, depth-stencil buffers, frame-gen/sharpening surfaces,
    /// and card-local buffer heaps (`D3D12_RESIDENCY_PRIORITY_HIGH`).
    Critical,
    /// Shader-writable UAV textures, card UAV buffers, and CPU-visible VRAM
    /// buffers (strictly above WDDM `NORMAL`, below `Critical`).
    Elevated,
    /// System-memory upload, read-back, and shared staging allocations
    /// (`D3D12_RESIDENCY_PRIORITY_LOW`).
    Low,
}

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Critical, Elevated, Low]`) plus failures.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` / `SetResidencyPriority` unsupported.
static SUPPORTED: AtomicBool = AtomicBool::new(true);

fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| {
            v != "0"
                && !v.eq_ignore_ascii_case("off")
                && !v.eq_ignore_ascii_case("false")
                && !v.eq_ignore_ascii_case("no")
        })
}

const MIN_DEFAULT_LOCAL_BUDGET_BYTES: u64 = 7 << 30;
const ENABLE_HYSTERESIS_BYTES: u64 = 256 << 20;
const BUDGET_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
static AUTO_ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_LOGGED: AtomicU8 = AtomicU8::new(0);

/// The explicit `LARP_RESIDENCY_PRIORITY` override, read once through
/// the shared three-state switch parser (`larp_core::switch::asked`):
/// on/off words are `Some`, unset/empty/unknown (a typo included) and
/// non-text values are `None`, so the budget default stays in effect
/// rather than an unrecognized word forcing residency on below the
/// gate. Cached here because `enabled` may be asked before the host
/// (and the budget) exists, and the shared reader warns per call.
fn residency_override() -> Option<bool> {
    static OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| larp_core::switch::asked("LARP_RESIDENCY_PRIORITY"))
}

fn enabled_for_local_budget(
    budget: Option<u64>,
    override_setting: Option<bool>,
    is_uma: bool,
    was_enabled: bool,
) -> bool {
    if let Some(on) = override_setting {
        return on;
    }
    if is_uma {
        return false;
    }
    let threshold = if was_enabled {
        MIN_DEFAULT_LOCAL_BUDGET_BYTES
    } else {
        MIN_DEFAULT_LOCAL_BUDGET_BYTES + ENABLE_HYSTERESIS_BYTES
    };
    budget.is_some_and(|budget| budget >= threshold)
}

// Serialize budget refreshes so a burst of allocations shares one DXGI budget sample.
// The short TTL still lets the default turn off after world-load budget drops.
#[derive(Default)]
struct BudgetCache {
    sampled_at: Option<Instant>,
    budget: Option<u64>,
}

impl BudgetCache {
    fn get(&mut self, now: Instant, refresh: impl FnOnce() -> Option<u64>) -> Option<u64> {
        if self
            .sampled_at
            .is_some_and(|at| now.saturating_duration_since(at) < BUDGET_REFRESH_INTERVAL)
        {
            return self.budget;
        }
        let budget = refresh();
        self.sampled_at = Some(now);
        self.budget = budget;
        budget
    }
}

static BUDGET_CACHE: OnceLock<Mutex<BudgetCache>> = OnceLock::new();

fn current_budget() -> Option<u64> {
    let cache = BUDGET_CACHE.get_or_init(|| Mutex::new(BudgetCache::default()));
    let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.get(Instant::now(), crate::cardmem::residency_budget)
}

/// Whether WDDM residency priority tagging is active. The budget policy is
/// refreshed on demand instead of being latched at the first allocation.
#[inline]
pub(crate) fn enabled() -> bool {
    let override_setting = residency_override();
    let Some(host) = crate::host::host_if_initialized() else {
        return override_setting.unwrap_or(false);
    };
    let is_uma = host.is_uma();
    let budget = if override_setting.is_none() && !is_uma {
        current_budget()
    } else {
        None
    };
    let was_enabled = AUTO_ENABLED.load(Ordering::Relaxed);
    let on = enabled_for_local_budget(budget, override_setting, is_uma, was_enabled);
    if override_setting.is_none() {
        AUTO_ENABLED.store(on, Ordering::Relaxed);
    }
    let state = if on { 2 } else { 1 };
    if LAST_LOGGED.swap(state, Ordering::Relaxed) != state {
        tracing::info!(
            on,
            local_budget_mib = ?budget.map(|bytes| bytes >> 20),
            override_setting = ?override_setting,
            uma = is_uma,
            "residency: WDDM tiered residency priorities (LARP_RESIDENCY_PRIORITY)"
        );
    }
    on
}
/// Whether the shared alias pool's heaps (`crate::poolheap`, on the cards
/// `crate::cardmem::share_pool` names) are tagged [`Priority::Critical`], as the committed
/// render targets and depth buffers they stand for are
/// (`LARP_RESIDENCY_ALIAS_POOL`, default on, `0` turns it off; needs
/// `LARP_RESIDENCY_PRIORITY` on).
///
/// Left at the default priority, that heap (about 0.5 GiB of every pass's
/// targets) ranks under the card buffer heaps and is what the system moves
/// to the PC's memory when a new heap needs room: a kernel trace of a run
/// on a card of 8 GB (issue #3789) shows a 512 MiB heap of aliased placed
/// resources at the default class moved off the card for two new 128 MiB
/// heaps of the high class, 22 failed moves back, and the wait for the card
/// at 90 to 128 ms a frame from then on. On by default since a run on a
/// card of 8 GB (issue #4650) compared the two: without it 25.9 fps fell to
/// 7.7 with the wait for the card at 98 ms, with it 26.5 fps fell only to
/// 18 to 20 with the wait at 3 to 15 ms.
pub(crate) fn alias_pool() -> bool {
    // Only the env flag is cached: `enabled()` is asked each time, so a
    // call made before the host (and its budget) exists cannot latch the
    // pool off for the rest of the run.
    static FLAG: OnceLock<bool> = OnceLock::new();
    enabled()
        && *FLAG.get_or_init(|| {
            let flag = flag_on(std::env::var_os("LARP_RESIDENCY_ALIAS_POOL").as_deref());
            tracing::info!(flag, "residency: the shared alias pool's heaps at the render targets' priority (LARP_RESIDENCY_ALIAS_POOL)");
            flag
        })
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` bitmask into a
/// residency tier, or `None` to leave read-only/streamed textures at WDDM's
/// default `NORMAL` priority.
///
/// Bit definitions match `D3D12_RESOURCE_FLAGS`:
/// `0x1` = `ALLOW_RENDER_TARGET`, `0x2` = `ALLOW_DEPTH_STENCIL`,
/// `0x4` = `ALLOW_UNORDERED_ACCESS`.
#[inline]
pub(crate) const fn for_texture_flags(flags: u32) -> Option<Priority> {
    const ALLOW_RENDER_TARGET: u32 = 1;
    const ALLOW_DEPTH_STENCIL: u32 = 2;
    const ALLOW_UNORDERED_ACCESS: u32 = 4;
    if flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        Some(Priority::Critical)
    } else if flags & ALLOW_UNORDERED_ACCESS != 0 {
        Some(Priority::Elevated)
    } else {
        None
    }
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`.
///
/// Must not be called on placed resources (call [`set_heap`] on their owning
/// `ID3D12Heap` instead).
pub(crate) fn set_resource(device: &ID3D12Device, resource: &ID3D12Resource, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap` (covering all resources
/// placed inside it).
pub(crate) fn set_heap(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

fn set_pageable(device: &ID3D12Device, pageable: &ID3D12Pageable, priority: Priority) {
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        return;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [priority.raw()];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn counts() -> [u64; 4] {
    [
        COUNTS[0].load(Ordering::Relaxed),
        COUNTS[1].load(Ordering::Relaxed),
        COUNTS[2].load(Ordering::Relaxed),
        COUNTS[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
        D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESIDENCY_PRIORITY_HIGH,
        D3D12_RESIDENCY_PRIORITY_LOW, D3D12_RESIDENCY_PRIORITY_MAXIMUM, D3D12_RESIDENCY_PRIORITY_MINIMUM,
        D3D12_RESIDENCY_PRIORITY_NORMAL, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12CreateDevice, ID3D12Device,
        ID3D12Heap, ID3D12Pageable, ID3D12Resource,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    use super::{
        BUDGET_REFRESH_INTERVAL, BudgetCache, Priority, counts, enabled_for_local_budget, flag_on,
        for_texture_flags, set_pageable,
    };
    use windows::core::Interface;

    #[test]
    fn env_flag_parses_explicit_overrides_and_empty_means_default() {
        // Through the shared three-state reader (`asked_in`): on/off
        // words are explicit, unset/empty/unknown are the budget default.
        let setting = |v: Option<&str>| {
            larp_core::switch::asked_in("LARP_RESIDENCY_PRIORITY", v.map(OsStr::new))
        };
        assert_eq!(setting(None), None);
        assert_eq!(setting(Some("")), None);
        assert_eq!(setting(Some("  ")), None);
        assert_eq!(setting(Some("1")), Some(true));
        assert_eq!(setting(Some("on")), Some(true));
        assert_eq!(setting(Some("true")), Some(true));
        assert_eq!(setting(Some("\"off\"")), Some(false));
        for off in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n", "\tfalse "] {
            assert_eq!(setting(Some(off)), Some(false), "{off:?} should disable residency priorities");
        }
        // An unrecognized word is not an override: the budget gate keeps
        // deciding instead of a typo forcing residency on.
        assert_eq!(setting(Some("treu")), None);
    }

    #[test]
    fn the_alias_pool_switch_is_on_unless_turned_off() {
        // `alias_pool` reads LARP_RESIDENCY_ALIAS_POOL with `flag_on`: unset is on.
        assert!(flag_on(None));
        for on in ["", "1", "on", "ON", "true", "Yes", " 1 ", "on\r\n"] {
            assert!(flag_on(Some(OsStr::new(on))), "{on:?} should keep the alias pool's priority");
        }
        for off in ["0", "off", "OFF", "false", "no", " 0 ", "0\r\n"] {
            assert!(!flag_on(Some(OsStr::new(off))), "{off:?} should leave the alias pool's priority alone");
        }
    }

    #[test]
    fn budget_hysteresis_turns_on_conservatively_and_off_after_world_load() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        let enable_at = 7 * GIB + 256 * MIB;
        assert!(!enabled_for_local_budget(None, None, false, false));
        assert!(!enabled_for_local_budget(Some(7 * GIB), None, false, false));
        assert!(!enabled_for_local_budget(Some(enable_at - 1), None, false, false));
        assert!(enabled_for_local_budget(Some(enable_at), None, false, false));
        assert!(enabled_for_local_budget(Some(7 * GIB), None, false, true));
        assert!(!enabled_for_local_budget(Some(7 * GIB - 1), None, false, true));
    }

    #[test]
    fn uma_defaults_off_but_explicit_override_wins() {
        const GIB: u64 = 1 << 30;
        assert!(!enabled_for_local_budget(Some(12 * GIB), None, true, false));
        assert!(enabled_for_local_budget(None, Some(true), true, false));
        assert!(!enabled_for_local_budget(Some(12 * GIB), Some(false), false, true));
    }

    #[test]
    fn budget_cache_refreshes_at_one_second_without_duplicate_queries() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut cache = BudgetCache::default();
        let mut queries = 0;
        assert_eq!(
            cache.get(now, || {
                queries += 1;
                Some(8)
            }),
            Some(8)
        );
        assert_eq!(
            cache.get(now + Duration::from_millis(500), || {
                queries += 1;
                Some(6)
            }),
            Some(8)
        );
        assert_eq!(queries, 1);
        assert_eq!(
            cache.get(now + BUDGET_REFRESH_INTERVAL, || {
                queries += 1;
                Some(6)
            }),
            Some(6)
        );
        assert_eq!(queries, 2);
    }

    #[test]
    fn priority_ordering_stays_within_d3d12_guaranteed_range() {
        let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
        let low = Priority::Low.raw().0 as u32;
        let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
        let elevated = Priority::Elevated.raw().0 as u32;
        let critical = Priority::Critical.raw().0 as u32;
        let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;

        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
        assert!(min < low);
        assert!(low < normal);
        assert!(normal < elevated);
        assert!(elevated < critical);
        assert!(critical < max);
    }

    #[test]
    fn texture_flags_classify_targets_uavs_and_read_only_textures() {
        // Plain read-only / streamed texture -> untouched WDDM NORMAL.
        assert_eq!(for_texture_flags(0), None);
        // Deny-shader-resource (0x8) without RT/DS/UAV -> untouched NORMAL.
        assert_eq!(for_texture_flags(0x8), None);
        // Render target, depth-stencil, or combined with UAV -> Critical.
        assert_eq!(for_texture_flags(0x1), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x1 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2 | 0x4), Some(Priority::Critical));
        // Compute UAV-only texture -> Elevated.
        assert_eq!(for_texture_flags(0x4), Some(Priority::Elevated));
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn set_residency_priority_succeeds_for_all_tiers_on_hardware() {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation on the default adapter.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice failed");
        let device = device.expect("D3D12 device missing");

        let before = counts();

        // 1. Committed DEFAULT UAV buffer -> Elevated.
        let default_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let uav_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 65536,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut uav_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &uav_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut uav_buf,
            )
        }
        .expect("CreateCommittedResource (default) failed");
        // Bypass `enabled()`/`set_resource` on purpose: this test creates a
        // standalone device without the host, so the policy gate would no-op
        // every call; what is under test is the COM call itself.
        let uav_pageable = uav_buf
            .as_ref()
            .unwrap()
            .cast::<ID3D12Pageable>()
            .expect("resource is pageable");
        set_pageable(&device, &uav_pageable, Priority::Elevated);

        // 2. Committed UPLOAD buffer -> Low.
        let upload_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let upload_desc = D3D12_RESOURCE_DESC { Flags: Default::default(), ..uav_desc };
        let mut upload_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed upload buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &upload_heap,
                D3D12_HEAP_FLAG_NONE,
                &upload_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
        }
        .expect("CreateCommittedResource (upload) failed");
        let upload_pageable = upload_buf
            .as_ref()
            .unwrap()
            .cast::<ID3D12Pageable>()
            .expect("resource is pageable");
        set_pageable(&device, &upload_pageable, Priority::Low);

        // 3. Card ID3D12Heap -> Critical.
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: 65536,
            Properties: default_heap,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut card_heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation.
        unsafe { device.CreateHeap(&heap_desc, &mut card_heap) }.expect("CreateHeap failed");
        let heap_pageable = card_heap
            .as_ref()
            .unwrap()
            .cast::<ID3D12Pageable>()
            .expect("heap is pageable");
        set_pageable(&device, &heap_pageable, Priority::Critical);

        let after = counts();
        assert_eq!(after[0] - before[0], 1, "Critical heap priority should succeed");
        assert_eq!(after[1] - before[1], 1, "Elevated resource priority should succeed");
        assert_eq!(after[2] - before[2], 1, "Low resource priority should succeed");
        assert_eq!(after[3] - before[3], 0, "no SetResidencyPriority errors expected");
    }
}
