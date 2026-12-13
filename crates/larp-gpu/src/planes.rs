//! The display planes of a present, drawn into the window's back buffer.
//!
//! The title hands the display one or two planes with each present
//! (`frame_end`): its back buffer, and, where its video settings ask for a
//! user interface of its own size (its Series S preset does), a second
//! back buffer that its HUD phase draws the whole interface into: start
//! screen, menus, map, HUD (`pass_rphase_hud_postfx_q`; with one plane it
//! draws the interface into a target of its own and lays that over its
//! back buffer itself). Each plane covers the whole screen (the placement
//! it passes is the constant 0, 0, 1, 1) whatever its size, and the
//! console's display lays them over each other.
//!
//! Here the window's back buffer is the screen: every plane is drawn over
//! all of it, stretched if it is of another size, the base plane as it is
//! and each other one, in the order the title gives them, blended over what
//! is there by its alpha. The blend takes the plane's colours as already
//! weighted by its alpha (one, one minus alpha): that is what blending
//! interface elements into a cleared target leaves in it.
//!
//! The base is the first plane, except under an HDR output mode with two
//! planes: there `frame_end` gives the interface first (sRGB, 8 bits) and
//! the scene second (HDR10 colour space, 10 bits), and the scene is the
//! base, the interface blended over it (`queue::base_plane`).
//!
//! HDR (`LARP_HDR=sdr`): the title stays in
//! SDR and its graded SDR picture is the base; only the highlights are lifted
//! above it. The back buffer is HDR10 (10-bit, PQ, Rec. 2020, [`set_hdr`]).
//! The title's final pass (replaced, shaders/replace/7c649c422f6208e4.pixel.hlsl)
//! leaves its graded SDR in the colour and, in the bits the 8-bit picture
//! drops, how much brighter the scene-linear colour it tone-mapped is
//! ([`keep_gain`] copies that right after the pass). Here the picture is SDR
//! x that gain, rolled off to the display's peak with an extended shoulder,
//! its white at the paper white; the interface goes at its own brightness.
//! `LARP_HDR=1` (`crate::hdr`) instead has the title make its own
//! HDR10 picture; the two are not used together.
//!
//! Not read in the title: the blend its own one-plane path uses for the
//! same picture.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const SOURCE: &str = r#"
Texture2D<float4> plane : register(t0);
// The HDR gain (flags & 4): a copy of the final picture pass's 10-bit target
// made right after it drew ([`keep_gain`]); the gain's 8-bit code is in its low bits.
Texture2D<float4> gains : register(t1);
// HDR under frame generation: the motion vectors of the real
// frame a generated one was made towards ([`Moved`]); a null view otherwise.
Texture2D<float4> vectors : register(t2);
SamplerState stretch : register(s0);
cbuffer Params : register(b0) {
    float exposure_mul;
    float paper_white_nits;
    uint flags;
    float bar_u_scale;
    // HDR: the peak, the gamma the SDR picture is decoded
    // with, and the interface's white ([`CONSTANTS`]; after the
    // interface's crop, `bar_u_scale`).
    float peak_nits;
    float gamma;
    float ui_nits;
    // A generated frame's way back to the real frame the gain is of
    // ([`Moved`]): how much of the vector to go back (0: a real frame),
    // motion vector units to UV, and the part of the vector texture in use.
    // mv_back first: each float2 then starts a 16-byte row's even dword, so
    // HLSL pads nothing and the fields are the root constants in order.
    float mv_back;
    float2 mv_scale;
    float2 mv_size;
};
struct Corner {
    float4 at : SV_Position;
    float2 uv : TEXCOORD0;
};
Corner corner(uint i : SV_VertexID) {
    Corner c;
    c.uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    c.at = float4(c.uv.x * 2.0 - 1.0, 1.0 - c.uv.y * 2.0, 0.0, 1.0);
    return c;
}
float3 pq_to_linear(float3 pq) {
    float3 p = pow(max(pq, 0.0), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(num / den, 1.0 / 0.1593017578125) * 10000.0;
}
float3 linear_to_pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
// HDR from an SDR base, flags 4 and 8: HDR10 out.
// The highlight gain the final pass worked out from the scene-linear colour it
// tone-mapped (shaders/replace/7c649c422f6208e4.pixel.hlsl): its code q (gain =
// 2^(6 q / 255)) in the low 2 bits of red, green, blue and in alpha of the copy,
// read point by point; no copy (a null view) is no gain.
float gain_at(float2 uv) {
    uint w, h;
    gains.GetDimensions(w, h);
    if (w == 0 || h == 0) return 1.0;
    uint2 at = min(uint2(saturate(uv) * float2(w, h)), uint2(w - 1, h - 1));
    float4 g = gains.Load(int3(at, 0));
    uint3 c = uint3(g.rgb * 1023.0 + 0.5) & 3u;
    uint q = c.r | (c.g << 2) | (c.b << 4) | ((uint(g.a * 3.0 + 0.5) & 3u) << 6);
    return exp2(float(q) / 255.0 * 6.0);
}
// The shoulder carried to the display's peak: the picture as it is up to the
// knee, then an exponential roll-off whose asymptote is the peak, in units of
// the paper white.
float shoulder(float y) {
    float top = peak_nits / max(paper_white_nits, 1.0);
    float knee = min(1.0, 0.6 * top);
    if (y <= knee) return y;
    float room = top - knee;
    return knee + room * (1.0 - exp(-(y - knee) / room));
}
// HDR10: Rec. 709 light in nits to Rec. 2020, PQ-encoded.
float3 hdr10(float3 nits) {
    static const float3x3 TO_2020 = {
        0.6274040, 0.3292820, 0.0433136,
        0.0690970, 0.9195400, 0.0113612,
        0.0163916, 0.0880132, 0.8955950,
    };
    return linear_to_pq(max(mul(TO_2020, nits), 0.0));
}
// Where the gain of the picture's point at `uv` is: there on a real frame. On a
// generated one, the gain copy is the real frame's (the one the generated frames
// lead up to), and a moving point is not yet where that frame has it: it is
// `mv_back` of its motion vector (which points from the real frame to the one
// before) away, so the gain is read that far back the other way.
//
// Which way the title's vectors point, and whether the gain copy already
// holds the frame after, are not taken on trust: the copy's high bits are
// that frame's own SDR colour, so points along the vector both ways, at half
// and whole steps, are tried, and the one whose colour is the generated
// point's is taken (the nearer one on a tie). A point no candidate matches
// (newly uncovered) takes the least gain of them, never a stray highlight.
float3 gain_colour(float2 uv) {
    uint w, h;
    gains.GetDimensions(w, h);
    if (w == 0 || h == 0) return 0.0;
    uint2 at = min(uint2(saturate(uv) * float2(w, h)), uint2(w - 1, h - 1));
    return gains.Load(int3(at, 0)).rgb;
}
float2 gain_uv(float2 uv, float3 colour) {
    if (mv_back <= 0.0) return uv;
    uint2 last = uint2(max(mv_size, 1.0)) - 1u;
    uint2 at = min(uint2(saturate(uv) * mv_size), last);
    float2 mv = vectors.Load(int3(at, 0)).xy;
    if (any(!isfinite(mv))) return uv;
    float2 step = mv * mv_scale;
    static const float K[9] = { 0.0, -0.5, 0.5, -1.0, 1.0, -1.5, 1.5, -2.0, 2.0 };
    float2 best = uv;
    float best_err = 1e9;
    float2 least = uv;
    float least_gain = 1e9;
    [unroll] for (int i = 0; i < 9; i++) {
        float2 c = uv + step * K[i];
        if (any(c < 0.0) || any(c > 1.0)) continue;
        float3 d = abs(gain_colour(c) - colour);
        float err = d.r + d.g + d.b + 0.004 * abs(K[i]);
        if (err < best_err) { best_err = err; best = c; }
        float g = gain_at(c);
        if (g < least_gain) { least_gain = g; least = c; }
    }
    return best_err < 0.12 ? best : least;
}
// The title's SDR picture as the base, its highlights lifted by the scene's gain.
float4 sdr_lifted(float4 v, float2 uv) {
    float3 l = pow(saturate(v.rgb), gamma) * exposure_mul;
    float y = dot(l, float3(0.2126, 0.7152, 0.0722));
    l *= shoulder(y * gain_at(gain_uv(uv, saturate(v.rgb)))) / max(y, 1e-6);
    return float4(hdr10(l * paper_white_nits), 1.0);
}
// The interface's colours are weighted by its alpha: encoded unweighted, then
// weighted again for its blend over the picture.
float4 interface_hdr10(float4 v) {
    float3 c = v.a > 0.0 ? saturate(v.rgb / v.a) : 0.0;
    return float4(hdr10(pow(c, gamma) * ui_nits) * v.a, v.a);
}
float4 texel(Corner c) : SV_Target {
    // bar_u_scale != 0: a 16:9 interface plane over a native output of
    // another aspect, drawn over the whole width. The plane's 16:9 area is
    // the middle: on a taller output (16:10) its sides are cropped; on a
    // wider one (21:9, 32:9), past it only the rows that are opaque black at
    // both of the plane's edges (a cinematic's bars) go on, so the bars span
    // the output (issue #1266). A row black at one edge only is left out, so
    // a dark texel at one edge cannot paint a line across that side.
    float2 uv = c.uv;
    if (bar_u_scale != 0.0) {
        uv.x = (uv.x - 0.5) * bar_u_scale + 0.5;
    }
    float4 col = plane.Sample(stretch, saturate(uv));
    if (uv.x < 0.0 || uv.x > 1.0) {
        float4 l = plane.SampleLevel(stretch, float2(0.0, uv.y), 0);
        float4 r = plane.SampleLevel(stretch, float2(1.0, uv.y), 0);
        float a = min(l.a, r.a);
        float m = max(max(l.r, max(l.g, l.b)), max(r.r, max(r.g, r.b)));
        if (a < 0.90 || m > 0.03) {
            discard;
        }
        col = float4(0.0, 0.0, 0.0, a);
    }
    if ((flags & 4u) != 0u) return sdr_lifted(col, c.uv);
    if ((flags & 8u) != 0u) return interface_hdr10(col);
    // flags & 2: SDR UI plane over HDR10 PQ back buffer
    if ((flags & 2u) != 0u) {
        float3 lin709 = pow(saturate(col.rgb), 2.2);
        float3 lin2020 = float3(
            0.6274039 * lin709.r + 0.3292830 * lin709.g + 0.0433131 * lin709.b,
            0.0690973 * lin709.r + 0.9195404 * lin709.g + 0.0113623 * lin709.b,
            0.0163914 * lin709.r + 0.0880133 * lin709.g + 0.8955953 * lin709.b
        );
        col.rgb = linear_to_pq(lin2020 * paper_white_nits);
        return col;
    }
    if (exposure_mul != 1.0) {
        if ((flags & 1u) != 0u) {
            col.rgb = linear_to_pq(pq_to_linear(col.rgb) * exposure_mul);
        } else {
            float3 lin = pow(max(col.rgb, 0.0), 2.2) * exposure_mul;
            col.rgb = pow(saturate(lin), 1.0 / 2.2);
        }
    }
    return col;
}
"#;

/// Live exposure offset in EV (`LARP_EXPOSURE`, -2.0 to +2.0, 0.0 = off), stored as f32 bits.
static EXPOSURE_EV: AtomicU32 = AtomicU32::new(0);

/// Sets the live exposure offset in EV (clamped to `-2.0..=2.0`, 0.0 = off).
pub fn ask_exposure(ev: f64) {
    let clamped = if ev.is_finite() { (ev as f32).clamp(-2.0, 2.0) } else { 0.0 };
    EXPOSURE_EV.store(clamped.to_bits(), Ordering::Relaxed);
}

/// Current exposure offset in EV.
pub fn exposure_ev() -> f32 {
    f32::from_bits(EXPOSURE_EV.load(Ordering::Relaxed))
}

/// Whether a non-zero exposure offset is currently active.
pub(crate) fn exposure_active() -> bool {
    exposure_ev().abs() > 1e-4
}

/// Status string for the F10 settings menu.
pub fn exposure_status() -> String {
    let ev = exposure_ev();
    if ev.abs() <= 1e-4 {
        String::new()
    } else {
        let sign_ev = format!("{ev:+.2}");
        let mul = format!("{:.2}", ev.exp2());
        larp_core::i18n::format("status.exposure_active", &[&sign_ev, &mul])
    }
}

/// Views of planes, in a heap of ours used as a ring: a view lasts until
/// its list has run, and a present records [`EACH`] (the plane, the HDR gain
/// copy, a generated frame's motion vectors) for each plane it draws.
const VIEWS: u32 = 192;
/// The views of one draw.
const EACH: u32 = 3;
/// The draw's 32-bit root constants (`cbuffer Params`).
const CONSTANTS: usize = 12;

/// HDR from an SDR base: whether the window's back buffer is
/// an HDR10 one of ours ([`set_hdr`]).
static HDR: AtomicBool = AtomicBool::new(false);

/// HDR settings: the game's white (paper white), the interface's and the
/// peak in nits, and the gamma the title's picture is decoded with. The
/// first three are the settings file's and the F10 menu's
/// (`hdr_game_brightness`, `hdr_ui_brightness`, `hdr_peak`: [`ask_game_brightness`]
/// and the others), [`DEFAULT_WHITE`] and [`DEFAULT_PEAK`] where unset; no
/// variable sets them (`LARP_HDR_PAPER_WHITE` is `LARP_HDR=1`'s alone).
struct HdrLook {
    paper: f32,
    ui: f32,
    peak: f32,
    gamma: f32,
}

static ASKED_GAME: AtomicU32 = AtomicU32::new(0);
static ASKED_UI: AtomicU32 = AtomicU32::new(0);
static ASKED_PEAK: AtomicU32 = AtomicU32::new(0);

/// The game's and the interface's white in nits where no setting says.
const DEFAULT_WHITE: f32 = 200.0;
/// The peak in nits where no setting says.
const DEFAULT_PEAK: f32 = 1000.0;
/// The gamma the title's SDR picture is decoded with.
const SDR_GAMMA: f32 = 2.2;

fn asked(at: &AtomicU32, range: std::ops::RangeInclusive<f32>) -> Option<f32> {
    let v = f32::from_bits(at.load(Ordering::Relaxed));
    range.contains(&v).then_some(v)
}

fn hdr_look() -> HdrLook {
    let game = asked(&ASKED_GAME, 80.0..=500.0).unwrap_or(DEFAULT_WHITE);
    let ui = asked(&ASKED_UI, 80.0..=500.0).unwrap_or(DEFAULT_WHITE);
    let peak = asked(&ASKED_PEAK, 200.0..=10000.0).unwrap_or(DEFAULT_PEAK).max(game);
    HdrLook { paper: game, ui, peak, gamma: SDR_GAMMA }
}

fn ask(at: &AtomicU32, nits: Option<f64>) {
    let v = nits.filter(|v| v.is_finite()).map_or(0.0, |v| v as f32);
    at.store(v.to_bits(), Ordering::Relaxed);
}

/// The game's white in nits under HDR (F10 "HDR game brightness"); `None`: [`DEFAULT_WHITE`].
pub fn ask_game_brightness(nits: Option<f64>) {
    ask(&ASKED_GAME, nits);
}

/// The interface's white in nits under HDR (F10 "HDR UI brightness"); `None`: [`DEFAULT_WHITE`].
pub fn ask_ui_brightness(nits: Option<f64>) {
    ask(&ASKED_UI, nits);
}

/// The peak the highlights roll off to, in nits (F10 "HDR peak brightness"); `None`: [`DEFAULT_PEAK`].
pub fn ask_peak(nits: Option<f64>) {
    ask(&ASKED_PEAK, nits);
}

/// How HDR stands, for the F10 menu.
pub fn hdr_status() -> String {
    if !hdr() {
        return if hdr_wanted() {
            "HDR asked for, but the display is not in HDR: turn on Windows HDR for it and start again.".to_owned()
        } else {
            "HDR is off: LARP_HDR=sdr (and Windows HDR on) turns it on.".to_owned()
        };
    }
    let l = hdr_look();
    format!("HDR on: game {:.0} nits, interface {:.0} nits, peak {:.0} nits.", l.paper, l.ui, l.peak)
}

/// Every word `LARP_HDR` takes: the shared on and off words (`crate::hdr`,
/// the title's own HDR10) and `sdr`. Any other value is ignored with a warning.
const HDR_WORDS: &[&str] = &["0", "1", "off", "on", "false", "true", "no", "yes", "sdr"];

/// Whether a `LARP_HDR` value asks for HDR from the SDR picture: `sdr`, in any
/// case, the spaces around it left out (`1` is the title's own HDR10,
/// `crate::hdr`), read by the shared word reader.
fn sdr_asked(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::word_in("LARP_HDR", value, HDR_WORDS) == Some("sdr")
}

#[cfg(test)]
#[test]
fn hdr_from_the_sdr_picture_is_asked_for_by_sdr_only() {
    use std::ffi::OsStr;
    for v in ["sdr", "SDR", " sdr ", "sdr\r\n"] {
        assert!(sdr_asked(Some(OsStr::new(v))), "{v:?} asks for it");
    }
    // `1` keeps meaning the title's own HDR10; the off words, blank and an
    // unknown word ask for nothing.
    for v in ["", " ", "0", "1", "on", "off", "false", "no", "sdr10", "hdr"] {
        assert!(!sdr_asked(Some(OsStr::new(v))), "{v:?} does not");
    }
    assert!(!sdr_asked(None), "unset does not");
}

/// Whether HDR output from the SDR base is asked for (`LARP_HDR=sdr`): read
/// once, as it is asked at every present.
pub(crate) fn hdr_wanted() -> bool {
    static WANTED: OnceLock<bool> = OnceLock::new();
    *WANTED.get_or_init(|| sdr_asked(std::env::var_os("LARP_HDR").as_deref()))
}

/// Marks the window's back buffer as HDR10 of ours or not, and has the
/// title's final picture pass encode the HDR gain only while it is
/// (`crate::descriptor::host::LAYER_WORD`): otherwise that pass writes what the
/// translation writes.
pub(crate) fn set_hdr(on: bool) {
    use crate::descriptor::host::{LAYER_WORD_HDR_GAIN, set_layer_word};
    let held = set_layer_word(if on { LAYER_WORD_HDR_GAIN } else { 0 });
    if on {
        let l = hdr_look();
        tracing::info!(game = l.paper, ui = l.ui, peak = l.peak, gamma = l.gamma, "HDR: on, HDR10 output from the SDR picture and the scene's gain");
        if !held {
            tracing::warn!("HDR: no view heap holds the layer's word (its slots reach it), so the final picture pass writes no gain; HDR10 output without the highlight lift");
        }
    }
    HDR.store(on, Ordering::Release);
}

/// Whether the window's back buffer is an HDR10 one of ours: then nothing is
/// copied into it, every plane is drawn.
pub(crate) fn hdr() -> bool {
    HDR.load(Ordering::Acquire)
}

/// The format of the window's back buffer for a title picture of `format`.
pub(crate) fn out_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    if hdr() { DXGI_FORMAT_R10G10B10A2_UNORM } else { format }
}


