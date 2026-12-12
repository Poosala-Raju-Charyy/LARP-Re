//! Malformed shader containers and guest code are refused with errors, not
//! panics or silent acceptance.
//!
//! Each case mutates one field of a minimal valid seed (a DXBC container, a
//! DXIL part, an XDAT/XBCH/FSSM native blob, or a GFX10 instruction stream)
//! and pins the exact `ShaderError` the parser or decoder is written to
//! return (`dxbc.rs`, `dxil.rs`, `native.rs`, `gfx10/mod.rs`, `ir.rs`).
//! Valid controls sit beside the refusals so a check loosened or tightened
//! both ways fails a test.
//!
//! The scalar-destination codes from 128 up are covered in
//! `tests/scalar_codes.rs` and deliberately not repeated here.

use larp_shader::ShaderError;
use larp_shader::dxbc::Container;
use larp_shader::dxil::DxilProgram;
use larp_shader::gfx10;
use larp_shader::ir;
use larp_shader::native_programs;

const S_ENDPGM: u32 = 0xBF81_0000;
const V_ADD_F32: u32 = 0x0600_0200;

fn w32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn w64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn isa(offset: usize, reason: &'static str) -> ShaderError {
    ShaderError::Isa { offset, reason }
}

fn malformed(reason: &'static str) -> ShaderError {
    ShaderError::Malformed(reason)
}

/// A DXBC container with one part, either well-formed or with one header
/// field replaced (`total`, `count`, the part offset, or the part size).
fn container(
    part: &[u8],
    total: Option<u32>,
    count: u32,
    part_offset: u32,
    part_size: Option<u32>,
) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x2C + part.len()];
    bytes[0..4].copy_from_slice(b"DXBC");
    let size = bytes.len() as u32;
    w32(&mut bytes, 0x18, total.unwrap_or(size));
    w32(&mut bytes, 0x1C, count);
    w32(&mut bytes, 0x20, part_offset);
    bytes[0x24..0x28].copy_from_slice(b"DXIL");
    w32(&mut bytes, 0x28, part_size.unwrap_or(part.len() as u32));
    bytes[0x2C..].copy_from_slice(part);
    bytes
}

/// The 28-byte DXIL part of `container`'s seed: SM 6.6 compute, bitcode of
/// just the LLVM magic at the standard offset 16 from the second magic.
fn dxil_part() -> Vec<u8> {
    let mut part = vec![0u8; 28];
    w32(&mut part, 0, (5 << 16) | (6 << 4) | 6);
    w32(&mut part, 4, 7);
    part[8..12].copy_from_slice(b"DXIL");
    w32(&mut part, 12, 0x106);
    w32(&mut part, 16, 16);
    w32(&mut part, 20, 4);
    part[24..28].copy_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);
    part
}

/// An XBCH blob zlib-wrapping `raw`, declaring `unpacked` inflated bytes.
fn xbch(raw: &[u8], unpacked: u64) -> Vec<u8> {
    let mut blob = b"XBCH".to_vec();
    blob.extend(3u32.to_le_bytes());
    let zlib = zlib_stored(raw);
    blob.extend((zlib.len() as u64).to_le_bytes());
    blob.extend(unpacked.to_le_bytes());
    blob.extend_from_slice(&zlib);
    blob
}

/// A zlib stream (RFC 1950) holding `raw` in one stored DEFLATE block
/// (RFC 1951 §3.2.4), so the fixture needs no compression crate: `78 01`
/// header, final stored block with `LEN`/`NLEN`, then the big-endian Adler-32.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    assert!(
        raw.len() <= u16::MAX as usize,
        "one stored block holds at most 64 KiB"
    );
    let len = raw.len() as u16;
    let mut out = vec![0x78, 0x01, 0x01];
    out.extend(len.to_le_bytes());
    out.extend((!len).to_le_bytes());
    out.extend_from_slice(raw);
    out.extend(adler32(raw).to_be_bytes());
    out
}

/// The Adler-32 checksum zlib trailers carry (RFC 1950 §8).
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// A DXIL part slice whose `XDAT` table (at 0x18, where `native_programs`
/// reads it) has one entry naming `blob` at 0x30.
fn native_part(blob: &[u8], count: u32, kind: u32, entry_offset: u32, entry_size: u32) -> Vec<u8> {
    let mut part = vec![0u8; 0x30 + blob.len()];
    part[0x18..0x1C].copy_from_slice(b"XDAT");
    w32(&mut part, 0x1C, count);
    w32(&mut part, 0x24, kind);
    w32(&mut part, 0x28, entry_offset);
    w32(&mut part, 0x2C, entry_size);
    part[0x30..].copy_from_slice(blob);
    part
}

