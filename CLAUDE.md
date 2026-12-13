# CLAUDE.md — InfiniteTogether conventions

2-player host-authoritative co-op mod for **BioShock Infinite: Legacy Edition** (PC/Steam).
Read `PLAN.md` first: it holds verified recon facts, the roadmap, open questions and risks.

## Hard rules
- **Never modify original game files.** The mod is a single added `Binaries\Win32\dinput8.dll` (plus its log and config). If an install step would overwrite an existing file, back it up to `<name>.infinitetogether.bak` first. `scripts/uninstall.ps1` must restore the folder exactly.
- **Offline, single-player only.** Do not hook, patch, read, call or scan *for the purpose of using* any 2K Account, 2K services SDK ("2kcoretech"), telemetry, Steam online, DRM or anti-cheat code. When a signature lands inside such code, discard it.
- **No hardcoded addresses.** Use pattern/signature scans relative to the module base (ASLR is on). Resolve struct fields **by name through UE reflection** wherever possible. Every signature gets a comment saying *what* it finds, *how* it was derived (string xref, function name), and the exe hash it was verified on.
- **Hash check:** `EXPECTED_EXE_SHA256` in `src/version.rs` = the build the mod was verified on. On a mismatch, the overlay shows a red warning, and the log records both hashes. Continue only if every signature still resolves.
- **Log everything** to `InfiniteTogether.log` next to the DLL (timestamped, thread-id, level). Never log secrets or account data.
- Re-verify any old (pre-Dec-2026) offset, pattern or guide against the files on disk before using it.

## Target facts (see PLAN.md §1)
- Exe: 32-bit x86, PE32, LAA, ASLR, built with MSVC 14.x. SHA-256 `BFE69D104A1D83CB25EEE33155D31F57321D0CDDFB6E6DEFCDC533488CA876C4` (Steam build 26635214, CL 29795).
- Renderer: D3D11 (delay-loaded), D3D9 fallback.
- Packages: UE3 v727 / licensee 75, `.xxx` extension; script packages are fully compressed.

## Build
- **Rust (edition 2024), toolchain pinned to 1.97.1 by `rust-toolchain.toml`, target `i686-pc-windows-msvc` (x86) only** (the default in `.cargo/config.toml`). Build with `cargo build --release`, test with `cargo test --workspace`, lint with `cargo clippy --workspace --all-targets`, format with `cargo fmt --all`.
- On this machine: VS 2022 Community (MSVC 14.38) is installed; it supplies the linker, the Windows SDK and `cl` for the vendored ImGui. Rust comes from rustup. The user has approved installing dev tools the project needs.
- Static CRT (`+crt-static`). Clippy and compiler warnings matter: keep both clean. Release builds keep PDBs (`debug = "full"`).
- Third-party code: crates pinned to an **exact version** (`=x.y.z`, `Cargo.lock` committed): `windows`, `minhook` (MinHook), `rusty_enet` (ENet 1.3.18), `cc` (build only). Dear ImGui 1.91.5 (Win32 + DX11 backends) is vendored in `third_party/imgui` and reached through the C shim `src/ui/imgui_shim.cpp`, the only C++ in the repo. No other dependencies without asking.
- Output DLL name: `dinput8.dll`. It forwards `DirectInput8Create` (and the other standard exports) to `dinput8_chain.dll` if present, else to `%WINDIR%\SysWOW64\dinput8.dll`.

## Layout
```
src/loader   proxy exports, DllMain → start init thread (no heavy work in DllMain)
src/core     log, crash records, ini, sha256, pattern scanner, hook manager (MinHook wrapper)
src/ui       D3D11 Present/ResizeBuffers hooks, WndProc hook, ImGui overlay (F8), imgui_shim.cpp
src/ue       GNames/GObjects, FName, UObject helpers, reflection walker, dumpers
src/game     player/pawn/world accessors (game-thread only)
src/version.rs  mod version (from Cargo.toml) and the verified exe hash
net          crate it-net: transport + protocol (Phase 3+), shared with tools/fakepeer
tools/fakepeer  fake network peer (`cargo run --release -p fakepeer -- host|join ...`)
third_party  vendored Dear ImGui
scripts      install.ps1 / uninstall.ps1 (take -GameDir)
tools/recon  offline Python analysis scripts (python -I, read-only on game files)
docs         RE notes: signatures.md (every signature + derivation), offsets.md
```

## Code style
- Standard Rust naming (rustfmt defaults): modules and files `snake_case.rs` (`crate::core`, `crate::ue`, ...), types `PascalCase`, functions and locals `snake_case`, constants `UPPER_SNAKE`. Unit tests live in a `#[cfg(test)] mod tests` next to the code.
- Game code is reached through raw addresses (`usize`) and `extern "thiscall"`/`"system"` fn pointers; every `unsafe` block gets a `// SAFETY:` comment. Hook detours use the `-unwind` ABIs and run their body in `core::guarded`, so a Rust panic is logged and never unwinds into game code.
- Shared state lives in `static` atomics, `Mutex`es or `OnceLock`s; no `static mut`.
- **Calling** game code or **writing** UObject memory happens only on the **game thread** (via a game-thread hook such as ProcessEvent, from Phase 3).
- **Read-only** sampling from other threads (the `game/player.rs` sampler) is allowed, but only through guarded reads (`ue/mem.rs`, `core/safe_read.rs`) and only after `objects::is_valid()` checks.
- **Never let a read fault.** The game's own first-chance exception handler turns any access violation into "Fatal error!", even inside `__try`, so SEH alone is not enough. `core::safe_read::safe_copy` checks pages with VirtualQuery first, then copies through ReadProcessMemory, which fails cleanly if the page vanished in between. Never dereference game pointers directly.
- For RE work, prefer the external, crash-proof inspector `tools/recon/live.py` (ReadProcessMemory) over rebuild-and-restart loops.
- Network I/O runs on its own thread, and the threads talk through queues.
- Fail soft: if a signature or hook fails, log it, show it in the overlay, and disable the dependent feature. Never crash the game.
- Read raw game memory defensively (`IsBadReadPtr` is banned; use the guarded readers in `core/safe_read.rs`).

## Workflow
- Phases are in PLAN.md. Finish and report a phase before starting the next one, and update PLAN.md's findings and open questions as facts are verified.
- Manual steps for the user (Cheat Engine, in-game checks) are written as exact numbered steps, and then you wait for the result.
- The user has approved Claude launching the game for test runs (2026-12-11). Still close only game instances Claude started.
- Test-driving tips: hold F8 for about 0.3 s, because the overlay polls the key once per frame and instant taps are missed. Click into the game window first so it has keyboard focus. Dismiss 2K/promo pop-ups with Esc ("Maybe Later"); never opt in. When driving through desktop control: overlay buttons need a tiny click-drag (a plain click is not seen by ImGui), game menus need the keyboard, and the app to request is `BioShockInfinite.exe`. `tools/recon/track.py <ActorName> <seconds>` measures how evenly an actor moves.
