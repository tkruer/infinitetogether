//! Log, crash records, paths, hashing, pattern scanning, guarded memory access and hooks.
//! Nothing here knows about the game's objects.

#[macro_use]
pub mod log;
pub mod crash;
pub mod hooks;
pub mod ini;
pub mod paths;
pub mod pattern;
pub mod safe_read;
pub mod sha256;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, Ordering};

/// Runs `f`, and returns `fallback` if it panics, so a bug in the mod never unwinds into game
/// code (which would abort the process). Every hook, exported function and thread entry goes
/// through this. The panic itself is logged by the hook from [`install_panic_hook`].
pub fn guarded<R>(fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// Logs panics (message and source location) instead of printing them to a console that does
/// not exist. Only the first ones: a panic in a per-frame hook would otherwise flood the log.
pub fn install_panic_hook() {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    const MAX_LOGGED: u32 = 20;
    std::panic::set_hook(Box::new(|info| {
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        if n < MAX_LOGGED {
            // try_write: the panic may have happened while this thread held the log lock.
            log::try_write(
                log::Level::Error,
                &format!("Rust panic (feature skipped, game continues): {info}"),
            );
        } else if n == MAX_LOGGED {
            log::try_write(log::Level::Error, "Further panics are not logged");
        }
    }));
}
