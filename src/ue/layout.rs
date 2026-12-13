//! Field offsets of Infinite's (heavily modified) UE3 core classes.
//!
//! Discovered at runtime by calibration (objects.rs / reflection.rs), never hardcoded, and
//! logged on every start so they can be recorded in docs/offsets.md. -1 = not known yet.

use std::sync::atomic::{AtomicI32, Ordering};

pub struct Offset(AtomicI32);

impl Offset {
    const fn unknown() -> Self {
        Self(AtomicI32::new(-1))
    }

    pub fn get(&self) -> i32 {
        self.0.load(Ordering::Acquire)
    }

    pub fn set(&self, v: i32) {
        self.0.store(v, Ordering::Release);
    }

    pub fn known(&self) -> bool {
        self.get() >= 0
    }

    /// `base + offset` (only meaningful once known).
    pub fn at(&self, base: usize) -> usize {
        base.wrapping_add(self.get() as usize)
    }
}

// UObject
/// INT Index into GObjects.
pub static OBJ_INDEX: Offset = Offset::unknown();
/// FName {INT Index; INT Number}.
pub static OBJ_NAME: Offset = Offset::unknown();
/// UClass*
pub static OBJ_CLASS: Offset = Offset::unknown();
/// UObject*
pub static OBJ_OUTER: Offset = Offset::unknown();
// UField / UStruct
/// UField* Next
pub static FIELD_NEXT: Offset = Offset::unknown();
/// UStruct* SuperField
pub static STRUCT_SUPER: Offset = Offset::unknown();
/// UField* Children
pub static STRUCT_CHILDREN: Offset = Offset::unknown();
// UProperty
/// INT Offset (into the owning object).
pub static PROP_OFFSET: Offset = Offset::unknown();
/// INT ElementSize
pub static PROP_ELEM_SIZE: Offset = Offset::unknown();