/// An FSSM blob (already inflated) whose payload holds one stage record at
/// 0x68 for the slot at payload offset `stage_slot` (PS 0x30, CS 0x60),
/// with `code` after a root-layout entry. `mutate` patches the payload and
/// the record offset before the code is appended.
fn fssm(stage_slot: usize, code: &[u32], mutate: impl FnOnce(&mut Vec<u8>, usize)) -> Vec<u8> {
    const RECORD: usize = 0x68;
    const STAGE_DATA: usize = RECORD + 0x54;
    const ROOT_LAYOUT: usize = STAGE_DATA + 0x200;
    const CODE: usize = ROOT_LAYOUT + 20;
    let mut payload = vec![0u8; CODE];
    w64(&mut payload, 0, 6);
    for slot in [0x08usize, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48, 0x60] {
        w64(&mut payload, slot, 0xDEAD_BEEF_DEAD_BEEF);
    }
    w64(&mut payload, stage_slot, RECORD as u64);
    w64(&mut payload, RECORD, CODE as u64);
    w64(&mut payload, RECORD + 8, (code.len() * 4) as u64);
    w32(&mut payload, RECORD + 0x14, 1 << 5); // wave32
    w64(&mut payload, RECORD + 0x28, ROOT_LAYOUT as u64);
    w32(&mut payload, RECORD + 0x38, 1);
    w32(&mut payload, RECORD + 0x50, 16); // VGPRs
    w32(&mut payload, ROOT_LAYOUT + 8, 4); // s[0:3]
    mutate(&mut payload, RECORD);
    payload.extend(code.iter().flat_map(|w| w.to_le_bytes()));
    let mut blob = b"FSSM".to_vec();
    blob.extend(0x101u32.to_le_bytes());
    blob.extend((payload.len() as u64).to_le_bytes());
    blob.extend_from_slice(&payload);
    blob
}

/// The seed FSSM for the native and end-to-end tests: one wave32 compute
/// program of `code`, compressed into an XBCH blob in a one-entry XDAT part.
fn native_seed(code: &[u32]) -> Vec<u8> {
    let fssm = fssm(0x60, code, |_, _| {});
    let blob = xbch(&fssm, fssm.len() as u64);
    native_part(&blob, 1, 0x0d, 0x30, blob.len() as u32)
}

/// The far-jump sequence compilers emit past a branch's reach:
/// `s_getpc_b64 s[2:3]`, `s_add_u32 s2, s2, delta`, `s_setpc_b64 s[2:3]`,
/// then blocks the walk reaches only through the jump (target = 4 + delta).
fn far_jump(delta: i32) -> Vec<u8> {
    let getpc = 0xBE80_0000 | (2 << 16) | (0x1F << 8);
    let add = 0x8000_0000 | (2 << 16) | (0xFF << 8) | 2;
    let setpc = 0xBE80_0000 | (0x20 << 8) | 2;
    words(&[getpc, add, delta as u32, setpc, V_ADD_F32, S_ENDPGM])
}

#[test]
fn container_rejects_malformed_headers() {
    let part = dxil_part();
    let valid = container(&part, None, 1, 0x24, None);
    let parsed = Container::parse(&valid).expect("valid seed");
    assert_eq!(parsed.parts.len(), 1);
    assert_eq!(parsed.size, valid.len());

    let mut short = b"DXBC".to_vec();
    short.resize(31, 0);
    let mut bad_magic = valid.clone();
    bad_magic[3] = b'X';
    let cases: Vec<(&[u8], ShaderError)> = vec![
        (&[], ShaderError::NotDxbc),
        (&short, ShaderError::NotDxbc),
        (&bad_magic, ShaderError::NotDxbc),
    ];
    for (bytes, expected) in cases {
        assert_eq!(Container::parse(bytes).err(), Some(expected));
    }

    let built: Vec<(Vec<u8>, ShaderError)> = vec![
        (
            container(&part, Some(10_000), 1, 0x24, None),
            malformed("container size disagrees with data"),
        ),
        (
            container(&part, Some(16), 1, 0x24, None),
            malformed("container size disagrees with data"),
        ),
        (
            container(&part, None, 257, 0x24, None),
            malformed("implausible part count"),
        ),
        (
            container(&part, Some(0x20), 1, 0x24, None),
            malformed("truncated"),
        ),
        (
            container(&part, None, 1, 0xFFFF_FFF0, None),
            malformed("part header out of bounds"),
        ),
        (
            container(&part, None, 1, 0x24, Some(0xFFFF_FFF0)),
            malformed("part data out of bounds"),
        ),
    ];
    for (bytes, expected) in built {
        assert_eq!(Container::parse(&bytes).err(), Some(expected));
    }

    // The largest accepted count still refuses a part table that runs off
    // the end of the container.
    let mut many = vec![0u8; 0x20 + 4 * 256];
    many[0..4].copy_from_slice(b"DXBC");
    let size = many.len() as u32;
    w32(&mut many, 0x18, size);
    w32(&mut many, 0x1C, 256);
    for i in 0..256 {
        w32(&mut many, 0x20 + 4 * i, size);
    }
    assert_eq!(
        Container::parse(&many).err(),
        Some(malformed("part header out of bounds"))
    );
}

