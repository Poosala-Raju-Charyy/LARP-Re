//! Instructions of the console's processor that the host's may lack, done in
//! software.
//!
//! The title was compiled for the console's processor (Zen 2) and uses some
//! of its instructions that other processors do not have: `clzero`, `rdpru`,
//! `monitorx` and `mwaitx`, SSE4a's `extrq` and `insertq`, and `rdpid` and
//! `clwb`, which older processors lack. On a host without one, the
//! instruction raises an illegal-instruction exception; [`emulate`], called
//! by the crate's vectored handler on the faulting thread, does its work on
//! the thread's context and steps over it. Everything else is left to the
//! caller (`ud2`, the title's own trap, among it).
//!
//! The handler runs very often: the title zeroes memory with a `clzero` loop
//! all through a frame, one exception per 64-byte line. So that loop is
//! recognised and done whole in one exception, and Windows is asked as little
//! as possible. Whether memory may be written is asked once per region and
//! remembered per thread ([`Regions`]): a `VirtualQuery` walks the pages of
//! the region it answers for and takes milliseconds in the title's large
//! heaps. Whether the page after the faulting instruction's may be read, once
//! per instruction address ([`Answers`]). Nothing on the path of every
//! exception allocates or blocks.
//!
//! The title also waits in spin loops of `monitorx` and `mwaitx`, one
//! exception per turn of the loop (tens of thousands a second). On a host
//! without them each one's site in the title's code is patched in place the
//! first time it faults ([`patch_wait`]), so that the loop runs natively.
//!
//! The decoding, the bit-field arithmetic, the loop's arithmetic and the
//! patch's bytes touch no Windows interface; the rest is compiled for Windows
//! only.
//!
//! `insertq` with immediates is not emulated past its first execution at a
//! site: it becomes a call to native code ([`insertq_thunk`]).

mod insertq_thunk;

use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache, M128A};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOMBINE, PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
#[cfg(windows)]
use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessorNumber};

/// The host's page size: the faulting instruction's page is readable, the
/// next one need not be.
const PAGE: u64 = 0x1000;
/// The line `clzero` zeroes.
const LINE: u64 = 64;
/// The bytes decoded at `Rip`: the zeroing loop's four instructions at their
/// longest (15 bytes each).
const WINDOW: usize = 64;
/// The most bytes one exception zeroes in a loop; the loop resumes with the
/// next exception.
const ZERO_BUDGET: u64 = 1 << 30;
/// The answers a remembered region gives before it is forgotten, so that a
/// region freed or protected meanwhile does not stay writable for long.
const REGION_USES: u32 = 4096;
/// The answers a remembered next page gives before it is forgotten, so that
/// a page freed or protected meanwhile does not stay readable for long: the
/// same allowance as a region's.
const ANSWER_USES: u32 = 4096;
/// The lengths a `clwb` with a memory operand can have.
const CLWB_LEN: std::ops::RangeInclusive<u64> = 4..=15;
/// The bytes left in the faulting instruction's page from which the caller
/// tells a `clwb` (it reads no further than the page).
const CALLER_READS: u64 = 15;
/// The emulated count from which every power of two is reported.
const REPORT_FROM: u64 = 1 << 16;
/// The switch that turns the in-place patch of `monitorx` and `mwaitx` off,
/// so that each is emulated at every execution (for comparison).
const PATCH_WAITS: &str = "LARP_PATCH_WAITS";
/// The plain encodings of `monitorx` and `mwaitx`, the only ones patched.
const MONITORX: [u8; 3] = [0x0f, 0x01, 0xfa];
const MWAITX: [u8; 3] = [0x0f, 0x01, 0xfb];
/// What a patched `monitorx` becomes: `nop dword [rax]`, which reads nothing.
const MONITORX_PATCHED: [u8; 3] = [0x0f, 0x1f, 0x00];
/// What a patched `mwaitx` becomes: `pause`, `nop`.
const MWAITX_PATCHED: [u8; 3] = [0xf3, 0x90, 0x90];
/// The wait sites remembered; once they are all taken, no more are patched.
const SITES: usize = 64;

/// The arithmetic flags in RFLAGS.
const CF: u32 = 1 << 0;
const PF: u32 = 1 << 2;
const AF: u32 = 1 << 4;
const ZF: u32 = 1 << 6;
const SF: u32 = 1 << 7;
const OF: u32 = 1 << 11;
const ARITHMETIC: u32 = CF | PF | AF | ZF | SF | OF;

/// The instructions handled, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `clzero`; with an address-size prefix the address is EAX.
    Clzero {
        addr32: bool,
    },
    /// The title's zeroing loop at `Rip`: `clzero` (64-bit address), `add rax,
    /// 40h`, `cmp rax, limit`, `jb` back to the `clzero`. `limit` is a general
    /// register's number.
    ZeroLoop {
        limit: usize,
    },
    Rdpru,
    /// `rdpid`, into the general register of this number.
    Rdpid {
        reg: usize,
    },
    Monitorx,
    Mwaitx,
    /// `clwb`. `plain`: encoded as the caller's own handling knows it (`66`,
    /// a REX prefix or none, `0F AE`).
    Clwb {
        plain: bool,
    },
    /// SSE4a `extrq` on XMM register `dst`.
    Extrq {
        dst: usize,
        field: Field,
    },
    /// SSE4a `insertq` of XMM register `src`'s low bits into `dst`.
    Insertq {
        dst: usize,
        src: usize,
        field: Field,
    },
    /// A short jump where an instruction faulted: another thread put it over
    /// a `clwb` ([`jump_over`]) after this one faulted on it, so the thread
    /// resumes at the same address. Only the jump that function writes
    /// counts: two bytes, to the end of an instruction a `clwb` can be.
    Replaced,
    /// What [`patch_wait`] writes over a `monitorx` (or, `mwaitx`: true, an
    /// `mwaitx`) where an instruction faulted: as [`Op::Replaced`], another
    /// thread patched it after this one faulted on it.
    Patched {
        mwaitx: bool,
    },
}

/// Where an `extrq` or `insertq` takes its field's length and index from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    /// The two immediates, length first.
    Immediate { len: u8, index: u8 },
    /// The source register: its low quadword for `extrq`, its high one for
    /// `insertq` (see [`field_of`]).
    Register(usize),
}

impl Op {
    /// The name in the log, and the bit that says it was logged once.
    fn kind(self) -> (&'static str, u32) {
        match self {
            Op::Clzero { .. } => ("clzero", 1 << 0),
            Op::ZeroLoop { .. } => ("clzero loop", 1 << 1),
            Op::Rdpru => ("rdpru", 1 << 2),
            Op::Rdpid { .. } => ("rdpid", 1 << 3),
            Op::Monitorx => ("monitorx", 1 << 4),
            Op::Mwaitx => ("mwaitx", 1 << 5),
            Op::Clwb { .. } => ("clwb", 1 << 6),
            Op::Extrq { .. } => ("extrq", 1 << 7),
            Op::Insertq { .. } => ("insertq", 1 << 8),
            Op::Replaced => ("replaced clwb", 1 << 9),
            Op::Patched { .. } => ("patched wait", 1 << 10),
        }
    }

    /// The counter of [`KINDS`] its exceptions add to: `clzero`, `monitorx`,
    /// `mwaitx` (a patched site's counting as its instruction's), the rest.
    fn tally(self) -> usize {
        match self {
            Op::Clzero { .. } | Op::ZeroLoop { .. } => 0,
            Op::Monitorx | Op::Patched { mwaitx: false } => 1,
            Op::Mwaitx | Op::Patched { mwaitx: true } => 2,
            _ => 3,
        }
    }
}

/// The names of the counters [`Op::tally`] picks, for the log.
const KINDS: [&str; 4] = ["clzero", "monitorx", "mwaitx", "other"];

/// What the bytes at an address are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decoded {
    /// None: nothing of this module's.
    op: Option<Op>,
    /// The address after the instruction, or after the loop's `jb`.
    next: u64,
    /// The bytes ended before the answer was certain: the instruction at
    /// the address, or the loop that may follow a `clzero`, runs past them.
    short: bool,
}

/// What the bytes at `ip` are, decoded in 64-bit mode.
fn classify(bytes: &[u8], ip: u64) -> Decoded {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let ins = decoder.decode();
    let short = decoder.last_error() == DecoderError::NoMoreBytes;
    let next = ins.next_ip();
    let xmm = |i: u32| xmm_number(ins.op_register(i));
    let op = match ins.code() {
        Code::Clzeroq => match zero_loop(&mut decoder, ip) {
            Tail::Loop { limit, end } => {
                return Decoded {
                    op: Some(Op::ZeroLoop { limit }),
                    next: end,
                    short: false,
                };
            }
            Tail::Not => Some(Op::Clzero { addr32: false }),
            Tail::Short => {
                return Decoded {
                    op: Some(Op::Clzero { addr32: false }),
                    next,
                    short: true,
                };
            }
        },
        Code::Clzerod => Some(Op::Clzero { addr32: true }),
        Code::Rdpru => Some(Op::Rdpru),
        Code::Rdpid_r64 => gpr_number(ins.op0_register()).map(|reg| Op::Rdpid { reg }),
        Code::Monitorxq | Code::Monitorxd => Some(Op::Monitorx),
        Code::Mwaitx => Some(Op::Mwaitx),
        Code::Clwb_m8 if ins.op0_kind() == OpKind::Memory => Some(Op::Clwb {
            plain: matches!(
                bytes,
                [0x66, 0x0f, 0xae, ..] | [0x66, 0x40..=0x4f, 0x0f, 0xae, ..]
            ),
        }),
        Code::Extrq_xmm_imm8_imm8 => xmm(0).map(|dst| Op::Extrq {
            dst,
            field: Field::Immediate {
                len: ins.immediate8(),
                index: ins.immediate8_2nd(),
            },
        }),
        Code::Extrq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Extrq {
                dst,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm_imm8_imm8 => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Immediate {
                    len: ins.immediate8(),
                    index: ins.immediate8_2nd(),
                },
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Jmp_rel8_64
            if ins.len() == 2 && CLWB_LEN.contains(&ins.near_branch_target().wrapping_sub(ip)) =>
        {
            Some(Op::Replaced)
        }
        // Neither faults: only a patch made after the fault puts them there.
        _ if bytes.starts_with(&MONITORX_PATCHED) => Some(Op::Patched { mwaitx: false }),
        _ if bytes.starts_with(&MWAITX_PATCHED) => Some(Op::Patched { mwaitx: true }),
        _ => None,
    };
    Decoded { op, next, short }
}

/// What [`patch_wait`] writes over `op`: the instruction's bytes and theirs.
/// Only the plain 3-byte encodings are patched: the patch checks that the
/// site holds them ([`splice`]), so a prefixed one is left to be emulated.
///
/// `mwaitx` waits for a store to the range `monitorx` armed, for its
/// optional timer, or for any other event, and may also return at once for
/// no reason at all; code that uses it checks its condition again after it
/// returns, in a loop. So a `pause`, which returns at once and tells the
/// processor this is a spin-wait loop, keeps the loop's meaning: it only
/// spins instead of sleeping. `monitorx` only arms the range for `mwaitx`,
/// which no longer looks at it, so it becomes a no-op. Both are what the
/// emulation already did, without the exception.
fn wait_patch(op: Op) -> Option<([u8; 3], [u8; 3])> {
    match op {
        Op::Monitorx => Some((MONITORX, MONITORX_PATCHED)),
        Op::Mwaitx => Some((MWAITX, MWAITX_PATCHED)),
        _ => None,
    }
}

/// The naturally aligned span of 8 or 16 bytes that holds a patch, written
/// with one compare-exchange so that a thread running the code sees the old
/// bytes or the new, never a mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    /// The span's address.
    at: u64,
    /// 8 or 16.
    width: usize,
    /// Where the patch starts in it.
    offset: usize,
}

