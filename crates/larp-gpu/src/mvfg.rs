//! The layer's own frame generation from the title's motion vectors and depth: the third of [`crate::dlssfg`]'s
//! generators, beside NVIDIA's and AMD's. It needs neither vendor's runtime, so it runs on any card, and it generates
//! one to five frames to each of the title's (2x to 6x).
//!
//! Ported from the frame generator written for the PS5 version of the same title (`mvfg.hlsl` says where from). Its
//! rules were tuned there against real frames: B's texels are carried to the time being generated (the nearest wins a
//! place), the gaps that leaves get their motion from a pyramid fill checked against A's own motion, and each pixel of
//! the generated frame is taken from A and B where both see it, from the one that does where only one does, and from
//! the same place in both where the title's motion does not describe what is shown (shading that stays in place on
//! screen, text outside the interface plane).
//!
//! It is given what FSR's generation is given ([`Frame`]) and keeps the rest itself: the frame before's picture,
//! depth and motion vectors, copied at the end of each generation into textures of its own. The first frame after it
//! is made, or after a reset, has no frame before: the generated frames are the title's picture.
//!
//! The passes are recorded on [`crate::dlssfg`]'s list, with a root signature, pipelines and a shader-visible heap of
//! their own; the shaders are compiled by `D3DCompile` when the first context is made (`crate::host::compile`,
//! cs_5_1). A failure there makes no context, and [`crate::dlssfg`] says why.
//!
//! [`interface`] is a pass of the same shader for any generator given the title's picture without its interface
//! ([`crate::hudless`]): it puts the interface back, unmoved, over the frames generated from such pictures.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::transition;

const SOURCE: &str = include_str!("mvfg.hlsl");

/// The most frames generated to one of the title's.
pub(crate) const MOST: u32 = 5;

/// Pyramid levels below the render size (7 textures in all).
const LEVELS: usize = 6;

/// Descriptors in one generated frame's table: t0-t5, then u0 (dilated motion), u1 (keys: score and winning source index), u2-u8 (the levels),
/// u9 (the output).
const TABLE: u32 = 16;
const SRVS: u32 = 6;

/// Tables in our heap, used as a ring: each lasts until its list has run.
const TABLES: u32 = 96;

/// The constants' 32-bit values (`Constants` in the shader).
const CONSTANTS: u32 = 16;

/// The passes, by the shader's PASS number.
const CLEAR: usize = 0;
const PREP: usize = 1;
const KEYS: usize = 2;
const SCATTER: usize = 3;
const DOWN: usize = 4;
const UP: usize = 5;
const RESOLVE: usize = 6;
const INTERFACE: usize = 7;
const TIE: usize = 8;
const PASSES: usize = 9;

/// Two `u32` elements per render texel (`[score, tie_src_idx]`).
fn key_buffer_elements(render: [u32; 2]) -> u64 {
    u64::from(render[0].max(1)) * u64::from(render[1].max(1)) * 2
}

/// Active mip dimensions at `level` for a frame of size `render`.
fn active_mip_size(render: [u32; 2], level: u32) -> [u32; 2] {
    let r = [render[0].max(1), render[1].max(1)];
    if level == 0 {
        return r;
    }
    let step = 1u32 << level;
    [r[0].div_ceil(step).max(1), r[1].div_ceil(step).max(1)]
}

// The shader's flags.
const F_DEPTH_INVERTED: u32 = 1;
const F_HDR: u32 = 2;
const F_SHOW_B: u32 = 4;

/// The rules turned off for comparing, as the shader's flag bits: `LARP_MVFG_OFF`, names separated by commas
/// (nogap, noedge, noshade, nocore, noboth, nofringe), and `mvflip` for vectors that point the other way.
fn switches() -> u32 {
    static FLAGS: OnceLock<u32> = OnceLock::new();
    *FLAGS.get_or_init(|| {
        let Ok(list) = std::env::var("LARP_MVFG_OFF") else { return 0 };
        let mut flags = 0;
        for name in list.split(',').map(str::trim) {
            flags |= match name {
                "nogap" => 8,
                "noedge" => 16,
                "noshade" => 32,
                "nocore" => 64,
                "noboth" => 128,
                "mvflip" => 256,
                "nofringe" => 0x8000_0000,
                _ => 0,
            };
        }
        if flags != 0 {
            tracing::info!(flags = format_args!("{flags:#x}"), "MVFG frame generation: rules off by LARP_MVFG_OFF={list}");
        }
        flags
    })
}

/// `Constants` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    rsz: [u32; 2],
    rsz_a: [u32; 2],
    osz: [u32; 2],
    vscale: [f32; 2],
    vscale_a: [f32; 2],
    t: f32,
    level: u32,
    flags: u32,
    near: f32,
    far: f32,
    pad: u32,
}
const _: () = assert!(size_of::<Constants>() == CONSTANTS as usize * 4);

/// What one generation is given.
pub(crate) struct Frame<'a> {
    /// Our copies of the frame's depth and motion vectors, in the state of a shader's read outside the pixel stage.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// The title's picture, in the same state; and the generated ones' textures, in the state of unordered access.
    /// Each is left as it was.
    pub picture: &'a ID3D12Resource,
    pub outputs: &'a [ID3D12Resource],
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    /// The part of the depth and motion vectors in use, and the vectors' scale to its pixels.
    pub render: [u32; 2],
    pub vectors_scale: [f32; 2],
    /// The two plane distances, in the title's order.
    pub planes: [f32; 2],
    pub depth_inverted: bool,
    pub reset: bool,
}

/// The root signature, the pipelines and the heap, made once for the run.
struct Shared {
    root: ID3D12RootSignature,
    pipelines: Vec<ID3D12PipelineState>,
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

fn shared(device: &ID3D12Device) -> Result<&'static Shared, String> {
    static SHARED: OnceLock<Result<Shared, String>> = OnceLock::new();
    SHARED.get_or_init(|| Shared::new(device)).as_ref().map_err(Clone::clone)
}

impl Shared {
    fn new(device: &ID3D12Device) -> Result<Shared, String> {
        let range = |kind, count, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: kind,
            NumDescriptors: count,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        let ranges = [
            range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, SRVS, 0),
            range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, TABLE - SRVS, SRVS),
        ];
        let params = [
            crate::host::root_param_constants(0, CONSTANTS),
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: the description points at the live parameters, ranges and sampler; the blob's bytes are used
        // before it is dropped; plain heap creation and queries.
        let (root, views) = unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
                .map_err(|e| format!("its root signature ({e})"))?;
            let blob = blob.ok_or("its root signature (no blob)")?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature =
                device.CreateRootSignature(0, bytes).map_err(|e| format!("its root signature ({e})"))?;
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: TABLE * TABLES,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("its heap ({e})"))?;
            (root, views)
        };
        let started = std::time::Instant::now();
        let mut pipelines = Vec::with_capacity(PASSES);
        for pass in 0..PASSES {
            let source = format!("#define PASS {pass}\n{SOURCE}");
            let code = crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .map_err(|e| format!("its pass {pass} did not compile ({e})"))?;
            // SAFETY: the description points at the live code and root signature through the call.
            let pso = unsafe {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
            }
            .map_err(|e| format!("its pass {pass}'s pipeline ({e})"))?;
            pipelines.push(pso);
        }
        tracing::info!(ms = started.elapsed().as_millis() as u64, "MVFG frame generation: {PASSES} passes compiled");
        // SAFETY: plain queries of a live heap and device.
        unsafe {
            Ok(Shared {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                root,
                pipelines,
                next: AtomicU32::new(0),
            })
        }
    }
}

/// The frame before: our copies of its picture, depth and motion vectors, the part of the latter in use and their
/// scale; `valid` once a generation has copied them.
struct History {
    picture: ID3D12Resource,
    depth: Option<ID3D12Resource>,
    vectors: Option<ID3D12Resource>,
    render: [u32; 2],
    vectors_scale: [f32; 2],
    valid: bool,
}

