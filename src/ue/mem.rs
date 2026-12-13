//! Tiny guarded readers for game memory (32-bit process: pointers are 4 bytes).

use crate::core::safe_read::{Pod, safe_read};

/// Pointer at `addr`, or 0 if unreadable.
pub fn rptr(addr: usize) -> usize {
    safe_read::<u32>(addr).map_or(0, |v| v as usize)
}

/// i32 at `addr`, or 0 if unreadable.
pub fn ri32(addr: usize) -> i32 {
    safe_read::<i32>(addr).unwrap_or(0)
}

/// Raw layout of a UE3 `TArray<T>` as it sits in memory.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TArrayRaw {
    pub data: u32,
    pub num: u32,
    pub max: u32,
}

// SAFETY: three u32s, no padding.
unsafe impl Pod for TArrayRaw {}
