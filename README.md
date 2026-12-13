# InfiniteTogether

A work-in-progress **2-player co-op mod** for **BioShock Infinite: Legacy Edition** (PC, Steam).

One player hosts and the other joins, and you see each other in the game world. The goal is to fight through
the **Clash in the Clouds** arena DLC together, and one day the main campaign. The mod is a single
`dinput8.dll` that you drop next to the game exe. It changes no game files and is removed just as easily.

> **Early days.** Right now the two games connect and you can watch each other walk around the
> Clash in the Clouds hub. Shooting, enemies, damage and progress are **not** shared yet. See
> [Status](#status).

---

## Status

| Phase | What | State |
|---|---|---|
| 1 | Loader DLL, in-game overlay (F8), crash-safe logging | ✅ Done |
| 2 | Read the game's objects: player position, rotation, health, map | ✅ Done |
| 3 | Networking: two games connect directly (LAN or Tailscale) and exchange player state | ✅ Done, tested between two PCs |
| 4 | The other player appears as a character that walks, runs and sprints, with network smoothing | ✅ Done on one PC against a test peer, two-PC test in progress |
| 5 | Clash in the Clouds combat: the host runs the enemies, both players can fight a wave | ⏳ Next |
| 6 | Full Clash in the Clouds: waves, deaths and respawn, money, arena changes | Planned |
| 7+ | Main campaign | Long term |

The detailed roadmap, verified findings and open questions are in [PLAN.md](PLAN.md).

### What works today
- **Connect** two games directly by IP: on the same network, or over the internet with [Tailscale](https://tailscale.com) (no port forwarding).
- **See the other player** in the Clash in the Clouds hub as a full character (body and head). The character plays idle, walk, run and sprint animations that match its speed, and faces where it is going. Movement is smoothed over the network: it is shown about 100 ms behind, with short extrapolation when a packet is late.
- **Overlay (F8):** connection state, ping, both players' positions and health, and test tools.
- **Safety:** the character can't be hit by bullets (no friendly fire, no crash). If the other player leaves the hub, disconnects or goes quiet, the character is removed, and it comes back on its own.

### Known limits
- Only the Clash in the Clouds **hub**. Arenas with moving platforms are not handled yet.
- Only position and facing are shared: no aiming, crouching, weapons or vigors.
- The character only has forward animations, so it turns to face where it moves instead of walking backwards or sideways.
- Each player's world is still their own: enemies, pickups and money are not shared.

---

## Install (players)

There are no published releases yet. Build it yourself (see [Build](#build)) or get a zip from
someone who did. **Both PCs need the same mod version and the same game build.**

1. Close the game.
2. If you have a zip, right-click it, open **Properties**, tick **Unblock** if it's shown, then unzip it.
3. Double-click **`Install.cmd`**. It finds the game in your Steam libraries and only *adds*
   `dinput8.dll` (and its `.pdb`) to `<game>\Binaries\Win32`. If anything there would be
   overwritten, it is backed up first.
4. Start the game. A small "InfiniteTogether loaded - F8 for overlay" note appears top left.
   Click into the game window, then **hold F8 for a moment** to open the overlay.

To uninstall, close the game and double-click **`Uninstall.cmd`**. The game folder is restored
exactly as it was.

The log is at `<game>\Binaries\Win32\InfiniteTogether.log`.

## Play together

1. Both players start **Clash in the Clouds** (title screen → Downloadable Content → Clash in the Clouds) and wait in the hub.
2. **Host:** overlay → **Net** → **Host** (UDP port 7777). Read out one of the addresses it lists:
   - same house / LAN: the `192.168.x.x` or `10.x.x.x` one
   - over the internet: the green `100.x.y.z` (Tailscale) one
3. **Joiner:** overlay → **Net** → type the host's address → **Join**.
4. "Connected" with a ping means it works. Close the overlay and you should see each other.

### Over the internet: Tailscale
The mod connects directly by IP, and [Tailscale](https://tailscale.com) makes that work over the
internet without opening router ports or exposing your real IP:

1. Both players install Tailscale and sign in, either to the same tailnet, or the host shares their PC with the other player from the Tailscale admin console.
2. The host's address is the `100.x.y.z` one shown in the Net tab (`tailscale ip -4` also prints it). Its MagicDNS machine name works too.
3. If the joiner times out, the **host** runs `Firewall.cmd`. It adds one Windows Firewall rule allowing UDP 7777 for the game. `Firewall.cmd -Remove` undoes it.

If it feels laggy, run `tailscale ping <host>`. A result that says "via DERP" means the traffic is relayed, which adds delay.

---

## Build

The mod is written in Rust. Requirements: Windows,
[rustup](https://rustup.rs) and the **Visual Studio 2022** build tools ("Desktop development with
C++": the MSVC linker, the Windows SDK, and `cl` for the vendored Dear ImGui). The mod is
**32-bit**, because the game is. `rust-toolchain.toml` pins Rust 1.97.1 and the
`i686-pc-windows-msvc` target, and rustup installs both on the first build.

```powershell
cargo build --release                      # the DLL
cargo test --workspace                     # unit tests (interpolation, crash logging, protocol)
cargo clippy --workspace --all-targets     # lints
```

Output: `target\i686-pc-windows-msvc\release\dinput8.dll` (+ `dinput8.pdb`), with a static
CRT. Dependencies are crates pinned to exact versions (`Cargo.lock` is committed):
[`windows`](https://github.com/microsoft/windows-rs),
[`minhook`](https://crates.io/crates/minhook) (builds [MinHook](https://github.com/TsudaKageyu/minhook)),
[`rusty_enet`](https://github.com/jabuwu/rusty_enet) (ENet 1.3.18 in Rust, same wire format)
and [`cc`](https://crates.io/crates/cc). [Dear ImGui](https://github.com/ocornut/imgui) 1.91.5
is vendored in `third_party/imgui` and reached through a small C shim (`src/ui/imgui_shim.cpp`).
The fake test peer is `cargo run --release -p fakepeer -- host` (or `join <ip>`).

```powershell
.\scripts\install.ps1      # install into the game (optional: -GameDir "D:\...\BioShock Infinite")
.\scripts\uninstall.ps1    # restore the game folder exactly
.\scripts\package.ps1      # build and write dist\InfiniteTogether-<version>.zip for another PC
```

`package.ps1` prints the DLL's SHA-256 so both PCs can check they run the same build.

## How it works

- **Loader.** The game loads `dinput8.dll` from its own folder. Ours passes the real DirectInput
  calls on to the system DLL, then starts the mod on its own thread.
- **No hardcoded addresses.** Game functions are found by byte-pattern scans relative to the
  exe, and data fields are found **by name** through the engine's (Unreal Engine 3) own
  reflection data. A SHA-256 check warns in the overlay if the game exe differs from the
  build the mod was verified on.
- **Game thread only.** Game code is called, and game memory written, only from the game's own
  thread. Other threads only read, and only through guarded reads that can't crash the game.
- **Networking.** [ENet](https://github.com/lsalzman/enet) over UDP on its own thread, 20 state
  updates per second, with interpolation on the receiving side.
- **The other player** is drawn as game-spawned skeletal mesh actors (body and head). The body
  plays the game's own Morpheme animation clips through a standard UE3 AnimTree. It is not an
  AI pawn, so no AI or combat code runs for it.
- **Host-authoritative plan (Phase 5+).** The host's game runs all enemies, damage and waves.
  The joiner sends its actions and mirrors the host's world.

## Repository layout

```
src/loader   proxy exports, DllMain → init thread
src/core     logging, SHA-256, pattern scanner, hooks (MinHook), crash logging, ini
src/ui       D3D11 Present hook, input blocking, ImGui overlay (+ imgui_shim.cpp, the C bridge)
src/ue       UE3 names/objects, reflection, safe memory reads, dumpers
src/game     player state, calling game functions, the other player's character
src/version.rs  mod version and the verified game exe hash
net          ENet transport and protocol (crate it-net, shared with fakepeer)
tools/fakepeer  a stand-alone test peer that hosts/joins and simulates a moving player
tools/recon  read-only Python tools for reverse engineering (live process inspector, scanners)
third_party  vendored Dear ImGui 1.91.5 (MIT)
scripts      install / uninstall / firewall / package
docs         every signature and how it was derived; field offsets
```

Unit tests sit next to the code they test (`#[cfg(test)]` modules).

Contributor conventions (hard rules, code style, test tips) are in [CLAUDE.md](CLAUDE.md).

## Ground rules

- **Never modifies game files.** Only adds `dinput8.dll` (plus its log and settings file), and the uninstaller restores the folder exactly.
- **Offline and single-player only.** The mod does not touch 2K account services, telemetry, Steam online features, DRM or anti-cheat code.
- **You need your own copy of the game.** This repository contains no game files or assets.

## License

[MIT](LICENSE). This covers the code in this repository only. Third-party code keeps its own
license: MinHook is BSD-2-Clause, Dear ImGui (vendored) and ENet are MIT, and the Rust crates
are MIT or MIT/Apache-2.0. BioShock
Infinite and its files are not covered and are not included.

## Disclaimer

InfiniteTogether is an unofficial fan project. It is not affiliated with or endorsed by 2K,
Take-Two Interactive or Irrational Games. BioShock is a trademark of Take-Two Interactive
Software, Inc. Use at your own risk.
