//! The in-game overlay (F8): status, the local player, the other player, the log.
//!
//! draw() runs on the render thread between im::new_frame() and im::render(), under the ImGui
//! lock (d3d11_hook.rs).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::Threading::GetCurrentThreadId;

use super::im::{self, Color};
use crate::core::{ini, log};
use crate::game::call::{self, Params};
use crate::game::game_thread as gt;
use crate::game::player::{self, DumpKind};
use crate::game::puppet;
use crate::version::{EXPECTED_BUILD_DESC, EXPECTED_EXE_SHA256, MOD_NAME, MOD_VERSION};
use it_net::{LocalAddr, Phase};

struct ExeCheck {
    hash: String,
    ok: bool,
}

/// Written once by the init thread (before hooks are installed), read by the render thread.
static EXE_CHECK: OnceLock<ExeCheck> = OnceLock::new();
static RENDERER: Mutex<&'static str> = Mutex::new("");
static BACKBUFFER_W: AtomicU32 = AtomicU32::new(0);
static BACKBUFFER_H: AtomicU32 = AtomicU32::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);

/// The exe hash check result (init thread, once).
pub fn set_exe_check(hash: String, ok: bool) {
    let _ = EXE_CHECK.set(ExeCheck { hash, ok });
}

/// e.g. "D3D11".
pub fn set_renderer(name: &'static str) {
    *RENDERER.lock().unwrap_or_else(|e| e.into_inner()) = name;
}

pub fn set_backbuffer(w: u32, h: u32) {
    BACKBUFFER_W.store(w, Ordering::Relaxed);
    BACKBUFFER_H.store(h, Ordering::Relaxed);
}

pub fn is_visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

/// Render thread, under the ImGui lock.
pub fn toggle() {
    let v = !VISIBLE.load(Ordering::Relaxed);
    VISIBLE.store(v, Ordering::Relaxed);
    im::set_mouse_draw_cursor(v);
}

const GREEN: Color = [0.4, 1.0, 0.4, 1.0];
const YELLOW: Color = [1.0, 0.8, 0.3, 1.0];
const RED: Color = [1.0, 0.35, 0.35, 1.0];

/// Render-thread state of the widgets.
struct Ui {
    autoscroll: bool,
    // Player tab: the test puppet's meshes.
    spec: puppet::SpawnSpec,
    mesh_buf: [u8; 160],
    head_buf: [u8; 160],
    // Net tab.
    host_buf: [u8; 128],
    port: i32,
    loaded: bool,
    addrs: Vec<LocalAddr>,
    next_refresh: f64,
}

static UI: Mutex<Option<Ui>> = Mutex::new(None);

fn level_color(l: log::Level) -> Color {
    match l {
        log::Level::Debug => [0.6, 0.6, 0.6, 1.0],
        log::Level::Info => [0.9, 0.9, 0.9, 1.0],
        log::Level::Warn => YELLOW,
        log::Level::Error => RED,
    }
}

fn draw_hash_line() {
    match EXE_CHECK.get() {
        None => im::text("Exe hash: checking..."),
        Some(c) if c.ok => im::text_colored(GREEN, &format!("Exe hash OK ({EXPECTED_BUILD_DESC})")),
        Some(c) => {
            im::text_colored(RED, "Exe hash MISMATCH: game was patched?");
            im::text_wrapped(&format!("Expected {EXPECTED_EXE_SHA256}"));
            im::text_wrapped(&format!(
                "Got      {}",
                if c.hash.is_empty() {
                    "(unreadable)"
                } else {
                    &c.hash
                }
            ));
        }
    }
}

/// Always-on, tiny corner badge (only shown when something needs attention or briefly at
/// start).
fn draw_badge() {
    let mismatch = EXE_CHECK.get().is_some_and(|c| !c.ok);
    let startup = im::time() < 10.0;
    if !mismatch && !startup {
        return;
    }
    im::set_next_window_pos(10.0, 10.0, 0);
    im::set_next_window_bg_alpha(0.6);
    im::begin(
        c"##it_badge",
        im::WINDOW_NO_DECORATION
            | im::WINDOW_ALWAYS_AUTO_RESIZE
            | im::WINDOW_NO_INPUTS
            | im::WINDOW_NO_SAVED_SETTINGS
            | im::WINDOW_NO_FOCUS_ON_APPEARING
            | im::WINDOW_NO_NAV,
    );
    if mismatch {
        im::text_colored(RED, "InfiniteTogether: exe hash mismatch (F8)");
    } else {
        im::text("InfiniteTogether loaded - F8 for overlay");
    }
    im::end();
}

