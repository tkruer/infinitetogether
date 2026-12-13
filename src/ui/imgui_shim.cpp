// C functions over the parts of Dear ImGui (C++) the overlay uses, so Rust can call them.
// Each one forwards 1:1; the overlay logic itself lives in Rust (src/ui/overlay.rs).
// Compiled by build.rs together with third_party/imgui. Keep src/ui/im.rs in sync.
//
// Text is passed as [begin, end) ranges (Rust strings are not NUL-terminated); labels and ids
// are NUL-terminated.
#include <windows.h>

#include <imgui.h>
#include <imgui_impl_dx11.h>
#include <imgui_impl_win32.h>

extern IMGUI_IMPL_API LRESULT ImGui_ImplWin32_WndProcHandler(HWND, UINT, WPARAM, LPARAM);

// The flag values src/ui/im.rs uses. A Dear ImGui update that changes one fails here.
static_assert(ImGuiWindowFlags_NoDecoration == 43);
static_assert(ImGuiWindowFlags_AlwaysAutoResize == 64);
static_assert(ImGuiWindowFlags_NoSavedSettings == 256);
static_assert(ImGuiWindowFlags_HorizontalScrollbar == 2048);
static_assert(ImGuiWindowFlags_NoFocusOnAppearing == 4096);
static_assert(ImGuiWindowFlags_NoNav == 196608);
static_assert(ImGuiWindowFlags_NoInputs == 197120);
static_assert(ImGuiCond_FirstUseEver == 4);
static_assert(ImGuiTableFlags_BordersInnerV == 512);
static_assert(ImGuiChildFlags_Borders == 1);

namespace {
ImVec4 Color(float r, float g, float b, float a) { return ImVec4(r, g, b, a); }
int Len(const char* s, const char* e) { return static_cast<int>(e - s); }
}  // namespace

extern "C" {

// ---- context, frame, backends ----------------------------------------------------------------

void it_ig_create_context() {
  ImGui::CreateContext();
  ImGuiIO& io = ImGui::GetIO();
  io.IniFilename = nullptr;  // never write imgui.ini into the game folder
  io.ConfigFlags |= ImGuiConfigFlags_NoMouseCursorChange;
  ImGui::StyleColorsDark();
}
bool it_ig_win32_init(void* hwnd) { return ImGui_ImplWin32_Init(hwnd); }
bool it_ig_dx11_init(void* device, void* context) {
  return ImGui_ImplDX11_Init(static_cast<ID3D11Device*>(device),
                             static_cast<ID3D11DeviceContext*>(context));
}
LRESULT it_ig_win32_wndproc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  return ImGui_ImplWin32_WndProcHandler(hwnd, msg, wp, lp);
}
void it_ig_new_frame() {
  ImGui_ImplDX11_NewFrame();
  ImGui_ImplWin32_NewFrame();
  ImGui::NewFrame();
}
void it_ig_render() { ImGui::Render(); }
void it_ig_dx11_render_draw_data() { ImGui_ImplDX11_RenderDrawData(ImGui::GetDrawData()); }

void it_ig_set_mouse_draw_cursor(bool on) { ImGui::GetIO().MouseDrawCursor = on; }
float it_ig_framerate() { return ImGui::GetIO().Framerate; }
double it_ig_get_time() { return ImGui::GetTime(); }

// ---- windows ---------------------------------------------------------------------------------

bool it_ig_begin(const char* name, bool* open, int flags) { return ImGui::Begin(name, open, flags); }
void it_ig_end() { ImGui::End(); }
void it_ig_set_next_window_pos(float x, float y, int cond) { ImGui::SetNextWindowPos(ImVec2(x, y), cond); }
void it_ig_set_next_window_size(float w, float h, int cond) { ImGui::SetNextWindowSize(ImVec2(w, h), cond); }
void it_ig_set_next_window_bg_alpha(float a) { ImGui::SetNextWindowBgAlpha(a); }
bool it_ig_begin_child(const char* id, float w, float h, int child_flags, int window_flags) {
  return ImGui::BeginChild(id, ImVec2(w, h), child_flags, window_flags);
}
void it_ig_end_child() { ImGui::EndChild(); }

// ---- text ------------------------------------------------------------------------------------

void it_ig_text(const char* s, const char* e) { ImGui::TextUnformatted(s, e); }
void it_ig_text_colored(float r, float g, float b, float a, const char* s, const char* e) {
  ImGui::TextColored(Color(r, g, b, a), "%.*s", Len(s, e), s);
}
void it_ig_text_wrapped(const char* s, const char* e) { ImGui::TextWrapped("%.*s", Len(s, e), s); }
void it_ig_text_disabled(const char* s, const char* e) { ImGui::TextDisabled("%.*s", Len(s, e), s); }
void it_ig_push_text_color(float r, float g, float b, float a) {
  ImGui::PushStyleColor(ImGuiCol_Text, Color(r, g, b, a));
}
void it_ig_pop_style_color() { ImGui::PopStyleColor(); }

// ---- layout ----------------------------------------------------------------------------------

void it_ig_same_line() { ImGui::SameLine(); }
void it_ig_separator() { ImGui::Separator(); }
void it_ig_set_next_item_width(float w) { ImGui::SetNextItemWidth(w); }
void it_ig_begin_disabled(bool disabled) { ImGui::BeginDisabled(disabled); }
void it_ig_end_disabled() { ImGui::EndDisabled(); }
float it_ig_get_scroll_y() { return ImGui::GetScrollY(); }
float it_ig_get_scroll_max_y() { return ImGui::GetScrollMaxY(); }
void it_ig_set_scroll_here_y(float ratio) { ImGui::SetScrollHereY(ratio); }

// ---- widgets ---------------------------------------------------------------------------------

bool it_ig_button(const char* label) { return ImGui::Button(label); }
bool it_ig_checkbox(const char* label, bool* v) { return ImGui::Checkbox(label, v); }
bool it_ig_input_text(const char* label, char* buf, size_t size) {
  return ImGui::InputText(label, buf, size);
}
bool it_ig_input_int(const char* label, int* v, int step) { return ImGui::InputInt(label, v, step); }
bool it_ig_slider_float(const char* label, float* v, float min, float max, const char* format) {
  return ImGui::SliderFloat(label, v, min, max, format);
}
bool it_ig_drag_float3(const char* label, float* v, float speed, float min, float max,
                       const char* format) {
  return ImGui::DragFloat3(label, v, speed, min, max, format);
}

bool it_ig_begin_tab_bar(const char* id) { return ImGui::BeginTabBar(id); }
void it_ig_end_tab_bar() { ImGui::EndTabBar(); }
bool it_ig_begin_tab_item(const char* label) { return ImGui::BeginTabItem(label); }
void it_ig_end_tab_item() { ImGui::EndTabItem(); }

bool it_ig_begin_table(const char* id, int columns, int flags) {
  return ImGui::BeginTable(id, columns, flags);
}
void it_ig_end_table() { ImGui::EndTable(); }
void it_ig_table_next_row() { ImGui::TableNextRow(); }
bool it_ig_table_next_column() { return ImGui::TableNextColumn(); }

}  // extern "C"
