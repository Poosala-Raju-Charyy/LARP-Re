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
use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS, FlushInstructionCache, M128A,
};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_FREE, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY,
    PAGE_READWRITE, PAGE_WRITECOMBINE, PAGE_WRITECOPY, VirtualAlloc, VirtualFree, VirtualProtect,
    VirtualQuery,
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
    /// A short jump over a `clwb` ([`jump_over`]) or a near jump to a `clzero`
    /// stub ([`patch_clzero_loop`]): another thread replaced the instruction
    /// after this one faulted on it, so the thread resumes at the same address.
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
            Op::Replaced => ("replaced instruction", 1 << 9),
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
        Code::Jmp_rel32_64 if ins.len() == 5 && in_stubs(ins.near_branch_target()) => {
            Some(Op::Replaced)
        }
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
/// A thread is replacing a `clwb` (see [`jump_over`]), a 12-byte `clzero`
/// loop (see [`patch_clzero_loop`]), a wait instruction ([`patch_wait`]), or
/// an `insertq` ([`insertq_thunk`]).
#[cfg(windows)]
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Reads the opt-in `clzero` patching switch and decides, once and before any
/// title code runs, whether `monitorx` and `mwaitx` are patched where they fault:
/// when the host lacks them (on one that has them they never fault) and
/// [`PATCH_WAITS`] is not off.
#[cfg(windows)]
pub(crate) fn configure() {
    insertq_thunk::configure();
    let _ = patches_clzero();
    ensure_zero_backstop();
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

#[cfg(any(windows, test))]
const MAX_STUB_RESERVE: usize = 256;
#[cfg(windows)]
const STUBS_LEN: usize = 64 << 10;
#[cfg(windows)]
const MAX_POOLS: usize = 32;
#[cfg(windows)]
const MAX_SITES: usize = 1024;

/// Fixed-capacity stack buffer for encoded replacement stubs, avoiding heap
/// allocations while holding `STUBS`.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct StubCode {
    bytes: [u8; MAX_STUB_RESERVE],
    len: usize,
}

#[cfg(any(windows, test))]
impl StubCode {
    const fn new() -> Self {
        Self {
            bytes: [0; MAX_STUB_RESERVE],
            len: 0,
        }
    }

    fn push(&mut self, byte: u8) -> Option<()> {
        *self.bytes.get_mut(self.len)? = byte;
        self.len += 1;
        Some(())
    }

    fn extend(&mut self, slice: &[u8]) -> Option<()> {
        let end = self.len.checked_add(slice.len())?;
        self.bytes.get_mut(self.len..end)?.copy_from_slice(slice);
        self.len = end;
        Some(())
    }

    fn len(&self) -> usize {
        self.len
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Executable stub pools (`(base, used)`) and built per-site stubs (`(at, stub)`)
/// stored inline so `in_stubs()` and `put_stub_in()` never allocate on the heap
/// under `STUBS` (preventing heap-lock inversion if a thread faults inside the
/// process allocator).
#[cfg(windows)]
struct StubStore {
    pools: [(usize, usize); MAX_POOLS],
    pool_len: usize,
    sites: [(u64, u64); MAX_SITES],
    site_len: usize,
}

#[cfg(windows)]
impl StubStore {
    const fn new() -> Self {
        Self {
            pools: [(0, 0); MAX_POOLS],
            pool_len: 0,
            sites: [(0, 0); MAX_SITES],
            site_len: 0,
        }
    }

    fn pools(&self) -> &[(usize, usize)] {
        &self.pools[..self.pool_len]
    }

    fn sites(&self) -> &[(u64, u64)] {
        &self.sites[..self.site_len]
    }

    fn push_pool(&mut self, pool: (usize, usize)) -> Option<usize> {
        let idx = self.pool_len;
        *self.pools.get_mut(idx)? = pool;
        self.pool_len = idx + 1;
        Some(idx)
    }

    fn pop_pool(&mut self) -> Option<(usize, usize)> {
        if self.pool_len == 0 {
            return None;
        }
        self.pool_len -= 1;
        Some(self.pools[self.pool_len])
    }

    fn push_site(&mut self, site: (u64, u64)) -> bool {
        let Some(slot) = self.sites.get_mut(self.site_len) else {
            return false;
        };
        *slot = site;
        self.site_len += 1;
        true
    }
}

#[cfg(windows)]
static STUBS: std::sync::Mutex<StubStore> = std::sync::Mutex::new(StubStore::new());

/// Opt-in switch for replacing hot `clzero` zeroing loops with native plain
/// stores / `rep stosb` (`LARP_PATCH_CLZERO`, default off / `0`;
/// `1`, `on`, `true`, `yes` enable).
pub fn patches_clzero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_PATCH_CLZERO");
        if on {
            tracing::info!(
                "console instructions: LARP_PATCH_CLZERO=1, hot clzero loops patched to native stores on !clzero CPUs"
            );
        }
        on
    })
}

/// True if `addr` lies inside one of our allocated stub pools.
/// Uses a blocking lock (nothing held under `STUBS` allocates or faults) so a
/// concurrent late-faulting thread never misses a valid stub due to contention.
#[cfg(any(windows, test))]
fn in_stubs(addr: u64) -> bool {
    #[cfg(windows)]
    {
        let store = STUBS.lock().unwrap_or_else(|e| e.into_inner());
        in_stubs_store(&store, addr)
    }
    #[cfg(not(windows))]
    {
        let _ = addr;
        false
    }
}

#[cfg(windows)]
fn in_stubs_store(store: &StubStore, addr: u64) -> bool {
    let addr = addr as usize;
    store
        .pools()
        .iter()
        .any(|&(base, used)| addr >= base && addr < base + used)
}

#[cfg(not(any(windows, test)))]
fn in_stubs(_addr: u64) -> bool {
    false
}

