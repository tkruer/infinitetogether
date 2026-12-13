//! First-chance exception records in the log, for crashes the game's own handler turns into
//! "Fatal error!" before anything else sees them.
//!
//! The handler runs on the faulting thread, possibly with the heap or the log lock in a broken
//! state: it does no formatting, allocation, locking, loader traversal or reads from faulting
//! addresses, and it never panics. It writes one line straight to the log file handle.

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use windows::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, GetLastError, HANDLE, SetLastError};
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_POINTERS, ReadProcessMemory,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{MEM_IMAGE, MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::ProcessStatus::{GetMappedFileNameW, GetModuleInformation, MODULEINFO};
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};
use windows::core::PCWSTR;

// Thread ids of the mod's threads (and the game thread), so a record names the thread's role.
pub static GAME: AtomicU32 = AtomicU32::new(0);
pub static RENDER: AtomicU32 = AtomicU32::new(0);
pub static SAMPLER: AtomicU32 = AtomicU32::new(0);
pub static NETWORK: AtomicU32 = AtomicU32::new(0);
pub static INIT: AtomicU32 = AtomicU32::new(0);

/// The last notable step any thread started ("sampler.Puppet", ...). Static strings only, so
/// the handler can print it without touching memory that may be freed.
static LAST: AtomicPtr<c_char> = AtomicPtr::new(c"startup".as_ptr().cast_mut());

pub fn set_last(label: &'static CStr) {
    LAST.store(label.as_ptr().cast_mut(), Ordering::Relaxed);
}

pub fn current_thread_id() -> u32 {
    // SAFETY: no preconditions.
    unsafe { GetCurrentThreadId() }
}

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
/// Code of a C++ `throw` (MSVC): routine, never a crash by itself.
const CPP_EXCEPTION: u32 = 0xE06D_7363;

static FILE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static HOST: AtomicU32 = AtomicU32::new(0);
static HOST_SIZE: AtomicU32 = AtomicU32::new(0);
static BUSY: AtomicBool = AtomicBool::new(false);

/// A fixed buffer, only touched by the thread that holds `BUSY`.
struct Record {
    data: [u8; 768],
    size: usize,
}

impl Record {
    fn byte(&mut self, b: u8) {
        if self.size < self.data.len() {
            self.data[self.size] = b;
            self.size += 1;
        }
    }

    fn add(&mut self, s: &[u8]) {
        for &b in s {
            self.byte(b);
        }
    }

    fn number(&mut self, mut n: u32, width: usize, base: u32) {
        let mut digits = [0u8; 32];
        let mut count = 0;
        loop {
            digits[count] = b"0123456789ABCDEF"[(n % base) as usize];
            count += 1;
            n /= base;
            if n == 0 && count >= width {
                break;
            }
        }
        while count > 0 {
            count -= 1;
            self.byte(digits[count]);
        }
    }

    fn dec(&mut self, n: u32) {
        self.number(n, 1, 10);
    }

    fn hex(&mut self, n: u32) {
        self.add(b"0x");
        self.number(n, 8, 16);
    }
}

struct Scratch {
    line: Record,
    path: [u16; 1024],
}

struct Exclusive(std::cell::UnsafeCell<Scratch>);
// SAFETY: only accessed by the one thread that won `BUSY`.
unsafe impl Sync for Exclusive {}

static SCRATCH: Exclusive = Exclusive(std::cell::UnsafeCell::new(Scratch {
    line: Record {
        data: [0; 768],
        size: 0,
    },
    path: [0; 1024],
}));

fn role(tid: u32) -> &'static [u8] {
    let is = |a: &AtomicU32| a.load(Ordering::Relaxed) == tid;
    if is(&GAME) {
        b"game"
    } else if is(&RENDER) {
        b"render"
    } else if is(&SAMPLER) {
        b"sampler"
    } else if is(&NETWORK) {
        b"net"
    } else if is(&INIT) {
        b"init"
    } else {
        b"other"
    }
}

