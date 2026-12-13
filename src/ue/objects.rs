//! GObjects: the global `TArray<UObject*>` (UObject::GObjObjects), plus UObject accessors.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

use super::layout::{OBJ_CLASS, OBJ_INDEX, OBJ_NAME, OBJ_OUTER};
use super::mem::{TArrayRaw, ri32, rptr};
use super::names;
use crate::core::paths::exe_base;
use crate::core::pattern;
use crate::core::safe_read::{safe_copy, safe_read};

static GLOBAL: AtomicUsize = AtomicUsize::new(0);
static CALIBRATED: AtomicBool = AtomicBool::new(false);
/// Search window for UObject fields.
const MAX_OBJ_OFFSET: i32 = 0x100;

fn plausible(a: &TArrayRaw) -> bool {
    (1000..=(1 << 22)).contains(&a.num) && a.max >= a.num && a.max <= (1 << 23) && a.data >= 0x10000
}

/// Validates a candidate GObjects global: returns the UObject::Index offset and the object
/// count.
///
/// Signature-free invariants: every UObject starts with a vtable pointer into the exe's
/// .rdata, and stores its own array index (UObject::Index) at a fixed offset. So for the real
/// array, element k has the value k at that offset for all sampled k.
fn check(global: usize) -> Option<(i32, u32)> {
    let rdata = pattern::section(exe_base(), ".rdata");
    let a = safe_read::<TArrayRaw>(global).filter(plausible)?;
    let ptrs = safe_read::<[u32; 64]>(a.data as usize)?;
    let valid = ptrs
        .iter()
        .filter(|&&p| {
            p != 0
                && safe_read::<u32>(p as usize).is_some_and(|vt| {
                    (vt as usize) >= rdata.start && (vt as usize) < rdata.start + rdata.size
                })
        })
        .count();
    if valid < 48 {
        return None;
    }
    for off in (4..MAX_OBJ_OFFSET).step_by(4) {
        let mut checked = 0;
        let mut ok = true;
        for (k, &p) in ptrs.iter().enumerate() {
            if !ok {
                break;
            }
            if p == 0 {
                continue;
            }
            ok = safe_read::<i32>(p as usize + off as usize) == Some(k as i32);
            checked += 1;
        }
        if ok && checked >= 48 {
            return Some((off, a.num));
        }
    }
    None
}

fn adopt(global: usize, index_off: i32, num: u32, method: &str) {
    OBJ_INDEX.set(index_off);
    GLOBAL.store(global, Ordering::Release);
    log_info!(
        "GObjects found ({method}): global @{global:08X} (RVA 0x{:X}), {num} objects, UObject::Index at +0x{index_off:X}",
        global - exe_base()
    );
}

/// Structural scan of .data: the plausible array with the most objects wins.
fn scan_data() -> bool {
    let data = pattern::section(exe_base(), ".data");
    if data.size == 0 {
        return false;
    }
    let mut snap = vec![0u8; data.size];
    if !safe_copy(&mut snap, data.start) {
        return false;
    }
    let mut best: Option<(usize, i32, u32)> = None;
    let mut i = 0;
    while i + size_of::<TArrayRaw>() <= data.size {
        let w =
            |k: usize| u32::from_le_bytes(snap[i + k..i + k + 4].try_into().unwrap_or_default());
        let a = TArrayRaw {
            data: w(0),
            num: w(4),
            max: w(8),
        };
        if plausible(&a)
            && let Some((off, num)) = check(data.start + i)
            && best.is_none_or(|(_, _, n)| num > n)
        {
            best = Some((data.start + i, off, num));
        }
        i += 4;
    }
    let Some((global, off, num)) = best else {
        return false;
    };
    adopt(global, off, num, ".data structural scan");
    true
}

/// A byte signature that yields the GObjects TArray as an absolute operand.
struct Sig {
    name: &'static str,
    pattern: &'static str,
    operand: usize,
}

// docs/signatures.md; verified with tools/recon/sigtest.py. Both match many inlined copies;
// resolve_abs_operand requires every copy to name the same global.
const SIGS: &[Sig] = &[
    // Index >= 0 && Index < GObjects.Num() && GObjects(Index)->ObjectFlags & ...
    Sig {
        name: "IndexCheck",
        pattern: "85 C9 78 ?? 3B 0D ?? ?? ?? ?? 7D ?? A1 ?? ?? ?? ?? 8B 04 88 F7 40 08",
        operand: 13,
    },
    // GObjects(Index) = NULL when an object is destroyed
    Sig {
        name: "ClearSlot",
        pattern: "83 3D ?? ?? ?? ?? 00 75 ?? A1 ?? ?? ?? ?? 6A 01 C7 04 88 00 00 00 00",
        operand: 10,
    },
];

