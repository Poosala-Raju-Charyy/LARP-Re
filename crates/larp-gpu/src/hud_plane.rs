use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT;
use windows::core::{Interface, s};

use crate::hud_layout::{Frame, HudState};

pub(super) const DESCRIPTORS: u32 = 3;
/// The split's seam candidates (half on each side), and the plane rows each `cover_seams` group checks.
const CANDIDATES: u32 = 16;
const SEAM_ROWS: u32 = 8;
/// The cuts buffer's words: the two cuts and the fade flag, then a covered mark per candidate.
const CUT_WORDS: u32 = 3 + CANDIDATES;

pub(super) fn source() -> String {
    format!(
        "#define CANDIDATES {CANDIDATES}\n#define SEAM_ROWS {SEAM_ROWS}\n{}",
        include_str!("hud_plane.hlsl")
    )
}

const COMPUTE_RANGES: [D3D12_DESCRIPTOR_RANGE; 2] = [
    D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    },
    D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 2,
    },
];

pub(super) const CONSTANTS: D3D12_ROOT_PARAMETER = D3D12_ROOT_PARAMETER {
    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    Anonymous: D3D12_ROOT_PARAMETER_0 {
        Constants: D3D12_ROOT_CONSTANTS {
            ShaderRegister: 1,
            RegisterSpace: 0,
            Num32BitValues: 3,
        },
    },
    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Layout {
    Fit([f32; 2]),
    CenterHud([f32; 2]),
}

impl Layout {
    pub(super) fn for_plane(
        source: (u64, u32),
        output: [u32; 2],
        overlay: bool,
        ui: Frame,
    ) -> Option<Self> {
        let canvas = ui.canvas?;
        let shape = (u64::from(canvas.0), canvas.1);
        placement(ui.state, ui.centered, source, output, shape, overlay)
    }

    fn constants(self) -> [u32; 3] {
        let ([left, right], mode) = match self {
            Self::Fit(band) => (band, 1),
            Self::CenterHud(band) => (band, 2),
        };
        [left.to_bits(), right.to_bits(), mode]
    }
}

fn placement(
    state: HudState,
    centered: bool,
    source: (u64, u32),
    output: [u32; 2],
    canvas: (u64, u32),
    overlay: bool,
) -> Option<Layout> {
    let [w, h] = output.map(u64::from);
    if h == 0 || w * 9 <= h * 16 {
        return None;
    }
    let band_width = crate::hud_layout::authored_width(h as f32).round() as u64;
    let left = (w - band_width) / 2;
    let band = [
        left as f32 / w as f32,
        (left + band_width) as f32 / w as f32,
    ];
    let legacy = source.0 * 9 == u64::from(source.1) * 16;
    match (state, overlay) {
        (HudState::Startup | HudState::Video, true) if legacy || source == canvas => {
            Some(Layout::Fit(band))
        }
        (HudState::Startup, false) if legacy => Some(Layout::Fit(band)),
        (HudState::Video, false) if legacy || source == canvas || source == (w, h as u32) => {
            Some(Layout::Fit(band))
        }
        (HudState::Gameplay | HudState::Pause, true)
            if source == canvas && centered =>
        {
            Some(Layout::CenterHud(band))
        }
        _ => None,
    }
}

pub(super) struct Split {
    pub(super) compute_root: ID3D12RootSignature,
    cover: ID3D12PipelineState,
    pick: ID3D12PipelineState,
    cuts: ID3D12Resource,
}

impl Split {
    pub(super) fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let table = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: COMPUTE_RANGES.len() as u32,
                    pDescriptorRanges: COMPUTE_RANGES.as_ptr(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let compute_root = crate::host::root_signature_from_params(device, &[table, CONSTANTS])?;
        let pipeline = |entry| -> windows::core::Result<ID3D12PipelineState> {
            let cs = crate::host::compile(crate::planes::shader_source(), entry, s!("cs_5_1"))?;
            // SAFETY: the description and compute shader bytecode outlive the call.
            unsafe {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&compute_root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: cs.as_ptr().cast(),
                        BytecodeLength: cs.len(),
                    },
                    ..Default::default()
                })
            }
        };
        let cover = pipeline(s!("cover_seams"))?;
        let pick = pipeline(s!("pick_cuts"))?;
        let cuts = crate::host::uav_buffer_on(device, crate::hostmem::Pool::HudLayers, u64::from(CUT_WORDS) * 4)
            .ok_or_else(windows::core::Error::empty)?;
        Ok(Self {
            compute_root,
            cover,
            pick,
            cuts,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn bind(
        &self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        root: &ID3D12RootSignature,
        cpu: usize,
        step: usize,
        gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
        layout: Layout,
        (plane_width, plane_height): (u64, u32),
    ) {
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    NumElements: 3,
                    ..Default::default()
                },
            },
        };
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    NumElements: CUT_WORDS,
                    ..Default::default()
                },
            },
        };
        let constants = layout.constants();
        let center = matches!(layout, Layout::CenterHud(_));
        // SAFETY: this draw owns the descriptor slot, and present lists share the graphics queue.
        unsafe {
            device.CreateShaderResourceView(
                center.then_some(&self.cuts),
                Some(&srv),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + step },
            );
            if center {
                device.CreateUnorderedAccessView(
                    &self.cuts,
                    None,
                    Some(&uav),
                    D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: cpu + 2 * step,
                    },
                );
                list.ResourceBarrier(&[crate::host::transition(
                    &self.cuts,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);
                list.SetComputeRootSignature(&self.compute_root);
                list.SetComputeRootDescriptorTable(0, gpu);
                list.SetComputeRoot32BitConstants(1, 3, constants.as_ptr().cast(), 0);
                list.SetPipelineState(&self.cover);
                list.Dispatch(plane_height.div_ceil(SEAM_ROWS), 1, 1);
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() }]);
                list.SetPipelineState(&self.pick);
                list.Dispatch(1, 1, 1);
                let readback = Readback::take(device, list, layout, plane_width);
                let read = if readback.is_some() {
                    D3D12_RESOURCE_STATE_COPY_SOURCE
                } else {
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                };
                list.ResourceBarrier(&[crate::host::transition(
                    &self.cuts,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    read,
                )]);
                if let Some(readback) = readback {
                    list.CopyBufferRegion(&readback.buffer, 0, &self.cuts, 0, 12);
                    list.ResourceBarrier(&[crate::host::transition(
                        &self.cuts,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    )]);
                    lock(&PENDING).push(readback);
                } else {
                    unmoved();
                }
            }
            list.SetGraphicsRootSignature(root);
            list.SetGraphicsRoot32BitConstants(2, 3, constants.as_ptr().cast(), 0);
        }
    }

    pub(super) unsafe fn unbind(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the draw that read the cuts precedes the transition.
        unsafe {
            list.ResourceBarrier(&[crate::host::transition(
                &self.cuts,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
    }
}

/// Where the centered split last moved the canvas' edge groups: its cuts as parts of the plane's width,
/// and the band the groups are shown at. The draws of the next frames read it ([`backdrop_shift`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Moved {
    cuts: [f32; 2],
    band: [f32; 2],
}

/// The latest [`Moved`] by the order its present was recorded in (`None`: the canvas was shown unmoved).
static MOVED: std::sync::Mutex<(u64, Option<Moved>)> = std::sync::Mutex::new((0, None));
static RECORDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Readback buffers of 12 bytes, free; and the copies recorded into lists not yet sent.
static SPARE: std::sync::Mutex<Vec<Spare>> = std::sync::Mutex::new(Vec::new());
static PENDING: std::sync::Mutex<Vec<Readback>> = std::sync::Mutex::new(Vec::new());

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn publish(order: u64, moved: Option<Moved>) {
    publish_into(&MOVED, order, moved);
}

fn publish_into(latest: &std::sync::Mutex<(u64, Option<Moved>)>, order: u64, moved: Option<Moved>) {
    let mut latest = lock(latest);
    if order > latest.0 {
        *latest = (order, moved);
    }
}

/// The canvas was composed without the centered split, or its cuts cannot be read back: its groups
/// count as standing where the title drew them.
pub(crate) fn unmoved() {
    publish(RECORDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1, None);
}

/// How far the split moves a sample of the scene at `origin` (a part of the canvas' width): a backdrop
/// drawn there reads the scene where its group is shown. None where the group stays.
pub(crate) fn backdrop_shift(origin: f32) -> Option<f32> {
    shift(lock(&MOVED).1?, origin)
}

/// As `center_hud` composes: the left group at `band[0]` past its place, the right one `1 - band[1]` before it.
fn shift(moved: Moved, origin: f32) -> Option<f32> {
    let ([left, right], [band_left, band_right]) = (moved.cuts, moved.band);
    if origin < left {
        Some(band_left)
    } else if origin > right {
        Some(band_right - 1.0)
    } else {
        None
    }
}

/// A free readback buffer and the device it was made on.
struct Spare(ID3D12Resource, usize);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Spare {}

/// A copy of the cuts into `buffer`, recorded into `list` for the present recorded as `order`.
pub(crate) struct Readback {
    buffer: ID3D12Resource,
    device: usize,
    list: usize,
    order: u64,
    width: u64,
    band: [f32; 2],
}
// SAFETY: D3D12 resources are free-threaded; `device` and `list` are only compared.
unsafe impl Send for Readback {}

impl Readback {
    fn take(device: &ID3D12Device, list: &ID3D12GraphicsCommandList, layout: Layout, width: u64) -> Option<Self> {
        let Layout::CenterHud(band) = layout else {
            return None;
        };
        let on = device.as_raw() as usize;
        let spare = {
            let mut spare = lock(&SPARE);
            spare.iter().position(|s| s.1 == on).map(|at| spare.swap_remove(at).0)
        };
        let buffer = match spare {
            Some(buffer) => buffer,
            None => crate::host::read_back_buffer_on(device, crate::hostmem::Pool::HudLayers, 12)?,
        };
        let order = RECORDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        Some(Self { buffer, device: on, list: list.as_raw() as usize, order, width, band })
    }
}

/// Moves the cut readbacks recorded into `list` onto `into`, to retire once it has run: each publishes
/// its cuts when dropped. Both keep their room, so a present that reuses `into` allocates for neither.
pub(crate) fn recorded_into(list: &ID3D12GraphicsCommandList, into: &mut Vec<Landed>) {
    let list = list.as_raw() as usize;
    into.extend(lock(&PENDING).extract_if(.., |r| r.list == list).map(|r| Landed(Some(r))));
}

/// A [`Readback`] whose list was sent: read and published when dropped, its buffer then free again.
pub(crate) struct Landed(Option<Readback>);

impl Drop for Landed {
    fn drop(&mut self) {
        let Some(r) = self.0.take() else { return };
        let mut data = std::ptr::null_mut();
        let read = D3D12_RANGE { Begin: 0, End: 12 };
        let written = D3D12_RANGE::default();
        // SAFETY: the list that copied into the buffer has run; 12 bytes are mapped and read.
        let cuts = unsafe {
            r.buffer.Map(0, Some(&raw const read), Some(&mut data)).ok().map(|()| {
                let cuts = data.cast::<[u32; 3]>().read_unaligned();
                r.buffer.Unmap(0, Some(&raw const written));
                cuts
            })
        };
        if let Some([left, right, _]) = cuts
            && r.width > 0
        {
            let part = |x: u32| (f64::from(x) / r.width as f64) as f32;
            publish(r.order, Some(Moved { cuts: [part(left), part(right)], band: r.band }));
        }
        lock(&SPARE).push(Spare(r.buffer, r.device));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backdrop_reads_the_scene_where_the_split_shows_its_group() {
        let moved = Moved { cuts: [0.125, 0.875], band: [0.25, 0.75] };
        assert_eq!(shift(moved, 0.0477), Some(0.25));
        assert_eq!(shift(moved, 0.93), Some(-0.25));
        assert_eq!(shift(moved, 0.5), None);
        assert_eq!(shift(moved, 0.125), None);
        let kept = Moved { cuts: [0.0, 1.0], band: [0.25, 0.75] };
        assert_eq!(shift(kept, 0.0477), None);
        assert_eq!(shift(kept, 0.99), None);
    }

    #[test]
    fn an_older_present_does_not_replace_a_newer_ones_cuts() {
        let latest = std::sync::Mutex::new((0, None));
        let moved = Moved { cuts: [0.125, 0.875], band: [0.25, 0.75] };
        publish_into(&latest, 5, Some(moved));
        publish_into(&latest, 4, None);
        assert_eq!(lock(&latest).1, Some(moved));
        publish_into(&latest, 6, None);
        assert_eq!(lock(&latest).1, None);
    }

    #[test]
    fn centered_hud_preserves_the_pause_maps_full_width_marker_plane() {
        let output = [5120, 1440];
        let canvas = (7680, 2160);
        let source = (u64::from(canvas.0), canvas.1);
        let mut frame = Frame { state: HudState::Pause, canvas: Some(canvas), centered: true };
        assert_eq!(Layout::for_plane(source, output, true, frame), Some(Layout::CenterHud([0.25, 0.75])));
        frame.state = HudState::Map;
        assert_eq!(Layout::for_plane(source, output, true, frame), None);
    }

    #[test]
    fn native_hud_uses_a_center_band_without_resizing_the_pause_map() {
        let canvas = (7680, 2160);
        let output = [5120, 1440];
        let band = [0.25, 0.75];
        assert_eq!(
            placement(
                HudState::Gameplay,
                true,
                canvas,
                output,
                canvas,
                true
            ),
            Some(Layout::CenterHud(band))
        );
        assert_eq!(
            placement(
                HudState::Pause,
                false,
                canvas,
                output,
                canvas,
                true
            ),
            None
        );
        assert_eq!(
            placement(
                HudState::Startup,
                false,
                canvas,
                output,
                canvas,
                true
            ),
            Some(Layout::Fit(band))
        );
        assert_eq!(
            placement(
                HudState::Loading,
                false,
                canvas,
                output,
                canvas,
                true
            ),
            None
        );
        assert_eq!(
            placement(
                HudState::Video,
                false,
                (1920, 1080),
                output,
                canvas,
                false
            ),
            Some(Layout::Fit(band))
        );
    }

    #[test]
    fn native_hud_shaders_compile_for_the_present_pipeline() {
        for (entry, model) in [
            (s!("corner"), s!("vs_5_1")),
            (s!("texel_hud"), s!("ps_5_1")),
            (s!("cover_seams"), s!("cs_5_1")),
            (s!("pick_cuts"), s!("cs_5_1")),
        ] {
            crate::host::compile(crate::planes::shader_source(), entry, model).unwrap();
        }
    }
}
