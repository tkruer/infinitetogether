# Dear ImGui (vendored)

- Upstream: https://github.com/ocornut/imgui
- Version: **v1.91.5**, commit `f401021d5a5d56fe2304056c391e78f81c8d4b8f` (the tag the C++ build fetched)
- License: MIT, see `LICENSE.txt`

Only the files the mod compiles are kept: the core (`imgui*.cpp/.h`, `imconfig.h`, `imstb_*.h`)
and the official Win32 and DirectX 11 backends. They are unmodified. `build.rs` compiles them
together with `src/ui/imgui_shim.cpp` (the C functions Rust calls).

To update: copy the same files from the new tag, update the version and commit above, and check
`src/ui/imgui_shim.cpp` still compiles.