fn to_degrees(ue_rot: i32) -> f32 {
    (ue_rot & 0xFFFF) as f32 * (360.0 / 65536.0)
}

fn trimmed(s: &str) -> String {
    s.trim_matches([' ', '\t', '\r', '\n']).to_owned()
}

fn save_flag(section: &str, key: &str, on: bool, what: &str) {
    if !ini::set(section, key, if on { "1" } else { "0" }) {
        log_warn!("{what}: could not save {key}");
    }
}

/// Read-only script calls on the controller via unnumbered natives (the kind Actor.Spawn is).
/// Numbered natives are NOT callable this way (they read params from the bytecode stream);
/// call::invoke refuses them. Also logs Actor.Spawn's reflected signature. Game thread.
fn test_script_call(pc: usize) {
    call::describe("Engine.Actor.Spawn");
    let (mut r1, mut r2, mut r3) = (7u32, 7u32, 7u32);
    let (mut ok1, mut ok2, mut ok3) = (false, false, false);
    if let Some(f) = call::describe("Engine.PlayerController.IsLocalPlayerController") {
        let mut p = Params::new(f);
        if call::invoke(pc, &mut p)
            && let Some(v) = p.get::<u32>("ReturnValue")
        {
            (ok1, r1) = (true, v);
        }
    }
    if let Some(f) = call::describe("Engine.Actor.IsBasedOn") {
        let mut p = Params::new(f);
        if p.set("TestActor", pc as u32)
            && call::invoke(pc, &mut p)
            && let Some(v) = p.get::<u32>("ReturnValue")
        {
            (ok2, r2) = (true, v);
        }
        let mut q = Params::new(f); // TestActor = None
        if call::invoke(pc, &mut q)
            && let Some(v) = q.get::<u32>("ReturnValue")
        {
            (ok3, r3) = (true, v);
        }
    }
    // Numbered natives (Core.Object.Abs = native(186), Actor.Destroy = 279) must be detected
    // from the UFunction header and refused by invoke.
    for path in ["Core.Object.Abs", "Engine.Actor.Destroy"] {
        let index = call::describe(path).map_or(-2, |f| f.native_index);
        log_info!("Numbered-native check: {path} native_index={index} (expect >0, calls refused)");
    }
    log_info!(
        "Script calls on the controller: IsLocalPlayerController ok={} ret={} (expect 1), IsBasedOn(self) ok={} ret={} \
         (expect 1), IsBasedOn(None) ok={} ret={} (expect 0)",
        i32::from(ok1),
        r1 & 1,
        i32::from(ok2),
        r2 & 1,
        i32::from(ok3),
        r3 & 1
    );
}

