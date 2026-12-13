//! Thin safe wrappers over the C shim in `imgui_shim.cpp` (the parts of Dear ImGui the overlay
//! uses). Labels and ids are `&CStr` (NUL-terminated, as ImGui wants them); displayed text is
//! `&str` and passed as a [begin, end) range.
//!
//! ImGui itself is not thread-safe: every call here must hold `d3d11_hook`'s ImGui lock.

use std::ffi::{CStr, c_char, c_void};

pub type Color = [f32; 4];

// Flag values, checked against imgui.h by static_asserts in imgui_shim.cpp.
pub const WINDOW_NO_DECORATION: i32 = 43;
pub const WINDOW_ALWAYS_AUTO_RESIZE: i32 = 64;
pub const WINDOW_NO_SAVED_SETTINGS: i32 = 256;
pub const WINDOW_HORIZONTAL_SCROLLBAR: i32 = 2048;
pub const WINDOW_NO_FOCUS_ON_APPEARING: i32 = 4096;
pub const WINDOW_NO_NAV: i32 = 196_608;
pub const WINDOW_NO_INPUTS: i32 = 197_120;
pub const COND_FIRST_USE_EVER: i32 = 4;
pub const TABLE_BORDERS_INNER_V: i32 = 512;
pub const CHILD_BORDERS: i32 = 1;

unsafe extern "C" {
    fn it_ig_create_context();
    fn it_ig_win32_init(hwnd: *mut c_void) -> bool;
    fn it_ig_dx11_init(device: *mut c_void, context: *mut c_void) -> bool;
    fn it_ig_win32_wndproc(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize;
    fn it_ig_new_frame();
    fn it_ig_render();
    fn it_ig_dx11_render_draw_data();
    fn it_ig_set_mouse_draw_cursor(on: bool);
    fn it_ig_framerate() -> f32;
    fn it_ig_get_time() -> f64;

    fn it_ig_begin(name: *const c_char, open: *mut bool, flags: i32) -> bool;
    fn it_ig_end();
    fn it_ig_set_next_window_pos(x: f32, y: f32, cond: i32);
    fn it_ig_set_next_window_size(w: f32, h: f32, cond: i32);
    fn it_ig_set_next_window_bg_alpha(a: f32);
    fn it_ig_begin_child(
        id: *const c_char,
        w: f32,
        h: f32,
        child_flags: i32,
        window_flags: i32,
    ) -> bool;
    fn it_ig_end_child();

    fn it_ig_text(s: *const u8, e: *const u8);
    fn it_ig_text_colored(r: f32, g: f32, b: f32, a: f32, s: *const u8, e: *const u8);
    fn it_ig_text_wrapped(s: *const u8, e: *const u8);
    fn it_ig_text_disabled(s: *const u8, e: *const u8);
    fn it_ig_push_text_color(r: f32, g: f32, b: f32, a: f32);
    fn it_ig_pop_style_color();

    fn it_ig_same_line();
    fn it_ig_separator();
    fn it_ig_set_next_item_width(w: f32);
    fn it_ig_begin_disabled(disabled: bool);
    fn it_ig_end_disabled();
    fn it_ig_get_scroll_y() -> f32;
    fn it_ig_get_scroll_max_y() -> f32;
    fn it_ig_set_scroll_here_y(ratio: f32);

    fn it_ig_button(label: *const c_char) -> bool;
    fn it_ig_checkbox(label: *const c_char, v: *mut bool) -> bool;
    fn it_ig_input_text(label: *const c_char, buf: *mut c_char, size: usize) -> bool;
    fn it_ig_input_int(label: *const c_char, v: *mut i32, step: i32) -> bool;
    fn it_ig_slider_float(
        label: *const c_char,
        v: *mut f32,
        min: f32,
        max: f32,
        format: *const c_char,
    ) -> bool;
    fn it_ig_drag_float3(
        label: *const c_char,
        v: *mut f32,
        speed: f32,
        min: f32,
        max: f32,
        format: *const c_char,
    ) -> bool;

    fn it_ig_begin_tab_bar(id: *const c_char) -> bool;
    fn it_ig_end_tab_bar();
    fn it_ig_begin_tab_item(label: *const c_char) -> bool;
    fn it_ig_end_tab_item();

    fn it_ig_begin_table(id: *const c_char, columns: i32, flags: i32) -> bool;
    fn it_ig_end_table();
    fn it_ig_table_next_row();
    fn it_ig_table_next_column() -> bool;
}

fn range(s: &str) -> (*const u8, *const u8) {
    let r = s.as_bytes().as_ptr_range();
    (r.start, r.end)
}

// ---- context, frame, backends (render thread, except wndproc) --------------------------------

pub fn create_context() {
    // SAFETY: no preconditions (called once).
    unsafe { it_ig_create_context() }
}

/// # Safety
/// `hwnd` must be a valid window handle.
pub unsafe fn win32_init(hwnd: *mut c_void) -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe { it_ig_win32_init(hwnd) }
}

