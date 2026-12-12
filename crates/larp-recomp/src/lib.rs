//! Surgical recompilation infrastructure for hot title functions in native Rust.
//!
//! This crate provides the detour infrastructure (prologue verification,
//! zero-clobber tail-jump installation, executable stub pool) that subsystem
//! modules use to replace individual title functions. The `mem` module is
//! included as the first subsystem; others will follow in separate PRs.
//!
//! `LARP_RECOMP=1` enables the master switch (default off).
//! `LARP_RECOMP=0` disables all subsystems.

pub mod mem;

use std::sync::atomic::AtomicU64;

/// Cumulative counters for recompiled function calls.
pub struct RecompStats {
    pub mem_allocs: AtomicU64,
    pub mem_frees: AtomicU64,
}

pub static STATS: RecompStats = RecompStats {
    mem_allocs: AtomicU64::new(0),
    mem_frees: AtomicU64::new(0),
};

/// What became of replacing one title function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecompStatus {
    /// Prologue matched and tail-jump detour installed.
    Done,
    /// The title's bytes at the target offset did not match (another build).
    Differs,
    /// Outside the image, out of reach, or Windows refused protection change.
    Failed(&'static str),
}

/// A target function in the title image to replace with a compiled Rust
/// function of matching Windows x64 ABI.
pub struct FunctionTarget {
    pub name: &'static str,
    pub offset: usize,
    pub prologue: &'static [u8],
    pub replacement: usize,
}

/// Builds a 14-byte zero-clobber indirect absolute tail jump:
/// `jmp qword ptr [rip + 0]` followed by the 64-bit destination address.
/// Preserves every GPR, XMM/YMM register, flag, and stack alignment.
pub fn tail_jump_stub(target: usize) -> [u8; 14] {
    let mut out = [0u8; 14];
    out[..6].copy_from_slice(&[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]);
    out[6..14].copy_from_slice(&(target as u64).to_le_bytes());
    out
}

const STUBS_LEN: usize = 64 * 1024;
const TLS_LOAD_LEN: usize = 9;

fn is_tls_load(c: &[u8]) -> bool {
    if c.len() < TLS_LOAD_LEN {
        return false;
    }
    let rex = c[1];
    let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
    c[0] == 0x65
        && (rex == 0x48 || rex == 0x4c)
        && c[2] == 0x8b
        && (c[3] & 0xc7) == 0x04
        && c[4] == 0x25
        && c[5..9] == [0x58, 0, 0, 0]
        && reg != 4
}

fn is_redirected_tls_load(c: &[u8]) -> bool {
    c.len() >= TLS_LOAD_LEN && c[0] == 0xe8 && c[5..9] == [0x0f, 0x1f, 0x40, 0x00]
}

fn same_code(live: &[u8], expected: &[u8]) -> bool {
    if live.len() != expected.len() {
        return false;
    }
    let mut i = 0;
    while i < expected.len() {
        if is_tls_load(&expected[i..])
            && (live[i..i + TLS_LOAD_LEN] == expected[i..i + TLS_LOAD_LEN]
                || is_redirected_tls_load(&live[i..]))
        {
            i += TLS_LOAD_LEN;
        } else if live[i] == expected[i] {
            i += 1;
        } else {
            return false;
        }
    }
    true
}

fn encode_jmp_rel32(from: usize, to: usize) -> Option<[u8; 5]> {
    let disp = (to as i128) - ((from + 5) as i128);
    let rel = i32::try_from(disp).ok()?;
    let mut out = [0xe9, 0, 0, 0, 0];
    out[1..5].copy_from_slice(&rel.to_le_bytes());
    Some(out)
}

