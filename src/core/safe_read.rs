//! Guarded access to game memory that may be invalid.
//!
//! IMPORTANT: BioShock Infinite installs its own first-chance exception handling (the UE3 crash
//! reporter), which turns ANY access violation into a "Fatal error!" dialog before anything
//! else runs. So the mod must never fault: every page is checked with VirtualQuery first, and
//! the copy itself goes through the kernel (Read/WriteProcessMemory), which fails cleanly on a
//! page that was unmapped in between (level transitions) instead of raising an exception.

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::MaybeUninit;

use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS, PAGE_READONLY,
    PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};
use windows::Win32::System::Threading::GetCurrentProcess;

/// Types for which every bit pattern is a valid value, so they can be copied out of raw game
/// memory.
///
/// # Safety
/// Implement only for plain data without padding-sensitive invariants (integers, floats,
/// arrays and `#[repr(C)]` structs of them).
pub unsafe trait Pod: Copy + 'static {}

macro_rules! pod {
    ($($t:ty),*) => { $(unsafe impl Pod for $t {})* };
}
pod!(u8, u16, u32, u64, i8, i16, i32, i64, f32, f64, usize, isize);
// SAFETY: arrays of plain data are plain data.
unsafe impl<T: Pod, const N: usize> Pod for [T; N] {}

const READABLE: PAGE_PROTECTION_FLAGS = PAGE_PROTECTION_FLAGS(
    PAGE_READONLY.0
        | PAGE_READWRITE.0
        | PAGE_WRITECOPY.0
        | PAGE_EXECUTE_READ.0
        | PAGE_EXECUTE_READWRITE.0
        | PAGE_EXECUTE_WRITECOPY.0,
);
const WRITABLE: PAGE_PROTECTION_FLAGS = PAGE_PROTECTION_FLAGS(
    PAGE_READWRITE.0 | PAGE_WRITECOPY.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0,
);
/// Re-query a cached region after this many hits.
const CACHE_USES: u32 = 4096;

thread_local! {
    // The last readable region this thread saw, so hot loops don't VirtualQuery every read.
    static CACHE: Cell<(usize, usize, u32)> = const { Cell::new((0, 0, 0)) };
}

fn query(addr: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is a valid out buffer of the given size.
    let n = unsafe {
        VirtualQuery(
            Some(addr as *const c_void),
            &mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    (n != 0).then_some(mbi)
}

fn usable(mbi: &MEMORY_BASIC_INFORMATION, wanted: PAGE_PROTECTION_FLAGS) -> bool {
    mbi.State == MEM_COMMIT
        && (mbi.Protect.0 & (PAGE_GUARD.0 | PAGE_NOACCESS.0)) == 0
        && (mbi.Protect.0 & wanted.0) != 0
}

/// True if every byte of `[addr, addr + size)` is committed, readable, non-guard memory.
pub fn is_readable(addr: usize, size: usize) -> bool {
    let Some(end) = addr.checked_add(size) else {
        return false;
    };
    if addr < 0x10000 {
        return false;
    }
    let mut a = addr;
    while a < end {
        let (base, cached_end, uses) = CACHE.get();
        if a >= base && a < cached_end && uses < CACHE_USES {
            CACHE.set((base, cached_end, uses + 1));
            a = cached_end;
            continue;
        }
        let Some(mbi) = query(a) else { return false };
        if !usable(&mbi, READABLE) {
            return false;
        }
        let base = mbi.BaseAddress as usize;
        let region_end = base.wrapping_add(mbi.RegionSize);
        CACHE.set((base, region_end, 0));
        if region_end <= a {
            return false; // wrapped at the top of the address space
        }
        a = region_end;
    }
    true
}

/// Page-checked kernel copy of `dst.len()` bytes from `src`. False instead of faulting.
pub fn safe_copy(dst: &mut [u8], src: usize) -> bool {
    // SAFETY: `dst` is a valid, writable buffer of its length.
    unsafe { safe_copy_raw(dst.as_mut_ptr(), src, dst.len()) }
}

/// # Safety
/// `dst` must be valid for writes of `size` bytes.
unsafe fn safe_copy_raw(dst: *mut u8, src: usize, size: usize) -> bool {
    if src == 0 || dst.is_null() || !is_readable(src, size) {
        return false;
    }
    let mut copied = 0usize;
    // SAFETY: guaranteed by the caller; the source is only read by the kernel.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            src as *const c_void,
            dst.cast(),
            size,
            Some(&mut copied),
        )
    };
    ok.is_ok() && copied == size
}

/// Reads a `T` at `addr`, or `None` if any byte is not readable.
pub fn safe_read<T: Pod>(addr: usize) -> Option<T> {
    let mut v = MaybeUninit::<T>::uninit();
    // SAFETY: `v` is writable for size_of::<T>() bytes; T accepts any bit pattern (Pod).
    unsafe { safe_copy_raw(v.as_mut_ptr().cast(), addr, size_of::<T>()).then(|| v.assume_init()) }
}

/// Validated write into game memory: every page must be committed and writable (checked with
/// VirtualQuery, no cache). GAME THREAD ONLY for UObject memory (see CLAUDE.md).
pub fn safe_write_bytes(dst: usize, src: &[u8]) -> bool {
    let Some(end) = dst.checked_add(src.len()) else {
        return false;
    };
    if dst < 0x10000 {
        return false;
    }
    let mut a = dst;
    while a < end {
        let Some(mbi) = query(a) else { return false };
        if !usable(&mbi, WRITABLE) {
            return false;
        }
        let next = (mbi.BaseAddress as usize).wrapping_add(mbi.RegionSize);
        if next <= a {
            return false;
        }
        a = next;
    }
    let mut written = 0usize;
    // SAFETY: the destination pages were checked to be writable; the kernel copy fails cleanly
    // if one was unmapped since.
    let ok = unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            dst as *const c_void,
            src.as_ptr().cast(),
            src.len(),
            Some(&mut written),
        )
    };
    ok.is_ok() && written == src.len()
}

/// Writes a `T` at `addr` (see [`safe_write_bytes`]).
pub fn safe_write<T: Pod>(addr: usize, v: T) -> bool {
    // SAFETY: a Pod value is plain bytes.
    let bytes = unsafe { std::slice::from_raw_parts((&raw const v).cast::<u8>(), size_of::<T>()) };
    safe_write_bytes(addr, bytes)
}