/// The span for `len` bytes at `at`: the aligned 8 bytes that hold them, or
/// else the aligned 16; None when they cross a 16-byte boundary (no one
/// compare-exchange covers them). An aligned 16-byte span never crosses a
/// page.
fn span(at: u64, len: usize) -> Option<Span> {
    [8, 16].into_iter().find_map(|width| {
        let offset = (at % width as u64) as usize;
        (offset + len <= width).then_some(Span {
            at: at - offset as u64,
            width,
            offset,
        })
    })
}

/// What a span's bytes, `now` (little-endian, in the low `width` bytes),
/// say of the patch from `old` to `new` at `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Splice {
    /// The old bytes are there: the span with the new ones in their place.
    Write(u128),
    /// The new bytes are already there.
    Done,
    /// Neither: the code is not what was decoded.
    Changed,
}

fn splice(now: u128, offset: usize, old: &[u8], new: &[u8]) -> Splice {
    let mut bytes = now.to_le_bytes();
    let Some(here) = bytes.get_mut(offset..offset + new.len()) else {
        return Splice::Changed;
    };
    if here == new {
        Splice::Done
    } else if here == old {
        here.copy_from_slice(new);
        Splice::Write(u128::from_le_bytes(bytes))
    } else {
        Splice::Changed
    }
}

/// The wait sites [`patch_wait`] has tried, each with whether it was
/// patched; a site is tried once. Lock-free: each slot holds a site's
/// address shifted left by one, its low bit set when it was patched, or 0.
struct Sites {
    slots: [AtomicU64; SITES],
}

impl Sites {
    const fn new() -> Sites {
        Sites {
            slots: [const { AtomicU64::new(0) }; SITES],
        }
    }

    /// Whether the site at `at` was patched; None when it was never tried.
    fn find(&self, at: u64) -> Option<bool> {
        self.slots
            .iter()
            .map(|s| s.load(Relaxed))
            .take_while(|&v| v != 0)
            .find(|v| v >> 1 == at)
            .map(|v| v & 1 == 1)
    }

    /// Remembers how the site at `at` went; false when every slot is taken.
    fn put(&self, at: u64, patched: bool) -> bool {
        let value = at << 1 | u64::from(patched);
        self.slots
            .iter()
            .any(|s| s.compare_exchange(0, value, Relaxed, Relaxed).is_ok())
    }

    /// Whether no slot is left.
    fn full(&self) -> bool {
        self.slots.last().is_some_and(|s| s.load(Relaxed) != 0)
    }
}

/// What follows a `clzero`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// The zeroing loop, with its limit register's number and the address
    /// after its `jb`.
    Loop {
        limit: usize,
        end: u64,
    },
    Not,
    /// The bytes end before the loop could be told from other code.
    Short,
}

/// Whether the instructions after the `clzero` at `at` (the decoder is past
/// it) are the rest of the zeroing loop.
fn zero_loop(decoder: &mut Decoder<'_>, at: u64) -> Tail {
    // Each step decodes one instruction and checks it; the bytes running out
    // at any step leave the answer open.
    let mut next = || {
        let ins = decoder.decode();
        (decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let Some(add) = next() else {
        return Tail::Short;
    };
    let adds = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds {
        return Tail::Not;
    }
    let Some(cmp) = next() else {
        return Tail::Short;
    };
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    };
    let Some(limit) = limit else { return Tail::Not };
    let Some(jb) = next() else { return Tail::Short };
    if matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) && jb.near_branch_target() == at {
        Tail::Loop {
            limit,
            end: jb.next_ip(),
        }
    } else {
        Tail::Not
    }
}

/// A 64-bit general register's number in the encoding (RAX 0 to R15 15).
fn gpr_number(reg: Register) -> Option<usize> {
    reg.is_gpr64().then(|| reg.number())
}

/// An XMM register's number, for the 16 a context holds.
fn xmm_number(reg: Register) -> Option<usize> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number())
}

/// The mask of a field of this length (six bits; 0 means 64).
fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

/// `extrq`: the field of `value` at `index`, moved down to bit 0 and
/// zero-extended. A field that runs past bit 63 gives the bits up to 63.
fn extrq(value: u64, len: u8, index: u8) -> u64 {
    (value >> (index & 63)) & field_mask(len)
}

/// `insertq`: `dst` with its field at `index` replaced by the low bits of
/// `src`. The bits of a field that would run past bit 63 are dropped.
fn insertq(dst: u64, src: u64, len: u8, index: u8) -> u64 {
    let mask = field_mask(len);
    let at = index & 63;
    (dst & !(mask << at)) | ((src & mask) << at)
}

/// A field's length and index as a register holds them: bits 5:0 and 13:8
/// of the quadword (`extrq`'s source's low one, `insertq`'s source's high
/// one).
fn field_of(control: u64) -> (u8, u8) {
    ((control & 63) as u8, ((control >> 8) & 63) as u8)
}

/// The arithmetic flags of `cmp a, b` (of `a - b`).
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    let mut flags = 0;
    if a < b {
        flags |= CF;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        flags |= AF;
    }
    if r == 0 {
        flags |= ZF;
    }
    if r >> 63 != 0 {
        flags |= SF;
    }
    if ((a ^ b) & (a ^ r)) >> 63 != 0 {
        flags |= OF;
    }
    flags
}

/// A stretch of the zeroing loop's iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Iterations run, 1 or more.
    iterations: u64,
    /// RAX after them.
    rax: u64,
    /// The arithmetic flags of the last one's `cmp`.
    flags: u32,
    /// That `cmp` found RAX below the limit: the loop goes on.
    more: bool,
}

/// The loop's next iterations from `rax`, `max` (1 or more) at most, as the
/// processor runs them: iteration k zeroes the line of `rax + 64k`, then
/// compares `rax + 64(k + 1)` with `limit`, going on while it is below. The
/// lines zeroed are the `iterations` lines from `rax`'s.
fn zero_loop_run(rax: u64, limit: u64, max: u64) -> Run {
    let start = u128::from(rax);
    let line = u128::from(LINE);
    // The iteration whose `cmp` first finds RAX not below, counted without
    // wrapping. RAX cannot wrap before it (a wrap passes every limit), only
    // at it: then the wrapped value is compared, as the processor does, and
    // the loop may go on from there.
    let until_end = (u128::from(limit).saturating_sub(start))
        .div_ceil(line)
        .max(1);
    let iterations = until_end.min(u128::from(max.max(1)));
    let after = (start + line * iterations) as u64;
    Run {
        iterations: iterations as u64,
        rax: after,
        flags: cmp_flags(after, limit),
        more: after < limit,
    }
}

/// Writable regions Windows named, remembered by a thread.
#[derive(Debug, Clone, Copy)]
struct Regions {
    /// Start, end, answers left (0: the slot is empty).
    slots: [(u64, u64, u32); 4],
    /// The slot the next region takes.
    next: usize,
}

impl Regions {
    const EMPTY: Regions = Regions {
        slots: [(0, 0, 0); 4],
        next: 0,
    };

    /// The end of a remembered region that holds `at`; each answer is one of
    /// the region's [`REGION_USES`].
    fn find(&mut self, at: u64) -> Option<u64> {
        let slot = self
            .slots
            .iter_mut()
            .find(|(start, end, uses)| *uses > 0 && *start <= at && at < *end)?;
        slot.2 -= 1;
        Some(slot.1)
    }

    fn remember(&mut self, start: u64, end: u64) {
        let i = self
            .slots
            .iter()
            .position(|s| s.2 == 0)
            .unwrap_or(self.next % self.slots.len());
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = (start, end, REGION_USES);
        }
        self.next = (i + 1) % self.slots.len();
    }
}

/// Answers Windows gave a thread about the page after an instruction's: the
/// instruction's address, whether that page is readable, and the answers left
/// (0: the slot is empty).
#[derive(Debug, Clone, Copy)]
struct Answers {
    slots: [(u64, bool, u32); 4],
    next: usize,
}

impl Answers {
    const EMPTY: Answers = Answers {
        slots: [(0, false, 0); 4],
        next: 0,
    };

    /// A remembered answer for `at`; each answer is one of its
    /// [`ANSWER_USES`], after which the slot is forgotten and the caller
    /// asks Windows again rather than trusting an aged positive.
    fn get(&mut self, at: u64) -> Option<bool> {
        let slot = self
            .slots
            .iter_mut()
            .find(|(a, _, uses)| *uses > 0 && *a == at)?;
        slot.2 -= 1;
        Some(slot.1)
    }

    fn put(&mut self, at: u64, readable: bool) {
        let i = self.next % self.slots.len();
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = (at, readable, ANSWER_USES);
        }
        self.next = (i + 1) % self.slots.len();
    }
}