#[cfg(windows)]
fn near_exec(near_addr: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
    let step: usize = 64 * 1024;
    let base = near_addr & !(step - 1);
    let max_dist: usize = 0x7000_0000;
    for d in (step..=max_dist).step_by(step) {
        for cand in [base.checked_sub(d), base.checked_add(d)].into_iter().flatten() {
            if cand < 0x1_0000 {
                continue;
            }
            // SAFETY: requesting a new RWX allocation at a candidate address.
            let p = unsafe { VirtualAlloc(cand as *const _, STUBS_LEN, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE) };
            if !p.is_null() {
                return Some(p as usize);
            }
        }
    }
    None
}

#[cfg(windows)]
#[derive(Debug)]
pub(crate) enum WriteError {
    BeforeWrite(&'static str),
    AfterWrite(&'static str),
}

#[cfg(windows)]
unsafe fn write_code_bytes(at: usize, bytes: &[u8]) -> Result<(), WriteError> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut old: u32 = 0;
    // SAFETY: caller guarantees `[at, at + bytes.len())` is mapped title code and no thread executes it yet.
    if unsafe { VirtualProtect(at as *const _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return Err(WriteError::BeforeWrite("VirtualProtect failed"));
    }
    // SAFETY: page is now writable and owned before title threads start.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        let _ = FlushInstructionCache(GetCurrentProcess(), at as *const _, bytes.len());
        if VirtualProtect(at as *const _, bytes.len(), old, &mut old) == 0 {
            return Err(WriteError::AfterWrite("VirtualProtect restore failed — page left writable+executable"));
        }
    }
    Ok(())
}

/// Pool of executable stub memory allocated within ±2 GiB of the title image
/// so 5-byte `jmp rel32` detours always reach.
#[cfg(windows)]
pub(crate) struct DetourPool {
    base: usize,
    used: usize,
}

#[cfg(windows)]
impl DetourPool {
    pub(crate) fn new(near_addr: usize) -> Option<Self> {
        Some(Self { base: near_exec(near_addr)?, used: 0 })
    }

