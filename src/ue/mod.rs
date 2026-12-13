//! Unreal Engine 3 access: GNames, GObjects, the calibrated layouts and reflection.

pub mod layout;
pub mod mem;
pub mod names;
pub mod objects;
pub mod reflection;

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

use crate::core::paths::exe_base;
use crate::core::pattern;
use layout::{OBJ_CLASS, OBJ_INDEX, OBJ_NAME, OBJ_OUTER};

static STATUS: Mutex<&'static str> = Mutex::new("not started");
static ATTEMPTS: AtomicU32 = AtomicU32::new(0);

fn set_status(s: &'static str) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

/// Short human-readable state for the overlay.
pub fn status() -> &'static str {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Logs code sites in .text that embed `addr` (or addr+4, i.e. .Num) as an absolute operand,
/// with surrounding bytes. Used offline to derive byte signatures (docs/signatures.md).
fn log_xrefs(what: &str, addr: usize) {
    let base = exe_base();
    let text = pattern::section(base, ".text");
    if text.size == 0 {
        return;
    }
    // SAFETY: the exe's .text section is mapped for its whole virtual size.
    let p = unsafe { std::slice::from_raw_parts(text.start as *const u8, text.size) };
    let mut found = 0;
    let mut i = 16;
    while i + 12 <= p.len() && found < 12 {
        let v = u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]) as usize;
        if v == addr || v == addr + 4 {
            let mut hex = String::new();
            for b in &p[i - 16..i + 12] {
                let _ = write!(hex, "{b:02X} ");
            }
            log_info!(
                "xref {what}{} @RVA 0x{:X}: {hex}",
                if v == addr { "" } else { "+4" },
                text.start + i - base
            );
            found += 1;
        }
        i += 1;
    }
    log_info!("xref {what}: {found} site(s) logged (operand at byte 16 of each dump)");
}

/// Incremental, idempotent: finds GNames, GObjects, then calibrates the layouts. Call
/// repeatedly (e.g. every few seconds) until it returns true. Logs each milestone once.
pub fn init() -> bool {
    if ready() {
        return true;
    }
    let attempts = ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1;
    let chatty = attempts == 1 || attempts.is_multiple_of(10);

    let had_names = names::ready();
    if !names::find() {
        set_status("searching GNames...");
        if chatty {
            log_warn!("GNames not found yet (attempt {attempts})");
        }
        return false;
    }
    if !had_names {
        log_xrefs("GNames", names::global());
    }

    let had_objs = objects::global() != 0;
    if !objects::find() {
        set_status("searching GObjects...");
        if chatty {
            log_warn!("GObjects not found yet (attempt {attempts})");
        }
        return false;
    }
    if !had_objs {
        log_xrefs("GObjects", objects::global());
    }

    if !objects::calibrate() {
        set_status("calibrating UObject layout...");
        return false;
    }
    if !reflection::calibrate() {
        set_status("calibrating reflection (waiting for Engine classes)...");
        return false;
    }
    set_status("ready");
    log_info!(
        "UE ready: {} names, {} objects",
        names::count(),
        objects::count()
    );
    true
}

pub fn ready() -> bool {
    objects::ready() && reflection::ready()
}

// ---- dumps (sampler thread). Each returns the number of entries written, or -1. ------------

fn create(path: &Path) -> Option<BufWriter<File>> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path);
    f.ok().map(BufWriter::new)
}

pub fn dump_names(path: &Path) -> i32 {
    let Some(mut f) = create(path) else { return -1 };
    let mut written = 0;
    for i in 0..names::count() {
        let s = names::get(i);
        if s.is_empty() {
            continue;
        }
        let _ = write!(f, "[{i:7}] {s}\r\n");
        written += 1;
    }
    if f.flush().is_err() { -1 } else { written }
}

pub fn dump_objects(path: &Path) -> i32 {
    let Some(mut f) = create(path) else { return -1 };
    let mut written = 0;
    for (i, &obj) in objects::snapshot().iter().enumerate() {
        if obj == 0 {
            continue;
        }
        let _ = write!(f, "[{i:7}] {obj:08X} {}\r\n", objects::full_name(obj));
        written += 1;
    }
    if f.flush().is_err() { -1 } else { written }
}

pub fn dump_classes(path: &Path) -> i32 {
    let c_class = objects::find_by_path("Core.Class", Some("Class"));
    if c_class == 0 {
        return -1;
    }
    let Some(mut f) = create(path) else { return -1 };
    let _ = write!(
        f,
        "// Class layouts from runtime reflection. Offsets are into the object.\r\n"
    );
    let _ = write!(
        f,
        "// UObject: Index +0x{:X} Name +0x{:X} Class +0x{:X} Outer +0x{:X}\r\n\r\n",
        OBJ_INDEX.get(),
        OBJ_NAME.get(),
        OBJ_CLASS.get(),
        OBJ_OUTER.get()
    );
    let mut written = 0;
    for obj in objects::snapshot() {
        if obj == 0 || objects::class_of(obj) != c_class {
            continue;
        }
        let name = objects::name_of(obj);
        if name.starts_with("Default__") {
            continue;
        }
        let _ = write!(
            f,
            "class {} : {}   // {name}\r\n",
            objects::path_of(obj),
            objects::name_of(reflection::super_of(obj))
        );
        let mut props = Vec::new();
        reflection::for_each_prop(obj, false, |p| {
            props.push(p.clone());
            true
        });
        props.sort_by_key(|p| p.offset);
        for p in &props {
            let _ = write!(
                f,
                "  +0x{:04X}  {:4}  {:<18} {}\r\n",
                p.offset, p.elem_size, p.type_name, p.name
            );
        }
        let _ = write!(f, "\r\n");
        written += 1;
    }
    if f.flush().is_err() { -1 } else { written }
}