/// What the planes are drawn with: the heap of their views, the root
/// signature, and a pipeline for each back buffer format, blending or not
/// (`None`: the host refused).
struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    made: Mutex<Vec<(i32, bool, Option<ID3D12PipelineState>)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| match Pass::new(device) {
        Ok(pass) => Some(pass),
        Err(e) => {
            tracing::warn!(error = %e, "present planes: nothing to draw them with, only the first is shown, if it has the window's size");
            None
        }
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: EACH,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: CONSTANTS as u32,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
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
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the description points at the live parameter, range and
        // sampler; the blob's bytes are used before it is dropped; plain
        // heap creation and queries.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                made: Mutex::default(),
            })
        }
    }

    /// The pipeline that draws into a target of `format`, blending over it
    /// (`blend`) or not.
    fn pipeline(&self, device: &ID3D12Device, format: DXGI_FORMAT, blend: bool) -> Option<ID3D12PipelineState> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (format.0, blend)) {
            return pipeline.clone();
        }
        let pipeline = match self.make(device, format, blend) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(error = %e, format = format.0, blend, "present planes: no pipeline to draw one, it is not shown");
                None
            }
        };
        made.push((format.0, blend, pipeline.clone()));
        pipeline
    }

    fn make(&self, device: &ID3D12Device, format: DXGI_FORMAT, blend: bool) -> windows::core::Result<ID3D12PipelineState> {
        use windows::core::s;
        let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1"))?;
        let ps = crate::host::compile(SOURCE, s!("texel"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blending = D3D12_BLEND_DESC::default();
        blending.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: blend.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
        targets[0] = format;
        // SAFETY: the description points at live data through the call.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                BlendState: blending,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: targets,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        }
    }
}

/// Records into `list`, a list of the layer's own, the draw of `plane`
/// over all of `back`: `back` a render target of `size` and `format`,
/// `plane` readable by pixel shaders and viewed as `viewed`; blended over
/// what `back` holds (`blend`) or in place of it. The draw sets the list's
/// descriptor heap, root signature, pipeline, target, viewport, scissor
/// and topology and puts none of them back. False if nothing was drawn.
/// Computes an aspect-preserving viewport inside `buf` (`[buf_w, buf_h]`) for a window
/// client size `win` (`[win_w, win_h]`) so DWM's stretch onto 16:10 (`1920x1200`),
/// 21:9 (`3440x1440`), or 32:9 (`5120x1440`) monitors produces unstretched square pixels
/// with black letterbox/pillarbox bars (Issue #22). Returns `None` when the aspect ratio
/// already matches within 1% (all 16:9 monitors) or when `LARP_STRETCH=1` is set.
fn aspect_viewport_for(buf: [u32; 2], win: [u32; 2]) -> Option<D3D12_VIEWPORT> {
    if buf[0] == 0 || buf[1] == 0 || win[0] == 0 || win[1] == 0 {
        return None;
    }
    let buf_ar = buf[0] as f32 / buf[1] as f32;
    let win_ar = win[0] as f32 / win[1] as f32;
    if (win_ar - buf_ar).abs() / buf_ar < 0.01 {
        return None;
    }
    let (bw, bh) = (buf[0] as f32, buf[1] as f32);
    let (x, y, w, h) = if win_ar < buf_ar {
        // Taller monitor (e.g. 1920x1200 16:10): letterbox top & bottom.
        let h = bh * (win_ar / buf_ar);
        (0.0, (bh - h) * 0.5, bw, h)
    } else {
        // Wider monitor (e.g. 3440x1440 21:9, 5120x1440 32:9): pillarbox left & right.
        let w = bw * (buf_ar / win_ar);
        ((bw - w) * 0.5, 0.0, w, bh)
    };
    Some(D3D12_VIEWPORT {
        TopLeftX: x,
        TopLeftY: y,
        Width: w,
        Height: h,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    })
}

fn stretch() -> bool {
    static STRETCH: OnceLock<bool> = OnceLock::new();
    *STRETCH.get_or_init(|| std::env::var("LARP_STRETCH").is_ok_and(|v| v.trim() == "1"))
}

/// Where a picture of size `buf` shows in a window of client size `client`, as
/// `[left, top, width, height]` shares of it: all of it, or what the bars of
/// [`aspect_viewport`] leave.
pub fn picture_area(client: [u32; 2], buf: (u32, u32)) -> [f32; 4] {
    picture_area_for(client, buf, stretch())
}

fn picture_area_for(client: [u32; 2], buf: (u32, u32), stretch: bool) -> [f32; 4] {
    let (bw, bh) = (buf.0 as f32, buf.1 as f32);
    match (!stretch).then(|| aspect_viewport_for([buf.0, buf.1], client)).flatten() {
        Some(v) => [v.TopLeftX / bw, v.TopLeftY / bh, v.Width / bw, v.Height / bh],
        None => [0.0, 0.0, 1.0, 1.0],
    }
}

/// Where the title's interface shows in that window with a native `output`:
/// the picture and, in it, the centred 16:9 when the title lays its interface
/// out on a 16:9 `stage`.
pub fn interface_area(client: [u32; 2], output: (u32, u32), stage: (u32, u32)) -> [f32; 4] {
    interface_area_for(client, output, stage, stretch())
}

fn interface_area_for(client: [u32; 2], output: (u32, u32), stage: (u32, u32), stretch: bool) -> [f32; 4] {
    let mut area = picture_area_for(client, output, stretch);
    if output.1 == 0 || u64::from(stage.0) * 9 != u64::from(stage.1) * 16 {
        return area;
    }
    // The 16:9 interface's width over the output's: under 1 on ultrawide
    // (bars beside it), over 1 on 16:10 (bars above and below).
    let share = output.1 as f32 * 16.0 / 9.0 / output.0 as f32;
    if share < 1.0 {
        area[0] += area[2] * (1.0 - share) * 0.5;
        area[2] *= share;
    } else if share > 1.0 {
        area[1] += area[3] * (1.0 - 1.0 / share) * 0.5;
        area[3] /= share;
    }
    area
}

pub(crate) fn aspect_viewport(buf: [u32; 2]) -> Option<D3D12_VIEWPORT> {
    if stretch() {
        return None;
    }
    let win = crate::host::shown_client_size()?;
    aspect_viewport_for(buf, win)
}

/// For a 16:9 interface plane (`plane`, its size) blended over a native
/// output of `size`: the output's width over the width of its 16:9 area,
/// the factor the pass's shader maps the plane's u with when it draws over
/// the whole width. Above 1 (21:9, 32:9) the interface stays in the middle
/// and only its opaque black rows, a cinematic's bars, go on to the sides
/// (issue #1266); below 1 (16:10) the plane's sides are cropped, as the
/// widened viewport this replaces did. 0 (the plane over the whole target)
/// for a 16:9 output, a plane that is not 16:9, or an empty size.
fn interface_u_scale(size: [u32; 2], plane: [u64; 2]) -> f32 {
    if size[0] == 0 || size[1] == 0 || plane[1] == 0 || plane[0] * 9 != plane[1] * 16 {
        return 0.0;
    }
    if u64::from(size[0]) * 9 == u64::from(size[1]) * 16 {
        return 0.0;
    }
    size[0] as f32 / (size[1] as f32 * 16.0 / 9.0)
}

/// Whether the interface plane is mapped with [`interface_u_scale`]: a
/// blended (interface) plane, no HUD layout of the user's, and the back
/// buffer at the native output size larp chose (`LARP_RESOLUTION`).
fn maps_interface(blend: bool, hud_layout: bool, native: Option<(u32, u32)>, size: [u32; 2]) -> bool {
    blend && !hud_layout && native == Some((size[0], size[1]))
}

pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    plane: &ID3D12Resource,
    viewed: DXGI_FORMAT,
    blend: bool,
) -> bool {
    record_moved(host, list, back, size, format, plane, viewed, blend, None)
}