#[test]
fn dxil_part_rejects_malformed_headers() {
    use larp_shader::ShaderKind;
    let valid = dxil_part();
    let parsed = DxilProgram::parse(&valid).expect("valid seed");
    assert_eq!(parsed.kind, ShaderKind::Compute);

    let mut unknown_kind = valid.clone();
    w32(&mut unknown_kind, 0, (99 << 16) | (6 << 4) | 6);
    assert_eq!(
        DxilProgram::parse(&unknown_kind).map(|p| p.kind),
        Ok(ShaderKind::Unknown(99))
    );

    let mutated = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut part = valid.clone();
        f(&mut part);
        part
    };
    let cases: Vec<(Vec<u8>, ShaderError)> = vec![
        (vec![], malformed("truncated")),
        (
            mutated(&|p| w32(p, 4, 0)),
            malformed("program size disagrees with part size"),
        ),
        (
            mutated(&|p| w32(p, 4, 0xFFFF_FFFF)),
            malformed("program size disagrees with part size"),
        ),
        (mutated(&|p| p[8] = b'X'), malformed("missing DXIL magic")),
        (
            mutated(&|p| w32(p, 16, 0xFFFF_FFF0)),
            malformed("bitcode out of bounds"),
        ),
        (
            mutated(&|p| w32(p, 20, 0xFFFF_FFF0)),
            malformed("bitcode out of bounds"),
        ),
        (
            mutated(&|p| p[24] = 0),
            malformed("bitcode lacks LLVM magic"),
        ),
        (
            mutated(&|p| {
                w32(p, 16, 4);
                p[12..16].copy_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);
            }),
            malformed("bitcode offset too small"),
        ),
    ];
    for (part, expected) in cases {
        assert_eq!(DxilProgram::parse(&part).err(), Some(expected));
    }
}

