//! The overlay's place in the frame: IDXGISwapChain::Present and ResizeBuffers hooks (found
//! through a throwaway device/swapchain's vtable), plus a window procedure hook for input.
//!
//! The game thread owns the window; the render thread calls Present. See the ImGui lock below.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, ID3D11DepthStencilView, ID3D11Device,
    ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGISwapChain,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_F8;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_WNDPROC,
    GetForegroundWindow, RegisterClassExW, SetWindowLongPtrW, WINDOW_EX_STYLE, WM_INPUT,
    WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST, WM_KEYUP, WM_KILLFOCUS, WM_MOUSEFIRST, WM_MOUSELAST,
    WNDCLASSEXW, WNDPROC, WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, Interface, PCWSTR, s, w};

use super::{im, overlay};
use crate::core::{crash, guarded, hooks};
use crate::game::player;

// IDXGISwapChain vtable slots (IUnknown 0-2, IDXGIObject 3-6, IDXGIDeviceSubObject 7).
const PRESENT_INDEX: usize = 8;
const RESIZE_BUFFERS_INDEX: usize = 13;

type PresentFn = unsafe extern "system-unwind" fn(sc: *mut c_void, sync: u32, flags: u32) -> i32;
type ResizeBuffersFn = unsafe extern "system-unwind" fn(
    sc: *mut c_void,
    count: u32,
    w: u32,
    h: u32,
    format: i32,
    flags: u32,
) -> i32;

static PRESENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static RESIZE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Render-thread state.
struct Render {
    /// The game's swapchain we attached to (not AddRef'd).
    swapchain: usize,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    rtv: Option<ID3D11RenderTargetView>,
    hwnd: usize,
}

// SAFETY: only ever used on the render thread; the Mutex is there for the static.
unsafe impl Send for Render {}

static RENDER: Mutex<Option<Render>> = Mutex::new(None);

fn render_state() -> MutexGuard<'static, Option<Render>> {
    RENDER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Published copy of the game window for other threads (0 before the first Present).
static PUBLIC_HWND: AtomicUsize = AtomicUsize::new(0);
static ORIG_WNDPROC: AtomicUsize = AtomicUsize::new(0);
/// Read by the game thread in hk_wndproc.
static READY: AtomicBool = AtomicBool::new(false);
static INIT_FAILED: AtomicBool = AtomicBool::new(false);
static F8_PRESSED: AtomicBool = AtomicBool::new(false);

/// A lock the same thread may take again while holding it.
///
/// The ImGui context is touched by two threads: the game thread (the window's owner) feeds it
/// input in hk_wndproc, and the render thread builds the frame in render_overlay. ImGui is not
/// thread-safe (io.Add*Event push into a vector that NewFrame consumes), so both hold this.
/// Input handling stays on the window's thread because the Win32 backend uses per-thread state
/// (GetKeyState, SetCapture, TrackMouseEvent). Never wait on the game thread while holding it.
/// RECURSIVE on purpose: the backend's ReleaseCapture()/SetCapture() make Windows send
/// WM_CAPTURECHANGED straight back into hk_wndproc on the same thread while the lock is held. A
/// plain mutex deadlocks or aborts the process there (verified 2026-12-11 with the C++ build:
/// clicking the overlay crashed the game with 0xC0000409 in Steam's crashhandler.dll).
struct RecursiveLock {
    /// (owner thread id, depth); thread ids are never 0.
    state: Mutex<(u32, u32)>,
    free: Condvar,
}

struct RecursiveGuard<'a>(&'a RecursiveLock);

impl RecursiveLock {
    const fn new() -> Self {
        Self {
            state: Mutex::new((0, 0)),
            free: Condvar::new(),
        }
    }

    fn lock(&self) -> RecursiveGuard<'_> {
        let me = crash::current_thread_id();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.1 == 0 {
                *s = (me, 1);
                break;
            }
            if s.0 == me {
                s.1 += 1;
                break;
            }
            s = self.free.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        RecursiveGuard(self)
    }
}