fn draw_player_tab(ui: &mut Ui) {
    let s = player::get_snapshot();
    im::text_colored(
        if s.ue_ready { GREEN } else { YELLOW },
        &format!("UE: {}", s.ue_status),
    );
    if !s.ue_ready {
        return;
    }

    let mut tap = player::tap_use();
    if im::checkbox(c"Tap F for pickups (CitC hub)", &mut tap) {
        player::set_tap_use(tap);
        save_flag("Input", "TapUse", tap, "Input");
    }
    im::text(&format!(
        "Map:   {}",
        if s.has_pc {
            &s.map
        } else {
            "(no player controller)"
        }
    ));
    if s.has_pc {
        im::text_wrapped(&format!("PC:    {}", s.pc_name));
    }
    if !s.has_pawn {
        im::text("Pawn:  (none - in a menu or loading?)");
    } else {
        im::text_wrapped(&format!("Pawn:  {}", s.pawn_name));
        im::text_wrapped(&format!("Class: {}", s.pawn_class_chain));
        im::text(&format!(
            "Base:  {}   floating section {}",
            if s.base.is_empty() {
                "(world)"
            } else {
                &s.base
            },
            s.floating_section
        ));
        im::text(&format!(
            "Position: X {:10.1}  Y {:10.1}  Z {:10.1}",
            s.location[0], s.location[1], s.location[2]
        ));
        im::text(&format!(
            "Rotation: Pitch {:6.1}  Yaw {:6.1}  Roll {:6.1}  (raw {} {} {})",
            to_degrees(s.rotation[0]),
            to_degrees(s.rotation[1]),
            to_degrees(s.rotation[2]),
            s.rotation[0],
            s.rotation[1],
            s.rotation[2]
        ));
        if s.stats.is_empty() {
            im::text("Health: (no health-like properties on pawn)");
        }
        if !s.stats.is_empty() && im::begin_table(c"##stats", 2, im::TABLE_BORDERS_INNER_V) {
            for (name, value) in &s.stats {
                im::table_next_row();
                im::table_next_column();
                im::text(name);
                im::table_next_column();
                im::text(value);
            }
            im::end_table();
        }
    }

    im::separator();
    let g = gt::get_stats();
    im::text_colored(
        if g.installed { GREEN } else { YELLOW },
        &format!(
            "Game-thread hook: {}",
            if g.status.is_empty() {
                "waiting for UE"
            } else {
                &g.status
            }
        ),
    );
    if g.installed {
        im::text(&format!(
            "ProcessEvent: slot {} @{:08X}  thread {}  {} calls/s  tasks {}  foreign {}",
            g.vtable_slot,
            g.process_event,
            g.game_thread_id,
            g.calls_per_sec,
            g.tasks_run,
            g.foreign_calls
        ));
        if im::button(c"Test game-thread task") {
            // Read-only: proves queued work runs on the game thread.
            gt::post(|| {
                // SAFETY: no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                log_info!(
                    "Game-thread task ran: on game thread={}, thread {tid}",
                    i32::from(gt::is_game_thread())
                );
            });
        }
        im::same_line();
        if im::button(c"Test script call") && s.pc != 0 {
            let pc = s.pc;
            gt::post(move || test_script_call(pc));
        }
    }

    im::separator();
    {
        // Phase 4: the other player's puppet, and a test puppet in front of the player.
        let ps = puppet::get_status();
        let mut follow = puppet::follow_net();
        if im::checkbox(
            c"Show the other player (CitC hub, while connected)",
            &mut follow,
        ) {
            puppet::set_follow_net(follow);
            save_flag("Puppet", "ShowOtherPlayer", follow, "Puppet");
        }
        im::text("Test puppet (animated mesh body + head, no AI):");
        im::set_next_item_width(420.0);
        im::input_text(c"Body mesh", &mut ui.mesh_buf);
        im::set_next_item_width(420.0);
        im::input_text(c"Head mesh (optional)", &mut ui.head_buf);
        im::begin_disabled(!s.has_pawn || ps.alive);
        if im::button(c"Spawn") {
            ui.spec.body_mesh = trimmed(im::buf_str(&ui.mesh_buf));
            ui.spec.head_mesh = trimmed(im::buf_str(&ui.head_buf));
            puppet::request_spawn(&ui.spec);
        }
        im::end_disabled();
        im::same_line();
        im::begin_disabled(!ps.alive || ps.net);
        if im::button(c"Nudge") {
            puppet::request_nudge();
        }
        im::same_line();
        if im::button(c"Remove") {
            puppet::request_remove();
        }
        im::same_line();
        if im::button(c"Walk") {
            puppet::request_walk_test();
        }
        im::end_disabled();
        im::same_line();
        let mut walk_speed = puppet::walk_test_speed();
        im::set_next_item_width(160.0);
        if im::slider_float(
            c"Walk test speed",
            &mut walk_speed,
            50.0,
            900.0,
            c"%.0f u/s",
        ) {
            puppet::set_walk_test_speed(walk_speed);
        }
        let mut clip = [
            puppet::clip_speed(1),
            puppet::clip_speed(2),
            puppet::clip_speed(3),
        ];
        im::set_next_item_width(320.0);
        if im::drag_float3(
            c"Clip speeds walk/run/sprint",
            &mut clip,
            2.0,
            20.0,
            3000.0,
            c"%.0f",
        ) {
            for (i, v) in clip.iter().enumerate() {
                puppet::set_clip_speed(i as i32 + 1, *v);
            }
        }
        im::same_line();
        let mut probe = puppet::foot_probe();
        if im::checkbox(c"Foot probe (log)", &mut probe) {
            puppet::set_foot_probe(probe);
        }
        let anim = if ps.anim.is_empty() {
            String::new()
        } else {
            format!("  |  {}", ps.anim)
        };
        let last = if ps.last.is_empty() {
            String::new()
        } else {
            format!("  |  {}", ps.last)
        };
        im::text_wrapped(&format!(
            "{}{}{anim}{last}",
            if ps.net { "[other player] " } else { "" },
            if ps.alive { &ps.actor } else { "(none)" }
        ));
    }
    im::separator();
    im::text("Dumps (written next to dinput8.dll):");
    if im::button(c"Dump names") {
        player::request_dump(DumpKind::Names);
    }
    im::same_line();
    if im::button(c"Dump objects") {
        player::request_dump(DumpKind::Objects);
    }
    im::same_line();
    if im::button(c"Dump classes") {
        player::request_dump(DumpKind::Classes);
    }
    if !s.last_dump.is_empty() {
        im::text(&format!("Last: {}", s.last_dump));
    }
}

