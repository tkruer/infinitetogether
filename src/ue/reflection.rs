//! UStruct/UField/UProperty walking, so game fields are found BY NAME (patch-resistant).

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use super::layout::{FIELD_NEXT, PROP_ELEM_SIZE, PROP_OFFSET, STRUCT_CHILDREN, STRUCT_SUPER};
use super::mem::{ri32, rptr};
use super::objects;

static READY: AtomicBool = AtomicBool::new(false);
const MAX_STRUCT_OFFSET: i32 = 0x100;
const MAX_CHAIN: i32 = 10000;

/// Length of the Next chain starting at `first` if every element is a live object whose Outer
/// is `owner` and the chain ends in null; -1 otherwise.
fn chain_length(first: usize, next_off: i32, owner: usize) -> i32 {
    let mut n = 0;
    let mut cur = first;
    while cur != 0 {
        if n >= MAX_CHAIN || !objects::is_valid(cur) || objects::outer_of(cur) != owner {
            return -1;
        }
        n += 1;
        cur = rptr(cur.wrapping_add(next_off as usize));
    }
    n
}

fn find_child(cls: usize, name: &str) -> usize {
    let mut f = children_of(cls);
    while f != 0 {
        if objects::name_of(f) == name {
            return f;
        }
        f = next_of(f);
    }
    0
}

pub fn super_of(s: usize) -> usize {
    if s != 0 && STRUCT_SUPER.known() {
        rptr(STRUCT_SUPER.at(s))
    } else {
        0
    }
}

pub fn children_of(s: usize) -> usize {
    if s != 0 && STRUCT_CHILDREN.known() {
        rptr(STRUCT_CHILDREN.at(s))
    } else {
        0
    }
}

pub fn next_of(f: usize) -> usize {
    if f != 0 && FIELD_NEXT.known() {
        rptr(FIELD_NEXT.at(f))
    } else {
        0
    }
}

/// `cls == base`, or `cls` derives from `base`.
pub fn is_a(mut cls: usize, base: usize) -> bool {
    for _ in 0..64 {
        if cls == 0 {
            break;
        }
        if cls == base {
            return true;
        }
        cls = super_of(cls);
    }
    false
}

fn warn_limited(counter: &AtomicI32, msg: impl FnOnce() -> String) {
    if counter.fetch_add(1, Ordering::Relaxed) < 3 {
        log_warn!("{}", msg());
    }
}