#[test]
fn native_part_rejects_malformed_blobs() {
    use larp_shader::HwStage;
    let seed = fssm(0x60, &[S_ENDPGM], |_, _| {});
    let blob = xbch(&seed, seed.len() as u64);

    // The PC layout and a skipped entry carry no native program.
    assert_eq!(native_programs(&[]), Ok(vec![]));
    assert_eq!(
        native_programs(&native_part(&blob, 1, 0x07, 0x30, blob.len() as u32)),
        Ok(vec![])
    );
    let programs = native_programs(&native_seed(&[S_ENDPGM])).expect("valid seed");
    assert_eq!(programs.len(), 1);
    assert_eq!(programs[0].stage, HwStage::Cs);

    let wrapped = |raw: &[u8]| {
        let blob = xbch(raw, raw.len() as u64);
        native_part(&blob, 1, 0x0d, 0x30, blob.len() as u32)
    };
    let cases: Vec<(Vec<u8>, ShaderError)> = vec![
        (
            native_part(&blob, 65, 0x0d, 0x30, blob.len() as u32),
            malformed("implausible XDAT entry count"),
        ),
        (
            native_part(&blob, 1, 0x0d, 0xFFFF_FFF0, 16),
            malformed("XDAT entry out of bounds"),
        ),
        (
            {
                let mut b = blob.clone();
                b[0] = b'Z';
                native_part(&b, 1, 0x0d, 0x30, b.len() as u32)
            },
            malformed("native blob lacks XBCH magic"),
        ),
        (
            {
                let mut b = blob.clone();
                w32(&mut b, 4, 99);
                native_part(&b, 1, 0x0d, 0x30, b.len() as u32)
            },
            malformed("unknown XBCH version"),
        ),
        (
            {
                let mut b = blob.clone();
                w64(&mut b, 16, (16 << 20) + 1);
                native_part(&b, 1, 0x0d, 0x30, b.len() as u32)
            },
            malformed("implausible XBCH unpacked size"),
        ),
        (
            {
                let mut b = blob.clone();
                w64(&mut b, 8, 0xFFFF_FFFF_FFFF_FFFF);
                native_part(&b, 1, 0x0d, 0x30, b.len() as u32)
            },
            malformed("XBCH stream out of bounds"),
        ),
        (
            {
                let b = xbch(&seed, 16);
                native_part(&b, 1, 0x0d, 0x30, b.len() as u32)
            },
            malformed("XBCH stream does not inflate to its stated size"),
        ),
        (
            {
                let mut f = seed.clone();
                f[0] = b'X';
                wrapped(&f)
            },
            malformed("native blob lacks FSSM magic"),
        ),
        (
            {
                let mut f = seed.clone();
                w32(&mut f, 4, 99);
                wrapped(&f)
            },
            malformed("unknown FSSM version"),
        ),
        (
            {
                let mut f = seed.clone();
                w64(&mut f, 8, 12345);
                wrapped(&f)
            },
            malformed("FSSM payload size disagrees"),
        ),
        (
            {
                let f = fssm(0x60, &[S_ENDPGM], |p, _| w64(p, 0, 7));
                wrapped(&f)
            },
            malformed("unexpected FSSM slot count"),
        ),
        (
            {
                let f = fssm(0x60, &[S_ENDPGM], |p, record| w32(p, record + 0x50, 257));
                wrapped(&f)
            },
            malformed("implausible VGPR count"),
        ),
        (
            {
                let f = fssm(0x60, &[S_ENDPGM], |p, record| {
                    w64(p, record, 0xFFFF_FFFF_FFFF_FFFF)
                });
                wrapped(&f)
            },
            malformed("native code out of bounds"),
        ),
        (
            {
                let f = fssm(0x60, &[S_ENDPGM], |p, record| {
                    w32(p, record + 0x38, 0xFFFF_FFFF)
                });
                wrapped(&f)
            },
            malformed("FSSM root table out of bounds"),
        ),
        (
            {
                let f = fssm(0x30, &[S_ENDPGM], |p, record| {
                    w32(p, record + 0x54 + 0x124, 33)
                });
                wrapped(&f)
            },
            malformed("implausible semantic count"),
        ),
        (
            {
                let f = fssm(0x30, &[S_ENDPGM], |p, record| {
                    w32(p, record + 0x54 + 0x148, 11)
                });
                wrapped(&f)
            },
            malformed("implausible export patch size"),
        ),
        (
            {
                let f = fssm(0x30, &[S_ENDPGM], |p, record| {
                    w32(p, record + 0x54 + 0x148, 1);
                    w32(p, record + 0x54 + 0x14C, 100);
                });
                wrapped(&f)
            },
            malformed("export patch outside the code"),
        ),
    ];
    for (part, expected) in cases {
        assert_eq!(native_programs(&part), Err(expected));
    }
}

