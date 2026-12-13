//! `InfiniteTogether.ini` next to the DLL: the few settings the overlay remembers.

use std::os::windows::ffi::OsStrExt as _;
use std::path::PathBuf;

use windows::Win32::System::WindowsProgramming::{
    GetPrivateProfileIntW, GetPrivateProfileStringW, WritePrivateProfileStringW,
};
use windows::core::PCWSTR;

use super::paths;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn path() -> Vec<u16> {
    let p: PathBuf = paths::self_dir().join("InfiniteTogether.ini");
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// `[section] key=` as an unsigned number, or `default` if absent.
pub fn get_int(section: &str, key: &str, default: i32) -> u32 {
    let (s, k, f) = (wide(section), wide(key), path());
    // SAFETY: NUL-terminated strings.
    unsafe {
        GetPrivateProfileIntW(
            PCWSTR(s.as_ptr()),
            PCWSTR(k.as_ptr()),
            default,
            PCWSTR(f.as_ptr()),
        ) as u32
    }
}

/// `[section] key=` as text (at most 127 characters), or "" if absent.
pub fn get_string(section: &str, key: &str) -> String {
    let (s, k, d, f) = (wide(section), wide(key), wide(""), path());
    let mut buf = [0u16; 128];
    // SAFETY: NUL-terminated strings and a valid buffer.
    let n = unsafe {
        GetPrivateProfileStringW(
            PCWSTR(s.as_ptr()),
            PCWSTR(k.as_ptr()),
            PCWSTR(d.as_ptr()),
            Some(&mut buf),
            PCWSTR(f.as_ptr()),
        )
    } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Writes `[section] key=value`. False if the file cannot be written.
pub fn set(section: &str, key: &str, value: &str) -> bool {
    let (s, k, v, f) = (wide(section), wide(key), wide(value), path());
    // SAFETY: NUL-terminated strings.
    unsafe {
        WritePrivateProfileStringW(
            PCWSTR(s.as_ptr()),
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            PCWSTR(f.as_ptr()),
        )
    }
    .is_ok()
}