    /// Allocates 16-byte-aligned stub space and writes a `tail_jump_stub` to
    /// `replacement`, returning the stub address.
    pub(crate) fn emit_tail_jump(&mut self, replacement: usize) -> Option<usize> {
        let stub = tail_jump_stub(replacement);
        let align_len = stub.len().next_multiple_of(16);
        if self.used + align_len > STUBS_LEN {
            return None;
        }
        let addr = self.base + self.used;
        // SAFETY: `self.base` is RWX memory allocated by `near_exec`,
        // of length `STUBS_LEN`, exclusively owned by this pool before any
        // title thread executes.
        unsafe {
            std::ptr::copy_nonoverlapping(stub.as_ptr(), addr as *mut u8, stub.len());
        }
        self.used += align_len;
        Some(addr)
    }
}

/// Verifies `target.prologue` at `base + target.offset` without modifying
/// memory, accepting TLS-redirected `mov r64, gs:[0x58]` loads via
/// [`same_code`].
///
/// # Safety
/// The image of `size` bytes at `base` must be mapped and readable.
#[cfg(windows)]
pub(crate) unsafe fn verify_target(base: usize, size: usize, target: &FunctionTarget) -> RecompStatus {
    if target.prologue.len() < 5 {
        return RecompStatus::Failed("prologue signature shorter than 5-byte jump");
    }
    if target.offset.checked_add(target.prologue.len()).is_none_or(|end| end > size) {
        return RecompStatus::Failed("target prologue extends past mapped image");
    }
    // SAFETY: delegated to caller; range checked within `[base, base + size)`.
    let live = unsafe { std::slice::from_raw_parts((base + target.offset) as *const u8, target.prologue.len()) };
    if same_code(live, target.prologue) {
        RecompStatus::Done
    } else {
        RecompStatus::Differs
    }
}

/// Installs a 5-byte `jmp rel32` at `base + target.offset` targeting a
/// `tail_jump_stub` in `pool` that transfers control to `target.replacement`.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread executes
/// `base + target.offset` yet. `target.replacement` must point to a valid
/// `extern "win64"` function with matching ABI that does not unwind.
#[cfg(windows)]
pub(crate) unsafe fn install_detour(base: usize, size: usize, pool: &mut DetourPool, target: &FunctionTarget) -> RecompStatus {
    // SAFETY: delegated to caller.
    let verified = unsafe { verify_target(base, size, target) };
    if verified != RecompStatus::Done {
        return verified;
    }
    let at = base + target.offset;
    let Some(stub_addr) = pool.emit_tail_jump(target.replacement) else {
        return RecompStatus::Failed("no room in detour pool");
    };
    let Some(jump) = encode_jmp_rel32(at, stub_addr) else {
        return RecompStatus::Failed("detour stub out of rel32 reach");
    };
    // SAFETY: verified >= 5 bytes inside mapped image, no thread running yet.
    match unsafe { write_code_bytes(at, &jump) } {
        Ok(()) => RecompStatus::Done,
        Err(e) => RecompStatus::Failed(match e { WriteError::BeforeWrite(s) | WriteError::AfterWrite(s) => s }),
    }
}

/// Applies surgical recompilations to the title image at `[base, base + size)`.
/// Only the `mem` subsystem is included; others follow in separate PRs.
///
/// `LARP_RECOMP=1` enables (default off). `LARP_RECOMP=0` disables.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped for the lifetime of the
/// process and no thread executes its code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) -> bool {
    if !larp_core::switch::on("LARP_RECOMP") {
        return false;
    }
    let Some(mut pool) = DetourPool::new(base) else {
        tracing::warn!("surgical recomp: could not allocate executable stub pool near title image");
        return false;
    };
    // SAFETY: delegated to caller.
    let ok = unsafe { mem::install(base, size, &mut pool) };
    if ok {
        tracing::info!("surgical recomp [mem]: Heap 0/2 resource alloc + free replaced in Rust");
    } else {
        tracing::warn!("surgical recomp [mem]: prologue verification failed; left untouched");
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_off() {
        // LARP_RECOMP is not set in test environment -> switch::on returns false.
        assert!(!larp_core::switch::on("LARP_RECOMP"));
    }

    #[test]
    fn tail_jump_stub_encoding() {
        let addr = 0x1122_3344_5566_7788usize;
        let stub = tail_jump_stub(addr);
        assert_eq!(&stub[..6], &[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(u64::from_le_bytes(stub[6..14].try_into().unwrap()), addr as u64);
    }

    #[cfg(windows)]
    #[test]
    fn detour_transfers_control_with_full_win64_abi() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};

        extern "win64" fn replacement(a: u64, b: u64, c: u64, d: u64) -> u64 {
            a.wrapping_mul(3).wrapping_add(b.wrapping_mul(5)).wrapping_add(c.wrapping_mul(7)).wrapping_add(d.wrapping_mul(11))
        }

        const ORIG: [u8; 16] = [0x48, 0x83, 0xec, 0x28, 0x31, 0xc0, 0x48, 0x83, 0xc4, 0x28, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc];
        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!mem.is_null());
            let off = 0x1000usize;
            std::ptr::copy_nonoverlapping(ORIG.as_ptr(), mem.add(off), ORIG.len());

            let mut pool = DetourPool::new(mem as usize).expect("detour pool");
            let target = FunctionTarget {
                name: "test_fn",
                offset: off,
                prologue: &ORIG[..11],
                replacement: replacement as *const () as usize,
            };
            assert_eq!(install_detour(mem as usize, 0x10000, &mut pool, &target), RecompStatus::Done);

            let f: extern "win64" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(mem.add(off));
            assert_eq!(f(2, 3, 5, 7), 2 * 3 + 3 * 5 + 5 * 7 + 7 * 11);

            assert_eq!(install_detour(mem as usize, 0x10000, &mut pool, &target), RecompStatus::Differs);

            VirtualFree(mem.cast(), 0, MEM_RELEASE);
        }
    }
}