#[test]
fn decode_rejects_truncated_and_out_of_bounds_code() {
    let runs_past = |offset| isa(offset, "instruction runs past the end of the code");

    // Valid controls: the literal forms decode with their extra dwords, and
    // an MIMG's extra address dwords count into its length.
    let list = gfx10::decode(&words(&[V_ADD_F32, S_ENDPGM])).expect("valid seed");
    assert_eq!(
        list.iter().map(|i| i.offset).collect::<Vec<_>>(),
        vec![0, 4]
    );
    let list =
        gfx10::decode(&words(&[V_ADD_F32 | 0xFF, 0xDEAD_BEEF, S_ENDPGM])).expect("literal present");
    assert_eq!(list[0].words.len(), 2);
    let vop3_first = 0xD400_0000 | (0x344 << 16);
    let list =
        gfx10::decode(&words(&[vop3_first, 0xFF, 0x1234_5678, S_ENDPGM])).expect("literal present");
    assert_eq!(list[0].words.len(), 3);
    let list = gfx10::decode(&words(&[(0x3C << 26) | (3 << 1), 0, 0, 0, 0, S_ENDPGM]))
        .expect("extra dwords present");
    assert_eq!(list[0].words.len(), 5);

    let cases: Vec<(Vec<u8>, ShaderError)> = vec![
        (vec![], runs_past(0)),
        (vec![0, 1, 2], isa(3, "code size is not a multiple of 4")),
        (words(&[V_ADD_F32]), runs_past(4)),
        (words(&[vop3_first]), runs_past(0)),
        (words(&[0x36 << 26]), runs_past(0)), // DS without its second dword
        (words(&[0x38 << 26]), runs_past(0)), // MUBUF without its second dword
        (words(&[(0x3C << 26) | (3 << 1), 0, 0]), runs_past(0)), // MIMG short of its extra dwords
        (words(&[V_ADD_F32 | 0xFF]), runs_past(0)), // VOP2 literal source, no literal
        (words(&[vop3_first, 0xFF]), runs_past(0)), // VOP3 literal source, no literal
        (words(&[0x34 << 26]), isa(0, "unknown encoding")),
        (
            words(&[(0x37 << 26) | (3 << 14)]),
            isa(0, "reserved FLAT segment"),
        ),
        (
            words(&[0xBF82_0064, S_ENDPGM]),
            isa(0, "branch target outside the code"),
        ), // s_branch +100
        (
            words(&[0xBF82_0001, S_ENDPGM]),
            isa(0, "branch target outside the code"),
        ), // s_branch onto the end
        (
            words(&[0xBF85_FF9C, S_ENDPGM]),
            isa(0, "branch target outside the code"),
        ), // s_cbranch_scc1 -100
    ];
    for (code, expected) in cases {
        assert_eq!(gfx10::decode(&code), Err(expected));
    }

    // A branch onto an aligned address inside an instruction is refused, as
    // is a far jump onto one (delta 4 lands on the s_add's literal dword).
    let inside_aligned = gfx10::decode(&words(&[
        0xBF84_0001,
        0x8000_0000 | (2 << 16) | (0xFF << 8) | 2,
        S_ENDPGM,
        S_ENDPGM,
    ]));
    assert_eq!(
        inside_aligned,
        Err(isa(8, "a branch lands inside an instruction"))
    );
    assert_eq!(
        gfx10::decode(&far_jump(4)),
        Err(isa(8, "a branch lands inside an instruction"))
    );
    let list = gfx10::decode(&far_jump(16)).expect("aligned far jump");
    assert_eq!(
        list.iter().map(|i| i.offset).collect::<Vec<_>>(),
        vec![0, 4, 12, 20]
    );
}

#[test]
fn ir_rejects_unknown_opcode_and_vector_range() {
    // VOP2 opcode 0x000 has no name in the decoder tables.
    let unknown = (1 << 9) | 256;
    assert_eq!(
        ir::build(&words(&[unknown, S_ENDPGM]), false, 16),
        Err(ShaderError::Unsupported {
            offset: 0,
            what: "unknown opcode"
        })
    );
    // A 64-bit VALU destination at v255 runs past the 256 VGPRs.
    let add_f64 = [0xD400_0000 | (0x164 << 16) | 255, (257 << 9) | 256];
    assert_eq!(
        ir::build(&words(&[add_f64[0], add_f64[1], S_ENDPGM]), false, 16),
        Err(isa(0, "register range out of bounds"))
    );
    assert!(ir::build(&words(&[S_ENDPGM]), false, 16).is_ok());
}

#[test]
fn translate_rejects_malformed_containers() {
    assert_eq!(larp_shader::emit::translate(&[]), Err(ShaderError::NotDxbc));

    let valid = container(&native_seed(&[S_ENDPGM]), None, 1, 0x24, None);
    assert!(larp_shader::emit::translate(&valid).is_ok());

    let mut truncated = valid.clone();
    truncated.pop();
    assert_eq!(
        larp_shader::emit::translate(&truncated),
        Err(malformed("container size disagrees with data"))
    );

    let fssm = fssm(0x60, &[S_ENDPGM], |_, _| {});
    let blob = xbch(&fssm, fssm.len() as u64);
    let bad_count = container(
        &native_part(&blob, 65, 0x0d, 0x30, blob.len() as u32),
        None,
        1,
        0x24,
        None,
    );
    assert_eq!(
        larp_shader::emit::translate(&bad_count),
        Err(malformed("implausible XDAT entry count"))
    );

    let truncated_code = container(
        &native_seed(&[0xD400_0000 | (0x344 << 16)]),
        None,
        1,
        0x24,
        None,
    );
    assert_eq!(
        larp_shader::emit::translate(&truncated_code),
        Err(isa(0, "instruction runs past the end of the code"))
    );
}