impl Drop for RecursiveGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        s.1 -= 1;
        if s.1 == 0 {
            s.0 = 0;
            self.0.free.notify_one();
        }
    }
}

static IMGUI_LOCK: RecursiveLock = RecursiveLock::new();

fn tick_ms() -> u64 {
    // SAFETY: no preconditions.
    unsafe { GetTickCount64() }
}

fn foreground() -> usize {
    // SAFETY: no preconditions.
    unsafe { GetForegroundWindow() }.0 as usize
}

/// Window thread only: when F went down (0 = not pressed).
static F_PRESSED: AtomicU64 = AtomicU64::new(0);

fn on_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let visible = overlay::is_visible();
    if msg == WM_KILLFOCUS || visible {
        F_PRESSED.store(0, Ordering::Relaxed);
    }
    let repeat = lp.0 & (1 << 30) != 0;
    if !visible && wp.0 == usize::from(b'F') && foreground() == hwnd.0 as usize {
        if msg == WM_KEYDOWN && !repeat {
            F_PRESSED.store(tick_ms(), Ordering::Relaxed);
        }
        let pressed = F_PRESSED.load(Ordering::Relaxed);
        if msg == WM_KEYUP && pressed != 0 {
            if tick_ms().wrapping_sub(pressed) < 200 {
                player::request_tap();
            }
            F_PRESSED.store(0, Ordering::Relaxed);
        }
    }
    // Queue the edge even if the entire press falls between two Present calls.
    if msg == WM_KEYDOWN && wp.0 == usize::from(VK_F8.0) && !repeat {
        F8_PRESSED.store(true, Ordering::Relaxed);
    }
    if READY.load(Ordering::Acquire) && visible {
        {
            let _lock = IMGUI_LOCK.lock();
            im::win32_wndproc(hwnd.0, msg, wp.0, lp.0);
        }
        // While the overlay is open, keep mouse/keyboard away from the game where we can.
        // DirectInput reads bypass window messages; ui/input_block.rs blanks those.
        if (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&msg)
            || (WM_KEYFIRST..=WM_KEYLAST).contains(&msg)
        {
            return Some(LRESULT(0));
        }
        if msg == WM_INPUT {
            // SAFETY: forwarding the message we were given.
            return Some(unsafe { DefWindowProcW(hwnd, msg, wp, lp) });
        }
    }
    None
}

unsafe extern "system-unwind" fn hk_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if let Some(r) = guarded(None, || on_message(hwnd, msg, wp, lp)) {
        return r;
    }
    let orig = ORIG_WNDPROC.load(Ordering::Acquire);
    if orig == 0 {
        // SAFETY: forwarding the message we were given.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // SAFETY: `orig` is the window procedure SetWindowLongPtrW returned.
    let orig: WNDPROC = unsafe { std::mem::transmute::<usize, WNDPROC>(orig) };
    // SAFETY: the game's own window procedure, called as Windows would.
    unsafe { CallWindowProcW(orig, hwnd, msg, wp, lp) }
}

fn create_rtv(r: &mut Render) {
    let raw = r.swapchain as *mut c_void;
    // SAFETY: the game's live swapchain (Present/ResizeBuffers is running on it).
    let Some(sc) = (unsafe { IDXGISwapChain::from_raw_borrowed(&raw) }) else {
        return;
    };
    // SAFETY: COM calls on live objects.
    let Ok(back) = (unsafe { sc.GetBuffer::<ID3D11Texture2D>(0) }) else {
        return;
    };
    let mut td = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: as above; `td` is a valid out pointer.
    unsafe { back.GetDesc(&mut td) };
    let mut rtv = None;
    // SAFETY: as above.
    let hr = unsafe { r.device.CreateRenderTargetView(&back, None, Some(&mut rtv)) };
    drop(back);
    overlay::set_backbuffer(td.Width, td.Height);
    match hr {
        Err(e) => log_error!(
            "CreateRenderTargetView failed 0x{:08x} (format {})",
            e.code().0 as u32,
            td.Format.0
        ),
        Ok(()) => {
            r.rtv = rtv;
            log_info!(
                "Backbuffer {}x{} format {}",
                td.Width,
                td.Height,
                td.Format.0
            );
        }
    }
}