/// `module.dll+0x...` for an image, else `base=0x...+0x...`.
fn location(s: &mut Scratch, pc: *const c_void) {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `info` is a valid out buffer of the given size.
    if unsafe { VirtualQuery(Some(pc), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return s.line.add(b"unknown");
    }
    let len = if info.Type == MEM_IMAGE {
        // SAFETY: `path` is a valid buffer; the call only reads the address space map.
        unsafe { GetMappedFileNameW(GetCurrentProcess(), pc, &mut s.path) as usize }
    } else {
        0
    };
    if len != 0 && len < s.path.len() {
        let mut start = len;
        while start > 0 && s.path[start - 1] != u16::from(b'\\') {
            start -= 1;
        }
        for &c in s.path[start..len].iter().take(255) {
            s.line.byte(if (32..127).contains(&c) {
                c as u8
            } else {
                b'?'
            });
        }
    } else {
        s.line.add(b"base=");
        s.line.hex(info.AllocationBase as u32);
    }
    s.line.add(b"+");
    s.line
        .hex((pc as u32).wrapping_sub(info.AllocationBase as u32));
}

unsafe extern "system" fn observe(e: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let (ex, ctx) = unsafe { (&*(*e).ExceptionRecord, &*(*e).ContextRecord) };
    let code = ex.ExceptionCode.0 as u32;
    // Ignore routine C++ throws, debugger notifications and guard page stack growth.
    if (code >> 30) != 3 || code == CPP_EXCEPTION || BUSY.swap(true, Ordering::Acquire) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: we own SCRATCH until BUSY is cleared below.
    let s = unsafe { &mut *SCRATCH.0.get() };
    // SAFETY: plain Win32 calls; every buffer is valid.
    unsafe {
        let saved = GetLastError();
        let tid = GetCurrentThreadId();
        let t = GetSystemTime();
        let line = &mut s.line;
        line.size = 0;
        line.number(u32::from(t.wHour), 2, 10);
        line.add(b":");
        line.number(u32::from(t.wMinute), 2, 10);
        line.add(b":");
        line.number(u32::from(t.wSecond), 2, 10);
        line.add(b".");
        line.number(u32::from(t.wMilliseconds), 3, 10);
        line.add(b"Z [ERR] [");
        line.dec(tid);
        line.add(b"] first-chance role=");
        line.add(role(tid));
        line.add(b" code=");
        line.hex(code);
        line.add(b" address=");
        line.hex(ex.ExceptionAddress as u32);
        line.add(b" module=");
        location(s, ex.ExceptionAddress);
        let line = &mut s.line;
        // x86: capture only code locations in the host image. A leaf function can save
        // registers before the return address. These are candidates, not a backtrace.
        if ex.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && ex.NumberParameters >= 2 {
            line.add(b" access=");
            line.hex(ex.ExceptionInformation[1] as u32);
            let mut words = [0u32; 32];
            let mut copied = 0usize;
            let ok = ReadProcessMemory(
                GetCurrentProcess(),
                ctx.Esp as *const c_void,
                words.as_mut_ptr().cast(),
                size_of_val(&words),
                Some(&mut copied),
            )
            .is_ok();
            if ok && copied == size_of_val(&words) {
                let (host, host_size) = (
                    HOST.load(Ordering::Relaxed),
                    HOST_SIZE.load(Ordering::Relaxed),
                );
                let mut found = 0;
                for (i, &w) in words.iter().enumerate() {
                    if found >= 8 {
                        break;
                    }
                    if w.wrapping_sub(host) >= host_size {
                        continue;
                    }
                    line.add(b" stack[");
                    line.dec(i as u32);
                    line.add(b"]=exe+");
                    line.hex(w.wrapping_sub(host));
                    found += 1;
                }
            }
        }
        line.add(b" last=");
        line.add(CStr::from_ptr(LAST.load(Ordering::Relaxed)).to_bytes());
        line.add(b"\r\n");
        let mut written = 0u32;
        let _ = WriteFile(
            HANDLE(FILE.load(Ordering::Relaxed)),
            Some(&line.data[..line.size]),
            Some(&mut written),
            None,
        );
        SetLastError(saved);
    }
    BUSY.store(false, Ordering::Release);
    EXCEPTION_CONTINUE_SEARCH
}

/// Installs the recorder. `file` must stay open for the life of the process (the DLL is
/// pinned and the log file is never closed).
pub fn install(file: *mut c_void) -> bool {
    FILE.store(file, Ordering::Relaxed);
    let mut info = MODULEINFO::default();
    // SAFETY: valid out buffer; the exe module handle is always valid.
    unsafe {
        if let Ok(exe) = GetModuleHandleW(PCWSTR::null())
            && GetModuleInformation(
                GetCurrentProcess(),
                exe,
                &mut info,
                size_of::<MODULEINFO>() as u32,
            )
            .is_ok()
        {
            HOST.store(info.lpBaseOfDll as u32, Ordering::Relaxed);
            HOST_SIZE.store(info.SizeOfImage, Ordering::Relaxed);
        }
        !AddVectoredExceptionHandler(1, Some(observe)).is_null()
    }
}

#[cfg(test)]
mod tests {
    //! Port of the C++ build's tests/crash_test.cpp. Rust has no `__try`, so a second vectored
    //! handler (installed after ours) resumes after the test exception instead.
    use super::*;
    use crate::core::log;
    use windows::Win32::System::Diagnostics::Debug::{
        EXCEPTION_CONTINUE_EXECUTION, RaiseException, RemoveVectoredExceptionHandler,
    };

    const TEST_CODE: u32 = 0xE123_4567;

    unsafe extern "system" fn resume(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes valid exception pointers to a vectored handler.
        let code = unsafe { (*(*info).ExceptionRecord).ExceptionCode.0 as u32 };
        if code == TEST_CODE {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }

    /// A first-chance exception raised while this thread holds the log lock is still
    /// recorded (straight to the file), and logging works afterwards.
    #[test]
    fn records_first_chance_exception_while_log_is_locked() {
        let dir = std::env::temp_dir().join(format!("it-crash-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crash_test.log");
        log::init(&path);
        GAME.store(current_thread_id(), Ordering::Relaxed);
        set_last(c"test");
        // SAFETY: a valid handler; removed again below.
        let resumer = unsafe { AddVectoredExceptionHandler(0, Some(resume)) };
        assert!(!resumer.is_null());
        let mut raised = 0;
        log::for_each(|_| {
            // SAFETY: a continuable software exception; `resume` continues after it.
            unsafe { RaiseException(TEST_CODE, 0, None) };
            raised += 1;
        });
        // SAFETY: the handle AddVectoredExceptionHandler returned.
        unsafe { RemoveVectoredExceptionHandler(resumer) };
        log_info!("after test");

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(raised, 1, "{text}");
        assert!(lines.len() >= 3, "{text}");
        let record = lines[1];
        assert!(
            record.contains("role=game code=0xE1234567 address=0x"),
            "{record}"
        );
        assert!(record.contains("+0x"), "{record}");
        assert!(record.contains("last=test"), "{record}");
        assert!(lines[2].contains("after test"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
