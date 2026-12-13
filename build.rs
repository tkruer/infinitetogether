//! Compiles Dear ImGui (third_party/imgui, with its official Win32 and DirectX 11 backends) and
//! the C shim the overlay calls (src/ui/imgui_shim.cpp). Only for the 32-bit Windows target:
//! elsewhere the crate is just the testable pure-Rust parts.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=third_party/imgui");
    println!("cargo:rerun-if-changed=src/ui/imgui_shim.cpp");

    let var = |name: &str| env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ARCH") != "x86" {
        return;
    }
    let gnu = var("CARGO_CFG_TARGET_ENV") == "gnu";

    let imgui = "third_party/imgui";
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .include(imgui)
        .include(format!("{imgui}/backends"))
        .files(
            [
                "imgui.cpp",
                "imgui_draw.cpp",
                "imgui_tables.cpp",
                "imgui_widgets.cpp",
            ]
            .map(|f| format!("{imgui}/{f}")),
        )
        .files(
            ["imgui_impl_win32.cpp", "imgui_impl_dx11.cpp"]
                .map(|f| format!("{imgui}/backends/{f}")),
        )
        .file("src/ui/imgui_shim.cpp")
        // Third-party code: its warnings are not ours to fix.
        .warnings(false);
    if var("PROFILE") == "release" {
        // As CMake's Release configuration did: IM_ASSERT is the CRT assert(), which would
        // abort the game with a dialog.
        build.define("NDEBUG", None);
    }
    if gnu {
        // MinGW (cross-builds and the Wine tests): link the C++ runtime statically, like /MT.
        build.cpp_link_stdlib(None);
    }
    build.compile("imgui");
    if gnu {
        // After libimgui on the link line, so that its C++ runtime references resolve.
        println!("cargo:rustc-link-lib=static=stdc++");
    }

    // What the ImGui sources request with `#pragma comment(lib, ...)`, which only MSVC reads.
    for lib in [
        "user32",
        "kernel32",
        "shell32",
        "imm32",
        "gdi32",
        "dwmapi",
        "d3dcompiler",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
