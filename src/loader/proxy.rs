//! dinput8.dll proxy.
//!
//! BioShockInfinite.exe statically imports DINPUT8.dll!DirectInput8Create. Windows looks for it
//! in the exe folder first (dinput8 is not a KnownDLL), so our DLL loads at process start.
//! Every export forwards to the real DLL:
//!   1. `<our folder>\dinput8_chain.dll` if present (another mod, e.g. ReShade/ASI loader), else
//!   2. the system dinput8.dll (SysWOW64 for this 32-bit process).
//!
//! The exports are undecorated (`DirectInput8Create`, not `_DirectInput8Create@20`), like the
//! system DLL's.

use std::ffi::{CStr, c_void};
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Foundation::{GetLastError, HMODULE};
use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{GUID, PCSTR, PCWSTR};

use crate::core::{guarded, paths};

const S_FALSE: i32 = 1;
const E_FAIL: i32 = 0x8000_4005_u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: i32 = 0x8004_0111_u32 as i32;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn load(p: &Path) -> Option<HMODULE> {
    let w = wide(p);
    // SAFETY: a NUL-terminated path.
    unsafe { LoadLibraryW(PCWSTR(w.as_ptr())) }.ok()
}

/// The real dinput8 (loaded once, on the first forwarded call).
fn real_module() -> Option<HMODULE> {
    static REAL: OnceLock<usize> = OnceLock::new();
    let m = *REAL.get_or_init(|| {
        let chain = paths::self_dir().join("dinput8_chain.dll");
        let w = wide(&chain);
        // SAFETY: a NUL-terminated path.
        if unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) } != INVALID_FILE_ATTRIBUTES {
            let m = load(&chain);
            log_info!(
                "dinput8 proxy: chain-loading {} -> {:08X}",
                chain.display(),
                m.map_or(0, |m| m.0 as usize)
            );
            if let Some(m) = m {
                return m.0 as usize;
            }
        }
        let mut sys = [0u16; 260];
        // SAFETY: valid buffer. WOW64 redirects System32 -> SysWOW64.
        let n = unsafe { GetSystemDirectoryW(Some(&mut sys)) } as usize;
        let path =
            PathBuf::from(String::from_utf16_lossy(&sys[..n.min(sys.len())])).join("dinput8.dll");
        match load(&path) {
            Some(m) => {
                log_info!(
                    "dinput8 proxy: forwarding to system dinput8.dll ({:08X})",
                    m.0 as usize
                );
                m.0 as usize
            }
            None => {
                // SAFETY: no preconditions.
                let err = unsafe { GetLastError() }.0;
                log_error!(
                    "dinput8 proxy: failed to load {} (err {err})",
                    path.display()
                );
                0
            }
        }
    });
    (m != 0).then_some(HMODULE(m as *mut c_void))
}

/// The real export `name`, as a function pointer of type `F`.
///
/// # Safety
/// `F` must be the export's exact function pointer type.
unsafe fn real<F: Copy>(name: &CStr) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    let m = real_module()?;
    // SAFETY: a valid module and a NUL-terminated name.
    let p = unsafe { GetProcAddress(m, PCSTR(name.as_ptr().cast())) }?;
    // SAFETY: guaranteed by the caller.
    Some(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, F>(&p) })
}

type DirectInput8CreateFn =
    unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void, *mut c_void) -> i32;
type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> i32;
type HresultFn = unsafe extern "system" fn() -> i32;
type GetdfDIJoystickFn = unsafe extern "system" fn() -> *const c_void;

/// Resolves an export once per process.
macro_rules! cached {
    ($ty:ty, $name:literal) => {{
        static FN: OnceLock<Option<$ty>> = OnceLock::new();
        // SAFETY: the type is the export's documented signature.
        *FN.get_or_init(|| unsafe { real::<$ty>($name) })
    }};
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DirectInput8Create(
    inst: *mut c_void,
    version: u32,
    riid: *const GUID,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    guarded(E_FAIL, || {
        let Some(f) = cached!(DirectInput8CreateFn, c"DirectInput8Create") else {
            return E_FAIL;
        };
        // SAFETY: forwarding the caller's arguments unchanged.
        let hr = unsafe { f(inst, version, riid, out, outer) };
        log_info!(
            "DirectInput8Create(version=0x{version:x}) -> 0x{:08x}",
            hr as u32
        );
        // SAFETY: on success `out` holds the new interface.
        if hr >= 0 && !out.is_null() && outer.is_null() {
            let created = unsafe { *out };
            if !created.is_null() {
                crate::ui::input_block::on_direct_input_created(created);
            }
        }
        hr
    })
}

/// We stay loaded for the life of the process.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> i32 {
    S_FALSE
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> i32 {
    guarded(CLASS_E_CLASSNOTAVAILABLE, || {
        match cached!(DllGetClassObjectFn, c"DllGetClassObject") {
            // SAFETY: forwarding the caller's arguments unchanged.
            Some(f) => unsafe { f(clsid, riid, out) },
            None => CLASS_E_CLASSNOTAVAILABLE,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> i32 {
    // SAFETY: no arguments.
    guarded(E_FAIL, || {
        cached!(HresultFn, c"DllRegisterServer").map_or(E_FAIL, |f| unsafe { f() })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> i32 {
    // SAFETY: no arguments.
    guarded(E_FAIL, || {
        cached!(HresultFn, c"DllUnregisterServer").map_or(E_FAIL, |f| unsafe { f() })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn GetdfDIJoystick() -> *const c_void {
    guarded(std::ptr::null(), || {
        // SAFETY: no arguments.
        cached!(GetdfDIJoystickFn, c"GetdfDIJoystick").map_or(std::ptr::null(), |f| unsafe { f() })
    })
}
