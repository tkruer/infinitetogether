//! Game-thread access via a hook on `UObject::ProcessEvent` (Phase 3).
//!
//! Everything that CALLS game code or WRITES UObject memory must run through [`post`] (or the
//! frame callback). Tasks run once per frame on the game thread, right after the per-frame drain
//! event (PlayerInput or PlayerTick, measured at runtime) returns at the outermost level. They
//! run in order and must be short and non-blocking. They do NOT run during loading screens (no
//! per-frame events then). Pointers captured earlier may be stale: re-validate them inside the
//! task. The queue is capped (1024); excess tasks are dropped and logged.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use crate::core::paths::exe_base;
use crate::core::safe_read::{safe_copy, safe_read};
use crate::core::{crash, guarded, hooks, pattern};
use crate::ue::layout::OBJ_NAME;
use crate::ue::{names, objects as obj};
use crate::ui::d3d11_hook;

pub type Task = Box<dyn FnOnce() + Send>;

/// `UObject::ProcessEvent(UFunction* Function, void* Parms, void* Result)`. The `-unwind` ABI
/// lets a game exception pass through our frame exactly as it did through the C++ detour.
type ProcessEventFn =
    unsafe extern "thiscall-unwind" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void);

// ---- state shared between threads -------------------------------------------------------------

static ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// The game thread = the thread that owns the game window (UE3 runs its loop on the thread that
/// created the viewport window). Set by tick() from the D3D11 hook's HWND, never from "whoever
/// calls first". 0 = not known yet: the detour only passes through.
static GAME_TID: AtomicU32 = AtomicU32::new(0);

// Counted only on the game thread, so a relaxed load+store (no lock prefix) is enough.
static CALLS: AtomicU32 = AtomicU32::new(0);
/// Calls on other threads while GAME_TID is known.
static FOREIGN: AtomicU32 = AtomicU32::new(0);
static TASKS_RUN: AtomicU64 = AtomicU64::new(0);

/// Drained once per frame at the drain point, never at arbitrary depth-0 calls.
const MAX_QUEUE: usize = 1024;
/// Fast check so the hot path never takes the lock.
static PENDING: AtomicBool = AtomicBool::new(false);
static QUEUE: Mutex<Vec<Task>> = Mutex::new(Vec::new());
static DROPPED: AtomicU32 = AtomicU32::new(0);
static FRAME_CB: AtomicUsize = AtomicUsize::new(0);

/// Drain point: a per-frame script event, called natively (depth 0) once per frame on the game
/// thread. Candidates are matched by FName (subclass overrides are distinct UFunctions with the
/// same name); tick() measures each one's depth-0 rate and picks the first that looks per-frame.
const DRAIN_CANDIDATES: [&str; 2] = ["PlayerInput", "PlayerTick"];
const CAND: usize = DRAIN_CANDIDATES.len();
/// UObject::Name offset (calibrated layout), copied before the hook goes live.
static NAME_OFF: AtomicI32 = AtomicI32::new(-1);
/// FName index of each candidate (set before hooking).
static CAND_NAME: [AtomicI32; CAND] = [AtomicI32::new(-1), AtomicI32::new(-1)];
/// Depth-0 calls, written by the game thread only.
static CAND_CALLS: [AtomicU32; CAND] = [AtomicU32::new(0), AtomicU32::new(0)];
/// The chosen candidate's FName index, -1 = none yet.
static DRAIN_NAME: AtomicI32 = AtomicI32::new(-1);

/// First distinct UFunctions seen on the game thread, logged once as a sanity check.
const SEEN: usize = 24;
static SEEN_FNS: [AtomicUsize; SEEN] = [const { AtomicUsize::new(0) }; SEEN];
static SEEN_N: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// ProcessEvent nesting on this thread (game thread only).
    static DEPTH: Cell<i32> = const { Cell::new(0) };
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub installed: bool,
    /// Human-readable state / failure reason.
    pub status: String,
    /// ProcessEvent slot in the UObject vtable.
    pub vtable_slot: i32,
    /// Absolute address.
    pub process_event: usize,
    pub game_thread_id: u32,
    pub calls_per_sec: u32,
    /// ProcessEvent calls seen on other threads (expected 0).
    pub foreign_calls: u64,
    pub tasks_run: u64,
}