fn init_imgui(sc_raw: *mut c_void) -> bool {
    // SAFETY: the swapchain Present was called on.
    let Some(sc) = (unsafe { IDXGISwapChain::from_raw_borrowed(&sc_raw) }) else {
        return false;
    };
    // SAFETY: COM calls on a live swapchain.
    let Ok(device) = (unsafe { sc.GetDevice::<ID3D11Device>() }) else {
        log_error!("Present: swapchain has no ID3D11Device (not a D3D11 swapchain?)");
        return false;
    };
    // SAFETY: as above.
    let Ok(context) = (unsafe { device.GetImmediateContext() }) else {
        log_error!("Present: no immediate context");
        return false;
    };
    // SAFETY: as above.
    let desc: DXGI_SWAP_CHAIN_DESC = unsafe { sc.GetDesc() }.unwrap_or_default();
    let hwnd = desc.OutputWindow;
    PUBLIC_HWND.store(hwnd.0 as usize, Ordering::Release);

    im::create_context();
    // SAFETY: the game window and the swapchain's own device/context.
    let ok = unsafe { im::win32_init(hwnd.0) && im::dx11_init(device.as_raw(), context.as_raw()) };
    if !ok {
        log_error!("ImGui backend init failed");
        return false;
    }
    let mut r = Render {
        swapchain: sc_raw as usize,
        context,
        device,
        rtv: None,
        hwnd: hwnd.0 as usize,
    };
    create_rtv(&mut r);
    *render_state() = Some(r);
    let detour =
        hk_wndproc as unsafe extern "system-unwind" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
    // SAFETY: replacing the window procedure with ours, which forwards to the original.
    // SetWindowLongPtrW is SetWindowLongW (i32) in 32-bit builds.
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, detour as usize as _) };
    ORIG_WNDPROC.store(prev as usize, Ordering::Release);
    log_info!(
        "Overlay initialized on HWND {:08X} (windowed={}, buffers={})",
        hwnd.0 as usize,
        desc.Windowed.0,
        desc.BufferCount
    );
    true
}

fn render_overlay() {
    let lock = IMGUI_LOCK.lock();
    let mut state = render_state();
    let Some(r) = state.as_mut() else {
        return;
    };
    // Edge-detect F8 only while the game window has focus.
    if F8_PRESSED.swap(false, Ordering::Relaxed) && foreground() == r.hwnd {
        overlay::toggle();
        log_info!(
            "Overlay {}",
            if overlay::is_visible() {
                "shown"
            } else {
                "hidden"
            }
        );
    }
    let Some(rtv) = r.rtv.clone() else {
        return;
    };

    im::new_frame();
    overlay::draw();
    im::render();
    drop(lock); // the draw data is only read below; input events never touch it

    // UE3's RHI caches render-target state: restore what was bound so we don't desync it.
    let mut old_rtv: [Option<ID3D11RenderTargetView>; 1] = [None];
    let mut old_dsv: Option<ID3D11DepthStencilView> = None;
    // SAFETY: COM calls on the game's live immediate context, on its render thread.
    unsafe {
        r.context
            .OMGetRenderTargets(Some(&mut old_rtv), Some(&mut old_dsv));
        r.context
            .OMSetRenderTargets(Some(&[Some(rtv)]), None::<&ID3D11DepthStencilView>);
    }
    im::dx11_render_draw_data(); // backs up/restores the rest of the state
    // SAFETY: as above; the old views are released when they go out of scope.
    unsafe {
        r.context
            .OMSetRenderTargets(Some(&old_rtv), old_dsv.as_ref())
    };
}