/// The plain name (no number suffix) of the FName at `obj + name_off`. Index 0 ("None") for an
/// unreadable object, like the C++ reader.
fn raw_name(obj: usize, name_off: i32) -> String {
    let idx = ri32(obj.wrapping_add(name_off as usize));
    if idx < 0 || idx >= names::count() {
        return String::new();
    }
    names::get(idx)
}

/// Locates GObjects (idempotent).
pub fn find() -> bool {
    if global() != 0 {
        return true;
    }
    for s in SIGS {
        let Some(addr) = pattern::resolve_abs_operand(exe_base(), s.pattern, s.operand) else {
            log_warn!("GObjects signature {}: no consistent match", s.name);
            continue;
        };
        // Not populated yet, or the signature went stale.
        let Some((off, num)) = check(addr) else {
            continue;
        };
        adopt(addr, off, num, &format!("signature {}", s.name));
        return true;
    }
    scan_data()
}

pub fn global() -> usize {
    GLOBAL.load(Ordering::Acquire)
}

pub fn count() -> i32 {
    let g = global();
    if g == 0 {
        return 0;
    }
    safe_read::<TArrayRaw>(g).map_or(0, |a| a.num as i32)
}

pub fn at(index: i32) -> usize {
    let g = global();
    if g == 0 || index < 0 {
        return 0;
    }
    match safe_read::<TArrayRaw>(g) {
        Some(a) if (index as u32) < a.num => {
            rptr((a.data as usize).wrapping_add(4 * index as usize))
        }
        _ => 0,
    }
}

/// Copy of the whole pointer array (may contain nulls); empty if unreadable.
pub fn snapshot() -> Vec<usize> {
    let g = global();
    let Some(a) = (g != 0)
        .then(|| safe_read::<TArrayRaw>(g))
        .flatten()
        .filter(|a| a.num != 0)
    else {
        return Vec::new();
    };
    let mut raw = vec![0u8; a.num as usize * 4];
    if !safe_copy(&mut raw, a.data as usize) {
        return Vec::new();
    }
    raw.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize)
        .collect()
}

/// `obj` is the live entry `GObjects[obj->Index]`.
pub fn is_valid(obj: usize) -> bool {
    if obj == 0 || !OBJ_INDEX.known() {
        return false;
    }
    at(ri32(OBJ_INDEX.at(obj))) == obj
}

pub fn class_of(obj: usize) -> usize {
    if obj != 0 && OBJ_CLASS.known() {
        rptr(OBJ_CLASS.at(obj))
    } else {
        0
    }
}

pub fn outer_of(obj: usize) -> usize {
    if obj != 0 && OBJ_OUTER.known() {
        rptr(OBJ_OUTER.at(obj))
    } else {
        0
    }
}

pub fn outermost(mut obj: usize) -> usize {
    for _ in 0..32 {
        if obj == 0 {
            break;
        }
        let o = outer_of(obj);
        if o == 0 {
            return obj;
        }
        obj = o;
    }
    obj
}

/// The object's name, including the `_N` number suffix.
pub fn name_of(obj: usize) -> String {
    if obj == 0 || !OBJ_NAME.known() {
        return String::new();
    }
    let mut s = raw_name(obj, OBJ_NAME.get());
    let number = ri32(OBJ_NAME.at(obj) + 4);
    if number > 0 && number < 0x100_0000 {
        s += &format!("_{}", number - 1);
    }
    s
}

/// `Outer.Outer.Name`
pub fn path_of(obj: usize) -> String {
    let mut path = name_of(obj);
    let mut o = outer_of(obj);
    for _ in 0..32 {
        if o == 0 {
            break;
        }
        path = format!("{}.{path}", name_of(o));
        o = outer_of(o);
    }
    path
}

/// `ClassName Outer.Name`
pub fn full_name(obj: usize) -> String {
    if obj == 0 {
        return "None".to_owned();
    }
    format!("{} {}", name_of(class_of(obj)), path_of(obj))
}

/// Finds an object by dotted path (e.g. "Engine.Actor"), optionally requiring its class name.
pub fn find_by_path(path: &str, class_name: Option<&str>) -> usize {
    let leaf = path.rsplit('.').next().unwrap_or(path);
    for p in snapshot() {
        if p == 0 || name_of(p) != leaf {
            continue;
        }
        if class_name.is_some_and(|c| name_of(class_of(p)) != c) {
            continue;
        }
        if path_of(p) == path {
            return p;
        }
    }
    0
}