/// Discovers the UField/UStruct/UProperty offsets (idempotent), from facts that hold in every
/// UE3 build:
///  - SuperField chain: Class -> State -> Struct -> Field -> Object -> null.
///  - Children/Next: Engine.Actor's fields form a null-terminated list, all with Outer == Actor.
///  - Actor.Rotation (FRotator) is declared right after Actor.Location (FVector, 12 bytes), so
///    Offset(Rotation) - Offset(Location) == 12, and both ElementSize == 12.
pub fn calibrate() -> bool {
    if ready() {
        return true;
    }
    if !objects::ready() {
        return false;
    }
    let class = |path| objects::find_by_path(path, Some("Class"));
    let c_object = class("Core.Object");
    let c_field = class("Core.Field");
    let c_struct = class("Core.Struct");
    let c_state = class("Core.State");
    let c_class = class("Core.Class");
    let c_actor = class("Engine.Actor");
    if [c_object, c_field, c_struct, c_state, c_class, c_actor].contains(&0) {
        static WARNED: AtomicI32 = AtomicI32::new(0);
        warn_limited(&WARNED, || {
            format!(
                "Reflection: core classes not all loaded yet (Object {c_object:08X} Field {c_field:08X} Struct \
                 {c_struct:08X} State {c_state:08X} Class {c_class:08X} Actor {c_actor:08X})"
            )
        });
        return false;
    }

    // --- SuperField
    let mut o = 4;
    while o < MAX_STRUCT_OFFSET && !STRUCT_SUPER.known() {
        let at = |p: usize| rptr(p + o as usize);
        if at(c_field) == c_object
            && at(c_struct) == c_field
            && at(c_state) == c_struct
            && at(c_class) == c_state
            && at(c_object) == 0
        {
            STRUCT_SUPER.set(o);
        }
        o += 4;
    }
    if !STRUCT_SUPER.known() {
        log_warn!("Reflection: SuperField not found");
        return false;
    }

    // --- Children + Next (the pair giving the longest valid chain on Actor)
    let (mut best_len, mut best_ch, mut best_nx) = (0, -1, -1);
    for ch in (4..MAX_STRUCT_OFFSET).step_by(4) {
        let first = rptr(c_actor + ch as usize);
        if !objects::is_valid(first) || objects::outer_of(first) != c_actor {
            continue;
        }
        for nx in (4..MAX_STRUCT_OFFSET).step_by(4) {
            let len = chain_length(first, nx, c_actor);
            if len > best_len {
                (best_len, best_ch, best_nx) = (len, ch, nx);
            }
        }
    }
    if best_len < 20 {
        log_warn!("Reflection: Children/Next not found (best chain {best_len})");
        return false;
    }
    STRUCT_CHILDREN.set(best_ch);
    FIELD_NEXT.set(best_nx);

    // --- UProperty::Offset / ElementSize via Actor's location/rotation pair.
    // Stock UE3 calls them Location/Rotation. Infinite (CL 29795) has no script-visible
    // Location; it exposes XPrivateLocalLocation/XPrivateLocalRotation instead (verified live:
    // Offset field +0x48, ElementSize +0x30, values 0x44/0x50).
    let (mut p_loc, mut p_rot) = (
        find_child(c_actor, "Location"),
        find_child(c_actor, "Rotation"),
    );
    if p_loc == 0 || p_rot == 0 {
        p_loc = find_child(c_actor, "XPrivateLocalLocation");
        p_rot = find_child(c_actor, "XPrivateLocalRotation");
    }
    if p_loc == 0 || p_rot == 0 {
        static WARNED: AtomicI32 = AtomicI32::new(0);
        warn_limited(&WARNED, || {
            format!("Reflection: Actor.Location/Rotation not found ({p_loc:08X} {p_rot:08X})")
        });
        return false;
    }
    let mut candidates = 0;
    for o in (4..MAX_STRUCT_OFFSET).step_by(4) {
        let (lo, ro) = (ri32(p_loc + o as usize), ri32(p_rot + o as usize));
        if ro.wrapping_sub(lo) != 12 || lo <= 0 || lo >= 0x10000 {
            continue;
        }
        // Every property of Actor must have a plausible offset at this slot.
        let (mut props, mut plausible) = (0, 0);
        let mut f = children_of(c_actor);
        while f != 0 {
            if objects::name_of(objects::class_of(f)).ends_with("Property") {
                props += 1;
                if (0..0x10000).contains(&ri32(f + o as usize)) {
                    plausible += 1;
                }
            }
            f = next_of(f);
        }
        if props == 0 || plausible != props {
            continue;
        }
        candidates += 1;
        if !PROP_OFFSET.known() {
            PROP_OFFSET.set(o);
        }
    }
    let mut o = 4;
    while o < MAX_STRUCT_OFFSET && !PROP_ELEM_SIZE.known() {
        if o != PROP_OFFSET.get()
            && ri32(p_loc + o as usize) == 12
            && ri32(p_rot + o as usize) == 12
        {
            PROP_ELEM_SIZE.set(o);
        }
        o += 4;
    }
    if !PROP_OFFSET.known() {
        log_warn!("Reflection: UProperty::Offset not found");
        return false;
    }

    READY.store(true, Ordering::Release);
    log_info!(
        "Struct layout: SuperField +0x{:X}, Children +0x{best_ch:X}, Next +0x{best_nx:X} (Actor has {best_len} fields)",
        STRUCT_SUPER.get()
    );
    log_info!(
        "Property layout: Offset +0x{:X} ({candidates} candidate(s)), ElementSize +0x{:X}; Actor.Location @+0x{:X}, \
         Actor.Rotation @+0x{:X}",
        PROP_OFFSET.get(),
        PROP_ELEM_SIZE.get(),
        ri32(PROP_OFFSET.at(p_loc)),
        ri32(PROP_OFFSET.at(p_rot))
    );
    true
}

pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// A reflected property.
#[derive(Clone, Debug)]
pub struct Prop {
    pub ptr: usize,
    pub offset: i32,
    pub elem_size: i32,
    pub name: String,
    /// Class name, e.g. "FloatProperty".
    pub type_name: String,
}

impl Default for Prop {
    fn default() -> Self {
        Self {
            ptr: 0,
            offset: -1,
            elem_size: 0,
            name: String::new(),
            type_name: String::new(),
        }
    }
}

/// Visits the properties of `cls` (and of its supers when `include_super`). Return false from
/// `f` to stop.
pub fn for_each_prop(mut cls: usize, include_super: bool, mut f: impl FnMut(&Prop) -> bool) {
    for _ in 0..64 {
        if cls == 0 {
            break;
        }
        let mut field = children_of(cls);
        let mut n = 0;
        while field != 0 && n < MAX_CHAIN {
            let type_name = objects::name_of(objects::class_of(field));
            if type_name.ends_with("Property") {
                let p = Prop {
                    ptr: field,
                    offset: ri32(PROP_OFFSET.at(field)),
                    elem_size: if PROP_ELEM_SIZE.known() {
                        ri32(PROP_ELEM_SIZE.at(field))
                    } else {
                        0
                    },
                    name: objects::name_of(field),
                    type_name,
                };
                if !f(&p) {
                    return;
                }
            }
            field = next_of(field);
            n += 1;
        }
        cls = if include_super { super_of(cls) } else { 0 };
    }
}

/// Finds a property by name, searching the super chain.
pub fn find_prop(cls: usize, name: &str) -> Option<Prop> {
    let mut found = None;
    for_each_prop(cls, true, |p| {
        if p.name != name {
            return true;
        }
        found = Some(p.clone());
        false
    });
    found
}