#[cfg(windows)]
thread_local! {
    static REGIONS: std::cell::Cell<Regions> = const { std::cell::Cell::new(Regions::EMPTY) };
    static ANSWERS: std::cell::Cell<Answers> = const { std::cell::Cell::new(Answers::EMPTY) };
    /// The last run of resident, writable pages [`resident_writable_end`]
    /// found (start, end, answers left as a region's [`REGION_USES`]).
    /// Kept apart from [`REGIONS`]: a run is at most [`RESIDENT_ASK`] pages,
    /// and a large zeroing loop walks many of them, which would push the
    /// thread's whole regions out.
    static RUN: std::cell::Cell<(u64, u64, u32)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// Exceptions handled (diagnostics).
#[cfg(windows)]
static EMULATED: AtomicU64 = AtomicU64::new(0);
/// Exceptions handled, by [`Op::tally`] (diagnostics).
#[cfg(windows)]
static BY_KIND: [AtomicU64; KINDS.len()] = [const { AtomicU64::new(0) }; KINDS.len()];
/// `monitorx` and `mwaitx` are patched where they fault ([`configure`]).
#[cfg(windows)]
static PATCHING: AtomicBool = AtomicBool::new(false);
/// The wait sites tried ([`patch_wait`]).
#[cfg(windows)]
static WAIT_SITES: Sites = Sites::new();
/// Wait sites patched, and left to be emulated (diagnostics).
#[cfg(windows)]
static SITES_PATCHED: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static SITES_REFUSED: AtomicU64 = AtomicU64::new(0);
/// Wait exceptions at a site never tried because every one of the [`SITES`]
/// was taken: each is emulated, as without the patch (diagnostics; the first
/// is logged as a warning, so that a partial patch shows).
#[cfg(windows)]
static SITES_FULL: AtomicU64 = AtomicU64::new(0);
/// Questions to Windows about memory (diagnostics).
#[cfg(windows)]
static QUERIES: AtomicU64 = AtomicU64::new(0);
/// `QueryWorkingSetEx` answers that gave a resident writable run, so no
/// `VirtualQuery` was asked (diagnostics).
#[cfg(windows)]
static RESIDENT_ANSWERS: AtomicU64 = AtomicU64::new(0);
/// `QueryWorkingSetEx` answers that did not, so `writable_end` went on to
/// `VirtualQuery` (diagnostics).
#[cfg(windows)]
static RESIDENT_MISSES: AtomicU64 = AtomicU64::new(0);
/// Bytes the zeroing loops zeroed (diagnostics).
#[cfg(windows)]
static ZEROED: AtomicU64 = AtomicU64::new(0);
/// The kinds of [`Op`] logged once, by [`Op::kind`]'s bits.
#[cfg(windows)]
static LOGGED: AtomicU32 = AtomicU32::new(0);
/// A thread is replacing a `clwb` (see [`jump_over`]), patching a wait
/// ([`patch_wait`]) or replacing an `insertq` ([`insertq_thunk`]).
#[cfg(windows)]
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Decides, once and before any title code runs, whether `monitorx` and
/// `mwaitx` are patched where they fault: when the host lacks them (on one
/// that has them they never fault) and [`PATCH_WAITS`] is not off.
#[cfg(windows)]
pub(crate) fn configure() {
    insertq_thunk::configure();
    use std::arch::x86_64::__cpuid;
    // CPUID 8000_0001h ECX bit 29: MONITORX and MWAITX; the extended leaf is
    // read only when the processor says it has it.
    let has_monitorx =
        __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).ecx & 1 << 29 != 0;
    if has_monitorx {
        return;
    }
    let on = std::env::var_os(PATCH_WAITS).is_none() || larp_core::switch::on(PATCH_WAITS);
    PATCHING.store(on, Relaxed);
    if on {
        tracing::info!(
            "console instructions: monitorx/mwaitx patched in place where they fault ({PATCH_WAITS}=0 emulates them each time)"
        );
    } else {
        tracing::info!(
            "console instructions: monitorx/mwaitx emulated each time ({PATCH_WAITS}=0)"
        );
    }
}

/// Does the work of the instruction at `ctx.Rip` if it is one the console's
/// processor has and this one may lack. Returns -1
/// (`EXCEPTION_CONTINUE_EXECUTION`) when it did, `ctx` then holding the
/// state the instruction would have left; 0 when it did not, `ctx`
/// unchanged.
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
#[cfg(windows)]
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip;
    let mut bytes = [0u8; WINDOW];
    let room = (PAGE - (rip & (PAGE - 1))).min(WINDOW as u64) as usize;
    // SAFETY: `room` bytes from `Rip` stay inside its page, which the
    // processor fetched the instruction from.
    unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), room) };
    let mut decoded = classify(bytes.get(..room).unwrap_or(&[]), rip);
    if decoded.short && room < WINDOW && next_page_readable(rip) {
        // SAFETY: the rest of the window lies in the page after `Rip`'s,
        // which Windows said is readable.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), WINDOW) };
        decoded = classify(&bytes, rip);
    }
    let Some(op) = decoded.op else {
        // Bytes read while another thread patched them may be a mix of old
        // and new: resume at the same address, to fault again on the old
        // instruction or run the new one.
        let replacing = REPLACING.load(std::sync::atomic::Ordering::Acquire);
        // The site is remembered before `REPLACING` clears, so a patch that
        // finished after the bytes were read still shows here.
        if retry_undecoded(PATCHING.load(Relaxed), replacing, WAIT_SITES.find(rip)) {
            return -1;
        }
        // An `insertq` this thread faulted on became a call meanwhile: run it.
        return if insertq_thunk::resumes(rip) { -1 } else { 0 };
    };
    // SAFETY: forwarded from the caller.
    if !unsafe { apply(ctx, op, decoded.next) } {
        return 0;
    }
    let (name, bit) = op.kind();
    if LOGGED.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::debug!(
            at = format_args!("{rip:#x}"),
            "console instruction: emulating {name}"
        );
    }
    if let Some(kind) = BY_KIND.get(op.tally()) {
        kind.fetch_add(1, Relaxed);
    }
    let count = EMULATED.fetch_add(1, Relaxed) + 1;
    if count >= REPORT_FROM && count.is_power_of_two() {
        let (thunk_aligned, thunk_unaligned) = clzero_thunk_stats();
        let kind = |i: usize| BY_KIND.get(i).map_or(0, |k| k.load(Relaxed));
        tracing::debug!(
            emulated = count,
            clzero = kind(0),
            monitorx = kind(1),
            mwaitx = kind(2),
            other = kind(3),
            wait_sites_patched = SITES_PATCHED.load(Relaxed),
            wait_sites_refused = SITES_REFUSED.load(Relaxed),
            wait_sites_full = SITES_FULL.load(Relaxed),
            memory_queries = QUERIES.load(Relaxed),
            resident_answers = RESIDENT_ANSWERS.load(Relaxed),
            resident_misses = RESIDENT_MISSES.load(Relaxed),
            zeroed_mib = ZEROED.load(Relaxed) >> 20,
            thunk_aligned,
            thunk_unaligned,
            "console instructions"
        );
    }
    -1
}

/// Whether an instruction that did not decode should be run again rather
/// than left to crash: while patching is on, when a patch is under way or
/// the site was patched (its bytes may have been read mid-patch).
fn retry_undecoded(patching: bool, replacing: bool, site: Option<bool>) -> bool {
    patching && (replacing || site == Some(true))
}

/// Does `op`'s work on `ctx`, `next` the address after it. False when it
/// cannot be done (memory that may not be written), `ctx` then unchanged.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn apply(ctx: &mut CONTEXT, op: Op, next: u64) -> bool {
    match op {
        Op::Clzero { addr32 } => {
            let address = if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            };
            let line = address & !(LINE - 1);
            if writable_end(line).is_none() {
                return false;
            }
            // SAFETY: the line lies in a region Windows said is writable
            // (lines are aligned, regions are whole pages).
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
        }
        Op::ZeroLoop { limit } => {
            let Some(limit) = gpr(ctx, limit).map(|r| *r) else {
                return false;
            };
            // SAFETY: forwarded from the caller.
            return unsafe { zero(ctx, limit, next) };
        }
        Op::Rdpru => {
            // MPERF and APERF; any other register reads as zero.
            let value = if ctx.Rcx as u32 <= 1 {
                let mut count = 0i64;
                // SAFETY: writes the counter to a local.
                unsafe { QueryPerformanceCounter(&mut count) };
                count as u64
            } else {
                0
            };
            ctx.Rax = value & 0xffff_ffff;
            ctx.Rdx = value >> 32;
        }
        Op::Rdpid { reg } => {
            // SAFETY: no arguments; reads the thread's processor number.
            let processor = unsafe { GetCurrentProcessorNumber() };
            let Some(r) = gpr(ctx, reg) else { return false };
            *r = u64::from(processor);
        }
        Op::Monitorx | Op::Mwaitx => {
            // SAFETY: the instruction's bytes, which the processor fetched.
            unsafe { patch_wait(ctx.Rip, op) };
            // This time it is done here, as before: the patch's work.
            if op == Op::Mwaitx {
                std::hint::spin_loop();
            }
        }
        Op::Clwb { plain } => {
            let len = next.saturating_sub(ctx.Rip) as usize;
            // SAFETY: the instruction's bytes, which the processor fetched.
            let replaced = unsafe { jump_over(ctx.Rip, len) };
            // One that stays faults at every execution, and the title
            // writes whole buffers back with a loop of them: the caller
            // does such a loop in one exception, so it is left to the
            // caller wherever the caller knows it: in its plain encoding,
            // with enough of the page left for the caller to read.
            if !replaced && plain && PAGE - (ctx.Rip & (PAGE - 1)) >= CALLER_READS {
                return false;
            }
        }
        Op::Extrq { dst, field } => {
            // SAFETY: an exception's context carries the XMM registers.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(src) => match xmm.get(src) {
                    Some(s) => field_of(s.Low),
                    None => return false,
                },
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: extrq(d.Low, len, index),
                High: 0,
            };
        }
        Op::Insertq { dst, src, field } => {
            if let Field::Immediate { len, index } = field {
                // SAFETY: the instruction the processor ran, ending at `next`.
                unsafe { insertq_thunk::patch(ctx.Rip, next, dst, src, len, index) };
            }
            // SAFETY: as above.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let Some(&s) = xmm.get(src) else { return false };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(_) => field_of(s.High as u64),
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: insertq(d.Low, s.Low, len, index),
                High: 0,
            };
        }
        Op::Replaced => return true,
        // Resumes where it faulted, to run what is there now.
        Op::Patched { .. } => return PATCHING.load(Relaxed),
    }
    ctx.Rip = next;
    true
}