unsafe extern "system-unwind" fn hk_present(sc: *mut c_void, sync: u32, flags: u32) -> i32 {
    guarded((), || {
        crash::RENDER.store(crash::current_thread_id(), Ordering::Relaxed);
        if !READY.load(Ordering::Acquire) && !INIT_FAILED.load(Ordering::Relaxed) {
            let ok = init_imgui(sc);
            READY.store(ok, Ordering::Release);
            INIT_FAILED.store(!ok, Ordering::Relaxed);
        }
        let ours = READY.load(Ordering::Acquire)
            && render_state()
                .as_ref()
                .is_some_and(|r| r.swapchain == sc as usize);
        if ours {
            render_overlay();
        }
    });
    // SAFETY: the trampoline was stored before the hook was enabled.
    let original =
        unsafe { std::mem::transmute::<*mut c_void, PresentFn>(PRESENT.load(Ordering::Acquire)) };
    // SAFETY: calling the original with the game's own arguments.
    unsafe { original(sc, sync, flags) }
}

unsafe extern "system-unwind" fn hk_resize_buffers(
    sc: *mut c_void,
    count: u32,
    w: u32,
    h: u32,
    format: i32,
    flags: u32,
) -> i32 {
    let ours = guarded(false, || {
        let mut state = render_state();
        match state.as_mut() {
            Some(r) if READY.load(Ordering::Acquire) && r.swapchain == sc as usize => {
                r.rtv = None; // releases our view of the old back buffer
                true
            }
            _ => false,
        }
    });
    // SAFETY: the trampoline was stored before the hook was enabled.
    let original = unsafe {
        std::mem::transmute::<*mut c_void, ResizeBuffersFn>(RESIZE.load(Ordering::Acquire))
    };
    // SAFETY: calling the original with the game's own arguments.
    let hr = unsafe { original(sc, count, w, h, format, flags) };
    if ours {
        guarded((), || {
            if let Some(r) = render_state().as_mut() {
                create_rtv(r);
            }
            log_info!("ResizeBuffers {w}x{h} -> 0x{:08x}", hr as u32);
        });
    }
    hr
}

type CreateDeviceAndSwapChainFn = unsafe extern "system" fn(
    adapter: *mut c_void,
    driver: D3D_DRIVER_TYPE,
    software: HMODULE,
    flags: u32,
    levels: *const D3D_FEATURE_LEVEL,
    num_levels: u32,
    sdk_version: u32,
    desc: *const DXGI_SWAP_CHAIN_DESC,
    swapchain: *mut *mut c_void,
    device: *mut *mut c_void,
    level: *mut D3D_FEATURE_LEVEL,
    context: *mut *mut c_void,
) -> i32;

