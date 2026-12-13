//! What this build is, and the game exe it was verified on.
//!
//! Also compiled into tools/fakepeer (`#[path]`), so the fake player sends the same Hello.

pub const MOD_NAME: &str = "InfiniteTogether";
/// The crate version comes from the workspace Cargo.toml.
pub const MOD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (Phase 4)");

/// The exact BioShockInfinite.exe this build was verified against.
/// Legacy Edition, Steam build 26635214, Changelist 29795, built 2026-11-12.
/// Update this (and re-verify every signature in docs/signatures.md) after a game patch.
pub const EXPECTED_EXE_SHA256: &str =
    "BFE69D104A1D83CB25EEE33155D31F57321D0CDDFB6E6DEFCDC533488CA876C4";
pub const EXPECTED_BUILD_DESC: &str = "Legacy Edition, Steam build 26635214, CL 29795";
