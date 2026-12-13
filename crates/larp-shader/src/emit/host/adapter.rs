//! Pure adapter-selection policy shared by the runtime and shader host checks.
//! LARP_GPU_LUID accepts a HIGH:LOW hexadecimal DXGI LUID printed by list-gpus.

/// The environment variable used to pin a host D3D12 adapter by LUID.
pub const LUID_ENV: &str = "LARP_GPU_LUID";

/// The requested adapter LUID, or an empty string for automatic selection.
pub fn requested() -> String {
    std::env::var(LUID_ENV).unwrap_or_default()
}

/// Parse a LUID written as two hexadecimal 32-bit words, HIGH:LOW.
fn parse_luid(value: &str) -> Option<u64> {
    let (high, low) = value.split_once(':')?;
    let word = |part: &str| {
        let part = part.trim();
        let part = part
            .strip_prefix("0x")
            .or_else(|| part.strip_prefix("0X"))
            .unwrap_or(part);
        if part.is_empty() || part.len() > 8 {
            return None;
        }
        u32::from_str_radix(part, 16).ok()
    };
    Some((u64::from(word(high)?) << 32) | u64::from(word(low)?))
}

/// Format a DXGI LUID as HIGH:LOW, suitable for LARP_GPU_LUID.
pub fn format_luid(luid: u64) -> String {
    format!("{:08X}:{:08X}", (luid >> 32) as u32, luid as u32)
}

/// What LARP_GPU_LUID asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    /// Unset or empty: try the first high-performance hardware adapter.
    Auto,
    /// Match this exact DXGI LUID.
    Luid(u64),
    /// A non-empty value that is not a valid HIGH:LOW LUID.
    Invalid(&'a str),
}

impl<'a> Request<'a> {
    pub fn parse(value: &'a str) -> Self {
        let value = value.trim();
        if value.is_empty() {
            Self::Auto
        } else if let Some(luid) = parse_luid(value) {
            Self::Luid(luid)
        } else {
            Self::Invalid(value)
        }
    }

    fn matches<H>(&self, adapter: &Adapter<H>) -> bool {
        match *self {
            Self::Luid(luid) => adapter.luid == luid,
            Self::Auto | Self::Invalid(_) => false,
        }
    }
}

/// An adapter as DXGI lists it, with handle the caller's own adapter object.
#[derive(Clone, Debug)]
pub struct Adapter<H> {
    /// Its place in IDXGIFactory1::EnumAdapters1.
    pub index: u32,
    /// Its place in EnumAdapterByGpuPreference(HIGH_PERFORMANCE), if available.
    pub rank: Option<u32>,
    /// DXGI_ADAPTER_DESC1::AdapterLuid, converted by luid().
    pub luid: u64,
    /// The description, without its NUL padding.
    pub name: String,
    pub vendor: u32,
    pub vram_mb: u64,
    /// Microsoft's Basic Render Driver or WARP: never chosen.
    pub software: bool,
    pub handle: H,
}

/// Whether an adapter is software: DXGI_ADAPTER_FLAG_SOFTWARE, or Microsoft's
/// Basic Render Driver, which some systems list without the flag.
pub fn is_software(flags: u32, vendor: u32, device: u32) -> bool {
    flags & 2 != 0 || (vendor == 0x1414 && device == 0x8c)
}

/// A DXGI LUID (LowPart, HighPart) as one number.
pub fn luid(low: u32, high: i32) -> u64 {
    (u64::from(high as u32) << 32) | u64::from(low)
}

/// The original high-performance enumeration index for an adapter LUID.
/// Missing descriptors leave gaps in `ranks`; do not compress those indices.
pub fn preference_rank(luid: u64, ranks: &[(u32, u64)]) -> Option<u32> {
    ranks
        .iter()
        .find_map(|&(rank, listed)| (listed == luid).then_some(rank))
}

/// What became of the LUID request, for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// LARP_GPU_LUID was unset or empty; automatic selection was used.
    Auto,
    /// The requested adapter made a device.
    Taken,
    /// LARP_GPU_LUID was not a valid HIGH:LOW LUID; automatic selection was used.
    Invalid,
    /// No hardware adapter has the requested LUID; automatic selection was used.
    Unmatched,
    /// The matching adapter made no usable device; automatic selection skipped it.
    Refused { index: u32 },
}

/// The adapter chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick<D> {
    /// The device made on the adapter with this LUID.
    Adapter { luid: u64, device: D },
    /// DXGI's default adapter: no device yet, the caller makes it.
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice<D> {
    pub pick: Pick<D>,
    pub asked: Asked,
}