/// The dummy window's procedure: DefWindowProcW (the windows crate's binding is a Rust fn).
unsafe extern "system" fn dummy_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: forwarding the message we were given.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Builds a throwaway device + swapchain on a hidden window just to read the swapchain vtable.
/// Returns (Present, ResizeBuffers). The device, swapchain and window are released here.
fn swapchain_functions() -> Option<(*mut c_void, *mut c_void)> {
    // d3d11.dll is looked up at run time: importing it would load it before the game does.
    // SAFETY: plain module/export lookups.
    let create = unsafe {
        let d3d11 = GetModuleHandleW(w!("d3d11.dll")).ok()?;
        GetProcAddress(d3d11, s!("D3D11CreateDeviceAndSwapChain"))?
    };
    // SAFETY: D3D11CreateDeviceAndSwapChain has exactly this signature.
    let create = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateDeviceAndSwapChainFn>(
            create,
        )
    };

    // SAFETY: registering a class and creating a hidden window with valid parameters.
    let wnd = unsafe {
        let instance = GetModuleHandleW(PCWSTR::null()).ok()?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dummy_wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("InfiniteTogetherDummy"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            wc.lpszClassName,
            w!(""),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            64,
            64,
            None,
            None,
            Some(wc.hInstance),
            None,
        )
        .ok()?
    };

    let mut sd = DXGI_SWAP_CHAIN_DESC {
        BufferCount: 1,
        OutputWindow: wnd,
        Windowed: BOOL(1),
        ..Default::default()
    };
    sd.BufferDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    sd.SampleDesc.Count = 1;
    sd.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;

    let (mut sc, mut dev, mut ctx) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    let mut level = D3D_FEATURE_LEVEL::default();
    // SAFETY: valid descriptor and out pointers.
    let hr = unsafe {
        create(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            D3D11_SDK_VERSION,
            &sd,
            &mut sc,
            &mut dev,
            &mut level,
            &mut ctx,
        )
    };
    let mut out = None;
    if hr < 0 {
        log_error!("Dummy D3D11 device creation failed 0x{:08x}", hr as u32);
    } else if !sc.is_null() {
        // SAFETY: the vtable of a live IDXGISwapChain (at least 14 slots).
        unsafe {
            let vtable = *(sc as *const *const *mut c_void);
            out = Some((
                *vtable.add(PRESENT_INDEX),
                *vtable.add(RESIZE_BUFFERS_INDEX),
            ));
        }
    }
    // SAFETY: taking ownership of the references the call returned, so they are released.
    unsafe {
        for p in [sc, ctx, dev] {
            if !p.is_null() {
                drop(windows::core::IUnknown::from_raw(p));
            }
        }
        let _ = DestroyWindow(wnd);
    }
    out
}

/// Blocks (on the init thread) until the game has loaded d3d11.dll, then hooks
/// IDXGISwapChain::Present and ResizeBuffers via a throwaway device/swapchain's vtable.
pub fn install() -> bool {
    // d3d11.dll is delay-loaded by the game: it only appears once the renderer starts.
    const WAIT_MS: u32 = 120_000;
    let loaded = || {
        // SAFETY: plain module lookup.
        unsafe { GetModuleHandleW(w!("d3d11.dll")) }.is_ok()
    };
    let mut waited = 0;
    while !loaded() && waited < WAIT_MS {
        std::thread::sleep(Duration::from_millis(100));
        waited += 100;
    }
    if !loaded() {
        log_error!(
            "d3d11.dll not loaded after {} s: game is probably on the D3D9 path (unsupported in Phase 1). Overlay disabled.",
            WAIT_MS / 1000
        );
        overlay::set_renderer("D3D9?");
        return false;
    }
    // SAFETY: plain module lookup.
    let d3d9 = unsafe { GetModuleHandleW(w!("d3d9.dll")) }.is_ok();
    log_info!(
        "d3d11.dll loaded after ~{waited} ms (d3d9.dll {})",
        if d3d9 { "also loaded" } else { "not loaded" }
    );
    overlay::set_renderer("D3D11");

    let Some((present, resize)) = swapchain_functions() else {
        return false;
    };
    let hk_resize = hk_resize_buffers as ResizeBuffersFn;
    let hk_present = hk_present as PresentFn;
    // SAFETY: vtable entries of IDXGISwapChain and detours with the same signatures.
    unsafe {
        let mut hooked = hooks::install(
            resize,
            hk_resize as *mut c_void,
            &RESIZE,
            "IDXGISwapChain::ResizeBuffers",
        );
        hooked &= hooks::install(
            present,
            hk_present as *mut c_void,
            &PRESENT,
            "IDXGISwapChain::Present",
        );
        hooked
    }
}

/// The game's window (the swapchain's OutputWindow), or None before the first Present. Its
/// owning thread is the UE3 game thread. Any thread.
pub fn game_window() -> Option<HWND> {
    match PUBLIC_HWND.load(Ordering::Acquire) {
        0 => None,
        h => Some(HWND(h as *mut c_void)),
    }
}

/// The foreground window is the game window (compared like the C++ build did: both unknown
/// also counts). Any thread.
pub fn is_foreground() -> bool {
    foreground() == PUBLIC_HWND.load(Ordering::Acquire)
}
