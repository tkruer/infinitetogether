//! GNames: the global `TArray<FNameEntry*>` (FName::Names).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::mem::{TArrayRaw, rptr};
use crate::core::paths::exe_base;
use crate::core::pattern;
use crate::core::safe_read::{safe_copy, safe_read};

static GLOBAL: AtomicUsize = AtomicUsize::new(0);
/// Offset of the string inside an FNameEntry.
static STR_OFF: AtomicUsize = AtomicUsize::new(0);
static WIDE: AtomicBool = AtomicBool::new(false);

/// Reads a NUL-terminated name (ANSI or UTF-16; non-ASCII becomes '?'). Truncated names are
/// returned as far as they could be read.
fn read_string(at: usize, wide: bool) -> Option<String> {
    let mut buf = [0u8; 256];
    // Shrink near page ends.
    let got = [256, 64, 16]
        .into_iter()
        .find(|&n| safe_copy(&mut buf[..n], at))?;
    let mut out = String::new();
    if wide {
        for pair in buf[..got].chunks_exact(2) {
            let c = u16::from_le_bytes([pair[0], pair[1]]);
            if c == 0 {
                break;
            }
            out.push(if c < 128 { char::from(c as u8) } else { '?' });
        }
    } else {
        for &b in &buf[..got] {
            if b == 0 {
                break;
            }
            // Bytes >= 128 are kept as Latin-1, like the C++ std::string held them raw.
            out.push(char::from(b));
        }
    }
    Some(out)
}

fn plausible(a: &TArrayRaw) -> bool {
    (1000..=(1 << 22)).contains(&a.num) && a.max >= a.num && a.data >= 0x10000
}

/// Structural scan of the exe's .data section.
///
/// GNames is a `TArray<FNameEntry*> {Data, Num, Max}` global. Entry 0 is always "None" and
/// entry 1 a hardcoded property type name (UE3: "ByteProperty"). The FNameEntry layout of this
/// fork is unknown, so the first 0x40 bytes of entry 0 are searched for the string (ANSI or
/// UTF-16) and the same offset is confirmed on entry 1. This survives recompiles because it
/// depends on data, not code bytes.
fn scan_data() -> bool {
    let r = pattern::section(exe_base(), ".data");
    if r.size == 0 {
        log_error!("GNames: exe has no .data section?");
        return false;
    }
    let mut snap = vec![0u8; r.size];
    if !safe_copy(&mut snap, r.start) {
        log_error!("GNames: could not snapshot .data");
        return false;
    }
    let mut i = 0;
    while i + size_of::<TArrayRaw>() <= r.size {
        let w =
            |k: usize| u32::from_le_bytes(snap[i + k..i + k + 4].try_into().unwrap_or_default());
        let a = TArrayRaw {
            data: w(0),
            num: w(4),
            max: w(8),
        };
        if plausible(&a) && a.max <= (1 << 23) && try_at(r.start + i, ".data structural scan") {
            return true;
        }
        i += 4;
    }
    false
}

/// A byte signature that yields the address of the GNames TArray as an absolute operand.
struct Sig {
    name: &'static str,
    pattern: &'static str,
    operand: usize,
}

// See docs/signatures.md; verified with tools/recon/sigtest.py.
const SIGS: &[Sig] = &[
    // FName::IsValid(): Index >= 0 && Index < Names.Num() && Names(Index) != NULL
    Sig {
        name: "FNameIsValid",
        pattern: "8B 0A 85 C9 78 ?? 3B 0D ?? ?? ?? ?? 7D ?? A1 ?? ?? ?? ?? 83 3C 88 00",
        operand: 15,
    },
    // FName::Init(): grows Names (mov eax,[Names.Num]; mov edx,eax; mov edi,[Names.Data])
    Sig {
        name: "FNameInit",
        pattern: "A1 ?? ?? ?? ?? 8B D0 8B 3D ?? ?? ?? ?? 89 1C 8D",
        operand: 9,
    },
];

/// Validates a candidate global and adopts it.
pub fn try_at(global: usize, method: &str) -> bool {
    let Some(a) = safe_read::<TArrayRaw>(global).filter(plausible) else {
        return false;
    };
    let Some(e) = safe_read::<[u32; 2]>(a.data as usize).filter(|e| e[0] != 0 && e[1] != 0) else {
        return false;
    };
    let mut buf = [0u8; 0x50];
    if !safe_copy(&mut buf, e[0] as usize) {
        return false;
    }
    const WIDE_NONE: [u8; 10] = [b'N', 0, b'o', 0, b'n', 0, b'e', 0, 0, 0];
    for off in 0..=0x40 {
        let ansi = &buf[off..off + 5] == b"None\0";
        let wide = !ansi && buf[off..off + 10] == WIDE_NONE;
        if !ansi && !wide {
            continue;
        }
        let Some(s1) = read_string(e[1] as usize + off, wide) else {
            continue;
        };
        if s1.len() < 8 || !s1.ends_with("Property") {
            continue;
        }
        STR_OFF.store(off, Ordering::Relaxed);
        WIDE.store(wide, Ordering::Relaxed);
        GLOBAL.store(global, Ordering::Release);
        log_info!(
            "GNames found ({method}): global @{global:08X} (RVA 0x{:X}), {} names, string at entry+0x{off:X} ({}), \
             entry[1]=\"{s1}\"",
            global - exe_base(),
            a.num,
            if wide { "UTF-16" } else { "ANSI" }
        );
        return true;
    }
    false
}

/// Locates GNames. Idempotent. Logs which method succeeded.
pub fn find() -> bool {
    if ready() {
        return true;
    }
    for s in SIGS {
        let Some(addr) = pattern::resolve_abs_operand(exe_base(), s.pattern, s.operand) else {
            log_warn!("GNames signature {}: no consistent match", s.name);
            continue;
        };
        if try_at(addr, &format!("signature {}", s.name)) {
            return true;
        }
        // Resolved, but the array isn't populated yet (early startup) or the sig went stale.
    }
    scan_data()
}

pub fn ready() -> bool {
    global() != 0
}

/// Address of the TArray global inside the exe's .data.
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

/// The name at `index`, or "" if out of range or unreadable.
pub fn get(index: i32) -> String {
    let g = global();
    if g == 0 || index < 0 {
        return String::new();
    }
    let Some(a) = safe_read::<TArrayRaw>(g) else {
        return String::new();
    };
    if index as u32 >= a.num {
        return String::new();
    }
    let entry = rptr((a.data as usize).wrapping_add(4 * index as usize));
    if entry == 0 {
        return String::new();
    }
    read_string(
        entry + STR_OFF.load(Ordering::Relaxed),
        WIDE.load(Ordering::Relaxed),
    )
    .unwrap_or_default()
}

/// Index of `name`, or -1. Scans every name: not for per-frame use.
pub fn index_of(name: &str) -> i32 {
    (0..count()).find(|&i| get(i) == name).unwrap_or(-1)
}