/// HDR under frame generation: a generated frame is lifted by
/// the gain copy of the real frame it leads up to, so its highlights are read
/// back along that frame's motion vectors ([`gain_uv`] in the shader).
pub(crate) struct Moved<'a> {
    /// Our copy of the real frame's motion vectors, readable by pixel shaders.
    pub vectors: &'a ID3D12Resource,
    /// Motion vector units to UV, each axis.
    pub scale: [f32; 2],
    /// The part of the vector texture in use.
    pub size: [u32; 2],
    /// How much of the vector a generated frame is short of the real frame:
    /// 1 - its time between the frame before (0) and the real one (1).
    pub back: f32,
}

/// [`record`], for a generated frame: `moved` says how its highlights are found.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_moved(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    plane: &ID3D12Resource,
    viewed: DXGI_FORMAT,
    blend: bool,
    moved: Option<Moved>,
) -> bool {
    let Some(pass) = pass(&host.device) else { return false };
    let Some(pipeline) = pass.pipeline(&host.device, format, blend) else { return false };
    let lifted = hdr();
    let slot = (pass.next.fetch_add(1, Ordering::Relaxed) % (VIEWS / EACH)) * EACH;
    let view = |viewed: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: viewed,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let cpu = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + ((slot + i) * pass.step) as usize };
    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(slot * pass.step) };
    let target = host.rtv(0, Some(back), None);
    // SAFETY: an open list; a slot of our heap; live resources and objects
    // (the pass's own live as long as the process).
    unsafe {
        host.device.CreateShaderResourceView(plane, Some(&view(viewed)), cpu(0));
        crate::shows::wrote(cpu(0), Some(plane), "as a pass's view of a plane");
        // HDR: the gain copy, a null view without one. A copy
        // the final pass has not refreshed lately (it did not run: an
        // ability's screen overlay, a cutscene or a menu has the title draw
        // its picture another way) is no gain either; else its highlights
        // stay where they were, lifted over whatever is drawn there now.
        let gain = if lifted && gain_fresh() {
            held(&GAIN).as_ref().map(|g| g.texture.clone())
        } else {
            None
        };
        host.device.CreateShaderResourceView(gain.as_ref(), Some(&view(DXGI_FORMAT_R10G10B10A2_UNORM)), cpu(1));
        // The motion vectors only where there is a gain to move.
        let moved = moved.filter(|_| gain.is_some() && !blend);
        let vectors = moved.as_ref().map(|m| m.vectors);
        let vectors_viewed = vectors.map_or(DXGI_FORMAT_R16G16_FLOAT, |v| typed(v.GetDesc().Format));
        host.device.CreateShaderResourceView(vectors, Some(&view(vectors_viewed)), cpu(2));
        list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        list.SetGraphicsRootSignature(&pass.root);
        list.SetPipelineState(&pipeline);
        list.SetGraphicsRootDescriptorTable(0, gpu);
        let native = crate::hdr::hdr_active();
        let look = hdr_look();
        let exposure_mul = if blend { 1.0f32 } else { exposure_ev().exp2() };
        let paper_white = if lifted { look.paper } else { crate::hdr::paper_white() };
        let flags: u32 = match (lifted, native, blend) {
            (true, _, false) => 4,
            (true, _, true) => 8,
            (false, true, true) => 2,
            (false, true, false) => 1,
            (false, false, _) => 0,
        };
        let window_viewport = aspect_viewport(size);
        let vp = window_viewport.unwrap_or(D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size[0] as f32,
            Height: size[1] as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        });
        let mut bar_u_scale = 0.0f32;
        if maps_interface(blend, crate::hud_layout::active(), larp_core::NATIVE_OUTPUT.get().copied(), size) {
            let source = plane.GetDesc();
            bar_u_scale = interface_u_scale(size, [source.Width, u64::from(source.Height)]);
        }
        let constants: [u32; CONSTANTS] = [
            exposure_mul.to_bits(),
            paper_white.to_bits(),
            flags,
            bar_u_scale.to_bits(),
            look.peak.to_bits(),
            look.gamma.to_bits(),
            look.ui.to_bits(),
            moved.as_ref().map_or(0.0, |m| m.back.clamp(0.0, 1.0)).to_bits(),
            moved.as_ref().map_or(0.0, |m| m.scale[0]).to_bits(),
            moved.as_ref().map_or(0.0, |m| m.scale[1]).to_bits(),
            moved.as_ref().map_or(0.0, |m| m.size[0] as f32).to_bits(),
            moved.as_ref().map_or(0.0, |m| m.size[1] as f32).to_bits(),
        ];
        list.SetGraphicsRoot32BitConstants(1, constants.len() as u32, constants.as_ptr().cast(), 0);
        if !blend && window_viewport.is_some() {
            list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None);
        }
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.RSSetViewports(&[vp]);
        list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
        list.DrawInstanced(3, 1, 0, 0);
    }
    true
}