/// Discovers the Name, Class and Outer offsets (idempotent; needs names::ready()) from facts
/// that hold in every UE3 build:
///  - The Core package's early objects are named Core/Object/Class/Field/Struct/...
///  - The object named "Class" (Core.Class) is its own class.
///  - The class object named "Object" has outer "Core".
pub fn calibrate() -> bool {
    if CALIBRATED.load(Ordering::Acquire) {
        return true;
    }
    if global() == 0 || !names::ready() {
        return false;
    }
    let objs = snapshot();
    if objs.len() < 1000 {
        return false;
    }
    let sample = &objs[..objs.len().min(8000)];
    let all: HashSet<usize> = objs.iter().copied().collect();
    let name_count = names::count();
    let index_off = OBJ_INDEX.get();

    // --- Name: the offset whose FName resolves to the most DISTINCT well-known class names.
    // Counting distinct names (not hits) matters: small ints like 1 or 4 are common in other
    // fields and resolve to hardcoded names ("ByteProperty", "FloatProperty"), which would
    // otherwise outscore the real Name field. Verified live: Name is at +0x18 on CL 29795.
    const KNOWN: &[&str] = &[
        "Object",
        "Class",
        "Field",
        "Struct",
        "State",
        "Function",
        "Package",
        "Enum",
        "Const",
        "Property",
        "TextBuffer",
        "System",
        "Subsystem",
        "Commandlet",
        "Interface",
        "Actor",
        "Pawn",
        "Controller",
        "PlayerController",
        "Info",
        "GameInfo",
        "Level",
        "World",
    ];
    let (mut best_name, mut best_score) = (-1, 0);
    for o in (4..MAX_OBJ_OFFSET).step_by(4) {
        if o == index_off {
            continue;
        }
        let mut seen = HashSet::new();
        for &p in sample {
            if p == 0 {
                continue;
            }
            let idx = ri32(p + o as usize);
            if idx <= 0 || idx >= name_count {
                continue;
            }
            let n = names::get(idx);
            if KNOWN.contains(&n.as_str()) {
                seen.insert(n);
            }
        }
        if seen.len() > best_score {
            best_score = seen.len();
            best_name = o;
        }
    }
    if best_score < 5 {
        static WARNED: AtomicI32 = AtomicI32::new(0);
        if WARNED.fetch_add(1, Ordering::Relaxed) < 3 {
            log_warn!("Calibrate: UObject::Name not found yet (best score {best_score})");
        }
        return false;
    }
    OBJ_NAME.set(best_name);

    // --- Class: a pointer into GObjects for ~all objects, and Core.Class is its own class.
    let mut best_class = -1;
    for o in (4..MAX_OBJ_OFFSET).step_by(4) {
        if o == index_off || o == best_name || o == best_name + 4 {
            continue;
        }
        let (mut in_set, mut nonnull) = (0usize, 0usize);
        for &p in sample {
            if p == 0 {
                continue;
            }
            nonnull += 1;
            if all.contains(&rptr(p + o as usize)) {
                in_set += 1;
            }
        }
        if nonnull == 0 || in_set * 100 < nonnull * 95 {
            continue;
        }
        let self_class = objs
            .iter()
            .any(|&p| p != 0 && rptr(p + o as usize) == p && raw_name(p, best_name) == "Class");
        if self_class {
            best_class = o;
            break;
        }
    }
    if best_class < 0 {
        log_warn!(
            "Calibrate: UObject::Class not found (Name was +0x{best_name:X}, score {best_score})"
        );
        return false;
    }
    OBJ_CLASS.set(best_class);

    // --- Outer: for the class object "Object", the outer is the package "Core" (whose outer is
    // null).
    let mut best_outer = -1;
    'outer: for o in (4..MAX_OBJ_OFFSET).step_by(4) {
        if o == index_off || o == best_name || o == best_name + 4 || o == best_class {
            continue;
        }
        for &p in &objs {
            if p == 0 || raw_name(p, best_name) != "Object" {
                continue;
            }
            if raw_name(rptr(p + best_class as usize), best_name) != "Class" {
                continue;
            }
            let outer = rptr(p + o as usize);
            if all.contains(&outer)
                && raw_name(outer, best_name) == "Core"
                && rptr(outer + o as usize) == 0
            {
                best_outer = o;
                break 'outer;
            }
        }
    }
    if best_outer < 0 {
        log_warn!("Calibrate: UObject::Outer not found");
        return false;
    }
    OBJ_OUTER.set(best_outer);

    CALIBRATED.store(true, Ordering::Release);
    log_info!(
        "UObject layout: Index +0x{index_off:X}, Name +0x{best_name:X} (score {best_score}), Class +0x{best_class:X}, \
         Outer +0x{best_outer:X}"
    );
    true
}

/// find() and calibrate() both succeeded.
pub fn ready() -> bool {
    global() != 0 && CALIBRATED.load(Ordering::Acquire)
}
