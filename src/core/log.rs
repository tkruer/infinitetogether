//! `InfiniteTogether.log` next to the DLL, plus an in-memory ring buffer for the overlay.
//!
//! Line format: `HH:MM:SS.mmm [INF] [ tid] message` (local time). Every line is written through
//! to the file immediately, so the log survives a crash.

// The logging macros (format!-style). Declared first: `macro_rules!` is order-dependent.
#[allow(unused_macros)]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::core::log::write($crate::core::log::Level::Debug, &::std::format!($($arg)*)) };
}
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::core::log::write($crate::core::log::Level::Info, &::std::format!($($arg)*)) };
}
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::core::log::write($crate::core::log::Level::Warn, &::std::format!($($arg)*)) };
}
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::core::log::write($crate::core::log::Level::Error, &::std::format!($($arg)*)) };
}

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentThreadId;

use super::crash;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[allow(dead_code)] // log_debug! exists, but nothing logs at Debug yet (as in the C++ build)
    Debug,
    Info,
    Warn,
    Error,
}

pub struct Line {
    pub level: Level,
    /// Already formatted, including the timestamp.
    pub text: String,
}

const MAX_LINES: usize = 2000;
/// Longer messages are cut (the C++ build formatted into a 2 KB buffer).
const MAX_MESSAGE: usize = 2047;

struct State {
    lines: VecDeque<Line>,
    file: Option<File>,
}

static STATE: Mutex<State> = Mutex::new(State {
    lines: VecDeque::new(),
    file: None,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn tag(level: Level) -> &'static str {
    match level {
        Level::Debug => "DBG",
        Level::Info => "INF",
        Level::Warn => "WRN",
        Level::Error => "ERR",
    }
}

/// Opens the log file (truncating; other processes may read it while the game runs) and
/// installs the first-chance exception recorder on it. Only the first call does anything;
/// lines written before it are kept in memory and flushed to the file here.
pub fn init(path: &Path) {
    let mut s = state();
    if s.file.is_some() {
        return;
    }
    let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
    else {
        return;
    };
    // Flush anything logged before the file was open.
    for l in &s.lines {
        let _ = write!(file, "{}\r\n", l.text);
    }
    let installed = crash::install(file.as_raw_handle());
    s.file = Some(file);
    drop(s);
    if installed {
        log_info!("First-chance exception logging enabled (UTC)");
    } else {
        log_error!("First-chance exception logging failed");
    }
}

pub fn write(level: Level, msg: &str) {
    let (level, text) = format_line(level, msg);
    append(&mut state(), level, text);
}

/// Like [`write`], but gives up after ~100 ms instead of waiting forever for the log lock (for
/// the panic hook, which may run while its own thread holds the lock).
pub fn try_write(level: Level, msg: &str) {
    let (level, text) = format_line(level, msg);
    for _ in 0..100 {
        match STATE.try_lock() {
            Ok(mut s) => return append(&mut s, level, text),
            Err(std::sync::TryLockError::Poisoned(e)) => {
                return append(&mut e.into_inner(), level, text);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
        }
    }
}

fn format_line(level: Level, msg: &str) -> (Level, String) {
    let mut end = msg.len().min(MAX_MESSAGE);
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    // SAFETY: plain Win32 queries without preconditions.
    let (t, tid) = unsafe { (GetLocalTime(), GetCurrentThreadId()) };
    let text = format!(
        "{:02}:{:02}:{:02}.{:03} [{}] [{tid:5}] {}",
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
        tag(level),
        &msg[..end]
    );
    (level, text)
}

fn append(s: &mut State, level: Level, text: String) {
    if let Some(file) = s.file.as_mut() {
        // Unbuffered: every line hits the disk (crash-safe).
        let _ = file.write_all(format!("{text}\r\n").as_bytes());
    }
    s.lines.push_back(Line { level, text });
    if s.lines.len() > MAX_LINES {
        s.lines.pop_front();
    }
}

/// Visits the in-memory ring buffer (the most recent lines) under the log lock. Keep `f`
/// cheap and do not log from it: it blocks every other thread that logs.
pub fn for_each(mut f: impl FnMut(&Line)) {
    for l in &state().lines {
        f(l);
    }
}

pub fn count() -> usize {
    state().lines.len()
}
