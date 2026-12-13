//! Calling UnrealScript functions (script or native) from our code, through ProcessEvent
//! (Phase 4).
//!
//! The parameter layout comes from reflection: a UFunction is a UStruct whose children are its
//! parameters (plus locals for script functions), each with an offset. Only POD parameters are
//! supported (int, float, byte, bool, object/class pointers, FName, plain structs such as
//! Vector/Rotator). FString/TArray parameters are refused: the engine would own/free that
//! memory.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{LazyLock, Mutex};

use super::game_thread as gt;
use crate::core::safe_read::{Pod, safe_read};
use crate::ue::{objects as obj, reflection};

#[derive(Clone, Debug, Default)]
pub struct Param {
    pub name: String,
    /// Property class, e.g. "FloatProperty".
    pub type_name: String,
    pub offset: i32,
    /// ElementSize.
    pub size: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Function {
    /// The UFunction.
    pub ptr: usize,
    /// e.g. "Engine.Actor.Spawn".
    pub path: String,
    pub params: Vec<Param>,
    /// Covers every child property, plus slack.
    pub buffer_size: i32,
    pub pod_only: bool,
    /// UFunction::iNative: >0 = a numbered native (stock UE3 "native(N)"). Those read their
    /// parameters from the script bytecode stream, not from the ProcessEvent buffer, so calling
    /// them this way passes garbage: invoke() refuses them. -1 = header layout not verified.
    pub native_index: i32,
}

impl Function {
    pub fn find(&self, name: &str) -> Option<&Param> {
        self.params.iter().find(|p| p.name == name)
    }
}

/// Beyond the last child: covers ParmsSize padding we cannot see.
const SLACK: i32 = 256;

// UFunction header fields after UStruct (Infinite, exe in version.rs). Derived 2026-12-11 by
// reading Engine.Actor.Spawn / SkeletalMeshComponent.SetSkeletalMesh /
// Actor.XSetLocalLocationAndMoveActor live (tools/recon, ReadProcessMemory) and matching them to
// reflection: +0x70 FunctionFlags (0x400 = FUNC_Native), +0x74 WORD iNative (267 = stock
// SetLocation's native index), +0x81 BYTE NumParms, +0x82 WORD ParmsSize, +0x84 WORD
// ReturnValueOffset. Each function re-verifies NumParms/ParmsSize against its own reflected
// parameters before iNative is trusted (see describe()).
const FUNC_FLAGS_OFF: usize = 0x70;
const INATIVE_OFF: usize = 0x74;
const NUM_PARMS_OFF: usize = 0x81;
const PARMS_SIZE_OFF: usize = 0x82;
const FUNC_NATIVE: u32 = 0x400;

/// iNative, or -1 if the header does not match this function's reflected params (e.g. a script
/// function, whose children also include locals).
fn read_native_index(f: usize, num_params: usize, params_end: i32) -> i32 {
    let (Some(flags), Some(num), Some(size), Some(inative)) = (
        safe_read::<u32>(f + FUNC_FLAGS_OFF),
        safe_read::<u8>(f + NUM_PARMS_OFF),
        safe_read::<u16>(f + PARMS_SIZE_OFF),
        safe_read::<u16>(f + INATIVE_OFF),
    ) else {
        return -1;
    };
    let aligned_end = (params_end + 3) & !3;
    if usize::from(num) != num_params
        || (i32::from(size) != params_end && i32::from(size) != aligned_end)
    {
        return -1;
    }
    if flags & FUNC_NATIVE == 0 {
        return 0; // script function
    }
    i32::from(inative)
}

fn is_pod(type_name: &str) -> bool {
    matches!(
        type_name,
        "IntProperty"
            | "FloatProperty"
            | "ByteProperty"
            | "BoolProperty"
            | "ObjectProperty"
            | "ClassProperty"
            | "NameProperty"
            | "StructProperty"
            | "ComponentProperty"
    )
}

/// Described functions live for the rest of the process (a handful of entries).
static CACHE: LazyLock<Mutex<HashMap<String, &'static Function>>> = LazyLock::new(Default::default);

/// Looks the function up by path ("Package.Class.Function"), cached after the first success.
/// Read-only; any thread. None if not found or not a Function.
pub fn describe(path: &str) -> Option<&'static Function> {
    if let Some(f) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        return Some(f);
    }
    let fptr = obj::find_by_path(path, Some("Function"));
    if fptr == 0 {
        log_warn!("Call: function {path} not found");
        return None;
    }
    let mut f = Function {
        ptr: fptr,
        path: path.to_owned(),
        pod_only: true,
        native_index: -1,
        ..Default::default()
    };
    let mut end = 0;
    reflection::for_each_prop(fptr, false, |p| {
        if p.offset < 0 || p.offset > 0x4000 || p.elem_size <= 0 || p.elem_size > 0x1000 {
            f.pod_only = false; // nonsense layout: refuse to call this one
            return false;
        }
        f.params.push(Param {
            name: p.name.clone(),
            type_name: p.type_name.clone(),
            offset: p.offset,
            size: p.elem_size,
        });
        if !is_pod(&p.type_name) {
            f.pod_only = false;
        }
        end = end.max(p.offset + p.elem_size);
        f.params.len() < 64
    });
    f.buffer_size = end + SLACK;
    f.native_index = read_native_index(fptr, f.params.len(), end);
    let sig: Vec<String> = f
        .params
        .iter()
        .map(|p| format!("{} {}@+0x{:X}/{}", p.type_name, p.name, p.offset, p.size))
        .collect();
    let nat = if f.native_index > 0 {
        format!(" [numbered native {}: calls refused]", f.native_index)
    } else if f.native_index < 0 {
        " [header unverified]".to_owned()
    } else {
        String::new()
    };
    log_info!(
        "Call: {path} @{fptr:08X} ({}){}{nat}",
        sig.join(", "),
        if f.pod_only {
            ""
        } else {
            " [has non-POD params: calls refused]"
        }
    );
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    Some(
        *cache
            .entry(path.to_owned())
            .or_insert_with(|| Box::leak(Box::new(f))),
    )
}