/// Guards the non-atomic Stats fields.
static STATS: Mutex<Stats> = Mutex::new(Stats {
    installed: false,
    status: String::new(),
    vtable_slot: -1,
    process_event: 0,
    game_thread_id: 0,
    calls_per_sec: 0,
    foreign_calls: 0,
    tasks_run: 0,
});

fn stats() -> MutexGuard<'static, Stats> {
    STATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Single-writer increment, no lock prefix.
fn bump(c: &AtomicU32) {
    c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
}

fn depth_add(d: i32) -> i32 {
    DEPTH.with(|c| {
        let v = c.get() + d;
        c.set(v);
        v
    })
}

fn original() -> Option<ProcessEventFn> {
    let p = ORIGINAL.load(Ordering::Acquire);
    // SAFETY: only ever set to MinHook's trampoline for ProcessEvent.
    (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, ProcessEventFn>(p) })
}

// ---- the detour (hot path: thousands of calls per frame) --------------------------------------

fn record_seen(f: usize) {
    let n = SEEN_N.load(Ordering::Relaxed);
    if n >= SEEN || SEEN_FNS[..n].iter().any(|s| s.load(Ordering::Relaxed) == f) {
        return;
    }
    SEEN_FNS[n].store(f, Ordering::Relaxed);
    SEEN_N.store(n + 1, Ordering::Release);
}