fn draw_addresses(ui: &mut Ui) {
    if im::time() >= ui.next_refresh {
        // cheap, but no need to query every frame
        ui.addrs = it_net::local_ipv4();
        ui.next_refresh = im::time() + 5.0;
    }
    im::text("This PC's addresses (give one to the other player):");
    if ui.addrs.is_empty() {
        im::text("  (none found)");
    }
    for a in &ui.addrs {
        let (ip, ad) = (&a.ip, &a.adapter);
        if a.tailscale_adapter && !a.cgnat {
            // typically 169.254.x while Tailscale is down
            im::text_colored(
                YELLOW,
                &format!("  {ip:<15}  {ad}   <- no 100.x address: is Tailscale connected?"),
            );
        } else if a.link_local {
            im::text_disabled(&format!(
                "  {ip:<15}  {ad}   (no network address assigned: not usable)"
            ));
        } else if !a.reply_from.is_empty() {
            im::text_disabled(&format!(
                "  {ip:<15}  {ad}   (this PC answers from {} on that network: give that one)",
                a.reply_from
            ));
        } else if a.tailscale_adapter && a.cgnat {
            im::text_colored(
                GREEN,
                &format!("  {ip:<15}  {ad}   <- Tailscale: use this for internet play"),
            );
        } else if a.cgnat {
            im::text_colored(
                YELLOW,
                &format!(
                    "  {ip:<15}  {ad}   <- carrier NAT (ISP/hotspot): not reachable from the internet, use Tailscale"
                ),
            );
        } else {
            im::text(&format!("  {ip:<15}  {ad}"));
        }
    }
}

// Last Host/Join settings, kept in InfiniteTogether.ini next to the DLL (render thread only).
fn load_net_settings(ui: &mut Ui) {
    let host = ini::get_string("Net", "JoinHost");
    if !host.is_empty() {
        ui.host_buf = im::to_buf(&host);
    }
    let p = ini::get_int("Net", "Port", i32::from(it_net::DEFAULT_PORT));
    ui.port = if (1..=65535).contains(&p) {
        p as i32
    } else {
        i32::from(it_net::DEFAULT_PORT)
    };
}

fn save_net_settings(host: &str, port: i32) {
    ini::set("Net", "JoinHost", host);
    ini::set("Net", "Port", &port.to_string());
}

fn draw_net_tab(ui: &mut Ui) {
    if !ui.loaded {
        load_net_settings(ui);
        ui.loaded = true;
    }
    let st = it_net::status();
    let idle = st.phase == Phase::Idle || st.phase == Phase::Error;

    let col = match st.phase {
        Phase::Connected => GREEN,
        Phase::Error => RED,
        Phase::Idle => [0.9, 0.9, 0.9, 1.0],
        _ => YELLOW,
    };
    im::text_colored(col, &format!("State: {}", st.phase.name()));
    if !st.detail.is_empty() {
        im::text_wrapped(&st.detail);
    }
    im::separator();

    im::begin_disabled(!idle);
    im::set_next_item_width(220.0);
    im::input_text(c"Host IP or name", &mut ui.host_buf);
    im::same_line();
    im::set_next_item_width(90.0);
    if im::input_int(c"Port", &mut ui.port, 0) {
        ui.port = ui.port.clamp(1, 65535);
    }
    if im::button(c"Host") {
        save_net_settings(im::buf_str(&ui.host_buf), ui.port);
        it_net::host(ui.port as u16, "");
    }
    im::same_line();
    let join_host = trimmed(im::buf_str(&ui.host_buf));
    im::begin_disabled(join_host.is_empty());
    if im::button(c"Join") {
        save_net_settings(&join_host, ui.port);
        it_net::join(&join_host, ui.port as u16);
    }
    im::end_disabled();
    im::end_disabled();
    im::same_line();
    // Disconnect is harmless in any state; it also clears a stale Error.
    im::begin_disabled(st.phase == Phase::Idle);
    if im::button(c"Disconnect") {
        it_net::disconnect();
    }
    im::end_disabled();
    im::text_disabled(
        "Host listens on all interfaces (Windows may ask to allow the game through the firewall once).",
    );
    im::separator();

    if st.phase == Phase::Connected || st.phase == Phase::Handshake {
        im::text(&format!(
            "Peer: {}  mod {}",
            st.peer,
            if st.peer_mod_version.is_empty() {
                "?"
            } else {
                &st.peer_mod_version
            }
        ));
        im::text(&format!(
            "Ping: {} ms   state packets sent {} / received {}",
            st.ping_ms, st.sent, st.received
        ));
    }
    if st.phase == Phase::Connected {
        if !st.has_remote {
            im::text("Other player: (no state yet)");
        } else {
            let r = &st.remote;
            im::text_colored(
                if st.remote_age_ms > 1000 {
                    YELLOW
                } else {
                    GREEN
                },
                &format!("Other player (seq {}, {} ms ago):", r.seq, st.remote_age_ms),
            );
            im::text(&format!(
                "  Map:  {}",
                if r.map.is_empty() { "(none)" } else { &r.map }
            ));
            if !r.has_pawn {
                im::text("  Pawn: (none - menu or loading)");
            } else {
                im::text(&format!(
                    "  Base: {}",
                    if r.base.is_empty() {
                        "(world)"
                    } else {
                        &r.base
                    }
                ));
                im::text(&format!(
                    "  Position: X {:10.1}  Y {:10.1}  Z {:10.1}",
                    r.loc[0], r.loc[1], r.loc[2]
                ));
                im::text(&format!(
                    "  Rotation: Pitch {:6.1}  Yaw {:6.1}  Roll {:6.1}",
                    to_degrees(r.rot[0]),
                    to_degrees(r.rot[1]),
                    to_degrees(r.rot[2])
                ));
                im::text(&format!("  Health: {:.0} / {:.0}", r.health, r.health_max));
            }
            let me = player::get_snapshot();
            if me.has_pawn && r.has_pawn && me.map == r.map && me.base == r.base {
                let (dx, dy, dz) = (
                    r.loc[0] - me.location[0],
                    r.loc[1] - me.location[1],
                    r.loc[2] - me.location[2],
                );
                im::text(&format!(
                    "  Distance to you: {:.0} units",
                    (dx * dx + dy * dy + dz * dz).sqrt()
                ));
            }
        }
    }
    im::separator();
    draw_addresses(ui);
}