/// `jmp rel32` from `at` to `to`, if reachable within signed 32-bit displacement.
#[cfg(any(windows, test))]
fn jmp_rel32(at: u64, to: u64) -> Option<[u8; 5]> {
    let rel = i32::try_from((to as i128) - (at as i128 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// Builds a plain-store replacement stub at `stub` for a 12-byte `clzero` loop
/// at `at` (`clzero; add rax, 0x40; cmp rax, limit; jb at`), preserving every
/// register and arithmetic flag, then jumping back to `at + 12`.
///
/// The 64-byte-aligned fast path (`(rax & 63) == 0`) executes zero stack ops so
/// `RSP` stays invariant for leaf unwinders; unaligned inputs fall back to a
/// hoisted single `push`/`pop` of a scratch register disjoint from `limit`.
/// Supports any GPR `limit` in `1..=15` except `4` (`RSP`, shifted on unaligned
/// fallback) and both `0x39`/`0x3B` original comparison encodings.
#[cfg(any(windows, test))]
fn clzero_stub(at: u64, stub: u64, limit: usize) -> Option<StubCode> {
    if limit == 0 || limit == 4 || limit >= 16 {
        return None;
    }
    let ext = u8::from(limit >= 8);
    let low = (limit & 7) as u8;
    let cmp = [0x48 | (ext << 2), 0x39, 0xc0 | (low << 3)];
    let mut code = StubCode::new();

    // Fast path when `rax` is 64-byte aligned (the common case in title calls):
    // zero `[rax .. rax + 64)` directly with no stack writes or `RSP` changes.
    code.extend(&[0xa8, 0x3f])?; // test al, 0x3f
    let jnz_disp_off = code.len() + 1;
    code.extend(&[0x75, 0x00])?; // jnz unaligned (patched below)

    let aligned_loop = code.len();
    code.extend(&[0x48, 0xc7, 0x00, 0, 0, 0, 0])?; // mov qword [rax], 0
    for k in 1u8..8 {
        code.extend(&[0x48, 0xc7, 0x40, k * 8, 0, 0, 0, 0])?; // mov qword [rax + 8*k], 0
    }
    code.extend(&[0x48, 0x83, 0xc0, 0x40])?; // add rax, 0x40
    code.extend(&cmp)?; // cmp rax, limit
    let aligned_back = -((code.len() - aligned_loop) as isize + 2);
    code.extend(&[0x72, i8::try_from(aligned_back).ok()? as u8])?; // jb aligned_loop
    let aligned_end = stub + code.len() as u64;
    code.extend(&jmp_rel32(aligned_end, at + 12)?)?;

    // Unaligned `rax`: hoist one scratch push/pop outside the loop and align down per line.
    let unaligned_off = code.len();
    let jnz_rel = unaligned_off.checked_sub(jnz_disp_off + 1)?;
    code.bytes[jnz_disp_off] = i8::try_from(jnz_rel).ok()? as u8;

    let scratch: u8 = if limit == 1 { 2 } else { 1 }; // RDX when limit == RCX, else RCX
    code.push(0x50 + scratch)?; // push scratch
    let unaligned_loop = code.len();
    code.extend(&[0x48, 0x89, 0xc0 + scratch])?; // mov scratch, rax
    code.extend(&[0x48, 0x83, 0xe0 + scratch, 0xc0])?; // and scratch, -64
    code.extend(&[0x48, 0xc7, scratch, 0, 0, 0, 0])?; // mov qword [scratch], 0
    for k in 1u8..8 {
        code.extend(&[0x48, 0xc7, 0x40 + scratch, k * 8, 0, 0, 0, 0])?; // mov qword [scratch + 8*k], 0
    }
    code.extend(&[0x48, 0x83, 0xc0, 0x40])?; // add rax, 0x40
    code.extend(&cmp)?; // cmp rax, limit
    let unaligned_back = -((code.len() - unaligned_loop) as isize + 2);
    code.extend(&[0x72, i8::try_from(unaligned_back).ok()? as u8])?; // jb unaligned_loop
    code.push(0x58 + scratch)?; // pop scratch (preserves RFLAGS)
    let unaligned_end = stub + code.len() as u64;
    code.extend(&jmp_rel32(unaligned_end, at + 12)?)?;
    Some(code)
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
        if retry_undecoded(
            PATCHING.load(Relaxed) || patches_clzero(),
            replacing,
            WAIT_SITES.find(rip),
        ) {
            return -1;
        }
        // An `insertq` this thread faulted on became a call meanwhile: run it.
        return if insertq_thunk::resumes(rip) { -1 } else { 0 };
    };
    // SAFETY: forwarded from the caller.
    if !unsafe { apply(ctx, op, decoded.next, &bytes) } {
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
unsafe fn apply(ctx: &mut CONTEXT, op: Op, next: u64, bytes: &[u8; WINDOW]) -> bool {
    match op {
        Op::Clzero { addr32 } => {
            let address = if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            };
            let line = address & !(LINE - 1);
            if writable_end(line).is_some() {
                // SAFETY: the line lies in a region Windows said is writable
                // (lines are aligned, regions are whole pages).
                unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
            } else if !unsafe { zero_through_fault(line) } {
                return false;
            }
        }
        Op::ZeroLoop { limit } => {
            let Some(limit_val) = gpr(ctx, limit).map(|r| *r) else {
                return false;
            };
            let rip = ctx.Rip;
            // SAFETY: forwarded from the caller.
            if !unsafe { zero(ctx, limit_val, next) } {
                return false;
            }
            if patches_clzero() && next.wrapping_sub(rip) == 12 {
                let expected = [bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]];
                // SAFETY: `rip` is the 12-byte loop we just decoded and emulated.
                unsafe { patch_clzero_loop(rip, limit, expected) };
            }
            return true;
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
            // Committed `PAGE_READONLY` page (e.g., write-watch guard): zero one
            // line with a volatile store so the guard's VEH unprotects it.
            if !unsafe { zero_through_fault(line) } {
                break;
            }
            let run = zero_loop_run(rax, limit, 1);
            zeroed += LINE;
            rax = run.rax;
            flags = Some(run.flags);
            if !run.more {
                done = true;
                break;
            }
            continue;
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

#[cfg(all(windows, target_arch = "x86_64"))]
std::arch::global_asm!(
    ".global larp_clzero_try_zero_line",
    ".global larp_clzero_try_zero_line_start",
    ".global larp_clzero_try_zero_line_end",
    ".global larp_clzero_try_zero_line_fault",
    "larp_clzero_try_zero_line:",
    "    xor eax, eax",
    "larp_clzero_try_zero_line_start:",
    "    mov qword ptr [rcx], 0",
    "    mov qword ptr [rcx + 8], 0",
    "    mov qword ptr [rcx + 16], 0",
    "    mov qword ptr [rcx + 24], 0",
    "    mov qword ptr [rcx + 32], 0",
    "    mov qword ptr [rcx + 40], 0",
    "    mov qword ptr [rcx + 48], 0",
    "    mov qword ptr [rcx + 56], 0",
    "larp_clzero_try_zero_line_end:",
    "    ret",
    "larp_clzero_try_zero_line_fault:",
    "    mov eax, 1",
    "    ret",
);

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "C" {
    /// Zeroes 64 bytes at `line`; returns 0 on success or 1 if a store raised
    /// an unhandled access violation caught by [`ensure_zero_backstop`].
    fn larp_clzero_try_zero_line(line: *mut u8) -> u32;
    static larp_clzero_try_zero_line_start: u8;
    static larp_clzero_try_zero_line_end: u8;
    static larp_clzero_try_zero_line_fault: u8;
}

/// Registers a tail VEH (`First = 0`) before `crash::report_crashes` installs
/// its crash logger so write-watch handlers (`First = 1`) run first and unprotect
/// watched `PAGE_READONLY` blocks, while genuine non-watch `PAGE_READONLY`
/// faults inside [`larp_clzero_try_zero_line`] unwind cleanly back to
/// [`zero_through_fault`] returning `false` instead of crashing inside the VEH.
#[cfg(windows)]
fn ensure_zero_backstop() {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe extern "system" fn on_zero_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
            if info.is_null() {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            // SAFETY: Windows passes valid exception and context records.
            unsafe {
                let record = (*info).ExceptionRecord;
                let context = (*info).ContextRecord;
                if record.is_null()
                    || context.is_null()
                    || (*record).ExceptionCode != EXCEPTION_ACCESS_VIOLATION
                {
                    return EXCEPTION_CONTINUE_SEARCH;
                }
                let rip = (*context).Rip as usize;
                let start = std::ptr::addr_of!(larp_clzero_try_zero_line_start) as usize;
                let end = std::ptr::addr_of!(larp_clzero_try_zero_line_end) as usize;
                if (start..end).contains(&rip) {
                    (*context).Rip = std::ptr::addr_of!(larp_clzero_try_zero_line_fault) as u64;
                    return EXCEPTION_CONTINUE_EXECUTION;
                }
            }
            EXCEPTION_CONTINUE_SEARCH
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: tail VEH only redirects faults originating inside our
            // 64-byte leaf store routine back to its failure return.
            unsafe {
                AddVectoredExceptionHandler(0, Some(on_zero_fault));
            }
        });
    }
}

/// Zeroes one 64-byte line when `writable_end` refused a committed, non-guard
/// `PAGE_READONLY` page (e.g., `larp-gpu::watch`'s write-watch guard, where a
/// store raises an access violation that the `First = 1` watch VEH unprotects).
/// Returns `false` without faulting for `MEM_FREE`, `MEM_RESERVE`, `PAGE_GUARD`,
/// `PAGE_NOACCESS`, execute-protected pages, and genuine non-watch
/// `PAGE_READONLY` pages (caught by [`ensure_zero_backstop`]), so unhandled
/// faults stay at the title's `clzero` address.
///
/// # Safety
/// `line` is 64-byte aligned and came from a faulting `clzero` instruction.
#[cfg(windows)]
unsafe fn zero_through_fault(line: u64) -> bool {
    let Some(info) = query(line) else {
        return false;
    };
    let base_protect = info.Protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE);
    if info.State != MEM_COMMIT
        || (info.Protect & PAGE_GUARD) != 0
        || base_protect != PAGE_READONLY
    {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        ensure_zero_backstop();
        // SAFETY: `line` is 64-byte aligned on a committed, non-guard
        // `PAGE_READONLY` page; write-watch VEH (`First = 1`) handles watched
        // blocks, and genuine read-only faults are caught by `on_zero_fault`.
        unsafe { larp_clzero_try_zero_line(line as *mut u8) == 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = line;
        false
    }
}

/// Releases an unused outside-the-lock stub pool reservation on drop.
#[cfg(windows)]
struct PoolGuard {
    base: Option<usize>,
    release: unsafe fn(usize),
}

#[cfg(windows)]
impl PoolGuard {
    fn new(base: usize, release: unsafe fn(usize)) -> Self {
        Self {
            base: Some(base),
            release,
        }
    }

    fn take(&mut self) -> Option<usize> {
        self.base.take()
    }
}

#[cfg(windows)]
impl Drop for PoolGuard {
    fn drop(&mut self) {
        if let Some(base) = self.base.take() {
            // SAFETY: `base` was reserved by the caller's allocator and never stored.
            unsafe { (self.release)(base) };
        }
    }
}

#[cfg(windows)]
unsafe fn virtual_free_pool(base: usize) {
    // SAFETY: `base` came from `VirtualAlloc(..., MEM_COMMIT | MEM_RESERVE, ...)`.
    let _ = unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

/// Walks `VirtualQuery` over `MEM_FREE` regions within `jmp rel32` reach of
/// `at` and allocates a 64 KiB `PAGE_EXECUTE_READ` stub pool (W^X at rest).
/// Runs outside the `STUBS` mutex so `in_stubs()` never blocks behind allocation.
#[cfg(windows)]
fn alloc_near(at: u64) -> Option<usize> {
    const GRAN: usize = 64 << 10;
    const SPAN: usize = 0x7000_0000;
    let base = (at as usize) & !(GRAN - 1);
    let min_addr = base.saturating_sub(SPAN).max(GRAN);
    let max_addr = base.saturating_add(SPAN);
    let try_alloc = |candidate: usize| -> Option<usize> {
        let aligned = candidate.next_multiple_of(GRAN);
        if aligned < min_addr || aligned.saturating_add(STUBS_LEN) > max_addr {
            return None;
        }
        // SAFETY: reserves and commits free virtual memory at an aligned free slot.
        let got = unsafe {
            VirtualAlloc(
                aligned as *const _,
                STUBS_LEN,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READ,
            )
        } as usize;
        (got != 0).then_some(got)
    };
    let mut cursor = base;
    while cursor < max_addr {
        let Some(info) = query(cursor as u64) else {
            break;
        };
        let region_end = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if info.State == MEM_FREE {
            let start = cursor.max(info.BaseAddress as usize).next_multiple_of(GRAN);
            if start.saturating_add(STUBS_LEN) <= region_end
                && let Some(got) = try_alloc(start)
            {
                return Some(got);
            }
        }
        if region_end <= cursor {
            break;
        }
        cursor = region_end;
    }
    let mut cursor = base;
    while cursor > min_addr {
        let probe = cursor.saturating_sub(GRAN);
        let Some(info) = query(probe as u64) else {
            break;
        };
        let region_base = info.BaseAddress as usize;
        let region_end = region_base.saturating_add(info.RegionSize);
        if info.State == MEM_FREE {
            let top = region_end.min(cursor) & !(GRAN - 1);
            if let Some(start) = top.checked_sub(STUBS_LEN)
                && start >= region_base
                && let Some(got) = try_alloc(start)
            {
                return Some(got);
            }
        }
        if region_base >= cursor {
            break;
        }
        cursor = region_base;
    }
    None
}

/// Temporarily makes only the new stub range RWX while copying, flushes the
/// instruction cache, and restores `PAGE_EXECUTE_READ` (W^X at rest).
///
/// # Safety
/// `stub..stub + code.len()` lies inside a `PAGE_EXECUTE_READ` stub pool.
#[cfg(windows)]
unsafe fn install_stub_code(stub: u64, code: &[u8]) -> bool {
    let mut old = 0;
    // SAFETY: unexecuted range inside our allocated stub pool.
    unsafe {
        if VirtualProtect(stub as *const _, code.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, code.len());
        let flushed = FlushInstructionCache(GetCurrentProcess(), stub as *const _, code.len()) != 0;
        let _ = VirtualProtect(stub as *const _, code.len(), PAGE_EXECUTE_READ, &mut old);
        flushed
    }
}

/// Core stub-pool allocator with injectable lock, allocator, and installer so
/// concurrent same-site and cross-site pool races are unit-testable.
#[cfg(windows)]
fn put_stub_in(
    mutex: &std::sync::Mutex<StubStore>,
    alloc: impl FnOnce(u64) -> Option<usize>,
    release: unsafe fn(usize),
    install: unsafe fn(u64, &[u8]) -> bool,
    at: u64,
    body: impl FnOnce(u64) -> Option<StubCode>,
) -> Option<u64> {
    let reach = |place: usize| {
        jmp_rel32(at, place as u64).is_some()
            && jmp_rel32(at, (place + STUBS_LEN) as u64).is_some()
    };
    let needs_pool = {
        let store = mutex.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, stub)) = store.sites().iter().find(|&&(site, _)| site == at) {
            return Some(stub);
        }
        if store.site_len >= MAX_SITES {
            return None;
        }
        let has_room = store
            .pools()
            .iter()
            .any(|&(place, used)| reach(place) && used + MAX_STUB_RESERVE <= STUBS_LEN);
        if !has_room && store.pool_len >= MAX_POOLS {
            return None;
        }
        !has_room
    };
    // Keep `PoolGuard` declared before `store` so any early return or rollback
    // unlocks `STUBS` before freeing an unused reservation.
    let mut fresh_pool = if needs_pool {
        Some(PoolGuard::new(alloc(at)?, release))
    } else {
        None
    };
    let mut store = mutex.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, stub)) = store.sites().iter().find(|&&(site, _)| site == at) {
        return Some(stub);
    }
    if store.site_len >= MAX_SITES {
        return None;
    }
    let existing_room = store
        .pools()
        .iter()
        .position(|&(place, used)| reach(place) && used + MAX_STUB_RESERVE <= STUBS_LEN);
    let (room, pushed_fresh) = if let Some(room) = existing_room {
        (room, false)
    } else {
        if store.pool_len >= MAX_POOLS {
            return None;
        }
        let pool = fresh_pool.as_mut().and_then(PoolGuard::take)?;
        if !reach(pool) {
            drop(store);
            // SAFETY: `pool` was just taken from `fresh_pool`, and `STUBS` is now unlocked.
            unsafe { release(pool) };
            return None;
        }
        let Some(room) = store.push_pool((pool, 0)) else {
            drop(store);
            // SAFETY: `pool` was just taken from `fresh_pool`, and `STUBS` is now unlocked.
            unsafe { release(pool) };
            return None;
        };
        (room, true)
    };
    let (place, used) = store.pools[room];
    let stub = (place + used) as u64;
    let rollback = |mut store: std::sync::MutexGuard<'_, StubStore>| {
        let released = if pushed_fresh { store.pop_pool() } else { None };
        drop(store);
        if let Some((empty, _)) = released {
            // SAFETY: empty newly pushed pool owned exclusively by this failed
            // attempt, released after `STUBS` is unlocked.
            unsafe { release(empty) };
        }
    };
    let Some(code) = body(stub) else {
        rollback(store);
        return None;
    };
    if used + code.len() > STUBS_LEN {
        rollback(store);
        return None;
    }
    // SAFETY: `stub..stub + code.len()` lies in unused space of our stub pool.
    if !unsafe { install(stub, code.as_slice()) } {
        rollback(store);
        return None;
    }
    store.pools[room].1 = used + code.len().next_multiple_of(16);
    let pushed = store.push_site((at, stub));
    debug_assert!(pushed);
    Some(stub)
}