/// Patches the `monitorx` or `mwaitx` at `at` in place ([`wait_patch`]), so
/// that the title's spin loop no longer faults at every turn. Tried once per
/// site, and only in a code section of a title image; where anything fails
/// (a span no compare-exchange covers, protection that cannot be changed,
/// bytes that are not the instruction's), the site is remembered and its
/// instruction is emulated at every execution, as without the patch.
///
/// Atomic as [`jump_over`]'s replacement: the bytes change with one
/// compare-exchange of their aligned 8 or 16 bytes ([`span`]), so a thread
/// running the code sees the old instruction or the new one; one that
/// faulted on the old finds the new ([`Op::Patched`]) and resumes at the
/// same address. One thread patches at a time, so that each gives the page
/// back the protection it found.
///
/// # Safety
/// `at` is the address of code of the process.
#[cfg(windows)]
unsafe fn patch_wait(at: u64, op: Op) {
    if !PATCHING.load(Relaxed) || WAIT_SITES.find(at).is_some() {
        return;
    }
    if WAIT_SITES.full() {
        if SITES_FULL.fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                at = format_args!("{at:#x}"),
                "console instructions: all {SITES} wait sites are taken; waits at other sites are emulated at every execution"
            );
        }
        return;
    }
    let Some((old, new)) = wait_patch(op) else {
        return;
    };
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return;
    }
    // Another thread may have tried the site, or taken the last slot,
    // meanwhile; sites are remembered only by the thread that patches, and
    // a site is patched only where it can be remembered (a patched site
    // that faults mid-patch is told apart by it, see `retry_undecoded`).
    if WAIT_SITES.find(at).is_none() && !WAIT_SITES.full() {
        let tried = match span(at, new.len()) {
            None => Err("crosses a 16-byte boundary"),
            Some(span) => match crate::threads::in_title_code(at as usize, new.len() as u32) {
                // The list of images is in use: another time.
                None => Ok(false),
                Some(false) => Err("outside the title's code"),
                // SAFETY: forwarded from the caller; the span holds the
                // site's bytes, in a title's code.
                Some(true) => unsafe { exchange(span, &old, &new) }.map(|()| true),
            },
        };
        match tried {
            Ok(false) => {}
            Ok(true) => {
                WAIT_SITES.put(at, true);
                SITES_PATCHED.fetch_add(1, Relaxed);
                let name = op.kind().0;
                tracing::debug!(
                    at = format_args!("{at:#x}"),
                    "console instruction: patched {name} in place"
                );
            }
            Err(why) => {
                WAIT_SITES.put(at, false);
                SITES_REFUSED.fetch_add(1, Relaxed);
                tracing::debug!(
                    at = format_args!("{at:#x}"),
                    "console instruction: wait left to emulation: {why}"
                );
            }
        }
    }
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
}

/// Writes `new` over `old` in `span` with one compare-exchange, the span
/// made writable meanwhile and given its protection back. Ok when the new
/// bytes are there after it.
///
/// # Safety
/// `span` lies in code of the process.
#[cfg(windows)]
unsafe fn exchange(span: Span, old: &[u8], new: &[u8]) -> Result<(), &'static str> {
    use std::sync::atomic::Ordering::SeqCst;
    if span.width == 16 && !std::arch::is_x86_feature_detected!("cmpxchg16b") {
        return Err("no 16-byte compare-exchange");
    }
    let word = span.at as *mut u8;
    let mut was = 0;
    // SAFETY: the span is code of the process (whole pages are protected).
    if unsafe { VirtualProtect(word.cast(), span.width, PAGE_EXECUTE_READWRITE, &mut was) } == 0 {
        return Err("its protection cannot be changed");
    }
    // One compare-exchange of the span: the bytes found there (`now` when
    // it wrote `next`). A span of 8 is the low 8 bytes of the value.
    let swap = |now: u128, next: u128| -> u128 {
        if span.width == 8 {
            // SAFETY: the span is aligned, mapped and now writable.
            let cell = unsafe { AtomicU64::from_ptr(word.cast()) };
            let found = cell.compare_exchange(now as u64, next as u64, SeqCst, SeqCst);
            u128::from(found.unwrap_or_else(|found| found))
        } else {
            // SAFETY: as above, aligned to 16.
            unsafe { std::arch::x86_64::cmpxchg16b(word.cast(), now, next, SeqCst, SeqCst) }
        }
    };
    // Exchanging 0 for 0 reads the span whole. Code does not change under
    // the patch, but a span of it might be patched by someone else: a few
    // turns, then the site is left alone.
    let mut now = swap(0, 0);
    let mut done = Err("its bytes kept changing");
    for _ in 0..4 {
        match splice(now, span.offset, old, new) {
            Splice::Done => done = Ok(()),
            Splice::Changed => done = Err("its bytes are not the instruction's"),
            Splice::Write(next) => {
                let found = swap(now, next);
                if found != now {
                    now = found;
                    continue;
                }
                done = Ok(());
            }
        }
        break;
    }
    // SAFETY: gives back the protection found; the bytes the processor may
    // have fetched before the change are dropped.
    unsafe {
        VirtualProtect(word.cast(), span.width, was, &mut was);
        FlushInstructionCache(GetCurrentProcess(), word.cast(), span.width);
    }
    done
}

/// The zeroing loop at `ctx.Rip`, `end` the address after its `jb`: runs
/// it to its end, region by region, or until a line that may not be written
/// or [`ZERO_BUDGET`]; then `Rip` stays at the `clzero` and the loop goes on
/// from there (with a fault of the processor's own at a line it may not
/// write). False when not even the first line may be written.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn zero(ctx: &mut CONTEXT, limit: u64, end: u64) -> bool {
    let mut rax = ctx.Rax;
    let mut flags = None;
    let mut zeroed = 0u64;
    let mut done = false;
    while zeroed < ZERO_BUDGET {
        let line = rax & !(LINE - 1);
        let Some(region_end) = writable_end(line) else {
            break;
        };
        let fits = region_end.saturating_sub(line) / LINE;
        let run = zero_loop_run(rax, limit, fits.min((ZERO_BUDGET - zeroed) / LINE));
        let bytes = run.iterations * LINE;
        // SAFETY: `run.iterations` lines from `line`'s, which fit in the
        // writable region that holds it.
        unsafe { std::ptr::write_bytes(line as *mut u8, 0, bytes as usize) };
        zeroed += bytes;
        rax = run.rax;
        flags = Some(run.flags);
        if !run.more {
            done = true;
            break;
        }
    }
    let Some(flags) = flags else { return false };
    ZEROED.fetch_add(zeroed, Relaxed);
    ctx.Rax = rax;
    ctx.EFlags = (ctx.EFlags & !ARITHMETIC) | flags;
    if done {
        ctx.Rip = end;
    }
    true
}

/// The general register of this number in `ctx`.
#[cfg(windows)]
fn gpr(ctx: &mut CONTEXT, number: usize) -> Option<&mut u64> {
    Some(match number {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        15 => &mut ctx.R15,
        _ => return None,
    })
}

/// What Windows says of the region that holds `at`.
#[cfg(windows)]
fn query(at: u64) -> Option<MEMORY_BASIC_INFORMATION> {
    QUERIES.fetch_add(1, Relaxed);
    // SAFETY: the structure is plain data, which VirtualQuery fills.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: asks about an address, any address, into a local.
    (unsafe { VirtualQuery(at as *const _, &mut info, size) } != 0).then_some(info)
}

/// The end of the writable region that holds `at`, or None if `at` may not
/// be written. Writable: committed, read-write or execute-read-write (a
/// caching modifier aside; a guard page is not). Asks Windows only when the
/// thread remembers no such region.
#[cfg(windows)]
fn writable_end(at: u64) -> Option<u64> {
    let remembered = REGIONS.try_with(|r| {
        let mut regions = r.get();
        let end = regions.find(at);
        r.set(regions);
        end
    });
    if let Ok(Some(end)) = remembered {
        return Some(end);
    }
    let in_run = RUN.try_with(|r| {
        let (start, end, uses) = r.get();
        let inside = uses > 0 && start <= at && at < end;
        if inside {
            r.set((start, end, uses - 1));
        }
        inside.then_some(end)
    });
    if let Ok(Some(end)) = in_run {
        return Some(end);
    }
    if let Some(end) = resident_writable_end(at) {
        let _ = RUN.try_with(|r| r.set((at & !(PAGE - 1), end, REGION_USES)));
        return Some(end);
    }
    let info = query(at)?;
    let protect = info.Protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE);
    if info.State != MEM_COMMIT || (protect != PAGE_READWRITE && protect != PAGE_EXECUTE_READWRITE)
    {
        return None;
    }
    let start = info.BaseAddress as u64;
    let end = start.saturating_add(info.RegionSize as u64);
    let _ = REGIONS.try_with(|r| {
        let mut regions = r.get();
        regions.remember(start, end);
        r.set(regions);
    });
    Some(end)
}

/// Pages [`resident_writable_end`] asks about at once.
#[cfg(windows)]
const RESIDENT_ASK: usize = 64;

/// The end of the run of resident, writable pages from `at`'s on (at most
/// [`RESIDENT_ASK`] of them), asking the kernel about each page alone
/// (`QueryWorkingSetEx`, no walk), or None when `at`'s page is not one:
/// the caller then asks [`query`]. A `VirtualQuery` walks from `at` to the
/// end of its region, which in the title's 0.3-2 GB blocks took 1-18 ms a
/// question (measured in game, i7-10700K), on the submitting thread, at
/// every region a thread's [`Regions`] had forgotten; these answers take
/// microseconds. A page with `PAGE_GUARD`, or not in the working set, is not
/// taken here.
#[cfg(windows)]
fn resident_writable_end(at: u64) -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION,
    };
    let first = at & !(PAGE - 1);
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; RESIDENT_ASK] = unsafe { std::mem::zeroed() };
    for (i, entry) in info.iter_mut().enumerate() {
        entry.VirtualAddress = first.wrapping_add(i as u64 * PAGE) as *mut _;
    }
    // SAFETY: `RESIDENT_ASK` entries of the size given; our own process.
    let asked = unsafe {
        K32QueryWorkingSetEx(
            GetCurrentProcess(),
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } != 0;
    let run = if asked {
        info.iter()
            // SAFETY: plain data the query filled in.
            .take_while(|entry| resident_writable(unsafe { entry.VirtualAttributes.Flags } as u64))
            .count() as u64
    } else {
        0
    };
    let counter = if run > 0 { &RESIDENT_ANSWERS } else { &RESIDENT_MISSES };
    counter.fetch_add(1, Relaxed);
    (run > 0).then(|| first + run * PAGE)
}

