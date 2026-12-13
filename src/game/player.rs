//! The local player, sampled read-only from a background thread, plus "tap F" pickups.
//!
//! The sampler thread initializes UE access, then samples the local player 20 times a second
//! with guarded reads. It never calls game code itself: game calls go through the game thread
//! (game_thread::post).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use windows::Win32::System::SystemInformation::GetTickCount64;

use super::call::{self, Function};
use super::game_thread as gt;
use super::puppet;
use crate::core::safe_read::safe_read;
use crate::core::{crash, guarded, ini, paths};
use crate::ue::mem::{ri32, rptr};
use crate::ue::reflection::{self, Prop};
use crate::ue::{self, objects as obj};
use crate::ui::{d3d11_hook, overlay};
use it_net::protocol;

#[derive(Clone, Debug)]
pub struct PlayerSnapshot {
    pub ue_status: &'static str,
    pub ue_ready: bool,
    pub has_pc: bool,
    pub has_pawn: bool,
    /// Raw pointers: re-validate (objects::is_valid) before use.
    pub pc: usize,
    pub pawn: usize,
    pub map: String,
    pub pc_name: String,
    pub pawn_name: String,
    /// e.g. "XPlayerPawn > XPawn > GamePawn > Pawn > Actor"
    pub pawn_class_chain: String,
    pub location: [f32; 3],
    /// it_net::now_ms() when location/rotation were read.
    pub sample_ms: u32,
    /// Pitch, yaw, roll in UE units (65536 = 360 deg).
    pub rotation: [i32; 3],
    /// Actor.XFloatingSectionIndex of the pawn (-1 = unknown).
    pub floating_section: i32,
    /// Name of Actor.Base (what the pawn stands on), "" = none/world.
    pub base: String,
    pub has_health: bool,
    pub health: f32,
    pub health_max: f32,
    /// Health-like properties: (name, value).
    pub stats: Vec<(String, String)>,
    /// Result of the last dump request.
    pub last_dump: String,
}