/// # Safety
/// `device` and `context` must be a live ID3D11Device and its ID3D11DeviceContext.
pub unsafe fn dx11_init(device: *mut c_void, context: *mut c_void) -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe { it_ig_dx11_init(device, context) }
}

/// ImGui_ImplWin32_WndProcHandler (window thread, under the ImGui lock).
pub fn win32_wndproc(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize {
    // SAFETY: the backend only reads the message and the window handle it was initialized with.
    unsafe { it_ig_win32_wndproc(hwnd, msg, wp, lp) }
}

/// DX11, Win32 and ImGui NewFrame.
pub fn new_frame() {
    // SAFETY: called after the backends were initialized.
    unsafe { it_ig_new_frame() }
}

pub fn render() {
    // SAFETY: after new_frame().
    unsafe { it_ig_render() }
}

/// ImGui_ImplDX11_RenderDrawData(GetDrawData()). Backs up and restores the device state it
/// changes (render targets aside).
pub fn dx11_render_draw_data() {
    // SAFETY: after render().
    unsafe { it_ig_dx11_render_draw_data() }
}

pub fn set_mouse_draw_cursor(on: bool) {
    // SAFETY: after create_context().
    unsafe { it_ig_set_mouse_draw_cursor(on) }
}

pub fn framerate() -> f32 {
    // SAFETY: after create_context().
    unsafe { it_ig_framerate() }
}

pub fn time() -> f64 {
    // SAFETY: after create_context().
    unsafe { it_ig_get_time() }
}

// ---- windows ----------------------------------------------------------------------------------

pub fn begin(name: &CStr, flags: i32) -> bool {
    // SAFETY: valid NUL-terminated string; no close button.
    unsafe { it_ig_begin(name.as_ptr(), std::ptr::null_mut(), flags) }
}

pub fn end() {
    // SAFETY: pairs with begin().
    unsafe { it_ig_end() }
}

pub fn set_next_window_pos(x: f32, y: f32, cond: i32) {
    // SAFETY: plain values.
    unsafe { it_ig_set_next_window_pos(x, y, cond) }
}

pub fn set_next_window_size(w: f32, h: f32, cond: i32) {
    // SAFETY: plain values.
    unsafe { it_ig_set_next_window_size(w, h, cond) }
}

pub fn set_next_window_bg_alpha(a: f32) {
    // SAFETY: plain value.
    unsafe { it_ig_set_next_window_bg_alpha(a) }
}

/// end_child() must follow whatever this returns.
pub fn begin_child(id: &CStr, w: f32, h: f32, child_flags: i32, window_flags: i32) -> bool {
    // SAFETY: valid NUL-terminated string.
    unsafe { it_ig_begin_child(id.as_ptr(), w, h, child_flags, window_flags) }
}

pub fn end_child() {
    // SAFETY: pairs with begin_child().
    unsafe { it_ig_end_child() }
}

// ---- text -------------------------------------------------------------------------------------

/// TextUnformatted.
pub fn text(s: &str) {
    let (b, e) = range(s);
    // SAFETY: [b, e) is a valid byte range.
    unsafe { it_ig_text(b, e) }
}

pub fn text_colored(c: Color, s: &str) {
    let (b, e) = range(s);
    // SAFETY: as above.
    unsafe { it_ig_text_colored(c[0], c[1], c[2], c[3], b, e) }
}

pub fn text_wrapped(s: &str) {
    let (b, e) = range(s);
    // SAFETY: as above.
    unsafe { it_ig_text_wrapped(b, e) }
}

pub fn text_disabled(s: &str) {
    let (b, e) = range(s);
    // SAFETY: as above.
    unsafe { it_ig_text_disabled(b, e) }
}

pub fn push_text_color(c: Color) {
    // SAFETY: plain values.
    unsafe { it_ig_push_text_color(c[0], c[1], c[2], c[3]) }
}

pub fn pop_style_color() {
    // SAFETY: pairs with push_text_color().
    unsafe { it_ig_pop_style_color() }
}

// ---- layout -----------------------------------------------------------------------------------

pub fn same_line() {
    // SAFETY: no preconditions inside a window.
    unsafe { it_ig_same_line() }
}

pub fn separator() {
    // SAFETY: as above.
    unsafe { it_ig_separator() }
}

pub fn set_next_item_width(w: f32) {
    // SAFETY: as above.
    unsafe { it_ig_set_next_item_width(w) }
}

pub fn begin_disabled(disabled: bool) {
    // SAFETY: as above.
    unsafe { it_ig_begin_disabled(disabled) }
}

pub fn end_disabled() {
    // SAFETY: pairs with begin_disabled().
    unsafe { it_ig_end_disabled() }
}

pub fn scroll_y() -> f32 {
    // SAFETY: inside a window.
    unsafe { it_ig_get_scroll_y() }
}

pub fn scroll_max_y() -> f32 {
    // SAFETY: inside a window.
    unsafe { it_ig_get_scroll_max_y() }
}

pub fn set_scroll_here_y(ratio: f32) {
    // SAFETY: inside a window.
    unsafe { it_ig_set_scroll_here_y(ratio) }
}

// ---- widgets ----------------------------------------------------------------------------------

pub fn button(label: &CStr) -> bool {
    // SAFETY: valid NUL-terminated string.
    unsafe { it_ig_button(label.as_ptr()) }
}

pub fn checkbox(label: &CStr, v: &mut bool) -> bool {
    // SAFETY: valid string and pointer.
    unsafe { it_ig_checkbox(label.as_ptr(), v) }
}

/// Edits a NUL-terminated UTF-8 string in `buf` (ImGui keeps it NUL-terminated).
pub fn input_text(label: &CStr, buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return false;
    }
    // SAFETY: valid string; ImGui writes at most `buf.len()` bytes.
    unsafe { it_ig_input_text(label.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) }
}

