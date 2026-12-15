//! Watches `OMSetRenderTargets` bindings to track the title's G-buffer pass at render size.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::*};

use super::Map;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    resource: usize,
    view_format: u32,
    format: u32,
    width: u64,
    height: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Bound {
    pub frame: u64,
    pub slots: Vec<usize>,
    pub size: [u32; 2],
}

const MAX_CACHED_SIZES: usize = 8;

#[derive(Default)]
struct SizeCache {
    entries: Vec<Bound>,
}

impl SizeCache {
    fn record(&mut self, bound: Bound) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.size == bound.size) {
            *existing = bound;
            return;
        }
        if self.entries.len() >= MAX_CACHED_SIZES
            && let Some((oldest, _)) = self.entries.iter().enumerate().min_by_key(|(_, e)| e.frame)
        {
            self.entries.swap_remove(oldest);
        }
        self.entries.push(bound);
    }

    fn latest_for(&self, render: [u32; 2]) -> Option<Bound> {
        self.entries.iter().find(|b| b.size == render).cloned()
    }

    fn latest(&self) -> Option<Bound> {
        self.entries.iter().max_by_key(|b| b.frame).cloned()
    }
}

static LATEST: Mutex<SizeCache> = Mutex::new(SizeCache {
    entries: Vec::new(),
});

pub(crate) fn latest() -> Option<Bound> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).latest()
}

pub(crate) fn latest_for(render: [u32; 2]) -> Option<Bound> {
    LATEST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .latest_for(render)
}

pub(crate) fn pass_key(formats: &[u32]) -> String {
    let formats: Vec<String> = formats
        .iter()
        .map(|&f| {
            if f == 0 {
                "_".to_owned()
            } else {
                f.to_string()
            }
        })
        .collect();
    format!("pass:{}", formats.join("/"))
}

pub(crate) fn active() -> bool {
    super::ready()
}

fn fits(slots: &[Slot], map: &Map, has_depth: bool) -> Option<[u32; 2]> {
    if !has_depth || slots.len() != map.pass.len() {
        return None;
    }
    if !slots
        .iter()
        .zip(&map.pass)
        .all(|(s, &f)| (s.resource == 0 && f == 0) || (s.resource != 0 && s.view_format == f))
    {
        return None;
    }
    let mut size: Option<[u32; 2]> = None;
    for (_, slot) in map.slots() {
        let s = slots.get(slot)?;
        if s.resource == 0 {
            return None;
        }
        let target = [u32::try_from(s.width).ok()?, s.height];
        if *size.get_or_insert(target) != target {
            return None;
        }
    }
    size
}

/// Inspects an `OMSetRenderTargets` binding with `(resource_address, rtv_view_format)` per slot.
pub(crate) fn bound(slots: &[(usize, u32)], depth_resource: usize) {
    let map = if super::ready() && depth_resource != 0 {
        super::map().ok().filter(|map| {
            slots.len() == map.pass.len()
                && slots
                    .iter()
                    .zip(&map.pass)
                    .all(|(&(resource, format), &expected)| {
                        if resource == 0 {
                            expected == 0
                        } else {
                            expected != 0 && (format == 0 || format == expected)
                        }
                    })
        })
    } else {
        None
    };
    let Some(map) = map else {
        return;
    };

    let resolved: Vec<Slot> = slots
        .iter()
        .map(|&(resource, view_format)| {
            let Some(held) = crate::resource::held_texture(resource) else {
                return Slot {
                    resource: 0,
                    view_format: 0,
                    format: 0,
                    width: 0,
                    height: 0,
                };
            };
            let Some(host_tex) = crate::resource::host_copy_made(held.get()) else {
                return Slot {
                    resource: 0,
                    view_format: 0,
                    format: 0,
                    width: 0,
                    height: 0,
                };
            };
            // SAFETY: live host texture while `held` keeps the title resource referenced.
            let desc = unsafe { host_tex.texture.GetDesc() };
            Slot {
                resource,
                view_format: if view_format != 0 {
                    view_format
                } else {
                    desc.Format.0 as u32
                },
                format: desc.Format.0 as u32,
                width: desc.Width,
                height: desc.Height,
            }
        })
        .collect();

    let frame = crate::queue::presented() + 1;
    let formats: Vec<u32> = resolved
        .iter()
        .map(|s| if s.resource == 0 { 0 } else { s.view_format })
        .collect();
    let key = pass_key(&formats);
    if let Some(size) = fits(&resolved, map, depth_resource != 0) {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Relaxed) {
            let slot_desc: Vec<(usize, u32, u32)> = resolved
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.view_format, s.format))
                .collect();
            tracing::info!(pass = %key, ?size, slots = ?slot_desc, "Ray Reconstruction: G-buffer pass matched");
        }
        LATEST
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(Bound {
                frame,
                slots: resolved.iter().map(|s| s.resource).collect(),
                size,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_pass_does_not_overwrite_main_render_size() {
        let mut cache = SizeCache::default();
        cache.record(Bound {
            frame: 100,
            slots: vec![1, 2, 3],
            size: [2560, 1440],
        });
        cache.record(Bound {
            frame: 100,
            slots: vec![9, 8, 7],
            size: [1024, 1024],
        });
        let main = cache
            .latest_for([2560, 1440])
            .expect("main render size must stay cached");
        assert_eq!(main.slots, vec![1, 2, 3]);
        assert_eq!(main.frame, 100);
    }

    #[test]
    fn latest_for_returns_none_when_only_other_size_exists() {
        let mut cache = SizeCache::default();
        cache.record(Bound {
            frame: 100,
            slots: vec![9, 8, 7],
            size: [1024, 1024],
        });
        assert!(cache.latest_for([2560, 1440]).is_none());
        assert_eq!(cache.latest().map(|b| b.size), Some([1024, 1024]));
    }

    #[test]
    fn same_size_new_frame_overwrites_old_frame_and_evicts_oldest_over_cap() {
        let mut cache = SizeCache::default();
        cache.record(Bound {
            frame: 10,
            slots: vec![1],
            size: [2560, 1440],
        });
        cache.record(Bound {
            frame: 11,
            slots: vec![2],
            size: [2560, 1440],
        });
        let updated = cache.latest_for([2560, 1440]).unwrap();
        assert_eq!(updated.frame, 11);
        assert_eq!(updated.slots, vec![2]);

        for i in 1..=MAX_CACHED_SIZES {
            cache.record(Bound {
                frame: 20 + i as u64,
                slots: vec![i],
                size: [640 + i as u32, 480],
            });
        }
        assert!(
            cache.latest_for([2560, 1440]).is_none(),
            "oldest size must be evicted when cap is exceeded"
        );
    }
}
