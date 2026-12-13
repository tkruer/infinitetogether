//! Where we are: our own DLL, the game exe.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::core::PCWSTR;

static SELF: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

pub fn set_module(module: HMODULE) {
    SELF.store(module.0, Ordering::Relaxed);
}

/// Our dinput8.dll.
pub fn self_module() -> HMODULE {
    HMODULE(SELF.load(Ordering::Relaxed))
}

/// Base address of BioShockInfinite.exe (ASLR: different on every start).
pub fn exe_base() -> usize {
    // SAFETY: no preconditions; the exe module is always loaded.
    unsafe { GetModuleHandleW(PCWSTR::null()) }.map_or(0, |m| m.0 as usize)
}

fn module_path(module: Option<HMODULE>) -> PathBuf {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is a valid buffer of its length.
        let n = unsafe { GetModuleFileNameW(module, &mut buf) } as usize;
        if n == 0 {
            return PathBuf::new();
        }
        if n < buf.len() {
            return OsString::from_wide(&buf[..n]).into();
        }
        buf.resize(buf.len() * 2, 0);
    }
}

/// Folder containing our dinput8.dll.
pub fn self_dir() -> PathBuf {
    let p = module_path(Some(self_module()));
    p.parent().map(PathBuf::from).unwrap_or(p)
}

/// Full path of the process exe.
pub fn host_exe_path() -> PathBuf {
    module_path(None)
}

/// File name only, e.g. BioShockInfinite.exe.
pub fn host_exe_name() -> String {
    host_exe_path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