/// HDR: the first 16 hex digits of the hash of the title's
/// final picture pass, whose replacement writes the HDR gain's code into its
/// 10-bit target's low bits (shaders/replace/7c649c422f6208e4.pixel.hlsl).
pub(crate) const FINAL_PICTURE: &str = "7c649c422f6208e4";

/// The copy of the final picture pass's target the gain is read from: a
/// later pass turns that target into the 8-bit picture shown (dropping the
/// low bits) and passes after it draw interface elements into the picture.
///
/// Between lists it is always in [`GAIN_REST`]: a list that writes it leaves it
/// there again, so no list depends on the order others were recorded or
/// submitted in. It is made zeroed (a committed resource), which reads as a
/// gain of 1: nothing lifted until the first copy has run.
struct GainCopy {
    texture: ID3D12Resource,
    size: (u64, u32),
}

/// The gain copy's state between lists: read by the planes' pass.
const GAIN_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

static GAIN: Mutex<Option<GainCopy>> = Mutex::new(None);
/// Copies replaced at a change of size, with the title frame then presented
/// ([`PRESENTING`]). A list recorded but not yet submitted may name one, which
/// [`crate::host::retire`] does not see; after [`GAIN_OLD_FRAMES`] presents
/// every such list has been submitted, and the copy is retired.
static GAIN_OLD: Mutex<Vec<(u64, ID3D12Resource)>> = Mutex::new(Vec::new());
/// Presents after which a replaced gain copy is handed to `retire`.
const GAIN_OLD_FRAMES: u64 = 2;