fn draw_log_tab(ui: &mut Ui) {
    im::text(&format!("Log ({} lines)", log::count()));
    im::same_line();
    im::checkbox(c"Auto-scroll", &mut ui.autoscroll);
    if im::begin_child(
        c"##log",
        0.0,
        0.0,
        im::CHILD_BORDERS,
        im::WINDOW_HORIZONTAL_SCROLLBAR,
    ) {
        log::for_each(|l| {
            im::push_text_color(level_color(l.level));
            im::text(&l.text);
            im::pop_style_color();
        });
        if ui.autoscroll && im::scroll_y() >= im::scroll_max_y() - 20.0 {
            im::set_scroll_here_y(1.0);
        }
    }
    im::end_child();
}

/// Called between im::new_frame() and im::render() on the render thread.
pub fn draw() {
    if !is_visible() {
        draw_badge();
        return;
    }
    let mut guard = UI.lock().unwrap_or_else(|e| e.into_inner());
    let ui = guard.get_or_insert_with(|| {
        let spec = puppet::SpawnSpec::default();
        Ui {
            autoscroll: true,
            mesh_buf: im::to_buf(&spec.body_mesh),
            head_buf: im::to_buf(&spec.head_mesh),
            spec,
            host_buf: [0; 128],
            port: i32::from(it_net::DEFAULT_PORT),
            loaded: false,
            addrs: Vec::new(),
            next_refresh: 0.0,
        }
    });

    im::set_next_window_size(720.0, 480.0, im::COND_FIRST_USE_EVER);
    im::set_next_window_pos(20.0, 20.0, im::COND_FIRST_USE_EVER);
    if im::begin(c"InfiniteTogether", 0) {
        im::text(&format!("Co-op mod loaded - {MOD_NAME} {MOD_VERSION}"));
        draw_hash_line();
        let renderer = *RENDERER.lock().unwrap_or_else(|e| e.into_inner());
        im::text(&format!(
            "Renderer: {renderer}  {}x{}  |  {:.0} FPS",
            BACKBUFFER_W.load(Ordering::Relaxed),
            BACKBUFFER_H.load(Ordering::Relaxed),
            im::framerate()
        ));
        im::separator();

        if im::begin_tab_bar(c"##tabs") {
            if im::begin_tab_item(c"Player") {
                draw_player_tab(ui);
                im::end_tab_item();
            }
            if im::begin_tab_item(c"Net") {
                draw_net_tab(ui);
                im::end_tab_item();
            }
            if im::begin_tab_item(c"Log") {
                draw_log_tab(ui);
                im::end_tab_item();
            }
            im::end_tab_bar();
        }
    }
    im::end();
}
