use super::*;

/// Both dispatch paths of `crate::draw` record the window visibility wait after a dispatch of
/// CS_DistanceWindowEmissivesCulling: a stand-in compute pipeline carrying its hash goes
/// through `State::dispatch` and `State::execute_indirect` on a real host list. (Run on a
/// D3D12 device with diagnostics.)
#[test]
#[ignore = "requires D3D12 with enhanced barriers; diagnostics feature"]
fn window_visibility_dispatch_records_its_wait() {
    use crate::barriers::stats::{SITE_WINDOW_VISIBILITY, count};
    use crate::pipeline::host::{Plan, Stage};
    use windows::Win32::Graphics::Direct3D12::*;
    const CS: &str = "RWByteAddressBuffer o : register(u0); [numthreads(64, 1, 1)] void main(uint3 i : SV_DispatchThreadID) {}";

    let host = crate::host::host().expect("a D3D12 host");
    let root = crate::host::root_signature_from_params(&host.device, &[]).unwrap();
    let dxbc = crate::host::compile(CS, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxbc.as_ptr().cast(), BytecodeLength: dxbc.len() },
        ..Default::default()
    };
    // SAFETY: the root signature and code stay live through the call.
    let pso: ID3D12PipelineState = unsafe { host.device.CreateComputePipelineState(&desc) }.unwrap();
    drop(std::mem::ManuallyDrop::into_inner(desc.pRootSignature));

    // The title's program, as far as the dispatch paths look: its hash and a translation
    // that binds nothing.
    let translated = super::super::Translated {
        host: larp_shader::emit::HostShader {
            stage: larp_shader::HwStage::Cs,
            dxil: dxbc.clone(),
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
        stores: true,
        stores_by_address: false,
        stores_images: false,
        threads: Some([64, 1, 1]),
        depth_first: false,
        diag: None,
        replaced: false,
    };
    let shader = Arc::new(Shader {
        stage: "compute",
        hash: "a1f6cdf8874960a9".to_owned(),
        blake3: [0; 32],
        container: Arc::from(&[][..]),
        translated: OnceLock::from(Some(translated)),
        quad: OnceLock::new(),
        unreplaced: OnceLock::new(),
        unreplaced_quad: OnceLock::new(),
    });
    let made = HostPipeline {
        compute: true,
        mesh: false,
        pso,
        root,
        stages: vec![Stage {
            shader: shader.clone(),
            user_data: None,
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            walks_listed: false,
            heap_structures: false,
            quad: false,
            fallback: false,
            plan: Plan {
                lists: false,
                memory: false,
                structures: false,
                biased: [0; 4],
                structure_user: [None; larp_shader::emit::sites::RTAS_VIEWS as usize],
                table_used: Vec::new(),
                tables: Vec::new(),
            },
        }],
        slots: 0,
        inputs: Vec::new(),
        rects: false,
        name: "stand-in CS_DistanceWindowEmissivesCulling".to_owned(),
        state: String::new(),
        samples: 1,
        sample_mask: u32::MAX,
        quad_stage: false,
        card_name: OnceLock::new(),
    };
    let pending = Pending::new(vec![shader.clone()], None);
    assert!(pending.made.set(Some(made)).is_ok());
    let title = Box::into_raw(Box::new(super::super::Pipeline {
        object: crate::object::Object::new(&super::super::FUNCTIONS),
        packet: [0; 8],
        shaders: vec![shader],
        bound: AtomicBool::new(false),
        host: Arc::new(pending),
        quad: OnceLock::new(),
        builder: false,
    }));

    let list = host.new_list().unwrap();
    let mut state = Box::<crate::draw::State>::default();
    state.set_pipeline(title.cast());
    let before = count(SITE_WINDOW_VISIBILITY);
    state.dispatch(&list, 1, 1, 1, false);
    assert_eq!(count(SITE_WINDOW_VISIBILITY), before + 1, "direct dispatch: no window visibility wait");

    // The indirect path: one dispatch record (1, 1, 1) in a title buffer, set up as
    // `copyback/readbacks/tests.rs` makes its guest buffer.
    const SIZE: usize = 64 * 1024;
    let guest: &'static mut [u32] = Box::leak(vec![0u32; SIZE / 4].into_boxed_slice());
    guest[..3].copy_from_slice(&[1, 1, 1]);
    let address = guest.as_ptr() as usize;
    crate::regions::reserved(address, SIZE, 0x2000, 0x183, 0x22004, false);
    crate::wcheap::creating(0x80, 0x10, true, false);
    crate::shadow::register(1, address as u64, SIZE as u64);
    crate::wcheap::create_ended(true);
    let before = count(SITE_WINDOW_VISIBILITY);
    assert!(
        state.execute_indirect(&list, (2, 12, 1), address as u64, None) == crate::draw::Prepare::Ready,
        "indirect dispatch: not executed"
    );
    assert_eq!(count(SITE_WINDOW_VISIBILITY), before + 1, "indirect dispatch: no window visibility wait");
    list.close();
    list.release();
    crate::wcheap::released(address, 2);
}