/// A zero-initialized parameter block for one call.
pub struct Params {
    f: &'static Function,
    buf: Vec<u8>,
}

impl Params {
    pub fn new(f: &'static Function) -> Self {
        Self {
            f,
            buf: vec![0; f.buffer_size.max(0) as usize],
        }
    }

    fn write<T: Pod>(&mut self, p: &Param, v: T) -> bool {
        if p.size < size_of::<T>() as i32 {
            return false;
        }
        let at = p.offset as usize;
        // SAFETY: a Pod value is plain bytes; the range lies inside `buf` (offset + size <=
        // buffer_size by construction).
        let bytes =
            unsafe { std::slice::from_raw_parts((&raw const v).cast::<u8>(), size_of::<T>()) };
        self.buf[at..at + bytes.len()].copy_from_slice(bytes);
        true
    }

    pub fn set<T: Pod>(&mut self, name: &str, v: T) -> bool {
        let f = self.f;
        f.find(name).is_some_and(|p| self.write(p, v))
    }

    /// By position (declaration order), for functions whose parameter names we do not know.
    pub fn set_at<T: Pod>(&mut self, index: usize, v: T) -> bool {
        let f = self.f;
        f.params.get(index).is_some_and(|p| self.write(p, v))
    }

    pub fn get<T: Pod>(&self, name: &str) -> Option<T> {
        let p = self
            .f
            .find(name)
            .filter(|p| p.size >= size_of::<T>() as i32)?;
        let at = p.offset as usize;
        let bytes = &self.buf[at..at + size_of::<T>()];
        // SAFETY: any bit pattern is a valid Pod value; the read is unaligned-safe.
        Some(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
    }

    pub fn data(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast()
    }

    pub fn func(&self) -> &'static Function {
        self.f
    }
}

/// Calls the function on `target` via the original (unhooked) ProcessEvent. GAME THREAD ONLY.
/// Validates the target and the UFunction first; returns false (and logs) instead of calling
/// on anything stale.
pub fn invoke(target: usize, p: &mut Params) -> bool {
    let f = p.func();
    if !gt::is_game_thread() {
        log_error!("Call: {} invoked off the game thread (refused)", f.path);
        return false;
    }
    if !f.pod_only {
        log_error!("Call: {} has non-POD params (refused)", f.path);
        return false;
    }
    if f.native_index > 0 {
        log_error!(
            "Call: {} is numbered native {}, not callable via ProcessEvent (refused)",
            f.path,
            f.native_index
        );
        return false;
    }
    if !obj::is_valid(target) || !obj::is_valid(f.ptr) {
        log_warn!(
            "Call: {} target or function no longer valid (skipped)",
            f.path
        );
        return false;
    }
    gt::call_process_event(target, f.ptr, p.data())
}