/// Whether a `QueryWorkingSetEx` answer is a page in the working set
/// (bit 0) whose protection (bits 4-14) is read-write or
/// execute-read-write, a caching modifier aside (as [`writable_end`] takes).
fn resident_writable(flags: u64) -> bool {
    const RW: u32 = 0x04;
    const ERW: u32 = 0x40;
    const NOCACHE_WRITECOMBINE: u32 = 0x200 | 0x400;
    let protect = ((flags >> 4) & 0x7ff) as u32 & !NOCACHE_WRITECOMBINE;
    flags & 1 != 0 && (protect == RW || protect == ERW)
}

/// Whether the page after the one holding `rip` is readable, asked once per
/// address and thread.
#[cfg(windows)]
fn next_page_readable(rip: u64) -> bool {
    let remembered = ANSWERS.try_with(|a| {
        let mut answers = a.get();
        let readable = answers.get(rip);
        a.set(answers);
        readable
    });
    if let Ok(Some(readable)) = remembered {
        return readable;
    }
    let page = (rip & !(PAGE - 1)).wrapping_add(PAGE);
    let readable = query(page).is_some_and(|info| {
        let readable = [
            PAGE_READONLY,
            PAGE_READWRITE,
            PAGE_WRITECOPY,
            PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY,
        ];
        info.State == MEM_COMMIT
            && info.Protect & PAGE_GUARD == 0
            && readable.contains(&(info.Protect & 0xff))
    });
    let _ = ANSWERS.try_with(|a| {
        let mut answers = a.get();
        answers.put(rip, readable);
        a.set(answers);
    });
    readable
}

/// Puts a short jump to the next instruction over the first two bytes of
/// the `len`-byte instruction at `at`, so that a `clwb` there does not fault
/// again. Another thread may be running the same code, so the two bytes
/// change in one atomic store, which it sees whole or not at all (one that
/// faulted before it finds the jump and resumes: [`Op::Replaced`]); that
/// needs them inside one aligned 8-byte word, as they are at seven addresses
/// of eight. One thread replaces at a time, so that each gives the page back
/// the protection it found. False where any of this cannot be had: the
/// instruction is as it was.
///
/// # Safety
/// `len` bytes at `at` are code of the process.
#[cfg(windows)]
unsafe fn jump_over(at: u64, len: usize) -> bool {
    let word = at & !7;
    let shift = 8 * (at - word);
    // `EB rel8`: the displacement counts from the jump's end.
    let Some(Ok(displacement)) = len.checked_sub(2).map(i8::try_from) else {
        return false;
    };
    if shift > 48 {
        return false;
    }
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let jump = (0xeb | u64::from(displacement as u8) << 8) << shift;
    let mask = 0xffff << shift;
    let mut old = 0;
    // SAFETY: an aligned word of code, made writable while it changes and
    // given its protection back; the store is atomic, so a thread running
    // the code sees the old instruction or the jump.
    let replaced = unsafe {
        let writable = VirtualProtect(word as *const _, 8, PAGE_EXECUTE_READWRITE, &mut old) != 0;
        if writable {
            let cell = AtomicU64::from_ptr(word as *mut u64);
            let _ = cell.try_update(Relaxed, Relaxed, |v| Some((v & !mask) | jump));
            VirtualProtect(word as *const _, 8, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, 2);
        }
        writable
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    replaced
}

#[cfg(test)]
mod tests {
    use super::{
        ANSWER_USES, Answers, MONITORX, MONITORX_PATCHED, MWAITX, MWAITX_PATCHED, Op, SITES, Sites,
        Span, Splice, classify, retry_undecoded, span, splice, wait_patch,
    };

    /// A span's bytes as the value [`splice`] takes.
    fn value(bytes: [u8; 16]) -> u128 {
        u128::from_le_bytes(bytes)
    }

    #[test]
    fn the_wait_instructions_and_their_patches_are_told_apart() {
        let op = |bytes: &[u8]| classify(bytes, 0x1000).op;
        assert_eq!(op(&MONITORX), Some(Op::Monitorx));
        assert_eq!(op(&MWAITX), Some(Op::Mwaitx));
        assert_eq!(op(&MONITORX_PATCHED), Some(Op::Patched { mwaitx: false }));
        assert_eq!(op(&MWAITX_PATCHED), Some(Op::Patched { mwaitx: true }));
        // A lone `pause` or another nop is nothing of ours.
        assert_eq!(op(&[0xf3, 0x90, 0xc3]), None);
        assert_eq!(op(&[0x0f, 0x1f, 0x40, 0x00]), None);
        // Patches are as long as what they replace.
        assert_eq!(classify(&MONITORX, 0x1000).next, 0x1003);
        assert_eq!(classify(&MWAITX, 0x1000).next, 0x1003);
    }

    #[test]
    fn only_the_wait_instructions_are_patched() {
        assert_eq!(wait_patch(Op::Monitorx), Some((MONITORX, MONITORX_PATCHED)));
        assert_eq!(wait_patch(Op::Mwaitx), Some((MWAITX, MWAITX_PATCHED)));
        assert_eq!(wait_patch(Op::Rdpru), None);
        assert_eq!(wait_patch(Op::Patched { mwaitx: true }), None);
    }

    #[test]
    fn a_patch_inside_an_aligned_8_bytes_takes_those() {
        for (at, offset) in [(0x1000, 0), (0x1003, 3), (0x1005, 5), (0x100d, 5)] {
            assert_eq!(
                span(at, 3),
                Some(Span {
                    at: at - offset as u64,
                    width: 8,
                    offset
                }),
                "{at:#x}"
            );
        }
    }

    #[test]
    fn a_patch_across_8_bytes_takes_the_aligned_16() {
        assert_eq!(
            span(0x1006, 3),
            Some(Span {
                at: 0x1000,
                width: 16,
                offset: 6
            })
        );
        assert_eq!(
            span(0x100f - 2, 3),
            Some(Span {
                at: 0x1008,
                width: 8,
                offset: 5
            })
        );
        assert_eq!(
            span(0x1007, 3),
            Some(Span {
                at: 0x1000,
                width: 16,
                offset: 7
            })
        );
    }

    #[test]
    fn a_patch_across_16_bytes_or_a_page_is_refused() {
        assert_eq!(span(0x100e, 3), None);
        assert_eq!(span(0x100f, 3), None);
        // The last bytes of a page: a 16-byte boundary too.
        assert_eq!(span(0x1ffe, 3), None);
        assert_eq!(span(0x1ffd, 3).map(|s| s.at + s.width as u64), Some(0x2000));
    }

    #[test]
    fn the_old_bytes_are_replaced_and_the_rest_kept() {
        let mut bytes: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        bytes[7..10].copy_from_slice(&MWAITX);
        let mut want = bytes;
        want[7..10].copy_from_slice(&MWAITX_PATCHED);
        assert_eq!(
            splice(value(bytes), 7, &MWAITX, &MWAITX_PATCHED),
            Splice::Write(value(want))
        );
    }

    #[test]
    fn an_8_byte_span_keeps_its_high_bytes_clear() {
        let mut bytes = [0xccu8; 16];
        bytes[8..].fill(0);
        bytes[2..5].copy_from_slice(&MONITORX);
        let Splice::Write(next) = splice(value(bytes), 2, &MONITORX, &MONITORX_PATCHED) else {
            panic!("not written");
        };
        assert_eq!(next >> 64, 0);
        assert_eq!(&next.to_le_bytes()[2..5], &MONITORX_PATCHED);
        assert_eq!(&next.to_le_bytes()[..2], &[0xcc, 0xcc]);
    }

    #[test]
    fn a_patched_site_is_found_patched() {
        let mut bytes = [0x90u8; 16];
        bytes[4..7].copy_from_slice(&MWAITX_PATCHED);
        assert_eq!(
            splice(value(bytes), 4, &MWAITX, &MWAITX_PATCHED),
            Splice::Done
        );
    }

    #[test]
    fn other_bytes_are_left_alone() {
        let mut bytes = [0x90u8; 16];
        // A prefixed `monitorx` (address size): not the plain encoding.
        bytes[4..8].copy_from_slice(&[0x67, 0x0f, 0x01, 0xfa]);
        assert_eq!(
            splice(value(bytes), 4, &MONITORX, &MONITORX_PATCHED),
            Splice::Changed
        );
        // A patch that would run past the span.
        assert_eq!(splice(0, 14, &MWAITX, &MWAITX_PATCHED), Splice::Changed);
    }

    #[test]
    fn sites_are_remembered_with_how_they_went() {
        let sites = Sites::new();
        assert_eq!(sites.find(0x7ff6_1234_5678), None);
        assert!(sites.put(0x7ff6_1234_5678, true));
        assert!(sites.put(0x7ff6_1234_9000, false));
        assert_eq!(sites.find(0x7ff6_1234_5678), Some(true));
        assert_eq!(sites.find(0x7ff6_1234_9000), Some(false));
        assert_eq!(sites.find(0x7ff6_1234_5679), None);
        assert!(!sites.full());
    }

    #[test]
    fn sites_stop_being_taken_when_full() {
        let sites = Sites::new();
        for i in 0..SITES as u64 {
            assert!(sites.put(0x1000 + i, i % 2 == 0));
        }
        assert!(sites.full());
        assert!(!sites.put(0x9000, true));
        assert_eq!(sites.find(0x1000 + SITES as u64 - 1), Some(false));
        assert_eq!(sites.find(0x9000), None);
    }

    #[test]
    fn undecoded_bytes_retry_when_their_patch_finished_after_the_read() {
        // Mid-patch, or patched since the bytes were read: run it again.
        assert!(retry_undecoded(true, true, None));
        assert!(retry_undecoded(true, false, Some(true)));
        // Refused, never tried, or patching off: an undecodable instruction.
        assert!(!retry_undecoded(true, false, Some(false)));
        assert!(!retry_undecoded(true, false, None));
        assert!(!retry_undecoded(false, true, Some(true)));
    }

    #[test]
    fn an_answer_is_forgotten_after_its_uses() {
        // Both answers are cached, so both must decay: a stale "unreadable"
        // keeps the emulator off a page that has since become readable.
        for readable in [true, false] {
            let mut answers = Answers::EMPTY;
            answers.put(0x1_000, readable);
            for _ in 0..ANSWER_USES {
                assert_eq!(answers.get(0x1_000), Some(readable));
            }
            // Spent: the caller asks Windows again instead of trusting it,
            // and the fresh answer it stores is the one given from then on.
            assert_eq!(answers.get(0x1_000), None);
            answers.put(0x1_000, !readable);
            assert_eq!(answers.get(0x1_000), Some(!readable));
        }
    }
}

#[cfg(windows)]
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
#[cfg(windows)]
const ZERO_THUNK_SIZE: usize = 128;
#[cfg(windows)]
const THUNK_STATS_PAGE_OFFSET: usize = 4096;
#[cfg(windows)]
const THUNK_ALIGNED_HITS_OFFSET: usize = 0;
#[cfg(windows)]
const THUNK_UNALIGNED_FALLBACKS_OFFSET: usize = 64;

/// Base addresses of writable diagnostic counter pages allocated next to
/// patched `clzero` thunk pages (when `LARP_CLZERO_STATS=1` or the
/// `diagnostics` feature is enabled).
#[cfg(windows)]
static THUNK_STATS_PAGES: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Returns `(aligned_hits, unaligned_fallbacks)` recorded across all patched
/// `clzero` zeroing thunks when diagnostic counters are enabled, or `(0, 0)`.
#[cfg(windows)]
pub fn clzero_thunk_stats() -> (u64, u64) {
    let pages = THUNK_STATS_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut aligned = 0u64;
    let mut unaligned = 0u64;
    for &page in pages.iter() {
        // SAFETY: each recorded page is a leaked 4 KiB `PAGE_READWRITE` page
        // holding two 64-byte-separated `AtomicU64` counters.
        unsafe {
            aligned = aligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_ALIGNED_HITS_OFFSET) as *mut u64).load(Relaxed),
            );
            unaligned = unaligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64)
                    .load(Relaxed),
            );
        }
    }
    (aligned, unaligned)
}