/// A frame generation context: for pictures of one size and format, and inputs of one render size at most.
pub(crate) struct Context {
    size: [u32; 2],
    format: DXGI_FORMAT,
    render: [u32; 2],
    dilated: ID3D12Resource,
    keys: ID3D12Resource,
    levels: Vec<ID3D12Resource>,
    level_size: Vec<[u32; 2]>,
    history: Mutex<History>,
    /// The card memory it took, in bytes.
    pub(crate) memory: u64,
}

// SAFETY: D3D12 objects are free-threaded; the history is behind its lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

fn heap_default() -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }
}

fn make_resource_on(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    what: &str,
) -> Result<ID3D12Resource, String> {
    let heap = heap_default();
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a resource.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) }
        .map_err(|e| format!("{what} could not be made ({e})"))?;
    let made = made.ok_or_else(|| format!("{what} could not be made"))?;
    crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, &made);
    crate::residency::set_resource(device, &made, crate::residency::Priority::Critical);
    Ok(made)
}

fn texture_desc(size: [u32; 2], format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0].max(1)),
        Height: size[1].max(1),
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

/// The state our history copies rest in: a shader's read outside the pixel stage, as the inputs.
const HISTORY_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// A format a shader can read a texture of `format` through: depth formats and typeless ones by their data.
fn read_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32G8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24G8_TYPELESS => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        other => other,
    }
}

/// A format the generated pictures can be written through (no sRGB storage).
fn write_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match read_format(format) {
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => DXGI_FORMAT_B8G8R8A8_UNORM,
        other => other,
    }
}

