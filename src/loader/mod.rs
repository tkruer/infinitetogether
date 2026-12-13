//! DLL entry: DllMain starts the init thread (no heavy work under the loader lock).

pub mod proxy;

use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HMODULE, TRUE};
use windows::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows::Win32::System::Threading::{CreateThread, THREAD_CREATION_FLAGS};
use windows::core::BOOL;
use windows::core::PCWSTR;

use crate::core::{crash, guarded, hooks, log, paths, sha256};
use crate::version::{EXPECTED_BUILD_DESC, EXPECTED_EXE_SHA256, MOD_NAME, MOD_VERSION};
use crate::{game, ui};

fn net_log(level: it_net::Level, msg: &str) {
    match level {
        it_net::Level::Error => log_error!("[net] {msg}"),
        it_net::Level::Warn => log_warn!("[net] {msg}"),
        it_net::Level::Info => log_info!("[net] {msg}"),
    }
}

fn net_thread_start() {
    crash::NETWORK.store(
        crash::current_thread_id(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn init() -> u32 {
    log::init(&paths::self_dir().join("InfiniteTogether.log"));
    crate::core::install_panic_hook();
    log_info!("{MOD_NAME} {MOD_VERSION} starting");

    let exe = paths::host_exe_path();
    log_info!("Host exe: {}", exe.display());
    log_info!(
        "Exe base {:08X}, our module {:08X}",
        paths::exe_base(),
        paths::self_module().0 as usize
    );

    // --- Exe hash check (published before any hook can read it) ---
    let hash = sha256::sha256_file(&exe);
    let ok = hash == EXPECTED_EXE_SHA256;
    if hash.is_empty() {
        log_error!("Exe hash: could not read {}", exe.display());
    } else if ok {
        log_info!("Exe hash OK ({EXPECTED_BUILD_DESC}): {hash}");
    } else {
        log_warn!(
            "Exe hash MISMATCH. Expected {EXPECTED_EXE_SHA256}, got {hash}. The game was probably patched; \
             signatures may fail."
        );
    }
    ui::overlay::set_exe_check(hash.clone(), ok);

    // Network thread (idle until Host/Join from the overlay). The peer must run the same exe.
    it_net::set_logger(net_log);
    it_net::set_crash_hooks(net_thread_start, crash::set_last);
    if !it_net::start(it_net::Config {
        mod_version: MOD_VERSION.to_owned(),
        exe_hash: hash,
    }) {
        log_error!("Net: failed to start");
    }

    game::player::start_sampler(); // finds GNames/GObjects and samples the player (read-only)

    if !hooks::init() {
        return 1;
    }
    ui::d3d11_hook::install(); // waits for the game to load d3d11.dll
    0
}

unsafe extern "system" fn init_thread(_: *mut c_void) -> u32 {
    crash::INIT.store(
        crash::current_thread_id(),
        std::sync::atomic::Ordering::Relaxed,
    );
    guarded(1, init)
}

#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllMain(module: HMODULE, reason: u32, reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        // SAFETY: our own module handle.
        let _ = unsafe { DisableThreadLibraryCalls(module) };
        paths::set_module(module);

        // Only activate inside the game; anywhere else we are a plain dinput8 forwarder.
        if !paths::host_exe_name().eq_ignore_ascii_case("BioShockInfinite.exe") {
            return TRUE;
        }

        // Pin ourselves: hooks point into this module, so it must never unload.
        let mut pinned = HMODULE::default();
        // SAFETY: the address of a function in this module; `pinned` is a valid out pointer.
        let _ = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                PCWSTR(DllMain as *const u16),
                &mut pinned,
            )
        };

        // No heavy work under the loader lock.
        // SAFETY: a valid thread routine that takes no parameter.
        if let Ok(t) = unsafe {
            CreateThread(
                None,
                0,
                Some(init_thread),
                None,
                THREAD_CREATION_FLAGS(0),
                None,
            )
        } {
            // SAFETY: we own the handle and do not need it.
            let _ = unsafe { CloseHandle(t) };
        }
    } else if reason == DLL_PROCESS_DETACH && reserved.is_null() {
        hooks::shutdown();
    }
    TRUE
}