fn drain() {
    let tasks = {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        PENDING.store(false, Ordering::Relaxed);
        std::mem::take(&mut *q)
    };
    for t in tasks {
        // A panicking task is logged by the panic hook and skipped.
        guarded((), t);
        TASKS_RUN.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runs after the outermost ProcessEvent call on the game thread returned.
fn after_outermost(function: usize) {
    // `function` is a live UFunction the engine itself dereferenced at the start of
    // ProcessEvent (FunctionFlags test), and nothing frees UObjects during the call, so this
    // plain read cannot fault.
    // SAFETY: see above; NAME_OFF is the calibrated UObject::Name offset.
    let name = unsafe {
        ((function + NAME_OFF.load(Ordering::Relaxed) as usize) as *const i32).read_unaligned()
    };
    for i in 0..CAND {
        if name == CAND_NAME[i].load(Ordering::Relaxed) {
            bump(&CAND_CALLS[i]);
        }
    }
    if name != DRAIN_NAME.load(Ordering::Relaxed) {
        return;
    }
    let frame_cb = FRAME_CB.load(Ordering::Acquire);
    let pending = PENDING.load(Ordering::Acquire);
    if frame_cb == 0 && !pending {
        return;
    }
    depth_add(1); // tasks that call ProcessEvent must not drain recursively
    if frame_cb != 0 {
        // SAFETY: only ever set from a `fn()` in set_frame_callback.
        let cb = unsafe { std::mem::transmute::<usize, fn()>(frame_cb) };
        guarded((), cb);
    }
    if pending {
        drain();
    }
    depth_add(-1);
}

unsafe extern "thiscall-unwind" fn process_event_detour(
    this: *mut c_void,
    function: *mut c_void,
    parms: *mut c_void,
    result: *mut c_void,
) {
    // The hook is only enabled after ORIGINAL is set.
    let Some(orig) = original() else { return };
    let game = GAME_TID.load(Ordering::Relaxed);
    if game == 0 || crash::current_thread_id() != game {
        if game != 0 {
            bump(&FOREIGN); // racy across threads, diagnostic only
        }
        // SAFETY: forwarding the engine's own call unchanged.
        return unsafe { orig(this, function, parms, result) };
    }

    bump(&CALLS);
    record_seen(function as usize);
    depth_add(1);
    // SAFETY: as above.
    unsafe { orig(this, function, parms, result) };
    if depth_add(-1) != 0 {
        return;
    }
    guarded((), || after_outermost(function as usize));
}

/// Calls the ORIGINAL ProcessEvent (no detour bookkeeping). Game thread only, from a post()
/// task or the frame callback; callers validate `obj` and `function` first (see call.rs).
/// False if not installed.
pub fn call_process_event(object: usize, function: usize, parms: *mut c_void) -> bool {
    let Some(orig) = original() else { return false };
    if !is_game_thread() {
        return false;
    }
    depth_add(1); // never let a nested outermost call drain the queue from inside a task
    // SAFETY: the caller validated the object and the function on the game thread.
    unsafe {
        orig(
            object as *mut c_void,
            function as *mut c_void,
            parms,
            std::ptr::null_mut(),
        )
    };
    depth_add(-1);
    true
}

// ---- resolution -------------------------------------------------------------------------------

const MAX_SLOTS: usize = 160;
const MAX_BODY: usize = 0x600;

#[derive(Clone, Copy)]
struct Text {
    start: usize,
    size: usize,
}

impl Text {
    fn contains(&self, a: usize) -> bool {
        a >= self.start && a < self.start + self.size
    }
}

/// Function bytes up to the first int3 padding (MSVC pads between functions with CC).
fn body(text: Text, f: usize) -> Vec<u8> {
    if !text.contains(f) {
        return Vec::new();
    }
    let mut b = vec![0u8; MAX_BODY.min(text.start + text.size - f)];
    if !safe_copy(&mut b, f) {
        return Vec::new();
    }
    if let Some(i) = (1..b.len()).find(|&i| b[i - 1] == 0xCC && b[i] == 0xCC) {
        b.truncate(i - 1);
    }
    b
}

/// Targets of direct call/jmp rel32 (E8/E9) in a body. Byte-level, so it can include some false
/// positives; the intersection tests in resolve() are what make the result reliable.
fn calls(text: Text, f: usize) -> BTreeSet<usize> {
    let b = body(text, f);
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 5 <= b.len() {
        if b[i] == 0xE8 || b[i] == 0xE9 {
            let rel = i32::from_le_bytes([b[i + 1], b[i + 2], b[i + 3], b[i + 4]]);
            out.insert((f + i + 5).wrapping_add_signed(rel as isize));
        }
        i += 1;
    }
    out
}

/// The vtable slots of `object` that point into .text (stops at the first one that doesn't).
fn read_vtable(object: usize, text: Text) -> Option<Vec<usize>> {
    let vt = safe_read::<u32>(object).filter(|_| object != 0)?;
    let slots = safe_read::<[u32; MAX_SLOTS]>(vt as usize)?;
    let out: Vec<usize> = slots
        .iter()
        .map(|&s| s as usize)
        .take_while(|&s| text.contains(s))
        .collect();
    (!out.is_empty()).then_some(out)
}

fn set_status(s: String) {
    stats().status = s;
}

enum Res {
    Ok(usize, i32),
    Retry,
    Fatal,
}

/// Derivation (tools/recon/find_processevent.py, docs/signatures.md): no RTTI in this exe, so
/// ProcessEvent is identified by behaviour. It is the UObject vtable slot whose function
///   (a) calls the MSVC stack probe (_alloca_probe: FFrame locals are sized at runtime),
///   (b) returns with `ret 0Ch` (thiscall, 3 stack args: Function, Parms, Result),
///   (c) is overridden in the AActor vtable by a function that calls the UObject one (UE3
///       AActor::ProcessEvent filters events, then calls Super).
/// Verified on exe SHA-256 BFE69D10...88CA876C4 (CL 29795): exactly one match, slot 31 (+0x7C),
/// RVA 0x27A920; the probe is unique at RVA 0xD90250.
fn resolve() -> Res {
    let exe = exe_base();
    let sec = pattern::section(exe, ".text");
    let text = Text {
        start: sec.start,
        size: sec.size,
    };

    let probes = pattern::find_all(
        exe,
        "51 8D 4C 24 04 2B C8 1B C0 F7 D0 23 C8 8B C4 25 00 F0 FF FF",
        ".text",
        4,
    );
    let [probe] = probes[..] else {
        set_status(format!("stack probe: {} matches (need 1)", probes.len()));
        return Res::Fatal;
    };

    // Engine.u may still be loading when ue::ready() first turns true: retryable.
    let (Some(vobj), Some(vact)) = (
        read_vtable(obj::find_by_path("Core.Default__Object", None), text),
        read_vtable(obj::find_by_path("Engine.Default__Actor", None), text),
    ) else {
        set_status("waiting for Default__Object / Default__Actor".to_owned());
        return Res::Retry;
    };

    let mut found = None;
    let mut matches = 0;
    for (i, (&fo, &fa)) in vobj.iter().zip(&vact).enumerate() {
        if fa == fo || !calls(text, fo).contains(&probe) {
            continue;
        }
        let b = body(text, fo);
        if !b.ends_with(&[0xC2, 0x0C, 0x00]) {
            continue;
        }
        if !calls(text, fa).contains(&fo) {
            continue;
        }
        matches += 1;
        found = Some((fo, i as i32));
    }
    match found {
        Some((f, slot)) if matches == 1 => Res::Ok(f, slot),
        _ => {
            set_status(format!(
                "ProcessEvent: {matches} candidates (need exactly 1)"
            ));
            Res::Fatal
        }
    }
}

fn arm_game_thread() {
    if GAME_TID.load(Ordering::Relaxed) != 0 {
        return;
    }
    let Some(hwnd) = d3d11_hook::game_window() else {
        return;
    };
    // SAFETY: any window handle is acceptable; an invalid one yields 0.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if tid == 0 {
        return;
    }
    crash::GAME.store(tid, Ordering::Relaxed);
    GAME_TID.store(tid, Ordering::Relaxed);
    log_info!(
        "Game thread = owner of HWND {:08X}: thread {tid}",
        hwnd.0 as usize
    );
}

fn pick_drain_point(rate: &[u32; CAND]) {
    if DRAIN_NAME.load(Ordering::Relaxed) >= 0 {
        return;
    }
    for i in 0..CAND {
        // Per-frame: at least ~15 fps, at most a few calls per frame at high frame rates.
        let name = CAND_NAME[i].load(Ordering::Relaxed);
        if name >= 0 && (15..=500).contains(&rate[i]) {
            DRAIN_NAME.store(name, Ordering::Relaxed);
            log_info!(
                "Game-thread drain point: {} ({} depth-0 calls/s)",
                DRAIN_CANDIDATES[i],
                rate[i]
            );
            set_status(format!("active (drains on {})", DRAIN_CANDIDATES[i]));
            return;
        }
    }
}

fn now_ms() -> u64 {
    // SAFETY: no preconditions.
    unsafe { GetTickCount64() }
}

struct InstallState {
    fatal: bool,
    tries: u32,
    next_try: u64,
}

/// Only the sampler thread calls install() and tick().
static INSTALL: Mutex<InstallState> = Mutex::new(InstallState {
    fatal: false,
    tries: 0,
    next_try: 0,
});

/// Resolves ProcessEvent and hooks it. Needs ue::ready(). Idempotent; fails soft (logs and
/// leaves the feature disabled). Call from the sampler thread.
pub fn install() -> bool {
    if stats().installed {
        return true;
    }
    let mut st = INSTALL.lock().unwrap_or_else(|e| e.into_inner());
    if st.fatal || now_ms() < st.next_try {
        return false;
    }
    st.next_try = now_ms() + 2000;

    let (pe, slot) = match resolve() {
        Res::Ok(pe, slot) => (pe, slot),
        Res::Retry => {
            st.tries += 1;
            if st.tries < 30 {
                return false;
            }
            set_status(format!("Default__Actor not found after {} tries", st.tries));
            st.fatal = true;
            log_error!("Game-thread hook disabled: {}", stats().status);
            return false;
        }
        Res::Fatal => {
            st.fatal = true;
            log_error!("Game-thread hook disabled: {}", stats().status);
            return false;
        }
    };
    log_info!(
        "ProcessEvent: UObject vtable slot {slot} (+0x{:X}) @{pe:08X} (RVA 0x{:X})",
        slot * 4,
        pe - exe_base()
    );

    // Everything the detour reads must be set before the hook goes live.
    NAME_OFF.store(OBJ_NAME.get(), Ordering::Relaxed);
    for (i, name) in DRAIN_CANDIDATES.iter().enumerate() {
        CAND_NAME[i].store(names::index_of(name), Ordering::Relaxed);
    }
    if NAME_OFF.load(Ordering::Relaxed) < 0 {
        st.fatal = true;
        set_status("UObject::Name offset unknown".to_owned());
        return false;
    }

    // SAFETY: `pe` is ProcessEvent (verified above) and the detour has its exact signature.
    let hooked = hooks::init()
        && unsafe {
            hooks::install(
                pe as *mut c_void,
                process_event_detour as *mut c_void,
                &ORIGINAL,
                "UObject::ProcessEvent",
            )
        };
    if !hooked {
        st.fatal = true;
        set_status("MinHook failed (see log)".to_owned());
        return false;
    }
    let mut s = stats();
    s.installed = true;
    s.vtable_slot = slot;
    s.process_event = pe;
    s.status = "active (waiting for a per-frame drain point)".to_owned();
    true
}

/// Queues `task` to run on the game thread (see the module docs).
pub fn post(task: impl FnOnce() + Send + 'static) {
    {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_QUEUE {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return; // hook inactive or no drain point yet: never grow without bound
        }
        q.push(Box::new(task));
    }
    PENDING.store(true, Ordering::Release);
}

/// `f` runs on the game thread once per frame at the drain point, before queued tasks, for as
/// long as the hook lives (not during loading screens). One callback; None clears it. It must
/// be short, must not block and must re-validate every game pointer it uses.
pub fn set_frame_callback(f: Option<fn()>) {
    FRAME_CB.store(f.map_or(0, |f| f as usize), Ordering::Release);
}

pub fn is_game_thread() -> bool {
    let g = GAME_TID.load(Ordering::Relaxed);
    g != 0 && g == crash::current_thread_id()
}

pub fn get_stats() -> Stats {
    let mut s = stats().clone();
    s.game_thread_id = GAME_TID.load(Ordering::Relaxed);
    s.foreign_calls = u64::from(FOREIGN.load(Ordering::Relaxed));
    s.tasks_run = TASKS_RUN.load(Ordering::Relaxed);
    s
}

struct TickState {
    last_ms: u64,
    last_calls: u32,
    last_cand: [u32; CAND],
    logged_seen: bool,
    last_dropped: u32,
}

static TICK: Mutex<TickState> = Mutex::new(TickState {
    last_ms: 0,
    last_calls: 0,
    last_cand: [0; CAND],
    logged_seen: false,
    last_dropped: 0,
});

/// Called periodically by the sampler thread: updates calls/s and logs one-time diagnostics.
pub fn tick() {
    let mut t = TICK.lock().unwrap_or_else(|e| e.into_inner());
    arm_game_thread();

    let now = now_ms();
    if now - t.last_ms >= 1000 {
        let dt = (now - t.last_ms) as u32;
        let c = CALLS.load(Ordering::Relaxed);
        let mut rate = [0u32; CAND];
        for i in 0..CAND {
            let v = CAND_CALLS[i].load(Ordering::Relaxed);
            // u32 wrap-safe
            rate[i] = if t.last_ms != 0 {
                v.wrapping_sub(t.last_cand[i]).wrapping_mul(1000) / dt
            } else {
                0
            };
            t.last_cand[i] = v;
        }
        let per_sec = if t.last_ms != 0 {
            c.wrapping_sub(t.last_calls).wrapping_mul(1000) / dt
        } else {
            0
        };
        t.last_calls = c;
        let first = t.last_ms == 0;
        t.last_ms = now;
        if !first && get_stats().installed {
            pick_drain_point(&rate);
        }
        stats().calls_per_sec = per_sec;
    }

    let dropped = DROPPED.load(Ordering::Relaxed);
    if dropped != t.last_dropped {
        log_warn!("Game-thread queue full: {dropped} task(s) dropped so far");
        t.last_dropped = dropped;
    }

    if !t.logged_seen && SEEN_N.load(Ordering::Acquire) >= SEEN {
        t.logged_seen = true;
        let list: Vec<String> = SEEN_FNS
            .iter()
            .map(|f| {
                let f = f.load(Ordering::Relaxed);
                if obj::is_valid(f) {
                    obj::path_of(f)
                } else {
                    "<invalid>".to_owned()
                }
            })
            .collect();
        log_info!(
            "ProcessEvent: game thread {}, first functions: {}",
            GAME_TID.load(Ordering::Relaxed),
            list.join(", ")
        );
    }
}