impl Context {
    /// A context for pictures of `size` and `format`, from inputs of `render` at most.
    pub(crate) fn make(size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2]) -> Result<Context, String> {
        let host = crate::host::host().ok_or("no host device")?;
        shared(&host.device)?;
        Self::make_on(&host.device, size, format, render)
    }

    fn make_on(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2]) -> Result<Context, String> {
        let uav = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        let state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dilated =
            make_resource_on(device, &texture_desc(render, DXGI_FORMAT_R16G16B16A16_FLOAT, uav), state, "the dilated motion")?;
        let elements = key_buffer_elements(render);
        let keys_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: elements * 4,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: uav,
            ..Default::default()
        };
        let keys = make_resource_on(device, &keys_desc, state, "the scatter keys")?;
        let mut levels = Vec::with_capacity(LEVELS + 1);
        let mut level_size = Vec::with_capacity(LEVELS + 1);
        for l in 0..=LEVELS {
            let s = active_mip_size(render, l as u32);
            levels.push(make_resource_on(
                device,
                &texture_desc(s, DXGI_FORMAT_R16G16B16A16_FLOAT, uav),
                state,
                "a motion level",
            )?);
            level_size.push(s);
        }
        let picture =
            make_resource_on(device, &texture_desc(size, format, D3D12_RESOURCE_FLAG_NONE), HISTORY_REST, "the picture before")?;
        let memory = 8 * u64::from(render[0]) * u64::from(render[1]) * 2 + elements * 4 + 4 * u64::from(size[0]) * u64::from(size[1]);
        Ok(Context {
            size,
            format,
            render,
            dilated,
            keys,
            levels,
            level_size,
            history: Mutex::new(History {
                picture,
                depth: None,
                vectors: None,
                render: [0, 0],
                vectors_scale: [0.0, 0.0],
                valid: false,
            }),
            memory,
        })
    }

    /// Records the generation of `f.outputs.len()` frames between the frame before and `f`'s picture on `list`,
    /// at even steps; Err: what failed.
    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<(), String> {
        let host = crate::host::host().ok_or("no host device")?;
        let device = &host.device;
        let shared = shared(device)?;
        self.generate_on(device, shared, list, f)
    }

    fn generate_on(
        &self,
        device: &ID3D12Device,
        shared: &Shared,
        list: &ID3D12GraphicsCommandList,
        f: &Frame,
    ) -> Result<(), String> {
        if f.size != self.size || f.format != self.format || f.render[0] > self.render[0] || f.render[1] > self.render[1] {
            return Err(format!(
                "the frame ({}x{} format {}, render {}x{}) does not fit the context",
                f.size[0], f.size[1], f.format.0, f.render[0], f.render[1]
            ));
        }
        let count = f.outputs.len().min(MOST as usize);
        if count == 0 {
            return Ok(());
        }
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        // Our copies of the frame's depth and motion vectors for the next generation: like the inputs, made again
        // when theirs change.
        let like = |r: &ID3D12Resource| {
            // SAFETY: a live resource.
            let mut d = unsafe { r.GetDesc() };
            d.Alignment = 0;
            d.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
            d
        };
        let fits = |ours: &Option<ID3D12Resource>, theirs: &ID3D12Resource| {
            ours.as_ref().is_some_and(|o| {
                // SAFETY: live resources.
                let (a, b) = unsafe { (o.GetDesc(), theirs.GetDesc()) };
                (a.Width, a.Height, a.Format) == (b.Width, b.Height, b.Format)
            })
        };
        if !fits(&history.depth, f.depth) || !fits(&history.vectors, f.vectors) {
            history.depth = Some(make_resource_on(device, &like(f.depth), HISTORY_REST, "the depth before")?);
            history.vectors = Some(make_resource_on(device, &like(f.vectors), HISTORY_REST, "the motion vectors before")?);
            history.valid = false;
        }
        let (Some(depth_a), Some(vectors_a)) = (history.depth.clone(), history.vectors.clone()) else {
            return Err("no copies of the frame before".to_owned());
        };
        let show_b = !history.valid || f.reset;
        let mut flags = switches();
        if f.depth_inverted {
            flags |= F_DEPTH_INVERTED;
        }
        if read_format(f.format) == DXGI_FORMAT_R16G16B16A16_FLOAT {
            flags |= F_HDR;
        }
        if show_b {
            flags |= F_SHOW_B;
        }
        let a_render = if history.valid { history.render } else { f.render };
        let a_scale = if history.valid { history.vectors_scale } else { f.vectors_scale };
        let base = Constants {
            rsz: [f.render[0].max(1), f.render[1].max(1)],
            rsz_a: [a_render[0].max(1), a_render[1].max(1)],
            osz: f.size,
            vscale: f.vectors_scale,
            vscale_a: a_scale,
            t: 0.5,
            level: 0,
            flags,
            near: f.planes[0],
            far: f.planes[1],
            pad: 0,
        };

        // The tables: one per generated frame, alike but for the output.
        let first = shared.next.fetch_add(count as u32, Relaxed);
        let srv = |resource: &ID3D12Resource, format: DXGI_FORMAT, at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: read_format(format),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                },
            };
            // SAFETY: a live resource and a slot of our heap.
            unsafe { device.CreateShaderResourceView(resource, Some(&desc), at) };
        };
        let uav_tex = |resource: &ID3D12Resource, format: DXGI_FORMAT, at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
            };
            // SAFETY: a live resource and a slot of our heap.
            unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, Some(&desc), at) };
        };
        let format_of = |r: &ID3D12Resource| {
            // SAFETY: a live resource.
            unsafe { r.GetDesc() }.Format
        };
        let mut tables = Vec::with_capacity(count);
        for k in 0..count {
            let slot = (first + k as u32) % TABLES * TABLE;
            let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot + at) * shared.step) as usize };
            srv(&history.picture, f.format, cpu(0));
            srv(f.picture, f.format, cpu(1));
            srv(f.depth, format_of(f.depth), cpu(2));
            srv(f.vectors, format_of(f.vectors), cpu(3));
            srv(&depth_a, format_of(&depth_a), cpu(4));
            srv(&vectors_a, format_of(&vectors_a), cpu(5));
            uav_tex(&self.dilated, DXGI_FORMAT_R16G16B16A16_FLOAT, cpu(6));
            let keys = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: u32::try_from(key_buffer_elements(self.render)).unwrap_or(u32::MAX),
                        ..Default::default()
                    },
                },
            };
            // SAFETY: a live buffer and a slot of our heap.
            unsafe { device.CreateUnorderedAccessView(&self.keys, None::<&ID3D12Resource>, Some(&keys), cpu(7)) };
            for (l, level) in self.levels.iter().enumerate() {
                uav_tex(level, DXGI_FORMAT_R16G16B16A16_FLOAT, cpu(8 + l as u32));
            }
            uav_tex(&f.outputs[k], write_format(f.format), cpu(15));
            tables.push(D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot * shared.step) });
        }

        let groups = |s: [u32; 2]| (s[0].div_ceil(8), s[1].div_ceil(8));
        let all_uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
            },
        };
        // SAFETY: an open list; our heap, root signature and pipelines, live for the run; tables written above;
        // resources that live at least as long as the list (the context's, kept by the caller until its lists have
        // run; the caller's inputs and pictures, likewise).
        unsafe {
            let dispatch = |pass: usize, table: D3D12_GPU_DESCRIPTOR_HANDLE, c: &Constants, size: [u32; 2]| {
                list.SetPipelineState(&shared.pipelines[pass]);
                list.SetComputeRoot32BitConstants(0, CONSTANTS, (c as *const Constants).cast(), 0);
                list.SetComputeRootDescriptorTable(1, table);
                let (x, y) = groups(size);
                list.Dispatch(x, y, 1);
                list.ResourceBarrier(std::slice::from_ref(&all_uav));
            };
            list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
            list.SetComputeRootSignature(&shared.root);
            if !show_b {
                dispatch(PREP, tables[0], &base, base.rsz);
            }
            for (k, &table) in tables.iter().enumerate() {
                let mut c = base;
                c.t = (k + 1) as f32 / (count + 1) as f32;
                if !show_b {
                    dispatch(CLEAR, table, &c, self.level_size[0]);
                    dispatch(KEYS, table, &c, base.rsz);
                    dispatch(TIE, table, &c, base.rsz);
                    dispatch(SCATTER, table, &c, base.rsz);
                    for l in 0..LEVELS {
                        c.level = l as u32;
                        dispatch(DOWN, table, &c, self.level_size[l + 1]);
                    }
                    for l in (0..LEVELS).rev() {
                        c.level = l as u32;
                        dispatch(UP, table, &c, active_mip_size(base.rsz, l as u32));
                    }
                    c.level = 0;
                }
                dispatch(RESOLVE, table, &c, f.size);
            }
            // This frame becomes the frame before.
            let copy = |from: &ID3D12Resource, to: &ID3D12Resource| {
                list.ResourceBarrier(&[
                    transition(from, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    transition(to, HISTORY_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                list.CopyResource(to, from);
                list.ResourceBarrier(&[
                    transition(from, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                    transition(to, D3D12_RESOURCE_STATE_COPY_DEST, HISTORY_REST),
                ]);
            };
            copy(f.picture, &history.picture);
            copy(f.depth, &depth_a);
            copy(f.vectors, &vectors_a);
        }
        history.render = f.render;
        history.vectors_scale = f.vectors_scale;
        history.valid = true;
        Ok(())
    }
}

/// Whether [`interface`] can run: its shader compiled (the first call compiles it).
pub(crate) fn interface_ready() -> bool {
    crate::host::host().is_some_and(|host| shared(&host.device).is_ok())
}

/// Records on `list` the title's interface put back over `outputs`, frames generated from its pictures without it:
/// where `picture` (the title's) and `hudless` (the same before the interface was drawn, [`crate::hudless`]) differ,
/// `picture`'s, unmoved, so the interface does not move with the scene. `picture` and `hudless` of `size` and
/// `format`, in the state of a shader's read outside the pixel stage; the outputs in that of unordered access; each
/// left as it was. Err: what failed.
pub(crate) fn interface(
    list: &ID3D12GraphicsCommandList,
    picture: &ID3D12Resource,
    hudless: &ID3D12Resource,
    outputs: &[ID3D12Resource],
    size: [u32; 2],
    format: DXGI_FORMAT,
) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let device = &host.device;
    let shared = shared(device)?;
    // SAFETY: live resources.
    let (a, b) = unsafe { (picture.GetDesc(), hudless.GetDesc()) };
    if (a.Width, a.Height) != (b.Width, b.Height) || read_format(a.Format) != read_format(b.Format) {
        return Err(format!(
            "the picture ({}x{} format {}) and the one without the interface ({}x{} format {}) differ",
            a.Width, a.Height, a.Format.0, b.Width, b.Height, b.Format.0
        ));
    }
    if outputs.is_empty() {
        return Ok(());
    }
    let mut flags = 0;
    if read_format(format) == DXGI_FORMAT_R16G16B16A16_FLOAT {
        flags |= F_HDR;
    }
    let constants = Constants { osz: size, flags, ..Default::default() };
    // One table a frame: t0 the picture, t1 the one without the interface, u9 the frame; the pass reads no other.
    let first = shared.next.fetch_add(outputs.len() as u32, Relaxed);
    let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: read_format(format),
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: write_format(format),
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let mut tables = Vec::with_capacity(outputs.len());
    for (k, output) in outputs.iter().enumerate() {
        let slot = (first + k as u32) % TABLES * TABLE;
        let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot + at) * shared.step) as usize };
        // SAFETY: live resources and slots of our heap.
        unsafe {
            device.CreateShaderResourceView(picture, Some(&srv), cpu(0));
            device.CreateShaderResourceView(hudless, Some(&srv), cpu(1));
            device.CreateUnorderedAccessView(output, None::<&ID3D12Resource>, Some(&uav), cpu(15));
        }
        tables.push(D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot * shared.step) });
    }
    let all_uav = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    };
    // SAFETY: an open list; our heap, root signature and pipeline, live for the run; tables written above; the
    // caller's resources live until the list has run.
    unsafe {
        // (the generator's writes to the frames finished before they are read here)
        list.ResourceBarrier(std::slice::from_ref(&all_uav));
        list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
        list.SetComputeRootSignature(&shared.root);
        list.SetPipelineState(&shared.pipelines[INTERFACE]);
        list.SetComputeRoot32BitConstants(0, CONSTANTS, (&constants as *const Constants).cast(), 0);
        for table in tables {
            list.SetComputeRootDescriptorTable(1, table);
            list.Dispatch(size[0].div_ceil(8), size[1].div_ceil(8), 1);
        }
        list.ResourceBarrier(std::slice::from_ref(&all_uav));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CLEAR, CONSTANTS, Context, Constants, Frame, HISTORY_REST, KEYS, LEVELS, PASSES, SCATTER, SOURCE, Shared, TABLE,
        TABLES, TIE, active_mip_size, key_buffer_elements, make_resource_on, texture_desc,
    };

    /// `active_mip_size` gives the same level sizes as the repeated `div_ceil(2)` halving it replaced, and
    /// `key_buffer_elements` allocates two `u32` slots (score, tie index) per render texel that still fit the
    /// `u32` UAV `NumElements` at 8K.
    #[test]
    fn active_mip_size_and_key_buffer_elements_match_allocation() {
        for render in [[1920, 1080], [1919, 1079], [1280, 720], [3840, 2160], [7680, 4320], [1, 1]] {
            let mut s = render;
            for l in 0..=LEVELS as u32 {
                assert_eq!(active_mip_size(render, l), s, "{render:?} level {l}");
                s = [s[0].div_ceil(2).max(1), s[1].div_ceil(2).max(1)];
            }
            let elements = key_buffer_elements(render);
            assert_eq!(elements, u64::from(render[0]) * u64::from(render[1]) * 2);
            assert!(u32::try_from(elements).is_ok(), "{render:?} keys overflow u32 NumElements");
        }
    }

    /// Pins the shader side of the scatter fix in the embedded `mvfg.hlsl`: the tie index is no longer
    /// wrapped to 8 bits, `SCATTER` writes only when both `keys` slots match, and `RESOLVE` reads the
    /// score from the first of the two slots.
    #[test]
    fn mvfg_hlsl_scatter_uses_two_slot_keys() {
        assert!(!SOURCE.contains("& 0xFFu"));
        assert!(SOURCE.contains("keys[slot + 1u] == tie"));
        assert!(SOURCE.contains("keys[(uint(r.y) * rsz.x + uint(r.x)) * 2u] == 0u"));
    }

    /// Compiles every pass (`PASS=0..8`) of the actual embedded `mvfg.hlsl` via `D3DCompile` (`cs_5_1`).
    #[cfg(windows)]
    #[test]
    fn mvfg_hlsl_all_passes_compile() {
        for pass in 0..PASSES {
            let source = format!("#define PASS {pass}\n{SOURCE}");
            match crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1")) {
                Ok(bytes) => {
                    assert!(
                        bytes.len() >= 4 && &bytes[..4] == b"DXBC",
                        "mvfg.hlsl PASS={pass} emitted unexpected bytecode ({} bytes)",
                        bytes.len()
                    );
                }
                Err(e) if crate::host::on_wine() && e.code() == windows::Win32::Foundation::E_NOTIMPL => {
                    eprintln!("skipping D3DCompile check for mvfg.hlsl PASS={pass} under Wine (E_NOTIMPL)");
                    return;
                }
                Err(e) => panic!("mvfg.hlsl PASS={pass} failed to compile via D3DCompile: {e}"),
            }
        }
    }

    #[cfg(windows)]
    mod gpu_hardware {
        use std::sync::atomic::Ordering::Relaxed;

        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            IDXGIAdapter1, IDXGIFactory6,
        };
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::core::Interface;

        use super::*;
        use crate::host::transition;

        fn f16_to_f32(bits: u16) -> f32 {
            let sign = u32::from(bits & 0x8000) << 16;
            let exp = u32::from((bits >> 10) & 0x1F);
            let mant = u32::from(bits & 0x03FF);
            let out = if exp == 0 {
                if mant == 0 {
                    sign
                } else {
                    let mut m = mant;
                    let mut e = 127i32 - 14;
                    while (m & 0x0400) == 0 {
                        m <<= 1;
                        e -= 1;
                    }
                    sign | ((e as u32) << 23) | ((m & 0x03FF) << 13)
                }
            } else if exp == 31 {
                sign | 0x7F80_0000 | (mant << 13)
            } else {
                sign | ((exp + 127 - 15) << 23) | (mant << 13)
            };
            f32::from_bits(out)
        }

        fn make_hardware_device(enable_gbv: bool) -> (ID3D12Device, String) {
            if enable_gbv {
                let mut debug: Option<ID3D12Debug> = None;
                // SAFETY: enabling the D3D12 debug layer and GPU-based validation before device creation.
                unsafe {
                    D3D12GetDebugInterface(&mut debug).expect("D3D12 Debug Layer (Graphics Tools)");
                    let debug = debug.expect("ID3D12Debug");
                    debug.EnableDebugLayer();
                    let d1: ID3D12Debug1 = debug.cast().expect("ID3D12Debug1 for GPU-Based Validation");
                    d1.SetEnableGPUBasedValidation(true);
                }
            }
            // SAFETY: enumerating hardware DXGI adapters and creating a D3D12 device.
            unsafe {
                let factory: IDXGIFactory6 =
                    CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("CreateDXGIFactory2");
                let mut idx = 0u32;
                while let Ok(adapter) = factory
                    .EnumAdapterByGpuPreference::<IDXGIAdapter1>(idx, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
                {
                    idx += 1;
                    let desc = adapter.GetDesc1().expect("adapter GetDesc1");
                    if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                        continue;
                    }
                    let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..end]);
                    let mut dev: Option<ID3D12Device> = None;
                    if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok() {
                        if let Some(dev) = dev {
                            return (dev, name);
                        }
                    }
                }
                panic!("no hardware D3D12 adapter found");
            }
        }

        fn assert_info_queue_clean(device: &ID3D12Device, phase: &str) {
            // SAFETY: querying device removal state and D3D12 InfoQueue on a live device.
            unsafe {
                device
                    .GetDeviceRemovedReason()
                    .unwrap_or_else(|e| panic!("{phase}: GetDeviceRemovedReason failed: {e}"));
                let Ok(queue) = device.cast::<ID3D12InfoQueue>() else {
                    return;
                };
                let count = queue.GetNumStoredMessages();
                let mut failures = Vec::new();
                for i in 0..count {
                    let mut size = 0usize;
                    if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                        continue;
                    }
                    let mut buf = vec![0u64; size.div_ceil(8)];
                    let msg = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if queue.GetMessage(i, Some(msg), &mut size).is_ok() {
                        let m = &*msg;
                        let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                        let text = String::from_utf8_lossy(text).trim_end_matches('\0').to_owned();
                        if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                            failures.push(format!("[sev={} id={}] {text}", m.Severity.0, m.ID.0));
                        }
                    }
                }
                queue.ClearStoredMessages();
                assert!(failures.is_empty(), "{phase}: D3D12 Debug Layer / GBV reported {} issue(s):\n{}", failures.len(), failures.join("\n"));
            }
        }

        struct GpuRunner {
            device: ID3D12Device,
            queue: ID3D12CommandQueue,
            alloc: ID3D12CommandAllocator,
            list: ID3D12GraphicsCommandList,
            fence: ID3D12Fence,
            fence_val: u64,
            event: windows::Win32::Foundation::HANDLE,
            gbv: bool,
        }

        impl Drop for GpuRunner {
            fn drop(&mut self) {
                // SAFETY: closing an owned Win32 event handle.
                unsafe {
                    let _ = CloseHandle(self.event);
                }
            }
        }

        impl GpuRunner {
            fn new(device: ID3D12Device, gbv: bool) -> Self {
                // SAFETY: creating direct command queue, allocator, list, fence, and Win32 event.
                unsafe {
                    let queue: ID3D12CommandQueue = device
                        .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                            ..Default::default()
                        })
                        .expect("CreateCommandQueue");
                    let alloc: ID3D12CommandAllocator =
                        device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("CreateCommandAllocator");
                    let list: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).expect("CreateCommandList");
                    let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("CreateFence");
                    let event = CreateEventW(None, false, false, None).expect("CreateEventW");
                    Self { device, queue, alloc, list, fence, fence_val: 0, event, gbv }
                }
            }

            fn submit_and_wait(&mut self, phase: &str) {
                // SAFETY: closing, executing, signaling, waiting, and resetting live command objects.
                unsafe {
                    self.list.Close().expect("list Close");
                    let raw: ID3D12CommandList = self.list.cast().expect("ID3D12CommandList");
                    self.queue.ExecuteCommandLists(&[Some(raw)]);
                    self.fence_val += 1;
                    self.queue.Signal(&self.fence, self.fence_val).expect("queue Signal");
                    if self.fence.GetCompletedValue() < self.fence_val {
                        self.fence.SetEventOnCompletion(self.fence_val, self.event).expect("SetEventOnCompletion");
                        assert_eq!(WaitForSingleObject(self.event, 30_000), WAIT_OBJECT_0, "{phase}: GPU fence wait timed out");
                    }
                    self.device
                        .GetDeviceRemovedReason()
                        .unwrap_or_else(|e| panic!("{phase}: device removed: {e}"));
                    if self.gbv {
                        assert_info_queue_clean(&self.device, phase);
                    }
                    self.alloc.Reset().expect("allocator Reset");
                    self.list.Reset(&self.alloc, None).expect("list Reset");
                }
            }

            fn make_buffer(&self, bytes: u64, heap_type: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
                let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                let mut res: Option<ID3D12Resource> = None;
                // SAFETY: creating a committed staging/readback buffer.
                unsafe {
                    self.device
                        .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                        .expect("CreateCommittedResource buffer");
                }
                res.expect("buffer resource")
            }

            fn make_texture(
                &self,
                size: [u32; 2],
                format: DXGI_FORMAT,
                flags: D3D12_RESOURCE_FLAGS,
                state: D3D12_RESOURCE_STATES,
            ) -> ID3D12Resource {
                make_resource_on(&self.device, &texture_desc(size, format, flags), state, "test texture")
                    .expect("test texture")
            }

            fn upload_texture<T: Copy>(
                &mut self,
                tex: &ID3D12Resource,
                before_state: D3D12_RESOURCE_STATES,
                after_state: D3D12_RESOURCE_STATES,
                width: u32,
                height: u32,
                data: &[T],
            ) {
                assert_eq!(data.len(), width as usize * height as usize);
                // SAFETY: querying copyable footprint and uploading row-by-row via mapped upload buffer.
                unsafe {
                    let desc = tex.GetDesc();
                    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                    let mut total_bytes = 0u64;
                    self.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total_bytes));
                    let upload = self.make_buffer(total_bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
                    let mut mapped = std::ptr::null_mut();
                    upload.Map(0, None, Some(&mut mapped)).expect("upload Map");
                    let row_pitch = footprint.Footprint.RowPitch as usize;
                    let src_row_bytes = width as usize * size_of::<T>();
                    let dst_base = mapped.cast::<u8>().add(footprint.Offset as usize);
                    for y in 0..height as usize {
                        let src_ptr = data.as_ptr().add(y * width as usize).cast::<u8>();
                        std::ptr::copy_nonoverlapping(src_ptr, dst_base.add(y * row_pitch), src_row_bytes);
                    }
                    upload.Unmap(0, None);

                    if before_state != D3D12_RESOURCE_STATE_COPY_DEST {
                        self.list.ResourceBarrier(&[transition(tex, before_state, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    }
                    let dst = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let src = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(upload.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                    };
                    self.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                    drop(std::mem::ManuallyDrop::into_inner(dst.pResource));
                    drop(std::mem::ManuallyDrop::into_inner(src.pResource));
                    if after_state != D3D12_RESOURCE_STATE_COPY_DEST {
                        self.list.ResourceBarrier(&[transition(tex, D3D12_RESOURCE_STATE_COPY_DEST, after_state)]);
                    }
                    self.submit_and_wait("upload_texture");
                }
            }

            fn readback_texture<T: Copy + Default>(
                &mut self,
                tex: &ID3D12Resource,
                current_state: D3D12_RESOURCE_STATES,
                width: u32,
                height: u32,
            ) -> Vec<T> {
                // SAFETY: copying texture to readback buffer and mapping after GPU fence completion.
                unsafe {
                    let desc = tex.GetDesc();
                    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                    let mut total_bytes = 0u64;
                    self.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total_bytes));
                    let readback = self.make_buffer(total_bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);

                    self.list.ResourceBarrier(&[transition(tex, current_state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    let dst = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(readback.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                    };
                    let src = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    self.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                    drop(std::mem::ManuallyDrop::into_inner(dst.pResource));
                    drop(std::mem::ManuallyDrop::into_inner(src.pResource));
                    self.list.ResourceBarrier(&[transition(tex, D3D12_RESOURCE_STATE_COPY_SOURCE, current_state)]);
                    self.submit_and_wait("readback_texture");

                    let mut mapped = std::ptr::null_mut();
                    readback
                        .Map(0, Some(&D3D12_RANGE { Begin: 0, End: total_bytes as usize }), Some(&mut mapped))
                        .expect("readback Map");
                    let mut out = vec![T::default(); width as usize * height as usize];
                    let row_pitch = footprint.Footprint.RowPitch as usize;
                    let dst_row_bytes = width as usize * size_of::<T>();
                    let src_base = mapped.cast::<u8>().add(footprint.Offset as usize);
                    for y in 0..height as usize {
                        let dst_ptr = out.as_mut_ptr().add(y * width as usize).cast::<u8>();
                        std::ptr::copy_nonoverlapping(src_base.add(y * row_pitch), dst_ptr, dst_row_bytes);
                    }
                    readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                    out
                }
            }

            fn readback_u32_buffer(&mut self, buf: &ID3D12Resource, current_state: D3D12_RESOURCE_STATES, count: usize) -> Vec<u32> {
                let bytes = (count * size_of::<u32>()) as u64;
                let readback = self.make_buffer(bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
                // SAFETY: copying buffer region to readback buffer and reading after fence completion.
                unsafe {
                    self.list.ResourceBarrier(&[transition(buf, current_state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    self.list.CopyBufferRegion(&readback, 0, buf, 0, bytes);
                    self.list.ResourceBarrier(&[transition(buf, D3D12_RESOURCE_STATE_COPY_SOURCE, current_state)]);
                    self.submit_and_wait("readback_u32_buffer");

                    let mut mapped = std::ptr::null_mut();
                    readback
                        .Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes as usize }), Some(&mut mapped))
                        .expect("readback buffer Map");
                    let mut out = vec![0u32; count];
                    std::ptr::copy_nonoverlapping(mapped.cast::<u32>(), out.as_mut_ptr(), count);
                    readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                    out
                }
            }
        }

        struct FrameTexSet {
            picture: ID3D12Resource,
            depth: ID3D12Resource,
            vectors: ID3D12Resource,
            output: ID3D12Resource,
        }

        impl FrameTexSet {
            fn new(runner: &GpuRunner, size: [u32; 2], render: [u32; 2]) -> Self {
                let picture = runner.make_texture(size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, HISTORY_REST);
                let depth = runner.make_texture(render, DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE, HISTORY_REST);
                let vectors = runner.make_texture(render, DXGI_FORMAT_R32G32_FLOAT, D3D12_RESOURCE_FLAG_NONE, HISTORY_REST);
                let output = runner.make_texture(
                    size,
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                );
                Self { picture, depth, vectors, output }
            }
        }

        fn paint_block_rgba(buf: &mut [[u8; 4]], w: u32, h: u32, cx: i32, cy: i32, radius: i32, color: [u8; 4]) {
            for dy in -radius..=radius {
                for dx in -radius..=radius {
                    let x = cx + dx;
                    let y = cy + dy;
                    if x >= 0 && y >= 0 && x < w as i32 && y < h as i32 {
                        buf[y as usize * w as usize + x as usize] = color;
                    }
                }
            }
        }

        /// Runs functional validation under D3D12 Debug Layer + GPU-Based Validation (`SetEnableGPUBasedValidation(true)`).
        fn run_gbv_validation() {
            let (device, adapter_name) = make_hardware_device(true);
            eprintln!("[GBV] Adapter: {adapter_name}");
            let shared = Shared::new(&device).expect("Shared::new on debug+GBV device");
            let mut runner = GpuRunner::new(device, true);
            assert_info_queue_clean(&runner.device, "after Shared::new");

            // 1. Unequal A/B render sizes (1080p -> 720p AND 720p -> 1080p):
            //    Verifies `mA` rescales motion vectors by `rsz / rszA` accurately on GPU.
            {
                let osz = [1920u32, 1080u32];
                let rsz_a = [1920u32, 1080u32];
                let rsz_b = [1280u32, 720u32];
                let ctx = Context::make_on(&runner.device, osz, DXGI_FORMAT_R8G8B8A8_UNORM, osz).expect("Context 1080p");

                // Frame A (rszA = 1920x1080): mvA = [150, 90], depthA = 0.25.
                // Expected rescaled mA in 720p = [100, 60] -> osz m = [150, 90] -> qA = [600.5, 360.5] + [75, 45] = [675.5, 405.5].
                let tex_a = FrameTexSet::new(&runner, osz, rsz_a);
                let mut pic_a = vec![[32u8, 32, 32, 255]; osz[0] as usize * osz[1] as usize];
                paint_block_rgba(&mut pic_a, osz[0], osz[1], 675, 405, 4, [20, 240, 40, 255]); // expected rescaled target (green)
                paint_block_rgba(&mut pic_a, osz[0], osz[1], 713, 428, 4, [240, 20, 20, 255]); // unscaled bug decoy (red)
                paint_block_rgba(&mut pic_a, osz[0], osz[1], 769, 462, 4, [20, 20, 240, 255]); // inverted rszA/rsz decoy (blue)
                runner.upload_texture(&tex_a.picture, HISTORY_REST, HISTORY_REST, osz[0], osz[1], &pic_a);
                runner.upload_texture(
                    &tex_a.depth,
                    HISTORY_REST,
                    HISTORY_REST,
                    rsz_a[0],
                    rsz_a[1],
                    &vec![0.25f32; rsz_a[0] as usize * rsz_a[1] as usize],
                );
                runner.upload_texture(
                    &tex_a.vectors,
                    HISTORY_REST,
                    HISTORY_REST,
                    rsz_a[0],
                    rsz_a[1],
                    &vec![[150.0f32, 90.0f32]; rsz_a[0] as usize * rsz_a[1] as usize],
                );
                let out_a = [tex_a.output.clone()];
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_a.depth,
                        vectors: &tex_a.vectors,
                        picture: &tex_a.picture,
                        outputs: &out_a,
                        size: osz,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: rsz_a,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: true,
                    },
                )
                .expect("generate frame A");
                runner.submit_and_wait("A/B test frame A");

                // Frame B (rsz = 1280x720 inside the same 1920x1080 input textures so history stays valid):
                // diverge at x = 400 so r = [400, 240] (p = [600, 360]) is a hole filled from mA,
                // while poisoning the inactive [1280..1920] / [720..1080] tails.
                let tex_b = FrameTexSet::new(&runner, osz, osz);
                let mut pic_b = vec![[220u8, 220, 220, 255]; osz[0] as usize * osz[1] as usize];
                paint_block_rgba(&mut pic_b, osz[0], osz[1], 960, 540, 4, [20, 240, 240, 255]); // cyan marker for Frame C upscale test
                runner.upload_texture(&tex_b.picture, HISTORY_REST, HISTORY_REST, osz[0], osz[1], &pic_b);
                let mut depth_b = vec![0.99f32; osz[0] as usize * osz[1] as usize];
                let mut mv_b = vec![[999.0f32, 999.0f32]; osz[0] as usize * osz[1] as usize];
                for y in 0..rsz_b[1] as usize {
                    for x in 0..rsz_b[0] as usize {
                        depth_b[y * osz[0] as usize + x] = 0.5;
                        mv_b[y * osz[0] as usize + x] = if x < 400 { [-80.0, 0.0] } else { [80.0, 0.0] };
                    }
                }
                runner.upload_texture(&tex_b.depth, HISTORY_REST, HISTORY_REST, osz[0], osz[1], &depth_b);
                runner.upload_texture(&tex_b.vectors, HISTORY_REST, HISTORY_REST, osz[0], osz[1], &mv_b);
                let out_b = [tex_b.output.clone()];
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_b.depth,
                        vectors: &tex_b.vectors,
                        picture: &tex_b.picture,
                        outputs: &out_b,
                        size: osz,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: rsz_b,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: false,
                    },
                )
                .expect("generate frame B (1080p -> 720p)");
                runner.submit_and_wait("A/B test frame B");

                let img_b: Vec<[u8; 4]> =
                    runner.readback_texture(&tex_b.output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, osz[0], osz[1]);
                let px_down = img_b[360 * osz[0] as usize + 600];
                eprintln!("[GBV] Unequal A/B (1080p->720p) outImg[600,360] = {px_down:?} (expected ~[20, 240, 40, 255])");
                assert!(
                    (i16::from(px_down[0]) - 20).abs() <= 2
                        && (i16::from(px_down[1]) - 240).abs() <= 2
                        && (i16::from(px_down[2]) - 40).abs() <= 2,
                    "1080p->720p mA scaling mismatch at [600,360]: got {px_down:?}, expected ~[20, 240, 40, 255]"
                );

                // Frame C (rszA = 1280x720 -> rsz = 1920x1080): diverge at x = 900 so p = [900, 540] is a hole sampling Frame B at [960, 540].
                // Frame B had mv = [80, 0] in 720p space -> rescaled to [120, 0] in 1080p -> qA = [900.5 + 60, 540.5] = [960.5, 540.5].
                let tex_c = FrameTexSet::new(&runner, osz, osz);
                runner.upload_texture(
                    &tex_c.picture,
                    HISTORY_REST,
                    HISTORY_REST,
                    osz[0],
                    osz[1],
                    &vec![[32u8, 32, 32, 255]; osz[0] as usize * osz[1] as usize],
                );
                runner.upload_texture(
                    &tex_c.depth,
                    HISTORY_REST,
                    HISTORY_REST,
                    osz[0],
                    osz[1],
                    &vec![0.8f32; osz[0] as usize * osz[1] as usize],
                );
                let mut mv_c = vec![[80.0f32, 0.0f32]; osz[0] as usize * osz[1] as usize];
                for y in 0..osz[1] as usize {
                    for x in 0..900usize {
                        mv_c[y * osz[0] as usize + x] = [-80.0, 0.0];
                    }
                }
                runner.upload_texture(&tex_c.vectors, HISTORY_REST, HISTORY_REST, osz[0], osz[1], &mv_c);
                let out_c = [tex_c.output.clone()];
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_c.depth,
                        vectors: &tex_c.vectors,
                        picture: &tex_c.picture,
                        outputs: &out_c,
                        size: osz,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: osz,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: false,
                    },
                )
                .expect("generate frame C (720p -> 1080p)");
                runner.submit_and_wait("A/B test frame C");

                let img_c: Vec<[u8; 4]> =
                    runner.readback_texture(&tex_c.output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, osz[0], osz[1]);
                let px_up = img_c[540 * osz[0] as usize + 900];
                eprintln!("[GBV] Unequal A/B (720p->1080p) outImg[900,540] = {px_up:?} (expected ~[20, 240, 240, 255])");
                assert!(
                    (i16::from(px_up[0]) - 20).abs() <= 2
                        && (i16::from(px_up[1]) - 240).abs() <= 2
                        && (i16::from(px_up[2]) - 240).abs() <= 2,
                    "720p->1080p mA scaling mismatch at [900,540]: got {px_up:?}, expected ~[20, 240, 240, 255]"
                );
            }

            // 2. 256-px colliding source texels (PASS=0 CLEAR -> PASS=2/8/3 scatter + TIE):
            //    [100, 100] and [356, 356] share identical (band, inv_speed) and target [228, 228].
            {
                let rsz = [512u32, 512u32];
                let ctx = Context::make_on(&runner.device, rsz, DXGI_FORMAT_R8G8B8A8_UNORM, rsz).expect("Context 512");
                let tex_a = FrameTexSet::new(&runner, rsz, rsz);
                runner.upload_texture(
                    &tex_a.picture,
                    HISTORY_REST,
                    HISTORY_REST,
                    rsz[0],
                    rsz[1],
                    &vec![[10u8, 10, 10, 255]; rsz[0] as usize * rsz[1] as usize],
                );
                runner.upload_texture(&tex_a.depth, HISTORY_REST, HISTORY_REST, rsz[0], rsz[1], &vec![0.0f32; 512 * 512]);
                runner.upload_texture(
                    &tex_a.vectors,
                    HISTORY_REST,
                    HISTORY_REST,
                    rsz[0],
                    rsz[1],
                    &vec![[0.0f32, 0.0f32]; 512 * 512],
                );
                let out_a = [tex_a.output.clone()];
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_a.depth,
                        vectors: &tex_a.vectors,
                        picture: &tex_a.picture,
                        outputs: &out_a,
                        size: rsz,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: rsz,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: true,
                    },
                )
                .expect("256px frame A");
                runner.submit_and_wait("256px frame A");

                let tex_b = FrameTexSet::new(&runner, rsz, rsz);
                runner.upload_texture(
                    &tex_b.picture,
                    HISTORY_REST,
                    HISTORY_REST,
                    rsz[0],
                    rsz[1],
                    &vec![[128u8, 128, 128, 255]; 512 * 512],
                );
                let mut depth_b = vec![0.0f32; 512 * 512];
                let mut mv_b = vec![[0.0f32, 0.0f32]; 512 * 512];
                depth_b[100 * 512 + 100] = 0.5;
                mv_b[100 * 512 + 100] = [256.0, 256.0];
                depth_b[356 * 512 + 356] = 0.5;
                mv_b[356 * 512 + 356] = [-256.0, -256.0];
                runner.upload_texture(&tex_b.depth, HISTORY_REST, HISTORY_REST, rsz[0], rsz[1], &depth_b);
                runner.upload_texture(&tex_b.vectors, HISTORY_REST, HISTORY_REST, rsz[0], rsz[1], &mv_b);

                let expected_tie = 356u32 * 512 + 356 + 1;
                // Shader key for z = 0.5, |v| = 362 px: band = floor((log2(0.5) + 40) * 3.8018) + 2 = 150,
                // inv_speed = 255 - min(|v|, 255) = 0, key = (150 << 8) | 0.
                let expected_key_full = 150u32 << 8;
                let out_b = [tex_b.output.clone()];
                for run in 0..10 {
                    ctx.generate_on(
                        &runner.device,
                        &shared,
                        &runner.list,
                        &Frame {
                            depth: &tex_b.depth,
                            vectors: &tex_b.vectors,
                            picture: &tex_b.picture,
                            outputs: &out_b,
                            size: rsz,
                            format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            render: rsz,
                            vectors_scale: [1.0, 1.0],
                            planes: [0.1, 1000.0],
                            depth_inverted: true,
                            reset: false,
                        },
                    )
                    .expect("256px frame B");
                    runner.submit_and_wait("256px frame B repeat");

                    let keys = runner.readback_u32_buffer(&ctx.keys, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 512 * 512 * 2);
                    let lvl0: Vec<[u16; 4]> =
                        runner.readback_texture(&ctx.levels[0], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, rsz[0], rsz[1]);
                    let slot = (228 * 512 + 228) * 2;
                    let cell = lvl0[228 * 512 + 228].map(f16_to_f32);
                    assert_eq!(keys[slot], expected_key_full, "run {run}: score key mismatch");
                    assert_eq!(keys[slot + 1], expected_tie, "run {run}: TIE winner must be [356,356]");
                    assert_eq!(cell, [-256.0, -256.0, 0.5, 1.0], "run {run}: SCATTER wrote wrong/hole texel");
                }
                eprintln!(
                    "[GBV] 256-px collide (10x full Context runs, t=0.5): key={expected_key_full} tie={expected_tie} lvl0[228,228]=[-256, -256, 0.5, 1]"
                );

                // Also test unsaturated speed (inv_speed > 0) at t=0.2 with direct PASS=0/2/8/3 dispatches.
                let mut dil_host = vec![[0u16; 4]; 512 * 512];
                // f16(160.0) = 0x5900, f16(-160.0) = 0xD900, f16(0.5) = 0x3800, f16(1.0) = 0x3C00
                dil_host[100 * 512 + 100] = [0x5900, 0x5900, 0x3800, 0x3C00];
                dil_host[356 * 512 + 356] = [0xD900, 0xD900, 0x3800, 0x3C00];
                runner.upload_texture(
                    &ctx.dilated,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    rsz[0],
                    rsz[1],
                    &dil_host,
                );
                // Same band (150) at z = 0.5; |v| = 226.3 px gives inv_speed = 255 - 226 = 29.
                let expected_unsat_key = (150u32 << 8) | 29;
                for run in 0..10 {
                    let first = shared.next.fetch_add(1, Relaxed);
                    let slot_idx = (first % TABLES) * TABLE;
                    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot_idx + at) * shared.step) as usize };
                    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot_idx * shared.step) };
                    let uav_tex = |res: &ID3D12Resource, fmt: DXGI_FORMAT, at: u32| {
                        let d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: fmt,
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 },
                            },
                        };
                        // SAFETY: valid device, live resource, valid descriptor heap slot.
                        unsafe { runner.device.CreateUnorderedAccessView(res, None::<&ID3D12Resource>, Some(&d), cpu(at)) };
                    };
                    uav_tex(&ctx.dilated, DXGI_FORMAT_R16G16B16A16_FLOAT, 6);
                    let kdesc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_UINT,
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_UAV {
                                FirstElement: 0,
                                NumElements: u32::try_from(key_buffer_elements(rsz)).unwrap(),
                                ..Default::default()
                            },
                        },
                    };
                    // SAFETY: valid device, live buffer, valid descriptor heap slot.
                    unsafe { runner.device.CreateUnorderedAccessView(&ctx.keys, None::<&ID3D12Resource>, Some(&kdesc), cpu(7)) };
                    uav_tex(&ctx.levels[0], DXGI_FORMAT_R16G16B16A16_FLOAT, 8);
                    let c = Constants { rsz, rsz_a: rsz, osz: rsz, t: 0.2, ..Default::default() };
                    let all_uav = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                pResource: std::mem::ManuallyDrop::new(None),
                            }),
                        },
                    };
                    // SAFETY: open command list, live pipelines/heap, valid dispatch dimensions.
                    unsafe {
                        runner.list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
                        runner.list.SetComputeRootSignature(&shared.root);
                        for pass in [CLEAR, KEYS, TIE, SCATTER] {
                            runner.list.SetPipelineState(&shared.pipelines[pass]);
                            runner.list.SetComputeRoot32BitConstants(0, CONSTANTS, (&c as *const Constants).cast(), 0);
                            runner.list.SetComputeRootDescriptorTable(1, gpu);
                            runner.list.Dispatch(rsz[0].div_ceil(8), rsz[1].div_ceil(8), 1);
                            runner.list.ResourceBarrier(std::slice::from_ref(&all_uav));
                        }
                    }
                    runner.submit_and_wait("256px unsaturated t=0.2");

                    let keys = runner.readback_u32_buffer(&ctx.keys, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 512 * 512 * 2);
                    let lvl0: Vec<[u16; 4]> =
                        runner.readback_texture(&ctx.levels[0], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, rsz[0], rsz[1]);
                    let slot = (228 * 512 + 228) * 2;
                    let cell = lvl0[228 * 512 + 228].map(f16_to_f32);
                    assert_eq!(keys[slot], expected_unsat_key, "t=0.2 run {run}: key mismatch");
                    assert_eq!(keys[slot + 1], expected_tie, "t=0.2 run {run}: tie mismatch");
                    assert_eq!(cell, [-160.0, -160.0, 0.5, 1.0], "t=0.2 run {run}: cell mismatch");
                }
                eprintln!(
                    "[GBV] 256-px collide (10x direct CLEAR->KEYS->TIE->SCATTER, t=0.2, inv_speed=29): key={expected_unsat_key} tie={expected_tie} lvl0[228,228]=[-160, -160, 0.5, 1]"
                );
            }

            // 3. Active pyramid bounds (DOWN zeroes inactive tails, UP clamps to active_parent - 1):
            //    Allocate [256, 256], poison all mips at [256, 256], then shrink to [131, 99] and [1, 1].
            {
                let alloc = [256u32, 256u32];
                let ctx = Context::make_on(&runner.device, alloc, DXGI_FORMAT_R8G8B8A8_UNORM, alloc).expect("Context 256");

                // Frame 0 (reset) + Frame 1 (full 256x256): populate every mip texel including tails with (3, -4, 0.75, 1).
                let tex_full = FrameTexSet::new(&runner, alloc, alloc);
                runner.upload_texture(
                    &tex_full.picture,
                    HISTORY_REST,
                    HISTORY_REST,
                    alloc[0],
                    alloc[1],
                    &vec![[50u8, 50, 50, 255]; 256 * 256],
                );
                runner.upload_texture(&tex_full.depth, HISTORY_REST, HISTORY_REST, alloc[0], alloc[1], &vec![0.75f32; 256 * 256]);
                runner.upload_texture(
                    &tex_full.vectors,
                    HISTORY_REST,
                    HISTORY_REST,
                    alloc[0],
                    alloc[1],
                    &vec![[3.0f32, -4.0f32]; 256 * 256],
                );
                let out_full = [tex_full.output.clone()];
                for reset in [true, false] {
                    ctx.generate_on(
                        &runner.device,
                        &shared,
                        &runner.list,
                        &Frame {
                            depth: &tex_full.depth,
                            vectors: &tex_full.vectors,
                            picture: &tex_full.picture,
                            outputs: &out_full,
                            size: alloc,
                            format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            render: alloc,
                            vectors_scale: [1.0, 1.0],
                            planes: [0.1, 1000.0],
                            depth_inverted: true,
                            reset,
                        },
                    )
                    .expect("pyramid poison frame");
                    runner.submit_and_wait("pyramid poison frame");
                }
                let lvl6_poison: Vec<[u16; 4]> = runner.readback_texture(
                    &ctx.levels[LEVELS],
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ctx.level_size[LEVELS][0],
                    ctx.level_size[LEVELS][1],
                );
                assert_eq!(lvl6_poison[3 * 4 + 3].map(f16_to_f32), [3.0, -4.0, 0.75, 1.0]);

                // Frame 2: shrink active render to odd [131, 99] while leaving [131..256] / [99..256] poisoned in inputs,
                // and force an active scatter hole at corner [130, 98] so UP must fill from active_parent - 1 = [65, 49]
                // (whose lvl[6][2,1] ancestor covers x=[128..130], y=[64..82]).
                let active = [131u32, 99u32];
                let tex_odd = FrameTexSet::new(&runner, alloc, alloc);
                runner.upload_texture(
                    &tex_odd.picture,
                    HISTORY_REST,
                    HISTORY_REST,
                    alloc[0],
                    alloc[1],
                    &vec![[180u8, 180, 180, 255]; 256 * 256],
                );
                let mut depth_odd = vec![0.9f32; 256 * 256];
                let mut mv_odd = vec![[77.0f32, -77.0f32]; 256 * 256];
                for y in 0..active[1] as usize {
                    for x in 0..active[0] as usize {
                        depth_odd[y * 256 + x] = 0.5;
                        mv_odd[y * 256 + x] = if y < 85 { [1.0, -2.0] } else { [50.0, 50.0] };
                    }
                }
                runner.upload_texture(&tex_odd.depth, HISTORY_REST, HISTORY_REST, alloc[0], alloc[1], &depth_odd);
                runner.upload_texture(&tex_odd.vectors, HISTORY_REST, HISTORY_REST, alloc[0], alloc[1], &mv_odd);
                let out_odd = [tex_odd.output.clone()];
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_odd.depth,
                        vectors: &tex_odd.vectors,
                        picture: &tex_odd.picture,
                        outputs: &out_odd,
                        size: alloc,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: active,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: false,
                    },
                )
                .expect("pyramid odd [131,99] frame");
                runner.submit_and_wait("pyramid odd [131,99]");

                let mut tail_zero_count = 0usize;
                for l in 0..=LEVELS {
                    let alloc_sz = ctx.level_size[l];
                    let act_sz = active_mip_size(active, l as u32);
                    let lvl_data: Vec<[u16; 4]> = runner.readback_texture(
                        &ctx.levels[l],
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        alloc_sz[0],
                        alloc_sz[1],
                    );
                    for y in 0..alloc_sz[1] {
                        for x in 0..alloc_sz[0] {
                            let val = lvl_data[y as usize * alloc_sz[0] as usize + x as usize].map(f16_to_f32);
                            if x >= act_sz[0] || y >= act_sz[1] {
                                assert_eq!(
                                    val,
                                    [0.0, 0.0, 0.0, 0.0],
                                    "level {l} tail texel [{x},{y}] (active={act_sz:?}) leaked stale data {val:?}"
                                );
                                tail_zero_count += 1;
                            }
                        }
                    }
                    if l == 0 {
                        let corner = lvl_data[98 * alloc_sz[0] as usize + 130].map(f16_to_f32);
                        eprintln!("[GBV] Active pyramid lvl[0] hole corner [130,98] filled via UP = {corner:?}");
                        assert_eq!(corner, [1.0, -2.0, 0.5, 1.0], "lvl[0] corner [130,98] must be filled cleanly by UP");
                    }
                }
                eprintln!("[GBV] Active pyramid [131,99] inside [256,256]: verified {tail_zero_count} inactive tail cells == [0,0,0,0] across all 7 mips");

                // Frame 3: degenerate [1, 1] active render size.
                let active_1 = [1u32, 1u32];
                depth_odd[0] = 0.25;
                mv_odd[0] = [0.0, 0.0];
                runner.upload_texture(&tex_odd.depth, HISTORY_REST, HISTORY_REST, alloc[0], alloc[1], &depth_odd);
                runner.upload_texture(&tex_odd.vectors, HISTORY_REST, HISTORY_REST, alloc[0], alloc[1], &mv_odd);
                ctx.generate_on(
                    &runner.device,
                    &shared,
                    &runner.list,
                    &Frame {
                        depth: &tex_odd.depth,
                        vectors: &tex_odd.vectors,
                        picture: &tex_odd.picture,
                        outputs: &out_odd,
                        size: alloc,
                        format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        render: active_1,
                        vectors_scale: [1.0, 1.0],
                        planes: [0.1, 1000.0],
                        depth_inverted: true,
                        reset: false,
                    },
                )
                .expect("pyramid [1,1] frame");
                runner.submit_and_wait("pyramid [1,1]");
                for l in 0..=LEVELS {
                    let alloc_sz = ctx.level_size[l];
                    let lvl_data: Vec<[u16; 4]> = runner.readback_texture(
                        &ctx.levels[l],
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        alloc_sz[0],
                        alloc_sz[1],
                    );
                    assert_eq!(lvl_data[0].map(f16_to_f32), [0.0, 0.0, 0.25, 1.0], "level {l} [0,0] mismatch");
                    assert_eq!(lvl_data[1].map(f16_to_f32), [0.0, 0.0, 0.0, 0.0], "level {l} [1,0] tail mismatch");
                }
            }

            assert_info_queue_clean(&runner.device, "final teardown");
            eprintln!("[GBV] ALL GPU readbacks passed with 0 Debug Layer / GBV errors and GetDeviceRemovedReason() == S_OK");
        }
        /// Executes the real compiled `mvfg.hlsl` passes on a hardware D3D12 device with the Debug Layer and
        /// GPU-Based Validation, with readback checks (unequal A/B render sizes, 256-px tie-break, active
        /// pyramid bounds).
        pub(super) fn run() {
            if crate::host::on_wine() {
                eprintln!("skipping native Windows D3D12 GBV hardware test under Wine");
                return;
            }
            run_gbv_validation();
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a hardware D3D12 adapter and Graphics Tools for GBV"]
    fn mvfg_gpu_executes_all_passes_with_gbv() {
        gpu_hardware::run();
    }
}