/// Replaces a 12-byte `clzero` loop at `at` with a 5-byte `jmp rel32` to a
/// plain-store stub using [`span`] + [`exchange`] (aligned 8-byte atomic CAS,
/// or aligned 16-byte `cmpxchg16b` when the 5-byte jump crosses an 8-byte
/// boundary) while verifying `expected` inside the atomic exchange.
///
/// # Safety
/// `at` points to a live 12-byte `clzero` loop whose first 5 bytes were
/// decoded as `expected`.
#[cfg(windows)]
unsafe fn patch_clzero_loop_in(
    store: &std::sync::Mutex<StubStore>,
    at: u64,
    limit: usize,
    expected: [u8; 5],
) -> bool {
    if limit == 0
        || limit == 4
        || limit >= 16
        || expected[..3] != [0x0f, 0x01, 0xfc]
        || REPLACING.load(std::sync::atomic::Ordering::Acquire)
    {
        return false;
    }
    let Some(patch_span) = span(at, 5) else {
        return false;
    };
    if patch_span.width == 16 && !std::arch::is_x86_feature_detected!("cmpxchg16b") {
        return false;
    }
    let Some(stub) = put_stub_in(
        store,
        alloc_near,
        virtual_free_pool,
        install_stub_code,
        at,
        |s| clzero_stub(at, s, limit),
    ) else {
        return false;
    };
    let Some(jump) = jmp_rel32(at, stub) else {
        return false;
    };
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    // SAFETY: `patch_span` covers `at..at + 5` inside the process's live code.
    let replaced = unsafe { exchange(patch_span, &expected, &jump) }.is_ok();
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    replaced
}