/// The text of an input_text() buffer, up to its NUL.
pub fn buf_str(buf: &[u8]) -> &str {
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    // ImGui only ever writes valid UTF-8; fall back to "" if something else did.
    std::str::from_utf8(&buf[..n]).unwrap_or("")
}

/// A zero-padded buffer holding `s` (truncated at a char boundary to leave room for the NUL).
pub fn to_buf<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [0u8; N];
    let mut n = s.len().min(N.saturating_sub(1));
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    out
}

pub fn input_int(label: &CStr, v: &mut i32, step: i32) -> bool {
    // SAFETY: valid string and pointer.
    unsafe { it_ig_input_int(label.as_ptr(), v, step) }
}

pub fn slider_float(label: &CStr, v: &mut f32, min: f32, max: f32, format: &CStr) -> bool {
    // SAFETY: valid strings and pointer.
    unsafe { it_ig_slider_float(label.as_ptr(), v, min, max, format.as_ptr()) }
}

pub fn drag_float3(
    label: &CStr,
    v: &mut [f32; 3],
    speed: f32,
    min: f32,
    max: f32,
    format: &CStr,
) -> bool {
    // SAFETY: valid strings; three floats.
    unsafe {
        it_ig_drag_float3(
            label.as_ptr(),
            v.as_mut_ptr(),
            speed,
            min,
            max,
            format.as_ptr(),
        )
    }
}

/// end_tab_bar() only if this returned true.
pub fn begin_tab_bar(id: &CStr) -> bool {
    // SAFETY: valid NUL-terminated string.
    unsafe { it_ig_begin_tab_bar(id.as_ptr()) }
}

pub fn end_tab_bar() {
    // SAFETY: after a successful begin_tab_bar().
    unsafe { it_ig_end_tab_bar() }
}

/// end_tab_item() only if this returned true.
pub fn begin_tab_item(label: &CStr) -> bool {
    // SAFETY: valid NUL-terminated string.
    unsafe { it_ig_begin_tab_item(label.as_ptr()) }
}

pub fn end_tab_item() {
    // SAFETY: after a successful begin_tab_item().
    unsafe { it_ig_end_tab_item() }
}

/// end_table() only if this returned true.
pub fn begin_table(id: &CStr, columns: i32, flags: i32) -> bool {
    // SAFETY: valid NUL-terminated string.
    unsafe { it_ig_begin_table(id.as_ptr(), columns, flags) }
}

pub fn end_table() {
    // SAFETY: after a successful begin_table().
    unsafe { it_ig_end_table() }
}

pub fn table_next_row() {
    // SAFETY: inside a table.
    unsafe { it_ig_table_next_row() }
}

pub fn table_next_column() -> bool {
    // SAFETY: inside a table.
    unsafe { it_ig_table_next_column() }
}
