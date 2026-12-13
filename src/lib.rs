//! InfiniteTogether: 2-player host-authoritative co-op mod for BioShock Infinite: Legacy
//! Edition (32-bit PC/Steam), built as a `dinput8.dll` proxy. See PLAN.md and CLAUDE.md.
//!
//! The mod only exists for the 32-bit Windows game. On any other target this crate compiles to
//! (almost) nothing, so the pure parts (snapshot interpolation) can be unit-tested anywhere.

#![cfg_attr(not(all(windows, target_arch = "x86")), allow(dead_code))]

#[cfg(all(windows, target_arch = "x86"))]
#[macro_use]
mod core;

mod game;
#[cfg(all(windows, target_arch = "x86"))]
mod loader;
#[cfg(all(windows, target_arch = "x86"))]
mod ue;
#[cfg(all(windows, target_arch = "x86"))]
mod ui;
mod version;

// Builds and links the MinHook C library (see core/hooks.rs).
#[cfg(all(windows, target_arch = "x86"))]
extern crate minhook;