/// Replaces a 12-byte `clzero` loop at `at` with a 5-byte `jmp rel32` to a
/// plain-store stub in [`STUBS`].
///
/// # Safety
/// `at` points to a live 12-byte `clzero` loop whose first 5 bytes were
/// decoded as `expected`.
#[cfg(windows)]
unsafe fn patch_clzero_loop(at: u64, limit: usize, expected: [u8; 5]) -> bool {
    // SAFETY: forwarded from caller.
    unsafe { patch_clzero_loop_in(&STUBS, at, limit, expected) }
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
    use super::*;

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

    #[test]
    fn clzero_stub_decodes_cleanly_and_jumps_past_loop() {
        use iced_x86::Mnemonic;

        let at = 0x1_4000_1000u64;
        let stub = 0x1_4010_0000u64;
        // All 14 valid GPR limits (`1..=15` excluding `RSP` = 4).
        for limit in (1usize..16).filter(|&r| r != 4) {
            let code = clzero_stub(at, stub, limit).expect("valid limit register");
            let mut decoder = Decoder::with_ip(64, code.as_slice(), stub, DecoderOptions::NONE);
            let mut insns = Vec::new();
            while decoder.can_decode() {
                let ins = decoder.decode();
                assert_eq!(decoder.last_error(), DecoderError::None);
                insns.push(ins);
            }
            assert!(insns.len() >= 28);
            assert_eq!(insns[0].mnemonic(), Mnemonic::Test);
            assert_eq!(insns[1].mnemonic(), Mnemonic::Jne);
            let unaligned_ip = insns[1].near_branch_target();
            assert!(
                insns.iter().any(|ins| ins.ip() == unaligned_ip),
                "jnz must target an exact instruction boundary (limit={limit})"
            );

            let mut aligned_jmps = 0usize;
            let mut total_jmps = 0usize;
            let mut jb_count = 0usize;
            for ins in &insns {
                if ins.ip() < unaligned_ip {
                    assert_ne!(ins.mnemonic(), Mnemonic::Push);
                    assert_ne!(ins.mnemonic(), Mnemonic::Pop);
                    assert_ne!(ins.memory_base(), Register::RSP);
                    assert_ne!(ins.memory_index(), Register::RSP);
                    assert!((0..ins.op_count()).all(|i| ins.op_register(i) != Register::RSP));
                }
                if ins.code() == Code::Jmp_rel32_64 {
                    assert_eq!(ins.near_branch_target(), at + 12);
                    total_jmps += 1;
                    if ins.ip() < unaligned_ip {
                        aligned_jmps += 1;
                    }
                }
                if ins.mnemonic() == Mnemonic::Jb {
                    let target = ins.near_branch_target();
                    assert!(target < ins.ip(), "jb must branch backward");
                    assert!(
                        insns.iter().any(|other| other.ip() == target),
                        "jb target must land on an instruction boundary"
                    );
                    jb_count += 1;
                }
            }
            assert_eq!(aligned_jmps, 1);
            assert_eq!(total_jmps, 2);
            assert_eq!(jb_count, 2);
        }
        // `RAX` (0), `RSP` (4), and out-of-range indices are rejected.
        assert!(clzero_stub(at, stub, 0).is_none());
        assert!(clzero_stub(at, stub, 4).is_none());
        assert!(clzero_stub(at, stub, 16).is_none());
    }

    #[test]
    fn classify_recognizes_zero_loop_both_cmp_opcodes() {
        // `clzero; add rax, 0x40; cmp rax, rdx (39 / 3B); jb -12`
        let cmp_39 = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4];
        let cmp_3b = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x3b, 0xc2, 0x72, 0xf4];
        assert_eq!(
            classify(&cmp_39, 0x1000).op,
            Some(Op::ZeroLoop { limit: 2 })
        );
        assert_eq!(
            classify(&cmp_3b, 0x1000).op,
            Some(Op::ZeroLoop { limit: 2 })
        );
    }

    #[test]
    fn clzero_span_supports_8_and_16_byte_alignment_and_rejects_16_byte_crossing() {
        for offset in 0..16u64 {
            let at = 0x1000 + offset;
            let got = span(at, 5);
            if offset <= 3 || (8..=11).contains(&offset) {
                let s = got.expect("5 bytes fit inside one 8-byte aligned word");
                assert_eq!(s.width, 8);
                assert_eq!(s.at + s.offset as u64, at);
            } else if (4..=7).contains(&offset) {
                let s = got.expect("5 bytes crossing 8-byte boundary fit inside 16-byte span");
                assert_eq!(s.width, 16);
                assert_eq!(s.at, 0x1000);
                assert_eq!(s.offset, offset as usize);
            } else {
                assert!(got.is_none(), "offset {offset} crosses 16-byte boundary");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn put_stub_reuses_site_sets_rx_protection_and_patch_executes_live() {
        struct LocalCleanup {
            page: *mut u8,
            store: std::sync::Mutex<StubStore>,
        }
        impl Drop for LocalCleanup {
            fn drop(&mut self) {
                let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                for &(base, _) in store.pools() {
                    unsafe { virtual_free_pool(base) };
                }
                drop(store);
                if !self.page.is_null() {
                    unsafe { VirtualFree(self.page as *mut _, 0, MEM_RELEASE) };
                }
            }
        }

        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        } as *mut u8;
        assert!(!page.is_null());
        let env = LocalCleanup {
            page,
            store: std::sync::Mutex::new(StubStore::new()),
        };

        // 1. `limit = RDX` (2) routine at `page + 0`, 12-byte loop at aligned `page + 8` (`0x3B` cmp, 8B span):
        //   mov rax, rcx        (48 89 C8)
        //   5x nop              (90...)
        //   clzero              (0F 01 FC)
        //   add rax, 0x40       (48 83 C0 40)
        //   cmp rax, rdx (3B)   (48 3B C2)
        //   jb -12              (72 F4)
        //   ret                 (C3)
        let code_rdx: [u8; 21] = [
            0x48, 0x89, 0xc8, 0x90, 0x90, 0x90, 0x90, 0x90, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0,
            0x40, 0x48, 0x3b, 0xc2, 0x72, 0xf4, 0xc3,
        ];
        // 2. `limit = RCX` (1) routine at `page + 64`, 12-byte loop at aligned `page + 72` (`0x39` cmp, 8B span),
        //    proving unaligned fallback picks `RDX` as scratch and restores `RDX` untouched:
        //    `fn(limit_rcx: u64, sentinel_rdx: u64, start_r8: u64, out_rdx: *mut u64) -> u64`
        let code_rcx: [u8; 24] = [
            0x4c, 0x89, 0xc0, 0x90, 0x90, 0x90, 0x90, 0x90, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0,
            0x40, 0x48, 0x39, 0xc8, 0x72, 0xf4, 0x49, 0x89, 0x11, 0xc3,
        ];
        // 3. `limit = RDX` (2) routine at `page + 128`, 12-byte loop at `page + 128 + 5` (`(at & 7) == 5`,
        //    crossing an 8-byte boundary inside a 16-byte span -> `cmpxchg16b`):
        //   mov rax, rcx        (48 89 C8)
        //   2x nop              (90 90)
        //   clzero ... ret
        let code_cross8: [u8; 18] = [
            0x48, 0x89, 0xc8, 0x90, 0x90, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x3b,
            0xc2, 0x72, 0xf4, 0xc3,
        ];
        // 4. `page + 192 + 12` (`(at & 15) == 12`): 5-byte jump crosses a 16-byte boundary -> refused.
        let loop_12b: [u8; 12] = [
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x3b, 0xc2, 0x72, 0xf4,
        ];
        let expected5: [u8; 5] = [0x0f, 0x01, 0xfc, 0x48, 0x83];
        unsafe {
            std::ptr::copy_nonoverlapping(code_rdx.as_ptr(), page, code_rdx.len());
            std::ptr::copy_nonoverlapping(code_rcx.as_ptr(), page.add(64), code_rcx.len());
            std::ptr::copy_nonoverlapping(code_cross8.as_ptr(), page.add(128), code_cross8.len());
            std::ptr::copy_nonoverlapping(loop_12b.as_ptr(), page.add(192 + 12), loop_12b.len());
            FlushInstructionCache(GetCurrentProcess(), page as *const _, 256);
        }

        // 16-byte crossing site must be rejected without mutating code or allocating a stub.
        let loop_cross16 = page as u64 + 192 + 12;
        assert!(!unsafe { patch_clzero_loop_in(&env.store, loop_cross16, 2, expected5) });
        assert_eq!(
            unsafe { std::slice::from_raw_parts(loop_cross16 as *const u8, 12) },
            &loop_12b
        );

        // Expected-byte mismatch inside `exchange` must be rejected without overwriting.
        let loop_rdx = page as u64 + 8;
        let wrong_expected = [0x0f, 0x01, 0xfc, 0x48, 0x81];
        assert!(!unsafe { patch_clzero_loop_in(&env.store, loop_rdx, 2, wrong_expected) });
        assert_eq!(
            unsafe { std::slice::from_raw_parts(loop_rdx as *const u8, 5) },
            &expected5
        );

        assert!(unsafe { patch_clzero_loop_in(&env.store, loop_rdx, 2, expected5) });
        let stub1 = put_stub_in(
            &env.store,
            alloc_near,
            virtual_free_pool,
            install_stub_code,
            loop_rdx,
            |_| None,
        )
        .expect("reused stub");
        let stub2 = put_stub_in(
            &env.store,
            alloc_near,
            virtual_free_pool,
            install_stub_code,
            loop_rdx,
            |_| None,
        )
        .expect("reused stub");
        assert_eq!(stub1, stub2);
        assert!(in_stubs_store(&env.store.lock().unwrap(), stub1));
        let info = query(stub1).expect("query stub");
        assert_eq!(info.Protect & 0xff, PAGE_EXECUTE_READ);
        let patched_rdx = unsafe { std::slice::from_raw_parts(loop_rdx as *const u8, 12) };
        assert_eq!(patched_rdx[0], 0xe9);

        let loop_rcx = page as u64 + 72;
        assert!(unsafe { patch_clzero_loop_in(&env.store, loop_rcx, 1, expected5) });
        let stub_rcx = put_stub_in(
            &env.store,
            alloc_near,
            virtual_free_pool,
            install_stub_code,
            loop_rcx,
            |_| None,
        )
        .expect("reused rcx stub");
        assert!(in_stubs_store(&env.store.lock().unwrap(), stub_rcx));
        let patched_rcx = unsafe { std::slice::from_raw_parts(loop_rcx as *const u8, 12) };
        assert_eq!(patched_rcx[0], 0xe9);

        let loop_cross8 = page as u64 + 128 + 5;
        let has_cx16 = std::arch::is_x86_feature_detected!("cmpxchg16b");
        assert_eq!(
            unsafe { patch_clzero_loop_in(&env.store, loop_cross8, 2, expected5) },
            has_cx16
        );
        if has_cx16 {
            let stub_c8 = put_stub_in(
                &env.store,
                alloc_near,
                virtual_free_pool,
                install_stub_code,
                loop_cross8,
                |_| None,
            )
            .expect("reused cross8 stub");
            assert!(in_stubs_store(&env.store.lock().unwrap(), stub_c8));
            assert_eq!(
                unsafe { std::slice::from_raw_parts(loop_cross8 as *const u8, 1) }[0],
                0xe9
            );
        }

        #[repr(align(64))]
        struct GuardedBuf([u8; 384]);
        let mut buf = GuardedBuf([0xAAu8; 384]);
        let aligned_base = unsafe { buf.0.as_mut_ptr().add(64) } as u64;

        let f_rdx: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(page) };
        let f_rcx: extern "C" fn(u64, u64, u64, *mut u64) -> u64 =
            unsafe { std::mem::transmute(page.add(64)) };
        let f_cross8: extern "C" fn(u64, u64) -> u64 =
            unsafe { std::mem::transmute(page.add(128)) };

        for offset in [0u64, 19u64] {
            buf.0.fill(0xAA);
            let start = aligned_base + offset;
            let limit = start + 256;
            let end_rax = f_rdx(start, limit);
            assert_eq!(end_rax, limit);
            assert!(buf.0[..64].iter().all(|&b| b == 0xAA));
            assert!(buf.0[64..320].iter().all(|&b| b == 0));
            assert!(buf.0[320..384].iter().all(|&b| b == 0xAA));

            buf.0.fill(0xAA);
            let sentinel = 0x1234_5678_9abc_def0u64 ^ offset;
            let mut observed_rdx = 0u64;
            let end_rax = f_rcx(limit, sentinel, start, &mut observed_rdx);
            assert_eq!(end_rax, limit);
            assert_eq!(observed_rdx, sentinel);
            assert!(buf.0[..64].iter().all(|&b| b == 0xAA));
            assert!(buf.0[64..320].iter().all(|&b| b == 0));
            assert!(buf.0[320..384].iter().all(|&b| b == 0xAA));

            if has_cx16 {
                buf.0.fill(0xAA);
                let end_rax = f_cross8(start, limit);
                assert_eq!(end_rax, limit);
                assert!(buf.0[..64].iter().all(|&b| b == 0xAA));
                assert!(buf.0[64..320].iter().all(|&b| b == 0));
                assert!(buf.0[320..384].iter().all(|&b| b == 0xAA));
            }
        }
        // `env` drop frees all test stub pools and `page`; global `STUBS` is untouched.
    }

    #[cfg(windows)]
    #[test]
    fn put_stub_releases_unused_pools_under_same_site_and_capacity_races() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Barrier, Mutex};

        let target = (&STUBS as *const _ as usize) as u64;
        static RELEASES_LOG: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        static CHECK_UNLOCKED_MUTEX: AtomicUsize = AtomicUsize::new(0);
        static RELEASED_WHILE_UNLOCKED: AtomicBool = AtomicBool::new(false);
        unsafe fn tracked_release(base: usize) {
            let ptr = CHECK_UNLOCKED_MUTEX.load(Ordering::Acquire);
            if ptr != 0 {
                // SAFETY: points to a live `Mutex<StubStore>` for the scope of Case 3.
                let m = unsafe { &*(ptr as *const Mutex<StubStore>) };
                RELEASED_WHILE_UNLOCKED.store(m.try_lock().is_ok(), Ordering::Release);
            }
            RELEASES_LOG.lock().unwrap().push(base);
            unsafe { virtual_free_pool(base) };
        }

        // 1. Same-site race: two threads both pass initial miss, allocate two pools,
        //    synchronize on a barrier, then race for `store`; loser must free its pool.
        let mutex = Box::new(Mutex::new(StubStore::new()));
        let allocated = Mutex::new(Vec::<usize>::new());
        let barrier = Barrier::new(2);
        RELEASES_LOG.lock().unwrap().clear();

        let (s1, s2) = std::thread::scope(|s| {
            let worker = || {
                put_stub_in(
                    &mutex,
                    |at| {
                        let p = alloc_near(at)?;
                        allocated.lock().unwrap().push(p);
                        barrier.wait();
                        Some(p)
                    },
                    tracked_release,
                    install_stub_code,
                    target,
                    |stub| clzero_stub(target, stub, 2),
                )
            };
            let h1 = s.spawn(worker);
            let h2 = s.spawn(worker);
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(s1, s2);
        let s1 = s1.unwrap();
        let allocs = allocated.lock().unwrap();
        assert_eq!(allocs.len(), 2);
        let store = mutex.lock().unwrap();
        assert_eq!(store.pools().len(), 1, "winning pool only; duplicate pool released");
        assert_eq!(store.sites().len(), 1);
        let winner = store.pools()[0].0;
        let loser = allocs.iter().copied().find(|&p| p != winner).unwrap();
        assert!(RELEASES_LOG.lock().unwrap().contains(&loser));
        let loser_info = query(loser as u64).expect("query released pool");
        assert_eq!(loser_info.State, MEM_FREE);
        assert!(in_stubs_store(&store, s1));
        drop(store);

        // 2. Cross-site race: two different nearby sites race when no pool exists;
        //    second entrant must reuse winner's new pool and release its own pool.
        RELEASES_LOG.lock().unwrap().clear();
        let mutex2 = Box::new(Mutex::new(StubStore::new()));
        let allocs2 = Mutex::new(Vec::<usize>::new());
        let barrier2 = Barrier::new(2);
        let (a1, a2) = std::thread::scope(|s| {
            let spawn_site = |site: u64| {
                put_stub_in(
                    &mutex2,
                    |at| {
                        let p = alloc_near(at)?;
                        allocs2.lock().unwrap().push(p);
                        barrier2.wait();
                        Some(p)
                    },
                    tracked_release,
                    install_stub_code,
                    site,
                    |stub| clzero_stub(site, stub, 2),
                )
            };
            let h1 = s.spawn(move || spawn_site(target));
            let h2 = s.spawn(move || spawn_site(target + 32));
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert!(a1.is_some() && a2.is_some() && a1 != a2);
        let store2 = mutex2.lock().unwrap();
        assert_eq!(store2.pools().len(), 1, "second site must reuse first thread's new pool");
        assert_eq!(store2.sites().len(), 2);
        let winner2 = store2.pools()[0].0;
        let loser2 = allocs2.lock().unwrap().iter().copied().find(|&p| p != winner2).unwrap();
        assert_eq!(query(loser2 as u64).expect("query released").State, MEM_FREE);
        drop(store2);

        // 3. Installer failure rollback: brand-new empty pool is released after
        //    unlocking the mutex instead of stranded or freed under lock.
        unsafe fn fail_install(_: u64, _: &[u8]) -> bool {
            false
        }
        let mutex3 = Box::new(Mutex::new(StubStore::new()));
        let mut p3 = 0usize;
        RELEASES_LOG.lock().unwrap().clear();
        RELEASED_WHILE_UNLOCKED.store(false, Ordering::Release);
        CHECK_UNLOCKED_MUTEX.store((&*mutex3 as *const Mutex<StubStore>) as usize, Ordering::Release);
        let res3 = put_stub_in(
            &mutex3,
            |at| {
                p3 = alloc_near(at)?;
                Some(p3)
            },
            tracked_release,
            fail_install,
            target,
            |stub| clzero_stub(target, stub, 2),
        );
        CHECK_UNLOCKED_MUTEX.store(0, Ordering::Release);
        assert!(res3.is_none());
        assert!(RELEASED_WHILE_UNLOCKED.load(Ordering::Acquire));
        assert_eq!(mutex3.lock().unwrap().pools().len(), 0);
        assert_eq!(query(p3 as u64).expect("query rolled back pool").State, MEM_FREE);

        for &(base, _) in mutex.lock().unwrap().pools() {
            unsafe { virtual_free_pool(base) };
        }
        for &(base, _) in mutex2.lock().unwrap().pools() {
            unsafe { virtual_free_pool(base) };
        }
    }

    #[cfg(windows)]
    #[test]
    fn zero_through_fault_handles_guard_and_rejects_exec_and_noaccess() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows_sys::Win32::System::Memory::PAGE_NOACCESS;
        static GUARDED_PAGE: AtomicUsize = AtomicUsize::new(0);

        let mem = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        assert!(!mem.is_null());

        let mut old = 0;
        assert_ne!(unsafe { VirtualProtect(mem as *const _, 4096, PAGE_NOACCESS, &mut old) }, 0);
        assert!(!unsafe { zero_through_fault(mem as u64) });

        assert_ne!(unsafe { VirtualProtect(mem as *const _, 4096, PAGE_EXECUTE_READ, &mut old) }, 0);
        assert!(!unsafe { zero_through_fault(mem as u64) });

        assert_ne!(
            unsafe { VirtualProtect(mem as *const _, 4096, PAGE_READONLY | PAGE_GUARD, &mut old) },
            0
        );
        assert!(!unsafe { zero_through_fault(mem as u64) });

        unsafe {
            assert_ne!(VirtualProtect(mem as *const _, 4096, PAGE_READWRITE, &mut old), 0);
            std::ptr::write_bytes(mem, 0xCC, 64);
            assert_ne!(VirtualProtect(mem as *const _, 4096, PAGE_READONLY, &mut old), 0);
        }
        // Genuine non-watch `PAGE_READONLY` page must return `false` cleanly
        // via the tail VEH backstop without crashing or modifying the page.
        assert!(!unsafe { zero_through_fault(mem as u64) });
        assert!(unsafe { std::slice::from_raw_parts(mem, 64) }.iter().all(|&b| b == 0xCC));

        GUARDED_PAGE.store(mem as usize, Ordering::Release);
        unsafe extern "system" fn unprotect_readonly(
            info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
        ) -> i32 {
            let r = unsafe { &*(*info).ExceptionRecord };
            let page = GUARDED_PAGE.load(Ordering::Acquire);
            if r.ExceptionCode == windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION
                && r.NumberParameters >= 2
                && page != 0
                && (page..page + 4096).contains(&r.ExceptionInformation[1])
            {
                let mut prev = 0;
                if unsafe { VirtualProtect(page as *const _, 4096, PAGE_READWRITE, &mut prev) } != 0 {
                    return -1;
                }
            }
            0
        }
        let veh = unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(
                1,
                Some(unprotect_readonly),
            )
        };
        assert!(!veh.is_null());
        let ok = unsafe { zero_through_fault(mem as u64) };
        GUARDED_PAGE.store(0, Ordering::Release);
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::RemoveVectoredExceptionHandler(veh);
        }
        assert!(ok);
        assert!(unsafe { std::slice::from_raw_parts(mem, 64) }.iter().all(|&b| b == 0));

        unsafe {
            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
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