/// Choose a requested adapter first, then fall back to the first ranked
/// hardware adapter that can create a device with enhanced barriers. A
/// refused LUID is not probed a second time. If no ranked adapter works,
/// leave DXGI's default adapter for the caller to create.
pub fn choose<H, D>(
    request: Request<'_>,
    adapters: &[Adapter<H>],
    mut make: impl FnMut(&Adapter<H>) -> Option<D>,
) -> Choice<D> {
    let picked = |adapter: &Adapter<H>, device, asked| Choice {
        pick: Pick::Adapter {
            luid: adapter.luid,
            device,
        },
        asked,
    };

    let mut refused = None;
    let asked = match request {
        Request::Auto => Asked::Auto,
        Request::Invalid(_) => Asked::Invalid,
        Request::Luid(_) => {
            let named = adapters
                .iter()
                .filter(|adapter| !adapter.software && request.matches(adapter))
                .min_by_key(|adapter| adapter.index);
            match named {
                None => Asked::Unmatched,
                Some(adapter) => match make(adapter) {
                    Some(device) => return picked(adapter, device, Asked::Taken),
                    None => {
                        refused = Some(adapter.luid);
                        Asked::Refused {
                            index: adapter.index,
                        }
                    }
                },
            }
        }
    };

    let mut ranked: Vec<&Adapter<H>> = adapters
        .iter()
        .filter(|adapter| {
            adapter.rank.is_some()
                && !adapter.software
                && Some(adapter.luid) != refused
        })
        .collect();
    ranked.sort_by_key(|adapter| adapter.rank);
    for adapter in ranked {
        if let Some(device) = make(adapter) {
            return picked(adapter, device, asked);
        }
    }

    Choice {
        pick: Pick::Default,
        asked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IGPU: u64 = 0x10;
    const DGPU: u64 = 0x20;
    const WARP: u64 = 0x30;

    /// A made-up adapter whose handle says whether it makes a device with
    /// enhanced barriers.
    fn adapter(
        index: u32,
        rank: Option<u32>,
        luid: u64,
        name: &str,
        enhanced_barriers: bool,
    ) -> Adapter<bool> {
        Adapter {
            index,
            rank,
            luid,
            name: name.to_owned(),
            vendor: 0,
            vram_mb: 0,
            software: false,
            handle: enhanced_barriers,
        }
    }

    /// A laptop: the iGPU lacks enhanced barriers, the dGPU ranks first,
    /// and the Basic Render Driver is listed last.
    fn laptop() -> Vec<Adapter<bool>> {
        vec![
            adapter(0, Some(1), IGPU, "Intel(R) UHD Graphics", false),
            adapter(1, Some(0), DGPU, "NVIDIA GeForce RTX 3050 Laptop GPU", true),
            Adapter {
                software: true,
                ..adapter(2, Some(2), WARP, "Microsoft Basic Render Driver", true)
            },
        ]
    }

    /// Run choose with a probe shared by runtime and translator; also record
    /// the LUIDs probed, in order.
    fn run(value: &str, adapters: &[Adapter<bool>]) -> (Choice<u64>, Vec<u64>) {
        let mut probed = Vec::new();
        let choice = choose(Request::parse(value), adapters, |adapter| {
            probed.push(adapter.luid);
            adapter.handle.then_some(adapter.luid)
        });
        (choice, probed)
    }

    fn on(luid: u64) -> Pick<u64> {
        Pick::Adapter { luid, device: luid }
    }

    #[test]
    fn preference_rank_preserves_gaps_when_a_descriptor_cannot_be_read() {
        let ranks = [(0, IGPU), (2, DGPU)];
        assert_eq!(preference_rank(IGPU, &ranks), Some(0));
        assert_eq!(preference_rank(DGPU, &ranks), Some(2));
        assert_eq!(preference_rank(WARP, &ranks), None);
    }

    #[test]
    fn values_parse_to_requests() {
        assert_eq!(Request::parse(""), Request::Auto);
        assert_eq!(Request::parse("  "), Request::Auto);
        assert_eq!(Request::parse("00000000:00000020"), Request::Luid(DGPU));
        assert_eq!(Request::parse("0x00000000:0x00000020"), Request::Luid(DGPU));
        assert_eq!(
            Request::parse("12345678:9ABCDEF0"),
            Request::Luid(0x1234_5678_9ABC_DEF0)
        );
        assert_eq!(Request::parse("default"), Request::Invalid("default"));
        assert_eq!(Request::parse("1"), Request::Invalid("1"));
        assert_eq!(Request::parse("rtx 3050"), Request::Invalid("rtx 3050"));
        assert_eq!(format_luid(DGPU), "00000000:00000020");
        assert_eq!(format_luid(0x1234_5678_9ABC_DEF0), "12345678:9ABCDEF0");
    }

    #[test]
    fn unset_takes_the_first_high_performance_adapter_with_enhanced_barriers() {
        let (choice, probed) = run("", &laptop());
        assert_eq!(
            choice,
            Choice {
                pick: on(DGPU),
                asked: Asked::Auto
            }
        );
        assert_eq!(probed, [DGPU]);
    }

    #[test]
    fn a_luid_selects_the_same_adapter_after_dxgi_indices_change() {
        let before = laptop();
        let after = [
            adapter(0, Some(0), DGPU, "NVIDIA GeForce RTX 3050 Laptop GPU", true),
            adapter(1, Some(1), IGPU, "Intel(R) UHD Graphics", false),
        ];
        assert_eq!(
            run("00000000:00000020", &before).0,
            Choice {
                pick: on(DGPU),
                asked: Asked::Taken
            }
        );
        assert_eq!(
            run("00000000:00000020", &after).0,
            Choice {
                pick: on(DGPU),
                asked: Asked::Taken
            }
        );
    }

    #[test]
    fn a_luid_that_is_not_usable_falls_back_to_the_next_adapter() {
        let (choice, probed) = run("00000000:00000010", &laptop());
        assert_eq!(
            choice,
            Choice {
                pick: on(DGPU),
                asked: Asked::Refused { index: 0 }
            }
        );
        assert_eq!(probed, [IGPU, DGPU]);
    }

    #[test]
    fn an_unknown_luid_falls_back_to_automatic_selection() {
        assert_eq!(
            run("00000000:00000021", &laptop()).0,
            Choice {
                pick: on(DGPU),
                asked: Asked::Unmatched
            }
        );
    }

    #[test]
    fn an_invalid_value_warns_and_falls_back_to_automatic_selection() {
        assert_eq!(
            run("not-a-luid", &laptop()).0,
            Choice {
                pick: on(DGPU),
                asked: Asked::Invalid
            }
        );
    }

    #[test]
    fn software_adapters_are_never_chosen() {
        assert!(is_software(2, 0, 0));
        assert!(is_software(0, 0x1414, 0x8c));
        assert!(!is_software(0, 0x10de, 0x2484));

        let only_warp = [
            Adapter {
                software: true,
                ..adapter(0, Some(0), WARP, "Microsoft Basic Render Driver", true)
            },
            adapter(1, Some(1), IGPU, "Intel(R) UHD Graphics", true),
        ];
        let (choice, probed) = run("", &only_warp);
        assert_eq!(
            choice,
            Choice {
                pick: on(IGPU),
                asked: Asked::Auto
            }
        );
        assert_eq!(probed, [IGPU]);

        let warp_only = [Adapter {
            software: true,
            ..adapter(0, Some(0), WARP, "Microsoft Basic Render Driver", true)
        }];
        assert_eq!(
            run("", &warp_only).0,
            Choice {
                pick: Pick::Default,
                asked: Asked::Auto
            }
        );
    }

    #[test]
    fn an_adapter_without_enhanced_barriers_falls_through_to_the_next() {
        let older_first = [
            adapter(0, Some(0), DGPU, "AMD Radeon RX 580", false),
            adapter(1, Some(1), IGPU, "AMD Radeon(TM) 780M", true),
        ];
        let (choice, probed) = run("", &older_first);
        assert_eq!(
            choice,
            Choice {
                pick: on(IGPU),
                asked: Asked::Auto
            }
        );
        assert_eq!(probed, [DGPU, IGPU]);

        let none = [adapter(0, Some(0), DGPU, "AMD Radeon RX 580", false)];
        assert_eq!(
            run("", &none).0,
            Choice {
                pick: Pick::Default,
                asked: Asked::Auto
            }
        );
    }

    #[test]
    fn without_a_preference_order_auto_uses_dxgi_default_but_luid_still_works() {
        let unranked = [
            adapter(0, None, IGPU, "Intel(R) UHD Graphics", true),
            adapter(1, None, DGPU, "NVIDIA GeForce RTX 3050", true),
        ];
        assert_eq!(
            run("", &unranked).0,
            Choice {
                pick: Pick::Default,
                asked: Asked::Auto
            }
        );
        assert_eq!(
            run("00000000:00000020", &unranked).0,
            Choice {
                pick: on(DGPU),
                asked: Asked::Taken
            }
        );
    }
}