/// Whether the host processor natively implements AMD's `CLZERO` instruction
/// (CPUID leaf `0x8000_0008`, EBX bit 0).
#[cfg(windows)]
fn host_has_clzero() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0008 {
            return false;
        }
        let ext = std::arch::x86_64::__cpuid(0x8000_0008);
        ext.ebx & 1 != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether load-time `clzero` loop patching is enabled (`LARP_PATCH_CLZERO`,
/// on by default when the host CPU lacks `CLZERO`).
#[cfg(windows)]
fn clzero_patch_enabled() -> bool {
    larp_core::switch::asked("LARP_PATCH_CLZERO") != Some(false)
}

/// Whether `LARP_CLZERO_STATS=1` was explicitly requested at runtime.
#[cfg(windows)]
fn clzero_stats_env_enabled() -> bool {
    larp_core::switch::asked("LARP_CLZERO_STATS") == Some(true)
}

/// Whether per-path aligned/unaligned thunk counters should be emitted.
/// Off by default in release builds to avoid cross-core atomic contention on
/// the hot aligned path; enabled under `--features diagnostics` or
/// `LARP_CLZERO_STATS=1`.
#[cfg(windows)]
fn clzero_stats_enabled() -> bool {
    cfg!(feature = "diagnostics") || clzero_stats_env_enabled()
}

/// Spawns a lightweight periodic reporter when `LARP_CLZERO_STATS=1` is set so
/// live workloads can log aligned-thunk hits versus unaligned VEH fallbacks.
#[cfg(windows)]
fn maybe_start_clzero_stats_reporter() {
    if !clzero_stats_env_enabled() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("clzero-stats".into())
            .spawn(|| {
                let mut last = (0u64, 0u64, 0u64);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let (aligned, unaligned) = clzero_thunk_stats();
                    let emulated = EMULATED.load(Relaxed);
                    if (aligned, unaligned, emulated) == last {
                        continue;
                    }
                    last = (aligned, unaligned, emulated);
                    let total = aligned.saturating_add(unaligned);
                    let aligned_pct = if total > 0 {
                        (aligned as f64) * 100.0 / (total as f64)
                    } else {
                        0.0
                    };
                    tracing::info!(
                        aligned_hits = aligned,
                        unaligned_fallbacks = unaligned,
                        aligned_pct = format_args!("{aligned_pct:.4}%"),
                        veh_emulated = emulated,
                        veh_queries = QUERIES.load(Relaxed),
                        "clzero thunk stats"
                    );
                }
            });
    });
}

/// Emits canonical x86-64 NOP instructions filling `buf`.
#[cfg(windows)]
fn fill_nops(mut buf: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !buf.is_empty() {
        let n = buf.len().min(NOPS.len());
        buf[..n].copy_from_slice(NOPS[n - 1]);
        buf = &mut buf[n..];
    }
}

/// Emits `lock inc qword ptr [rip + disp32]` targeting `counter_off` relative
/// to the start of the thunk block. Preserves all GPRs, XMMs, and stack.
#[cfg(windows)]
fn emit_lock_inc_rip(code: &mut Vec<u8>, thunk_offset: usize, counter_off: usize) {
    // `F0 48 FF 05 disp32` is 8 bytes.
    let next_rip = thunk_offset + code.len() + 8;
    let disp = i32::try_from(counter_off as i64 - next_rip as i64)
        .expect("clzero thunk counter within rip-rel32 reach");
    code.extend_from_slice(&[0xF0, 0x48, 0xFF, 0x05]);
    code.extend_from_slice(&disp.to_le_bytes());
}

/// Builds a leaf native x86-64 zeroing thunk for `Op::ZeroLoop { limit }`:
/// - Fast path (`rax & 63 == 0`): zeroes 64 bytes/iteration with eight 64-bit
///   immediate stores (no scratch registers, no stack frame, no XMM touch),
///   advances `rax` by `0x40`, runs `cmp rax, <limit>`, and returns with exact
///   hardware flags.
/// - Cold fallback (`rax & 63 != 0`): executes the original `clzero` loop so
///   the VEH handler preserves cache-line masking semantics.
///
/// When `stats_page_offset` is `Some(off)`, each path emits a single
/// `lock inc qword ptr [rip + disp32]` before its loop (counting calls, not
/// iterations) into the adjacent writable counter page without touching any
/// register or final `cmp` flags.
#[cfg(windows)]
fn build_zero_loop_thunk(
    limit: u8,
    thunk_offset: usize,
    stats_page_offset: Option<usize>,
) -> Vec<u8> {
    debug_assert!(limit != 0 && limit != 4 && limit < 16);
    let cmp_rex = 0x48u8 | ((limit >> 3) << 2);
    let cmp_modrm = 0xC0u8 | ((limit & 7) << 3);

    let mut code = Vec::with_capacity(112);
    // test al, 0x3f; jnz .unaligned (displacement patched below)
    code.extend_from_slice(&[0xA8, 0x3F, 0x75, 0x00]);
    let jnz_disp_at = code.len() - 1;

    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(&mut code, thunk_offset, stats_off + THUNK_ALIGNED_HITS_OFFSET);
    }

    // .aligned_loop:
    let aligned_start = code.len();
    // mov qword ptr [rax], 0
    code.extend_from_slice(&[0x48, 0xC7, 0x00, 0, 0, 0, 0]);
    // mov qword ptr [rax + disp8], 0 for disp8 in 8, 16, ..., 56
    for off in [8u8, 16, 24, 32, 40, 48, 56] {
        code.extend_from_slice(&[0x48, 0xC7, 0x40, off, 0, 0, 0, 0]);
    }
    // add rax, 0x40
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]);
    // cmp rax, <limit>
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]);
    // jb .aligned_loop
    let aligned_rel = (aligned_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, aligned_rel as i8 as u8]);
    // ret
    code.push(0xC3);

    // .unaligned:
    let unaligned_entry = code.len();
    let jnz_rel = (unaligned_entry as isize) - ((jnz_disp_at as isize) + 1);
    code[jnz_disp_at] = jnz_rel as i8 as u8;
    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(
            &mut code,
            thunk_offset,
            stats_off + THUNK_UNALIGNED_FALLBACKS_OFFSET,
        );
    }
    // .unaligned_loop: clzero; add rax, 0x40; cmp rax, <limit>; jb .unaligned_loop; ret
    let unaligned_loop_start = code.len();
    code.extend_from_slice(&[0x0F, 0x01, 0xFC]);
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]);
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]);
    let unaligned_rel = (unaligned_loop_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, unaligned_rel as i8 as u8]);
    code.push(0xC3);

    debug_assert!(code.len() <= ZERO_THUNK_SIZE);
    code
}

/// Writes one zeroing thunk per valid limit register (`1..16`, excluding `rsp`)
/// into `block` (page 0, sealed `PAGE_EXECUTE_READ`). When `with_stats` is
/// true, `block` must span two pages (8 KiB) so page 1 stays `PAGE_READWRITE`
/// for the aligned/unaligned hit counters.
#[cfg(windows)]
fn emit_zero_thunks(block: *mut u8, with_stats: bool) -> anyhow::Result<usize> {
    let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
    // SAFETY: `block` is a fresh writable allocation (4 KiB, or 8 KiB when
    // `with_stats` is true) from `crate::tls::near_block`.
    unsafe {
        std::ptr::write_bytes(block, 0xCC, 4096);
        if with_stats {
            std::ptr::write_bytes(block.add(THUNK_STATS_PAGE_OFFSET), 0, 4096);
        }
    }
    for reg in 1..16u8 {
        if reg == 4 {
            continue;
        }
        let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
        let code = build_zero_loop_thunk(reg, thunk_offset, stats_off);
        // SAFETY: `16 * ZERO_THUNK_SIZE = 2048 <= 4096`, and page 0 is writable.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), block.add(thunk_offset), code.len());
        }
    }
    let mut old = 0;
    // SAFETY: sealing page 0 of our allocation as execute-read (W^X).
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        anyhow::bail!(
            "VirtualProtect(clzero thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: flushing the executable page we just wrote.
    unsafe { FlushInstructionCache(GetCurrentProcess(), block as _, 4096) };
    Ok(block as usize)
}

/// Finds all patchable `Op::ZeroLoop` sites in `code` (mapped at `at`),
/// returning `(offset, byte_len, limit_reg)`.
#[cfg(windows)]
fn find_zero_loops(code: &[u8], at: usize) -> Vec<(usize, usize, u8)> {
    let mut sites = Vec::new();
    let mut i = 0;
    while i + 12 <= code.len() {
        if code[i] == 0x0F && code[i + 1] == 0x01 && code[i + 2] == 0xFC {
            // Skip `67 0F 01 FC` (`clzerod`, 32-bit address override).
            if i > 0 && code[i - 1] == 0x67 {
                i += 3;
                continue;
            }
            let end = (i + WINDOW).min(code.len());
            let ip = (at + i) as u64;
            let decoded = classify(&code[i..end], ip);
            if let Some(Op::ZeroLoop { limit }) = decoded.op {
                let len = (decoded.next - ip) as usize;
                if limit != 0 && limit != 4 && limit < 16 && len >= 5 && i + len <= code.len() {
                    sites.push((i, len, limit as u8));
                    i += len;
                    continue;
                }
            }
        }
        i += 1;
    }
    sites
}