impl Default for PlayerSnapshot {
    fn default() -> Self {
        Self {
            ue_status: "",
            ue_ready: false,
            has_pc: false,
            has_pawn: false,
            pc: 0,
            pawn: 0,
            map: String::new(),
            pc_name: String::new(),
            pawn_name: String::new(),
            pawn_class_chain: String::new(),
            location: [0.0; 3],
            sample_ms: 0,
            rotation: [0; 3],
            floating_section: -1,
            base: String::new(),
            has_health: false,
            health: 0.0,
            health_max: 0.0,
            stats: Vec::new(),
            last_dump: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DumpKind {
    Names = 1,
    Objects = 2,
    Classes = 3,
}

static SNAPSHOT: LazyLock<Mutex<PlayerSnapshot>> = LazyLock::new(Default::default);
static DUMP: AtomicU8 = AtomicU8::new(0);

fn now_ms() -> u64 {
    // SAFETY: no preconditions.
    unsafe { GetTickCount64() }
}

/// Sampler-thread state.
#[derive(Default)]
struct Cache {
    ok: bool,
    pc_class: usize,
    pawn: Prop,
    location: Prop,
    rotation: Prop,
    /// Actor.Base (optional).
    base: Option<Prop>,
    /// Actor.XFloatingSectionIndex (optional).
    section: Option<Prop>,
    pc: usize,
    pawn_class: usize,
    stats: Vec<Prop>,
    is_pc_class: HashMap<usize, bool>,
    next_pc_search: u64,
    next_setup_try: u64,
    setup_warned: bool,
    feed_seq: u32,
    last_dump: String,
}

fn setup_cache(c: &mut Cache) -> bool {
    if c.ok {
        return true;
    }
    let now = now_ms();
    if now < c.next_setup_try {
        return false; // find_by_path walks every object: rate-limit retries
    }
    c.next_setup_try = now + 5000;
    c.pc_class = obj::find_by_path("Engine.PlayerController", Some("Class"));
    let actor = obj::find_by_path("Engine.Actor", Some("Class"));
    if c.pc_class == 0 || actor == 0 {
        return false;
    }
    // Infinite exposes Actor.XPrivateLocalLocation/Rotation instead of stock Location/Rotation.
    let find_either = |a: &str, b: &str| {
        reflection::find_prop(actor, a).or_else(|| reflection::find_prop(actor, b))
    };
    let location = find_either("Location", "XPrivateLocalLocation");
    let rotation = find_either("Rotation", "XPrivateLocalRotation");
    let (Some(pawn), Some(location), Some(rotation)) = (
        reflection::find_prop(c.pc_class, "Pawn"),
        location,
        rotation,
    ) else {
        if !c.setup_warned {
            log_error!("Player: Controller.Pawn / Actor location / rotation not found");
        }
        c.setup_warned = true;
        return false;
    };
    c.base = reflection::find_prop(actor, "Base").filter(|p| p.type_name == "ObjectProperty");
    if c.base.is_none() {
        log_warn!("Player: Actor.Base not found; positions are sent as world space");
    }
    c.section = reflection::find_prop(actor, "XFloatingSectionIndex");
    log_info!(
        "Player: Controller.Pawn @+0x{:X} ({}), Actor.{} @+0x{:X}, Actor.{} @+0x{:X}",
        pawn.offset,
        pawn.type_name,
        location.name,
        location.offset,
        rotation.name,
        rotation.offset
    );
    (c.pawn, c.location, c.rotation) = (pawn, location, rotation);
    c.ok = true;
    true
}

fn is_pc_class(c: &mut Cache, cls: usize) -> bool {
    let pc_class = c.pc_class;
    *c.is_pc_class
        .entry(cls)
        .or_insert_with(|| reflection::is_a(cls, pc_class))
}

/// The live (non-default) PlayerController, preferring one that has a pawn.
fn find_pc(c: &mut Cache) -> usize {
    let mut first = 0;
    for o in obj::snapshot() {
        if o == 0 || !is_pc_class(c, obj::class_of(o)) || obj::name_of(o).starts_with("Default__") {
            continue;
        }
        if first == 0 {
            first = o;
        }
        if obj::is_valid(rptr(o + c.pawn.offset as usize)) {
            return o;
        }
    }
    first
}

fn class_chain(mut cls: usize) -> String {
    let mut parts = Vec::new();
    for _ in 0..12 {
        if cls == 0 {
            break;
        }
        let n = obj::name_of(cls);
        if n == "Object" {
            break;
        }
        parts.push(n);
        cls = reflection::super_of(cls);
    }
    parts.join(" > ")
}

fn read_value(o: usize, p: &Prop) -> String {
    let at = o.wrapping_add(p.offset as usize);
    match p.type_name.as_str() {
        "IntProperty" => ri32(at).to_string(),
        "FloatProperty" => format!("{:.2}", safe_read::<f32>(at).unwrap_or(0.0)),
        "ByteProperty" => safe_read::<u8>(at).unwrap_or(0).to_string(),
        t => format!("({t})"),
    }
}

fn rebuild_stats(c: &mut Cache, pawn_class: usize) {
    c.stats.clear();
    reflection::for_each_prop(pawn_class, true, |p| {
        let n = p.name.to_lowercase();
        let interesting = n.contains("health") || n.contains("shield") || n.contains("salt");
        let readable = matches!(
            p.type_name.as_str(),
            "IntProperty" | "FloatProperty" | "ByteProperty"
        );
        if interesting && readable {
            c.stats.push(p.clone());
        }
        c.stats.len() < 24
    });
    log_info!(
        "Player: pawn class {}, {} health-like properties",
        obj::path_of(pawn_class),
        c.stats.len()
    );
}

/// Phase 4 recon: which mesh the local pawn renders (Pawn.Mesh -> SkeletalMesh). Read-only.
fn log_pawn_mesh(pawn: usize) {
    let Some(mesh_prop) = reflection::find_prop(obj::class_of(pawn), "Mesh") else {
        return;
    };
    let comp = rptr(pawn + mesh_prop.offset as usize);
    if !obj::is_valid(comp) {
        log_info!("Player: pawn Mesh component: none");
        return;
    }
    let skel = reflection::find_prop(obj::class_of(comp), "SkeletalMesh")
        .map_or(0, |p| rptr(comp + p.offset as usize));
    log_info!(
        "Player: pawn Mesh = {}, SkeletalMesh = {}",
        obj::full_name(comp),
        if obj::is_valid(skel) {
            obj::full_name(skel)
        } else {
            "none".to_owned()
        }
    );
}

fn sample(c: &mut Cache, s: &mut PlayerSnapshot) {
    if !setup_cache(c) {
        return;
    }
    let now = now_ms();
    if c.pc != 0 && !obj::is_valid(c.pc) {
        c.pc = 0; // destroyed (e.g. map change)
    }
    if now >= c.next_pc_search {
        let pc = find_pc(c);
        if pc != c.pc {
            log_info!("Player: controller {}", obj::full_name(pc));
        }
        c.pc = pc;
        c.next_pc_search = now + 2000;
    }
    if c.pc == 0 {
        return;
    }
    s.has_pc = true;
    s.pc = c.pc;
    s.pc_name = obj::full_name(c.pc);
    s.map = obj::name_of(obj::outermost(c.pc));

    let pawn = rptr(c.pc + c.pawn.offset as usize);
    if !obj::is_valid(pawn) {
        return;
    }
    s.has_pawn = true;
    s.pawn = pawn;
    let pawn_class = obj::class_of(pawn);
    if pawn_class != c.pawn_class {
        c.pawn_class = pawn_class;
        rebuild_stats(c, pawn_class);
        log_pawn_mesh(pawn);
    }
    s.pawn_name = obj::full_name(pawn);
    s.pawn_class_chain = class_chain(pawn_class);
    s.sample_ms = it_net::now_ms();
    if let Some(v) = safe_read::<[f32; 3]>(pawn + c.location.offset as usize) {
        s.location = v;
    }
    if let Some(v) = safe_read::<[i32; 3]>(pawn + c.rotation.offset as usize) {
        s.rotation = v;
    }
    if let Some(p) = &c.section {
        s.floating_section = ri32(pawn.wrapping_add(p.offset as usize));
    }
    if let Some(p) = &c.base {
        let base = rptr(pawn.wrapping_add(p.offset as usize));
        if obj::is_valid(base) {
            s.base = obj::name_of(base);
        }
    }
    for p in &c.stats {
        s.stats.push((p.name.clone(), read_value(pawn, p)));
        // Infinite: XHealth / XHealthMax (verified, PLAN.md section 1); stock: Health / HealthMax.
        let n = p.name.to_lowercase();
        let is_health = n == "xhealth" || n == "health";
        if !is_health && n != "xhealthmax" && n != "healthmax" {
            continue;
        }
        let at = pawn.wrapping_add(p.offset as usize);
        let dst = if is_health {
            &mut s.health
        } else {
            &mut s.health_max
        };
        match p.type_name.as_str() {
            "FloatProperty" => {
                if let Some(v) = safe_read::<f32>(at) {
                    *dst = v;
                }
            }
            "IntProperty" => *dst = ri32(at) as f32,
            _ => {}
        }
        if is_health {
            s.has_health = true;
        }
    }
}

/// At most `MAX_STR` bytes, cut at a character boundary.
fn cut(s: &str) -> String {
    let mut end = s.len().min(protocol::MAX_STR);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Hands the local player to the network thread (it sends at 20 Hz while connected).
fn feed_net(c: &mut Cache, s: &PlayerSnapshot) {
    c.feed_seq = c.feed_seq.wrapping_add(1);
    let mut st = protocol::State {
        seq: c.feed_seq,
        has_pawn: s.has_pawn,
        map: cut(&s.map),
        ..Default::default()
    };
    if s.has_pawn {
        st.base = cut(&s.base);
        st.section = s.floating_section;
        st.time_ms = s.sample_ms;
        st.loc = s.location;
        st.rot = s.rotation;
        st.health = s.health;
        st.health_max = s.health_max;
        // The peer drops packets with non-finite floats; never send a torn/garbage read.
        for f in st
            .loc
            .iter_mut()
            .chain([&mut st.health, &mut st.health_max])
        {
            if !f.is_finite() {
                *f = 0.0;
            }
        }
    }
    it_net::set_local_state(&st);
}

fn handle_dump(c: &mut Cache) {
    let kind = DUMP.swap(0, Ordering::Relaxed);
    let (file, dump): (&str, fn(&std::path::Path) -> i32) = match kind {
        1 => ("NameDump.txt", ue::dump_names),
        2 => ("ObjectDump.txt", ue::dump_objects),
        3 => ("ClassDump.txt", ue::dump_classes),
        _ => return,
    };
    let t0 = now_ms();
    let n = dump(&paths::self_dir().join(file));
    c.last_dump = if n < 0 {
        format!("{file}: FAILED")
    } else {
        format!("{file}: {n} entries in {} ms", now_ms() - t0)
    };
    log_info!("Dump {}", c.last_dump);
}

// ---- tap F to pick up (Clash in the Clouds hub) -----------------------------------------------

static TAP: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicU64 = AtomicU64::new(0);

struct Use {
    start: Option<&'static Function>,
    stop: Option<&'static Function>,
    /// Offset of PlayerController.ButtonUseTarget, -1 = unknown.
    target: i32,
}

static USE: Mutex<Use> = Mutex::new(Use {
    start: None,
    stop: None,
    target: -1,
});

fn game_window_has_focus() -> bool {
    d3d11_hook::is_foreground()
}

/// Game thread: keeps the interaction going while F is held (up to `until`), then ends it.
fn finish_use(pc: usize, target: usize, until: u64, stop: &'static Function, target_off: i32) {
    if !obj::is_valid(pc) || obj::name_of(obj::class_of(pc)) != "XPlayerControllerSPChallenge" {
        return;
    }
    if now_ms() < until
        && TAP.load(Ordering::Relaxed)
        && !overlay::is_visible()
        && game_window_has_focus()
        && obj::is_valid(target)
        && rptr(pc + target_off as usize) == target
    {
        gt::post(move || finish_use(pc, target, until, stop, target_off));
        return;
    }
    let mut p = call::Params::new(stop);
    if call::invoke(pc, &mut p) {
        log_info!("Tap F: ended interaction");
    }
}

fn handle_tap(s: &PlayerSnapshot) {
    if !s.has_pawn || s.map != "DLCA_Master_P" || !TAP.load(Ordering::Relaxed) {
        REQUESTED.store(0, Ordering::Relaxed);
        return;
    }
    let (start, stop, target_off) = {
        let mut u = USE.lock().unwrap_or_else(|e| e.into_inner());
        if u.start.is_none() {
            u.start = call::describe("XCore.XPlayerController.StartUsingButtonUseTarget");
            u.stop = call::describe("XCore.XPlayerController.StopUsingButtonUseTarget");
            if obj::is_valid(s.pc)
                && let Some(p) = reflection::find_prop(obj::class_of(s.pc), "ButtonUseTarget")
                && p.type_name == "InterfaceProperty"
                && p.elem_size == 8
            {
                u.target = p.offset;
            }
        }
        (u.start, u.stop, u.target)
    };
    let when = REQUESTED.swap(0, Ordering::Relaxed);
    let (Some(start), Some(stop)) = (start, stop) else {
        return;
    };
    if when == 0
        || start.native_index != 0
        || stop.native_index != 0
        || target_off < 0
        || !obj::is_valid(s.pc)
    {
        return;
    }
    let pc = s.pc;
    let target = rptr(pc + target_off as usize);
    gt::post(move || {
        if !TAP.load(Ordering::Relaxed)
            || now_ms().saturating_sub(when) > 400
            || overlay::is_visible()
            || !game_window_has_focus()
            || !obj::is_valid(pc)
            || obj::name_of(obj::class_of(pc)) != "XPlayerControllerSPChallenge"
            || rptr(pc + target_off as usize) != target
            || !obj::is_valid(target)
            || !obj::name_of(obj::class_of(target)).starts_with("XLootContainer")
        {
            return;
        }
        let mut p = call::Params::new(start);
        if call::invoke(pc, &mut p) {
            log_info!("Tap F: started interaction");
            finish_use(pc, target, now_ms() + 850, stop, target_off);
        }
    });
}

// ---- the sampler thread -----------------------------------------------------------------------

/// 20 Hz, the rate the network thread sends at: every packet carries a fresh position.
const SAMPLE_MS: u64 = 50;

fn sampler_thread() {
    crash::SAMPLER.store(crash::current_thread_id(), Ordering::Relaxed);
    log_info!("Sampler thread started");
    let mut c = Cache::default();
    let mut next_init = 0u64;
    loop {
        // A bug in one step is logged (panic hook) and skipped; sampling goes on.
        guarded((), || {
            let mut s = PlayerSnapshot::default();
            if !ue::ready() {
                let now = now_ms();
                if now >= next_init {
                    ue::init();
                    next_init = now + 3000;
                }
            } else {
                gt::install(); // once; fails soft
                gt::tick();
                handle_dump(&mut c);
                sample(&mut c, &mut s);
                feed_net(&mut c, &s);
                puppet::tick(&s);
            }
            handle_tap(&s);
            s.ue_ready = ue::ready();
            s.ue_status = ue::status();
            s.last_dump.clone_from(&c.last_dump);
            *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = s;
        });
        std::thread::sleep(Duration::from_millis(if ue::ready() {
            SAMPLE_MS
        } else {
            250
        }));
    }
}

pub fn tap_use() -> bool {
    TAP.load(Ordering::Relaxed)
}

pub fn set_tap_use(enabled: bool) {
    TAP.store(enabled, Ordering::Relaxed);
}

/// A short F press on the game window (window thread).
pub fn request_tap() {
    if TAP.load(Ordering::Relaxed) {
        REQUESTED.store(now_ms(), Ordering::Relaxed);
    }
}

/// Starts the sampler thread: initializes UE access, then samples the local player ~20x per
/// second. Read-only, guarded memory access; it never calls game code.
pub fn start_sampler() {
    TAP.store(ini::get_int("Input", "TapUse", 1) != 0, Ordering::Relaxed);
    if let Err(e) = std::thread::Builder::new()
        .name("it-sampler".into())
        .spawn(sampler_thread)
    {
        log_error!("Sampler: cannot start the thread: {e}");
    }
}

pub fn get_snapshot() -> PlayerSnapshot {
    SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn request_dump(kind: DumpKind) {
    DUMP.store(kind as u8, Ordering::Relaxed);
}
