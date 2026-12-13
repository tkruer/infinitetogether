//! Player/pawn/world access, the game-thread hook and the remote player's puppet.

pub mod interp;

#[cfg(all(windows, target_arch = "x86"))]
pub mod call;
#[cfg(all(windows, target_arch = "x86"))]
pub mod game_thread;
#[cfg(all(windows, target_arch = "x86"))]
pub mod player;
#[cfg(all(windows, target_arch = "x86"))]
pub mod puppet;