/// Rewrites every discovered `ZeroLoop` site in `code` (at `at`) into
/// `call thunks[limit]` + canonical NOPs.
#[cfg(windows)]
fn patch_zero_loop_sites(
    code: &mut [u8],
    at: usize,
    thunks: usize,
    sites: &[(usize, usize, u8)],
) -> anyhow::Result<usize> {
    for &(off, len, limit) in sites {
        let target = thunks + usize::from(limit) * ZERO_THUNK_SIZE;
        let rel = target as i64 - (at + off + 5) as i64;
        let Ok(rel) = i32::try_from(rel) else {
            anyhow::bail!("clzero thunk out of rel32 reach");
        };
        code[off] = 0xE8;
        code[off + 1..off + 5].copy_from_slice(&rel.to_le_bytes());
        fill_nops(&mut code[off + 5..off + len]);
    }
    Ok(sites.len())
}

/// On hosts without native `CLZERO`, rewrites every `clzero` zeroing loop in
/// executable sections of the freshly mapped image into a `call` to a native
/// register-preserving zeroing thunk, eliminating `#UD` VEH traps and
/// `NtQueryVirtualMemory` overhead.
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title code is
/// running in it yet.
#[cfg(windows)]
pub(crate) unsafe fn patch_clzero_loops(
    base: usize,
    info: &larp_pe::ImageInfo,
) -> anyhow::Result<usize> {
    if host_has_clzero() {
        return Ok(0);
    }
    maybe_start_clzero_stats_reporter();
    if !clzero_patch_enabled() {
        return Ok(0);
    }
    let mut section_sites: Vec<(usize, usize, Vec<(usize, usize, u8)>)> = Vec::new();
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        if len < 12 {
            continue;
        }
        // SAFETY: executable section of the mapped image; readable.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let sites = find_zero_loops(code, start);
        if !sites.is_empty() {
            section_sites.push((start, len, sites));
        }
    }
    if section_sites.is_empty() {
        return Ok(0);
    }
    let with_stats = clzero_stats_enabled();
    let block_len = if with_stats { 8192 } else { 4096 };
    let block = crate::tls::near_block(base, info.size_of_image as usize, block_len)?;
    let thunks = emit_zero_thunks(block, with_stats)?;
    if with_stats {
        THUNK_STATS_PAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(thunks + THUNK_STATS_PAGE_OFFSET);
    }
    let mut patched = 0;
    for (start, len, sites) in section_sites {
        let mut old = 0;
        // SAFETY: executable section of the mapped image.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(clzero code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        let res = patch_zero_loop_sites(code, start, thunks, &sites);
        // SAFETY: restoring the section protection and flushing I-cache.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
        patched += res?;
    }
    tracing::info!(
        patched,
        stats = with_stats,
        "clzero: patched zeroing loops into native thunks"
    );
    Ok(patched)
}

#[cfg(all(test, windows))]
mod clzero_patch_tests {
    use super::*;

    #[test]
    fn zero_loop_thunks_decode_cleanly_for_all_limit_regs() {
        for with_stats in [false, true] {
            let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
            for reg in 1..16u8 {
                if reg == 4 {
                    continue;
                }
                let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
                let bytes = build_zero_loop_thunk(reg, thunk_offset, stats_off);
                assert!(bytes.len() <= ZERO_THUNK_SIZE);
                if with_stats {
                    let base_ip = 0x10_0000u64;
                    let mut dec = Decoder::with_ip(
                        64,
                        &bytes,
                        base_ip + thunk_offset as u64,
                        DecoderOptions::NONE,
                    );
                    let mut inc_targets = Vec::new();
                    while dec.can_decode() {
                        let ins = dec.decode();
                        assert_ne!(dec.last_error(), DecoderError::InvalidInstruction);
                        if ins.code() == Code::Inc_rm64 && ins.has_lock_prefix() {
                            inc_targets.push(ins.ip_rel_memory_address() - base_ip);
                        }
                    }
                    assert_eq!(
                        inc_targets,
                        vec![
                            (THUNK_STATS_PAGE_OFFSET + THUNK_ALIGNED_HITS_OFFSET) as u64,
                            (THUNK_STATS_PAGE_OFFSET + THUNK_UNALIGNED_FALLBACKS_OFFSET) as u64,
                        ],
                        "reg={reg} stats counter targets"
                    );
                }
                // Verify the cold unaligned tail decodes as Op::ZeroLoop { limit: reg }.
                let clzero_pos = bytes
                    .windows(3)
                    .position(|w| w == [0x0F, 0x01, 0xFC])
                    .expect("cold unaligned clzero loop present");
                let d = classify(&bytes[clzero_pos..], 0x1000 + clzero_pos as u64);
                assert_eq!(d.op, Some(Op::ZeroLoop { limit: usize::from(reg) }));
            }
        }
    }

    #[test]
    fn find_and_patch_zero_loops_rewrites_matching_site_and_skips_clzerod() {
        // clzero; add rax, 0x40; cmp rax, rdx; jb -12
        let loop_bytes: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x39, 0xD0, // cmp rax, rdx
            0x72, 0xF4, // jb -12
        ];
        // 67 0F 01 FC followed by the same tail must NOT be patched as 64-bit clzero.
        let mut buf = vec![0x90u8; 64];
        buf[4] = 0x67;
        buf[5..17].copy_from_slice(&loop_bytes);
        buf[24..36].copy_from_slice(&loop_bytes);

        let at = 0x0000_7FF6_8000_0000usize;
        let thunks = 0x0000_7FF6_8010_0000usize;
        let sites = find_zero_loops(&buf, at);
        assert_eq!(sites, vec![(24, 12, 2)]);

