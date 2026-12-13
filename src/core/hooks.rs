//! Function hooks (MinHook).
//!
//! The `minhook` crate builds and links the MinHook C library. Its Rust wrapper initializes
//! MinHook lazily and panics if that fails, which does not fit "fail soft", so the few C
//! functions needed here are declared directly (the crate is linked by `extern crate minhook`
//! in lib.rs).

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

type MhStatus = i32;
const MH_OK: MhStatus = 0;
const MH_ERROR_ALREADY_INITIALIZED: MhStatus = 1;
/// `MH_ALL_HOOKS`
const ALL_HOOKS: *mut c_void = std::ptr::null_mut();

unsafe extern "system" {
    fn MH_Initialize() -> MhStatus;
    fn MH_Uninitialize() -> MhStatus;
    fn MH_CreateHook(
        target: *mut c_void,
        detour: *mut c_void,
        original: *mut *mut c_void,
    ) -> MhStatus;
    fn MH_RemoveHook(target: *mut c_void) -> MhStatus;
    fn MH_EnableHook(target: *mut c_void) -> MhStatus;
    fn MH_DisableHook(target: *mut c_void) -> MhStatus;
    fn MH_StatusToString(status: MhStatus) -> *const c_char;
}

fn status_name(s: MhStatus) -> String {
    // SAFETY: MinHook returns a static string for every value.
    unsafe { CStr::from_ptr(MH_StatusToString(s)) }
        .to_string_lossy()
        .into_owned()
}

pub fn init() -> bool {
    // SAFETY: MinHook's own initialization; safe to repeat.
    let s = unsafe { MH_Initialize() };
    if s != MH_OK && s != MH_ERROR_ALREADY_INITIALIZED {
        log_error!("MinHook init failed: {}", status_name(s));
        return false;
    }
    log_info!("MinHook initialized");
    true
}

/// Creates and enables a hook from `target` to `detour`. The trampoline that calls the
/// original is stored into `original` BEFORE the hook goes live, so the detour can always call
/// it. `name` is for the log only.
///
/// # Safety
/// `target` must be the start of a function and `detour` a function with the same signature
/// and calling convention, alive for the rest of the process.
pub unsafe fn install(
    target: *mut c_void,
    detour: *mut c_void,
    original: &AtomicPtr<c_void>,
    name: &str,
) -> bool {
    let mut trampoline = std::ptr::null_mut();
    // SAFETY: guaranteed by the caller.
    let s = unsafe { MH_CreateHook(target, detour, &mut trampoline) };
    if s != MH_OK {
        log_error!(
            "Hook {name} @{:08X}: create failed: {}",
            target as usize,
            status_name(s)
        );
        return false;
    }
    original.store(trampoline, Ordering::Release);
    // SAFETY: the hook was just created.
    let s = unsafe { MH_EnableHook(target) };
    if s != MH_OK {
        log_error!(
            "Hook {name} @{:08X}: enable failed: {}",
            target as usize,
            status_name(s)
        );
        // SAFETY: as above.
        unsafe { MH_RemoveHook(target) };
        return false;
    }
    log_info!("Hook {name} installed @{:08X}", target as usize);
    true
}

pub fn shutdown() {
    // SAFETY: disabling and uninitializing are valid in any state.
    unsafe {
        MH_DisableHook(ALL_HOOKS);
        MH_Uninitialize();
    }
}