/// Of the replaced copies `old` (each with the frame it was replaced at), those
/// to retire at frame `now`: replaced [`GAIN_OLD_FRAMES`] or more frames ago.
fn gain_to_retire<T>(old: &mut Vec<(u64, T)>, now: u64) -> Vec<T> {
    let (gone, kept): (Vec<_>, Vec<_>) =
        old.drain(..).partition(|(at, _)| now.saturating_sub(*at) >= GAIN_OLD_FRAMES);
    *old = kept;
    gone.into_iter().map(|(_, t)| t).collect()
}

/// The title frame last presented ([`presenting`]), and the one that was
/// current when the gain copy was last refreshed ([`keep_gain`]).
static PRESENTING: AtomicU64 = AtomicU64::new(0);
static GAIN_KEPT_AT: AtomicU64 = AtomicU64::new(0);
/// How many title frames the gain copy may lag its present by: the title
/// records a frame's final pass up to a frame or two ahead of presenting it.
const GAIN_FRESH_FRAMES: u64 = 3;

/// Says the title's frame `frame` is being presented (`Host::present`).
pub(crate) fn presenting(frame: u64) {
    PRESENTING.store(frame, Ordering::Relaxed);
}

/// Whether the gain copy was refreshed in the last few frames; says once
/// each time it goes stale.
fn gain_fresh() -> bool {
    static STALE: AtomicBool = AtomicBool::new(false);
    let now = PRESENTING.load(Ordering::Relaxed);
    let fresh = now.saturating_sub(GAIN_KEPT_AT.load(Ordering::Relaxed)) <= GAIN_FRESH_FRAMES;
    if STALE.swap(!fresh, Ordering::Relaxed) == fresh {
        if fresh {
            tracing::debug!(frame = now, "HDR: the final picture pass runs again; highlights lifted again");
        } else {
            tracing::debug!(frame = now, "HDR: the final picture pass did not run lately; no highlight lift until it does");
        }
    }
    fresh
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `stages` are those of the title's final picture pass
/// ([`FINAL_PICTURE`]): `HostPipeline::final_picture`, worked out once when the
/// pipeline is made.
pub(crate) fn is_final_picture(stages: &[crate::pipeline::host::Stage]) -> bool {
    stages.iter().any(|s| s.shader.hash.as_str() == FINAL_PICTURE)
}

/// Records on `list`, right after the final picture pass drew into
/// `target` (bound, so in the render target layout), a copy of it into the
/// gain copy, left in [`GAIN_REST`] for the planes' pass.
pub(crate) fn keep_gain(list: &ID3D12GraphicsCommandList, target: &ID3D12Resource) {
    // SAFETY: a live resource.
    let d = unsafe { target.GetDesc() };
    if !(23..=25).contains(&d.Format.0) || d.SampleDesc.Count != 1 || d.DepthOrArraySize != 1 || d.MipLevels != 1 {
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            tracing::warn!(format = d.Format.0, "HDR: the final picture pass's target is not 10-bit RGB; no gain copy");
        }
        return;
    }
    let Some(host) = crate::host::host() else { return };
    let mut gain = held(&GAIN);
    if gain.as_ref().is_none_or(|g| g.size != (d.Width, d.Height)) {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: d.Width,
            Height: d.Height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R10G10B10A2_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a texture of ours.
        let ok = unsafe {
            host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, GAIN_REST, None, &mut made)
        };
        let Some(texture) = ok.ok().and(made) else {
            tracing::warn!(width = d.Width, height = d.Height, "HDR: the gain copy could not be made");
            return;
        };
        if let Some(old) = gain.take() {
            held(&GAIN_OLD).push((PRESENTING.load(Ordering::Relaxed), old.texture));
        }
        tracing::info!(width = d.Width, height = d.Height, "HDR: gain copy made");
        *gain = Some(GainCopy { texture, size: (d.Width, d.Height) });
    }
    {
        // Lock order: GAIN, then GAIN_OLD.
        let mut old = held(&GAIN_OLD);
        if !old.is_empty() {
            for texture in gain_to_retire(&mut old, PRESENTING.load(Ordering::Relaxed)) {
                crate::host::retire(texture);
            }
        }
    }
    let Some(g) = gain.as_ref() else { return };
    let Some([read, back]) = crate::barriers::read_first(target, 0x4, false) else { return };
    // SAFETY: an open list; live resources; our texture in GAIN_REST, where
    // every list leaves it.
    unsafe {
        list.ResourceBarrier(&[crate::host::transition(&g.texture, GAIN_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
        crate::barriers::record_textures(list, &[read]);
        list.CopyResource(&g.texture, target);
        crate::barriers::record_textures(list, &[back]);
        list.ResourceBarrier(&[crate::host::transition(&g.texture, D3D12_RESOURCE_STATE_COPY_DEST, GAIN_REST)]);
    }
    GAIN_KEPT_AT.store(PRESENTING.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// HDR10 window: an SDR colour (linear, 0 to 1, Rec. 709) at
/// the interface's brightness, as HDR10's PQ code values (0 to 1, Rec. 2020).
/// For the layer's panel, which is drawn on the CPU.
pub(crate) fn hdr10_of_sdr(rgb: [f32; 3]) -> [f32; 3] {
    const TO_2020: [[f32; 3]; 3] =
        [[0.627_404, 0.329_282, 0.043_313_6], [0.069_097, 0.919_54, 0.011_361_2], [0.016_391_6, 0.088_013_2, 0.895_595]];
    let nits = hdr_look().ui;
    TO_2020.map(|row| {
        let n = (row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2]).max(0.0) * nits;
        let y = (n / 10000.0).powf(0.159_301_76);
        ((0.835_937_5 + 18.851_563 * y) / (1.0 + 18.6875 * y)).powf(78.84375)
    })
}

/// A view format for a texture of `format`: a typeless one read as floats
/// (the title's motion vectors are 16- or 32-bit float pairs).
fn typed(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32G32B32A32_TYPELESS => DXGI_FORMAT_R32G32B32A32_FLOAT,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The root constants the pass sets are the shader's `cbuffer Params`,
    /// dword for dword: a field added on one side only, or one HLSL's packing
    /// moves (a vector may not cross a 16-byte row, so it starts the next),
    /// would read another's value or one never set.
    #[test]
    fn the_root_constants_are_the_shaders_params() {
        let params = SOURCE.split("cbuffer Params : register(b0) {").nth(1).and_then(|r| r.split("};").next());
        let params = params.expect("the shader's cbuffer Params");
        let mut names = Vec::new();
        let mut at = 0usize;
        for line in params.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")) {
            let (ty, name) = line.split_once(' ').expect("a field: type and name");
            let dwords = match ty {
                "float" | "uint" => 1,
                "float2" | "uint2" => 2,
                "float3" | "uint3" => 3,
                "float4" | "uint4" => 4,
                _ => panic!("{line:?}: a type this test does not lay out"),
            };
            // HLSL's packing: a field that would cross a 16-byte row starts the next.
            let packed = if at % 4 + dwords > 4 { at.next_multiple_of(4) } else { at };
            assert_eq!(packed, at, "{name} is padded to dword {packed}, past root constant {at}");
            at += dwords;
            names.push(name.trim_end_matches(';'));
        }
        assert_eq!(at, CONSTANTS, "{names:?}");
        // The interface's crop keeps its slot ahead of the HDR values.
        assert_eq!(names[3], "bar_u_scale");
    }

    /// A replaced gain copy waits [`GAIN_OLD_FRAMES`] presents, so a list
    /// recorded but not yet submitted that names it has been submitted, and
    /// is then retired, not kept to the end.
    #[test]
    fn a_replaced_gain_copy_is_retired_after_its_frames() {
        let mut old = vec![(10, "a"), (11, "b"), (12, "c")];
        assert_eq!(gain_to_retire(&mut old, 12), vec!["a"]);
        assert_eq!(old, vec![(11, "b"), (12, "c")]);
        assert_eq!(gain_to_retire(&mut old, 14), vec!["b", "c"]);
        assert!(old.is_empty());
        // A frame counter behind the replacement (none presented since) waits.
        let mut old = vec![(5, "d")];
        assert!(gain_to_retire(&mut old, 0).is_empty());
        assert_eq!(old.len(), 1);
    }

    fn near(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    #[test]
    fn the_interface_area_of_a_native_output() {
        let centred = (3840, 2160);
        // 32:9 and 21:9, a 16:9 stage: the middle 2560 of 5120 and of 3440.
        assert!(near(interface_area_for([5120, 1440], (5120, 1440), centred, false), [0.25, 0.0, 0.5, 1.0]));
        assert!(near(
            interface_area_for([3440, 1440], (3440, 1440), centred, false),
            [440.0 / 3440.0, 0.0, 2560.0 / 3440.0, 1.0]
        ));
        // Screen edges: the stage has the output's aspect.
        assert!(near(interface_area_for([5120, 1440], (5120, 1440), (7680, 2160), false), [0.0, 0.0, 1.0, 1.0]));
        assert!(near(interface_area_for([3440, 1440], (3440, 1440), (5160, 2160), false), [0.0, 0.0, 1.0, 1.0]));
        // 16:10: bars above and below.
        assert!(near(interface_area_for([1920, 1200], (1920, 1200), centred, false), [0.0, 0.05, 1.0, 0.9]));
        // 16:9 is the whole window.
        assert!(near(interface_area_for([2560, 1440], (2560, 1440), centred, false), [0.0, 0.0, 1.0, 1.0]));
        // A 21:9 picture with bars in a 32:9 window.
        assert!(near(interface_area_for([5120, 1440], (3440, 1440), centred, false), [0.25, 0.0, 0.5, 1.0]));
    }

    #[test]
    fn the_picture_area_leaves_out_the_bars() {
        let buf = (3840, 2160);
        assert!(near(picture_area_for([5120, 1440], buf, false), [0.25, 0.0, 0.5, 1.0]));
        assert!(near(picture_area_for([1920, 1200], buf, false), [0.0, 0.05, 1.0, 0.9]));
        assert!(near(picture_area_for([5120, 1440], buf, true), [0.0, 0.0, 1.0, 1.0]));
    }

    #[test]
    fn interface_u_scale_widens_only_past_16_9() {
        // 32:9 and 21:9 native outputs: the 16:9 plane is the middle part.
        assert_eq!(interface_u_scale([5120, 1440], [3840, 2160]), 2.0);
        assert!((interface_u_scale([3440, 1440], [3840, 2160]) - 3440.0 / 2560.0).abs() < 1e-6);
        // 16:9 outputs keep the plane over the whole target.
        assert_eq!(interface_u_scale([3840, 2160], [3840, 2160]), 0.0);
        assert_eq!(interface_u_scale([2560, 1440], [3840, 2160]), 0.0);
        // A 16:10 output crops the plane's sides, as the widened viewport did.
        assert!((interface_u_scale([1920, 1200], [3840, 2160]) - 0.9).abs() < 1e-6);
        assert!((interface_u_scale([2560, 1600], [3840, 2160]) - 0.9).abs() < 1e-6);
        // A plane that is not 16:9, or an empty size, is left alone.
        assert_eq!(interface_u_scale([5120, 1440], [5120, 1440]), 0.0);
        assert_eq!(interface_u_scale([5120, 1440], [0, 0]), 0.0);
        assert_eq!(interface_u_scale([0, 0], [3840, 2160]), 0.0);
    }

    #[test]
    fn maps_interface_only_for_the_blended_plane_at_the_native_output() {
        let native = Some((5120, 1440));
        assert!(maps_interface(true, false, native, [5120, 1440]));
        // the scene plane, a HUD layout of the user's, no native output, or
        // a back buffer of another size (a resize in flight) is left alone
        assert!(!maps_interface(false, false, native, [5120, 1440]));
        assert!(!maps_interface(true, true, native, [5120, 1440]));
        assert!(!maps_interface(true, false, None, [5120, 1440]));
        assert!(!maps_interface(true, false, native, [3440, 1440]));
    }

    #[test]
    fn aspect_viewport_matches_16_9_and_letterboxes_16_10_and_21_9() {
        assert!(aspect_viewport_for([3840, 2160], [1920, 1080]).is_none());
        assert!(aspect_viewport_for([3840, 2160], [2560, 1440]).is_none());
        // 1920x1200 (16:10): letterboxed vertically so displayed image is 1920x1080
        let vp = aspect_viewport_for([3840, 2160], [1920, 1200]).unwrap();
        assert_eq!(vp.TopLeftX, 0.0);
        assert!((vp.Height - 1944.0).abs() < 0.5);
        assert!((vp.TopLeftY - 108.0).abs() < 0.5);
        // 3440x1440 (21:9): pillarboxed horizontally so displayed image is 2560x1440
        let uw = aspect_viewport_for([3840, 2160], [3440, 1440]).unwrap();
        assert_eq!(uw.TopLeftY, 0.0);
        assert!((uw.Width - 2857.67).abs() < 1.0);
    }

    #[test]
    fn aspect_viewport_fills_a_native_32_10_window() {
        assert!(aspect_viewport_for([3840, 1200], [3840, 1200]).is_none());
    }
}