        let count = patch_zero_loop_sites(&mut buf, at, thunks, &sites).unwrap();
        assert_eq!(count, 1);
        assert_eq!(buf[24], 0xE8);
        let expected_rel = (thunks + 2 * ZERO_THUNK_SIZE) as i64 - (at + 24 + 5) as i64;
        assert_eq!(&buf[25..29], &i32::try_from(expected_rel).unwrap().to_le_bytes());
        // Remaining 7 bytes are a canonical 7-byte NOP.
        assert_eq!(&buf[29..36], &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00]);
        // Untouched clzerod site.
        assert_eq!(&buf[5..17], &loop_bytes);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn native_zero_thunk_executes_and_zeroes_aligned_range_preserving_regs() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: allocate one page for the thunk table.
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();
        // Test with limit in rdx (reg 2) over 5 cache lines surrounded by sentinel bytes.
        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 7]);
        let mut buf = AlignedBuf([0xA5; 64 * 7]);
        let start = buf.0.as_mut_ptr().wrapping_add(64) as u64;
        let limit = buf.0.as_mut_ptr().wrapping_add(64 * 6) as u64;
        let thunk_addr = base + 2 * ZERO_THUNK_SIZE;
        let end_rax: u64;
        let out_rdx: u64;
        let out_r8: u64;
        let zf_set: u8;
        // SAFETY: `thunk_addr` is a sealed executable thunk for limit=rdx; `start..limit`
        // is valid aligned writable memory inside `buf`.
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                "sete cl",
                thunk = in(reg) thunk_addr,
                inout("rax") start => end_rax,
                inout("rdx") limit => out_rdx,
                inout("r8") 0x1234_5678_9ABC_DEF0u64 => out_r8,
                out("cl") zf_set,
            );
        }
        assert_eq!(end_rax, limit);
        assert_eq!(out_rdx, limit);
        assert_eq!(out_r8, 0x1234_5678_9ABC_DEF0);
        assert_eq!(zf_set, 1, "final cmp rax, rdx should set ZF when equal");
        assert!(buf.0[..64].iter().all(|&b| b == 0xA5), "leading guard intact");
        assert!(buf.0[64..64 * 6].iter().all(|&b| b == 0), "target lines zeroed");
        assert!(buf.0[64 * 6..].iter().all(|&b| b == 0xA5), "trailing guard intact");
        // SAFETY: frees the test page allocated above.
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn zero_thunk_stats_count_aligned_hits_and_unaligned_fallbacks() {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            AddVectoredExceptionHandler, RemoveVectoredExceptionHandler,
        };
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };

        // SAFETY: allocate two adjacent pages outside the image:
        // page 0 = RX thunks, page 1 = RW counters.
        let block = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                8192,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        assert!(!block.is_null());
        let base = emit_zero_thunks(block, true).unwrap();
        let stats_base = base + THUNK_STATS_PAGE_OFFSET;
        // SAFETY: page 1 of our 8 KiB allocation holds two zero-initialized `AtomicU64`s.
        let read_stats = || unsafe {
            (
                AtomicU64::from_ptr((stats_base + THUNK_ALIGNED_HITS_OFFSET) as *mut u64)
                    .load(Relaxed),
                AtomicU64::from_ptr((stats_base + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64)
                    .load(Relaxed),
            )
        };

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 6]);
        let mut buf = AlignedBuf([0x5A; 64 * 6]);
        let thunk_rdx = base + 2 * ZERO_THUNK_SIZE;
        let thunk_r12 = base + 12 * ZERO_THUNK_SIZE;

        // 1. Aligned call (3 cache lines): increments aligned_hits once.
        let start_a = buf.0.as_mut_ptr().wrapping_add(64) as u64;
        let limit_a = buf.0.as_mut_ptr().wrapping_add(64 * 4) as u64;
        let end_a: u64;
        // SAFETY: `thunk_rdx` is a sealed thunk for limit=rdx; `start_a..limit_a` is valid.
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                thunk = in(reg) thunk_rdx,
                inout("rax") start_a => end_a,
                in("rdx") limit_a,
            );
        }
        assert_eq!(end_a, limit_a);
        assert_eq!(read_stats(), (1, 0));
        assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
        assert!(buf.0[64..64 * 4].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 4..].iter().all(|&b| b == 0x5A));

        // 2. Forced-unaligned calls through the real production VEH (`crash::handler`):
        //    executes `clzero` from the allocated thunk page (outside the image),
        //    traps into `crash::handler` -> `console_insn::emulate` on non-CLZERO CPUs,
        //    and increments `unaligned_fallbacks`.
        // SAFETY: installs the crate's production VEH handler for the duration of these calls.
        let veh = unsafe { AddVectoredExceptionHandler(1, Some(crate::crash::handler)) };
        assert!(!veh.is_null());
        let mut expected_unaligned = 0u64;
        for &off in &[1usize, 7, 63] {
            buf.0.fill(0x5A);
            let emulated_before = EMULATED.load(Relaxed);
            let start_u = buf.0.as_mut_ptr().wrapping_add(64 + off) as u64;
            let limit_u = buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64;
            let end_u: u64;
            let zf_set: u8;
            // SAFETY: `thunk_rdx` is a sealed thunk for limit=rdx; lines 1..3 are valid.
            unsafe {
                std::arch::asm!(
                    "call {thunk}",
                    "sete cl",
                    thunk = in(reg) thunk_rdx,
                    inout("rax") start_u => end_u,
                    in("rdx") limit_u,
                    out("cl") zf_set,
                );
            }
            expected_unaligned += 1;
            assert_eq!(end_u, limit_u, "rdx off={off}");
            assert_eq!(zf_set, 1, "rdx off={off} final ZF");
            assert_eq!(read_stats(), (1, expected_unaligned));
            if !host_has_clzero() {
                assert!(
                    EMULATED.load(Relaxed) > emulated_before,
                    "expected production VEH to emulate clzero at thunk RIP (off={off})"
                );
            }
            assert!(buf.0[..64].iter().all(|&b| b == 0x5A), "line 0 untouched");
            assert!(buf.0[64..64 * 3].iter().all(|&b| b == 0), "lines 1..3 zeroed");
            assert!(buf.0[64 * 3..].iter().all(|&b| b == 0x5A), "line 3+ untouched");
        }

        // Also exercise a REX-extended limit register (r12) through production VEH.
        buf.0.fill(0x5A);
        let emulated_before = EMULATED.load(Relaxed);
        let start_r12 = buf.0.as_mut_ptr().wrapping_add(64 + 13) as u64;
        let limit_r12 = buf.0.as_mut_ptr().wrapping_add(64 * 4 + 13) as u64;
        let end_r12: u64;
        // SAFETY: `thunk_r12` is a sealed thunk for limit=r12; lines 1..4 are valid.
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                thunk = in(reg) thunk_r12,
                inout("rax") start_r12 => end_r12,
                in("r12") limit_r12,
            );
        }
        expected_unaligned += 1;
        // SAFETY: removes the VEH handler installed above.
        unsafe { RemoveVectoredExceptionHandler(veh) };
        assert_eq!(end_r12, limit_r12);
        assert_eq!(read_stats(), (1, expected_unaligned));
        if !host_has_clzero() {
            assert!(
                EMULATED.load(Relaxed) > emulated_before,
                "expected production VEH to emulate r12 thunk clzero"
            );
        }
        assert!(buf.0[..64].iter().all(|&b| b == 0x5A), "r12 line 0 untouched");
        assert!(buf.0[64..64 * 4].iter().all(|&b| b == 0), "r12 lines 1..4 zeroed");
        assert!(buf.0[64 * 4..].iter().all(|&b| b == 0x5A), "r12 line 4+ untouched");

        // SAFETY: frees the 8 KiB test allocation.
        unsafe { VirtualFree(block as _, 0, MEM_RELEASE) };
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn forced_unaligned_thunk_clzero_emulates_through_emulate_on_any_cpu() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };

        // SAFETY: allocate one page outside the image for sealed RX thunks.
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 6]);
        let mut buf = AlignedBuf([0x5A; 64 * 6]);

        // Deterministic direct test of `emulate(&mut ctx)` with `ctx.Rip` pointing at
        // the cold `clzero` inside the allocated thunk page (runs even on AMD CPUs
        // where hardware `clzero` would not trap into VEH).
        for &reg in &[2u8, 9, 12, 15] {
            let thunk_start = base + usize::from(reg) * ZERO_THUNK_SIZE;
            // SAFETY: `thunk_start..thunk_start + ZERO_THUNK_SIZE` is readable RX code.
            let thunk_bytes = unsafe {
                std::slice::from_raw_parts(thunk_start as *const u8, ZERO_THUNK_SIZE)
            };
            let clzero_off = thunk_bytes
                .windows(3)
                .position(|w| w == [0x0F, 0x01, 0xFC])
                .expect("cold clzero present in thunk");
            let clzero_rip = (thunk_start + clzero_off) as u64;

            for &(off, align_limit) in &[(1usize, false), (7, true), (63, false)] {
                buf.0.fill(0x5A);
                let start_u = buf.0.as_mut_ptr().wrapping_add(64 + off) as u64;
                let limit_u = if align_limit {
                    buf.0.as_mut_ptr().wrapping_add(64 * 3) as u64
                } else {
                    buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64
                };
                // SAFETY: plain-data CONTEXT zero-initialized for emulation.
                let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
                ctx.Rip = clzero_rip;
                ctx.Rax = start_u;
                *gpr(&mut ctx, usize::from(reg)).expect("valid limit reg") = limit_u;

                let emulated_before = EMULATED.load(Relaxed);
                // SAFETY: `ctx.Rip` points to a valid `clzero` loop in the sealed thunk page,
                // and `ctx.Rax..limit_u` lies within writable `buf`.
                let status = unsafe { emulate(&mut ctx) };
                assert_eq!(status, -1, "emulate must handle thunk clzero (reg={reg}, off={off})");
                assert!(
                    EMULATED.load(Relaxed) > emulated_before,
                    "EMULATED must increment (reg={reg}, off={off})"
                );
                // `emulate` advances `ctx.Rip` to the thunk's trailing `ret` (0xC3).
                // SAFETY: `ctx.Rip` is inside the readable thunk page.
                assert_eq!(unsafe { *(ctx.Rip as *const u8) }, 0xC3, "rip at ret");
                let expected_rax = buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64;
                assert_eq!(ctx.Rax, expected_rax, "reg={reg}, off={off}");
                assert_eq!(ctx.EFlags & CF, 0, "loop finished so CF=0");
                assert_eq!(
                    ctx.EFlags & ZF != 0,
                    !align_limit,
                    "ZF matches final cmp rax, limit (reg={reg}, off={off})"
                );
                assert!(buf.0[..64].iter().all(|&b| b == 0x5A), "line 0 untouched");
                assert!(buf.0[64..64 * 3].iter().all(|&b| b == 0), "lines 1..3 zeroed");
                assert!(buf.0[64 * 3..].iter().all(|&b| b == 0x5A), "line 3+ untouched");
            }
        }

        // SAFETY: frees the thunk page allocated above.
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod resident_tests {
    use super::*;

    /// 16 pages reserved, the first 8 committed read-write and touched: a
    /// resident run that ends at `base + 8 pages` whatever other test threads
    /// do to the heap.
    #[cfg(windows)]
    struct Fixed(u64);

    #[cfg(windows)]
    impl Fixed {
        fn new() -> Self {
            use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc};
            // SAFETY: fresh reservation of our own, released in `drop`.
            let base = unsafe {
                let size = 16 * PAGE as usize;
                let base = VirtualAlloc(std::ptr::null(), size, MEM_RESERVE, PAGE_NOACCESS);
                assert!(!base.is_null());
                let committed = VirtualAlloc(base, 8 * PAGE as usize, MEM_COMMIT, PAGE_READWRITE);
                assert!(!committed.is_null());
                std::ptr::write_bytes(base.cast::<u8>(), 1, 8 * PAGE as usize);
                base as u64
            };
            Fixed(base)
        }

        fn end(&self) -> u64 {
            self.0 + 8 * PAGE
        }
    }

    #[cfg(windows)]
    impl Drop for Fixed {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            // SAFETY: made by `new`, released once.
            unsafe { VirtualFree(self.0 as *mut _, 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn resident_writable_reads_valid_and_protection() {
        let page = |valid: u64, protect: u64| valid | protect << 4;
        assert!(resident_writable(page(1, 0x04)));
        assert!(resident_writable(page(1, 0x40)));
        assert!(
            resident_writable(page(1, 0x04 | 0x400)),
            "write-combined read-write"
        );
        assert!(!resident_writable(page(0, 0x04)), "not in the working set");
        assert!(
            !resident_writable(page(1, 0x02)),
            "read-only (a guarded block)"
        );
        assert!(!resident_writable(page(1, 0x04 | 0x100)), "a guard page");
        assert!(!resident_writable(page(1, 0x08)), "copy-on-write");
        // Share count, shared and node bits around the protection change nothing.
        assert!(resident_writable(
            page(1, 0x04) | 0b1110 | 1 << 15 | 0x3f << 16
        ));
    }

    #[cfg(windows)]
    #[test]
    fn resident_writable_end_takes_touched_heap_pages_only() {
        let fixed = Fixed::new();
        let at = fixed.0 + 100;
        let end = resident_writable_end(at);
        assert_eq!(end, Some(fixed.end()), "the 8 touched pages, not the reserved rest");
        assert!(resident_writable_end(0x10).is_none(), "the null page");
        let code = resident_writable_end as *const () as usize as u64;
        assert!(
            resident_writable_end(code).is_none(),
            "code is not writable"
        );
    }

    /// A resident run answers from the thread's one run entry, not from a
    /// region slot: walking many runs leaves the remembered regions alone.
    #[cfg(windows)]
    #[test]
    fn a_resident_run_takes_no_region_slot() {
        let fixed = Fixed::new();
        let (at, end) = (fixed.0, fixed.end());
        REGIONS.with(|r| r.set(Regions::EMPTY));
        RUN.with(|r| r.set((0, 0, 0)));
        assert_eq!(writable_end(at), Some(end), "the 8 touched pages");
        let (start, run_end, uses) = RUN.with(|r| r.get());
        assert_eq!((start, run_end, uses), (at, end, REGION_USES));
        assert!(
            REGIONS.with(|r| r.get().slots.iter().all(|s| s.2 == 0)),
            "no region slot taken"
        );
        // Asked again inside the run, the answer is the run's own, one use spent.
        assert_eq!(writable_end(at + 64), Some(end));
        assert_eq!(RUN.with(|r| r.get().2), REGION_USES - 1);
        // Spent, it is asked again rather than trusted.
        RUN.with(|r| r.set((start, end, 0)));
        assert_eq!(writable_end(at), Some(end));
        assert_eq!(RUN.with(|r| r.get().2), REGION_USES, "a fresh answer");
    }
}
