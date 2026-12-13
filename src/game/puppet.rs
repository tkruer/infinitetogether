//! Phase 4: a visible stand-in ("puppet") for the other player: two mesh actors, body and head,
//! in the CitC hub.
//!
//! The body is a copy of the game's animated crowd-figure archetype and plays
//! idle/walk/run/sprint clips matched to its speed (falls back to a static pose). It is not an
//! NPC pawn: see PLAN.md open question 7 before revisiting that. While connected and both
//! players are in the hub it follows the other player's network state (game/interp.rs). The
//! overlay can also spawn it as a test puppet.
//!
//! Objects are resolved on the sampler thread; spawning, moving and removing run on the game
//! thread. Every actor is re-identified (pointer + GObjects index + name) before each use.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows::Win32::System::SystemInformation::GetTickCount64;

use super::call::{self, Function, Params};
use super::game_thread as gt;
use super::interp::{Interp, Pose};
use super::player::PlayerSnapshot;
use crate::core::safe_read::{Pod, safe_copy, safe_read, safe_write};
use crate::core::{crash, ini};
use crate::ue::layout::{OBJ_INDEX, OBJ_NAME};
use crate::ue::mem::{TArrayRaw, ri32, rptr};
use crate::ue::reflection::{self, Prop};
use crate::ue::{names, objects as obj};

/// What to spawn for the test puppet.
#[derive(Clone, Debug)]
pub struct SpawnSpec {
    pub body_mesh: String,
    pub head_mesh: String,
}

impl Default for SpawnSpec {
    fn default() -> Self {
        Self {
            body_mesh: "DLCA_Toasty.DLCA_MaleBody_Toasty".to_owned(),
            head_mesh: "DLCA_Toasty.DLCA_MaleHead_Toasty".to_owned(),
        }
    }
}

/// What the overlay shows.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub alive: bool,
    /// It is the other player's puppet, not the test puppet.
    pub net: bool,
    /// Full name.
    pub actor: String,
    /// e.g. "walk x1.05 at 180 u/s" (empty: not animated).
    pub anim: String,
    /// Result of the last request.
    pub last: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Req {
    None,
    Spawn,
    Nudge,
    Remove,
    Walk,
}

struct Shared {
    req: Req,
    req_spec: SpawnSpec,
    status: Status,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    req: Req::None,
    req_spec: SpawnSpec {
        body_mesh: String::new(),
        head_mesh: String::new(),
    },
    status: Status {
        alive: false,
        net: false,
        actor: String::new(),
        anim: String::new(),
        last: String::new(),
    },
});

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

// The puppet is only shown here for now: the one place where positions are verified to be plain
// world coordinates on both PCs (floating section 0, PLAN.md Phase 4 step 2).
const HUB_MAP: &str = "DLCA_Master_P";
/// No state from the other player for this long: remove.
const STALE_MS: u32 = 3000;
/// The socket on a body mesh that the game's own head attachments use
/// (XActorAttachment.BoneOrSocketName of DLCA_Arc_XActorAttachments.DLCA_MaleHead_Toasty).
const HEAD_SOCKET: &str = "HeadRIGsocket";

// Walking legs without a pawn (PLAN.md Phase 4 step 3, "Animation"): the body is spawned from
// the game's own animated crowd-figure archetype, an XReactiveSkeletalMeshActor whose mesh
// component runs the UE3 anim tree GenMale_AnimTrees.Idle_Base_AT. That tree's full-body node
// "Idle" is an AnimNodeMorphemeSequence, which plays any Morpheme clip found in the component's
// AnimSets. The archetype's AnimSets has empty slots (designers fill one per placed actor); we
// put the male locomotion set into one, on our own instance only.
const ANIM_TEMPLATE: &str = "Arc_ActorBase.XIdleActor";
const LOCO_SET: &str = "GenMale_Unarmed_Animations.GenMale_UA_Locomotion_AnimSet";
const ANIM_NODE: &str = "Idle";
const IDLE: usize = 0;
const WALK: usize = 1;
const RUN: usize = 2;
const SPRINT: usize = 3;
const GAITS: usize = 4;
const CLIPS: [&str; GAITS] = [
    "IdleBase_untitled",
    "WalkFwd_untitled",
    "RunFwd_untitled",
    "SprintFwd_untitled",
];
const GAIT_NAMES: [&str; GAITS] = ["idle", "walk", "run", "sprint"];

/// An f32 in an AtomicU32 (bit pattern).
struct AtomicF32(AtomicU32);

impl AtomicF32 {
    const fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

// Ground speed (units/s) at which each moving clip's feet don't slide, at play rate 1. Measured
// 2026-12-11 with the foot probe (planted foot in component space, CL 29795): WalkFwd ~185,
// RunFwd ~420, SprintFwd ~580.
static CLIP_SPEED: [AtomicF32; GAITS] = [
    AtomicF32::new(0.0),
    AtomicF32::new(185.0),
    AtomicF32::new(420.0),
    AtomicF32::new(580.0),
];
static WALK_TEST_SPEED: AtomicF32 = AtomicF32::new(150.0);
/// Tuning aid (overlay checkbox): measures each clip's real ground speed from the planted foot.
static FOOT_PROBE: AtomicBool = AtomicBool::new(false);
const FEET: [&str; 2] = ["GenericHumanLFoot", "GenericHumanRFoot"];

/// Show the other player as a puppet (overlay checkbox).
static FOLLOW: AtomicBool = AtomicBool::new(true);
/// Our own pawn is in the hub, section 0 (sampler).
static LOCAL_HUB: AtomicBool = AtomicBool::new(false);

/// One actor of ours. A pointer alone is not an identity: the engine reuses the address of a
/// destroyed actor, also for a new actor of the same class (PLAN.md open question 8). The
/// GObjects index and the FName (name + instance number) are compared on every use as well.
#[derive(Clone, Copy, Debug)]
struct ActorRef {
    ptr: usize,
    cls: usize,
    index: i32,
    name: i32,
    number: i32,
}

impl Default for ActorRef {
    fn default() -> Self {
        Self {
            ptr: 0,
            cls: 0,
            index: -1,
            name: 0,
            number: 0,
        }
    }
}

// Both meshes have their origin at the feet.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Rot {
    pitch: i32,
    yaw: i32,
    roll: i32,
}

// SAFETY: #[repr(C)] structs of three 4-byte fields, no padding.
unsafe impl Pod for Vec3 {}
// SAFETY: as above.
unsafe impl Pod for Rot {}

/// Where the head goes: the body mesh's head socket. Its bone and relative transform are read
/// once; the bone's animated pose is read again on every move. `offset`/`rot` (the socket in the
/// body's own frame, as if the body had yaw 0) are the fallback if that read fails.
#[derive(Clone, Copy, Default)]
struct HeadFit {
    ready: bool,
    tries: i32,
    /// FName of the socket's bone.
    bone: [i32; 2],
    rel_loc: Vec3,
    rel_rot: Rot,
    /// From the body's origin (its feet).
    offset: Vec3,
    rot: Rot,
}

/// The body's animation (game thread). `node` is the anim tree's AnimNodeSequence "Idle".
#[derive(Clone, Copy)]
struct Anim {
    comp: usize,
    node: usize,
    /// -1 = none yet.
    gait: i32,
    rate: f32,
    /// Smoothed ground velocity, units/s.
    vel: [f32; 2],
    /// Where the body was at the previous frame.
    prev: Vec3,
    /// 0 = no previous frame yet.
    prev_ms: u32,
    // Foot probe: last frame's foot positions, and per-gait sums of the clip speed estimate.
    foot: [Vec3; 2],
    planted: i32,
    est_sum: [f64; 4],
    est_n: [i32; 4],
    pelvis_min: [f32; 2],
    pelvis_max: [f32; 2],
    est_log_ms: u32,
}

impl Default for Anim {
    fn default() -> Self {
        Self {
            comp: 0,
            node: 0,
            gait: -1,
            rate: 0.0,
            vel: [0.0; 2],
            prev: Vec3::default(),
            prev_ms: 0,
            foot: [Vec3::default(); 2],
            planted: -1,
            est_sum: [0.0; 4],
            est_n: [0; 4],
            pelvis_min: [0.0; 2],
            pelvis_max: [0.0; 2],
            est_log_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Puppet {
    body: ActorRef,
    head: ActorRef,
    fit: HeadFit,
    anim: Anim,
    feet: Vec3,
    yaw: i32,
    height: f32,
    /// Unique per spawn; 0 = none.
    serial: u32,
    /// Follows the other player (else: the overlay's test puppet).
    net: bool,
}

/// Game-thread state. The lock is never contended (only the game thread takes it) and never
/// taken twice in one call chain.
struct Gt {
    current: Puppet,
    serial: u32,
    /// Only the newest walk test may move the puppet.
    walk_gen: u32,
    track: Interp,
    track_recv: u32,
}

static GT: Mutex<Option<Gt>> = Mutex::new(None);

/// Runs `f` with the game-thread state (game thread only).
fn with_gt<R>(f: impl FnOnce(&mut Gt) -> R) -> R {
    let mut guard = GT.lock().unwrap_or_else(|e| e.into_inner());
    let gs = guard.get_or_insert_with(|| Gt {
        current: Puppet::default(),
        serial: 0,
        walk_gen: 0,
        track: Interp::default(),
        track_recv: 0,
    });
    f(gs)
}

fn set_last(s: &str) {
    log_info!("Puppet: {s}");
    shared().status.last = s.to_owned();
}

/// `base + prop.offset`, wrapping like the C-style address arithmetic it replaces.
fn field(base: usize, prop: &Prop) -> usize {
    base.wrapping_add(prop.offset as usize)
}

/// The animated body's classes, fields and functions (all present, or no animation).
struct AnimRes {
    /// XCore.XReactiveSkeletalMeshActor
    cls: usize,
    /// XReactiveSkeletalMeshActor.SkeletalMeshComponent
    comp: Prop,
    /// SkeletalMeshComponent.AnimSets
    sets: Prop,
    /// Engine.AnimNodeSequence
    seq_node_cls: usize,
    /// AnimNodeSequence.Rate / CurrentTime / AnimSeq
    node_rate: Prop,
    node_time: Prop,
    node_seq: Prop,
    /// AnimSequence.SequenceLength
    seq_len: Prop,
    /// SkeletalMeshComponent.FindAnimNode
    find_node: &'static Function,
    /// AnimNodeSequence.SetAnim
    set_anim: &'static Function,
    /// AnimNodeSequence.PlayAnim
    play_anim: &'static Function,
    /// AnimNodeSequence.SetRootBoneAxisOption
    root_axis: Option<&'static Function>,
    /// ERootBoneAxis values (RBA_Discard: 0 = unknown).
    rba_default: u8,
    rba_discard: u8,
}

/// Resolved once on the sampler thread (find_by_path scans every object).
struct Resolved {
    /// Engine.SkeletalMeshActorSpawnable
    cls: usize,
    spawn: &'static Function,
    set_mesh: &'static Function,
    /// Animated body (optional: without it the body is an inert SkeletalMeshActorSpawnable).
    anim: Option<AnimRes>,
    // The head: where the body mesh's head socket is (see fit_head).
    /// SkeletalMeshComponent.GetSocketByName
    get_socket: Option<&'static Function>,
    /// SkeletalMeshComponent.GetBoneLocation
    bone_loc: Option<&'static Function>,
    /// SkeletalMeshComponent.GetBoneQuaternion
    bone_quat: Option<&'static Function>,
    /// SkeletalMeshComponent.GetBoneName (foot probe)
    bone_name: Option<&'static Function>,
    /// SkeletalMeshSocket.BoneName / RelativeLocation / RelativeRotation
    sock_bone: Prop,
    sock_loc: Prop,
    sock_rot: Prop,
    /// FName index of HEAD_SOCKET.
    head_socket: i32,
    /// XSetFloatingLocationAndMoveActor
    set_loc: &'static Function,
    /// XSetFloatingRotationAndMoveActor
    set_rot: &'static Function,
    get_local: &'static Function,
    get_floating: &'static Function,
    get_world: &'static Function,
    get_floating_rot: &'static Function,
    comp: Prop,
    loc: Prop,
    lifespan: Prop,
    set_collision: Option<&'static Function>,
    set_trace: Option<&'static Function>,
    primitive: usize,
    components: Prop,
    no_collision: u8,
    /// Pawn.CylinderComponent, CylinderComponent.CollisionHeight
    pawn_cyl: Prop,
    cyl_height: Prop,
    /// Actor.bDeleteMe (optional): set once the engine has destroyed it.
    delete_me: Prop,
    delete_mask: u32,
}

static RESOLVED: OnceLock<Resolved> = OnceLock::new();

/// A UBoolProperty's bit mask (docs/offsets.md). None unless it is a single bit of a DWORD.
fn bool_prop(cls: usize, name: &str) -> Option<(Prop, u32)> {
    const BOOL_MASK: usize = 0x58;
    let prop = reflection::find_prop(cls, name)?;
    if prop.type_name != "BoolProperty"
        || prop.elem_size != 4
        || prop.offset <= 0
        || !obj::is_valid(prop.ptr)
    {
        return None;
    }
    let mask = safe_read::<u32>(prop.ptr + BOOL_MASK)?;
    mask.is_power_of_two().then_some((prop, mask))
}

/// Index, name and number of a UObject.
fn identity(actor: usize) -> Option<(i32, i32, i32)> {
    Some((
        safe_read::<i32>(OBJ_INDEX.at(actor))?,
        safe_read::<i32>(OBJ_NAME.at(actor))?,
        safe_read::<i32>(OBJ_NAME.at(actor).wrapping_add(4))?,
    ))
}

fn capture(actor: usize, cls: usize) -> ActorRef {
    if cls == 0 || !obj::is_valid(actor) || obj::class_of(actor) != cls {
        return ActorRef::default();
    }
    identity(actor).map_or_else(ActorRef::default, |(index, name, number)| ActorRef {
        ptr: actor,
        cls,
        index,
        name,
        number,
    })
}

/// Still the actor we spawned: the live GObjects entry at the same index, with the same name and
/// class, and not destroyed (a destroyed actor stays in GObjects until garbage collection).
fn same(r: &Resolved, a: &ActorRef) -> bool {
    if a.ptr == 0 || !obj::is_valid(a.ptr) || obj::class_of(a.ptr) != a.cls {
        return false;
    }
    if identity(a.ptr) != Some((a.index, a.name, a.number)) {
        return false;
    }
    if r.delete_mask != 0 {
        match safe_read::<u32>(field(a.ptr, &r.delete_me)) {
            Some(flags) if flags & r.delete_mask == 0 => {}
            _ => return false,
        }
    }
    true
}

fn alive(r: &Resolved, p: &Puppet) -> bool {
    same(r, &p.body) && (p.head.ptr == 0 || same(r, &p.head))
}

/// The value of `name` in a UEnum (UEnum.Names is the TArray<FName> after UField,
/// docs/offsets.md). -1 if not found.
fn enum_value(path: &str, name: &str) -> i32 {
    let ty = obj::find_by_path(path, Some("Enum"));
    if !obj::is_valid(ty) {
        return -1;
    }
    let Some(names_arr) = safe_read::<TArrayRaw>(ty + 0x2C) else {
        return -1;
    };
    if names_arr.data == 0
        || names_arr.num < 2
        || names_arr.num > 255
        || names_arr.max < names_arr.num
    {
        return -1;
    }
    (0..names_arr.num)
        .find(|i| names::get(ri32(names_arr.data as usize + *i as usize * 8)) == name)
        .map_or(-1, |i| i as i32)
}

fn no_collision_type() -> u8 {
    let v = enum_value("Engine.Actor.ECollisionType", "COLLIDE_NoCollision");
    if v > 0 { v as u8 } else { 0 }
}

// FName indices of the clips and of the anim node (sampler thread; index_of scans every name,
// and the clip names only exist once their package is loaded). Read on the game thread.
static CLIP_NAME: [AtomicI32; GAITS] = [
    AtomicI32::new(-1),
    AtomicI32::new(-1),
    AtomicI32::new(-1),
    AtomicI32::new(-1),
];
static NODE_NAME: AtomicI32 = AtomicI32::new(-1);
static FOOT_NAME: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];
static PELVIS_NAME: AtomicI32 = AtomicI32::new(-1);

fn resolve_name(slot: &AtomicI32, name: &str) -> i32 {
    let mut v = slot.load(Ordering::Relaxed);
    if v < 0 {
        v = names::index_of(name);
        slot.store(v, Ordering::Relaxed);
    }
    v
}

fn resolve_anim_names() -> bool {
    for (slot, name) in FOOT_NAME.iter().zip(FEET) {
        resolve_name(slot, name);
    }
    resolve_name(&PELVIS_NAME, "GenericHumanPelvis");
    let mut ok = true;
    for (slot, name) in CLIP_NAME.iter().zip(CLIPS) {
        ok = resolve_name(slot, name) >= 0 && ok;
    }
    ok && resolve_name(&NODE_NAME, ANIM_NODE) >= 0
}

fn resolve_anim() -> Option<AnimRes> {
    let cls = obj::find_by_path("XCore.XReactiveSkeletalMeshActor", Some("Class"));
    let comp_cls = obj::find_by_path("Engine.SkeletalMeshComponent", Some("Class"));
    let seq_node_cls = obj::find_by_path("Engine.AnimNodeSequence", Some("Class"));
    let seq_cls = obj::find_by_path("Engine.AnimSequence", Some("Class"));
    let find_node = call::describe("Engine.SkeletalMeshComponent.FindAnimNode");
    let set_anim = call::describe("Engine.AnimNodeSequence.SetAnim");
    let play_anim = call::describe("Engine.AnimNodeSequence.PlayAnim");
    let root_axis = call::describe("Engine.AnimNodeSequence.SetRootBoneAxisOption");
    let def = enum_value("Engine.AnimNodeSequence.ERootBoneAxis", "RBA_Default");
    let discard = enum_value("Engine.AnimNodeSequence.ERootBoneAxis", "RBA_Discard");
    let callable = |f: Option<&'static Function>| f.filter(|f| f.native_index == 0);
    let res = (|| {
        if cls == 0 || comp_cls == 0 || seq_node_cls == 0 || seq_cls == 0 {
            return None;
        }
        let sets =
            reflection::find_prop(comp_cls, "AnimSets").filter(|p| p.type_name == "ArrayProperty");
        Some(AnimRes {
            cls,
            comp: reflection::find_prop(cls, "SkeletalMeshComponent")?,
            sets: sets?,
            seq_node_cls,
            node_rate: reflection::find_prop(seq_node_cls, "Rate")?,
            node_time: reflection::find_prop(seq_node_cls, "CurrentTime")?,
            node_seq: reflection::find_prop(seq_node_cls, "AnimSeq")?,
            seq_len: reflection::find_prop(seq_cls, "SequenceLength")?,
            find_node: callable(find_node)?,
            set_anim: callable(set_anim)?,
            play_anim: callable(play_anim)?,
            root_axis,
            rba_default: if def >= 0 { def as u8 } else { 0 },
            rba_discard: if discard > 0 { discard as u8 } else { 0 },
        })
    })();
    if res.is_none() {
        log_warn!("Puppet: animation classes/functions not found; the body will not animate");
    }
    res
}

/// Resolves everything once (sampler thread). None (and a status message) if a required part is
/// missing; tried again on the next request.
fn resolve() -> Option<&'static Resolved> {
    if let Some(r) = RESOLVED.get() {
        return Some(r);
    }
    let cls = obj::find_by_path("Engine.SkeletalMeshActorSpawnable", Some("Class"));
    let spawn = call::describe("Engine.Actor.Spawn");
    let set_mesh = call::describe("Engine.SkeletalMeshComponent.SetSkeletalMesh");
    let get_socket = call::describe("Engine.SkeletalMeshComponent.GetSocketByName");
    let bone_loc = call::describe("Engine.SkeletalMeshComponent.GetBoneLocation");
    let bone_quat = call::describe("Engine.SkeletalMeshComponent.GetBoneQuaternion");
    let bone_name = call::describe("Engine.SkeletalMeshComponent.GetBoneName");
    let head_socket = names::index_of(HEAD_SOCKET);
    let (mut sock_bone, mut sock_loc, mut sock_rot) =
        (Prop::default(), Prop::default(), Prop::default());
    let sock = obj::find_by_path("Engine.SkeletalMeshSocket", Some("Class"));
    if sock != 0 {
        sock_bone = reflection::find_prop(sock, "BoneName").unwrap_or_default();
        sock_loc = reflection::find_prop(sock, "RelativeLocation").unwrap_or_default();
        sock_rot = reflection::find_prop(sock, "RelativeRotation").unwrap_or_default();
    }
    // Infinite renamed SetLocation/SetRotation to XSetLocal*AndMoveActor but kept them numbered
    // natives (267/299), which ProcessEvent cannot call. The XSetFloating* pair is unnumbered.
    let set_loc = call::describe("Engine.Actor.XSetFloatingLocationAndMoveActor");
    let set_rot = call::describe("Engine.Actor.XSetFloatingRotationAndMoveActor");
    let get_local = call::describe("Engine.Actor.XGetLocalLocation");
    let get_floating = call::describe("Engine.Actor.XGetFloatingLocation");
    let get_world = call::describe("Engine.Actor.XGetWorldLocation");
    let get_floating_rot = call::describe("Engine.Actor.XGetFloatingRotation");
    let props = (cls != 0)
        .then(|| {
            Some((
                reflection::find_prop(cls, "SkeletalMeshComponent")?,
                reflection::find_prop(cls, "XPrivateLocalLocation")?,
                reflection::find_prop(cls, "XPrivateLocalRotation")?,
                reflection::find_prop(cls, "LifeSpan")?,
            ))
        })
        .flatten();
    let pawn_cls = obj::find_by_path("Engine.Pawn", Some("Class"));
    let cyl_cls = obj::find_by_path("Engine.CylinderComponent", Some("Class"));
    let ground = (pawn_cls != 0 && cyl_cls != 0)
        .then(|| {
            Some((
                reflection::find_prop(pawn_cls, "CylinderComponent")?,
                reflection::find_prop(cyl_cls, "CollisionHeight")?,
            ))
        })
        .flatten();
    if ground.is_none() {
        log_warn!("Puppet: Pawn.CylinderComponent/CollisionHeight not found; puppet will float");
    }
    let (pawn_cyl, cyl_height) = ground.unwrap_or_default();
    let actor_cls = obj::find_by_path("Engine.Actor", Some("Class"));
    let set_collision = call::describe("Engine.Actor.SetCollisionType");
    let set_trace = call::describe("Engine.PrimitiveComponent.SetTraceBlocking");
    let primitive = obj::find_by_path("Engine.PrimitiveComponent", Some("Class"));
    let no_collision = no_collision_type();
    let components = if actor_cls != 0 {
        reflection::find_prop(actor_cls, "AllComponents").unwrap_or_default()
    } else {
        Prop::default()
    };
    let anim = resolve_anim();
    let delete = if actor_cls != 0 {
        bool_prop(actor_cls, "bDeleteMe")
    } else {
        None
    };
    if delete.is_none() {
        log_warn!("Puppet: Actor.bDeleteMe not found; relying on GObjects index + name alone");
    }
    let (delete_me, delete_mask) = delete.unwrap_or_default();
    let r = (|| {
        let (comp, loc, _rot, lifespan) = props?;
        if actor_cls == 0 {
            return None;
        }
        Some(Resolved {
            cls,
            spawn: spawn?,
            set_mesh: set_mesh?,
            anim,
            get_socket,
            bone_loc,
            bone_quat,
            bone_name,
            sock_bone,
            sock_loc,
            sock_rot,
            head_socket,
            set_loc: set_loc?,
            set_rot: set_rot?,
            get_local: get_local?,
            get_floating: get_floating?,
            get_world: get_world?,
            get_floating_rot: get_floating_rot?,
            comp,
            loc,
            lifespan,
            set_collision,
            set_trace,
            primitive,
            components,
            no_collision,
            pawn_cyl,
            cyl_height,
            delete_me,
            delete_mask,
        })
    })();
    let Some(r) = r else {
        set_last("cannot resolve SkeletalMeshActorSpawnable / its functions (see log)");
        return None;
    };
    let r = RESOLVED.get_or_init(|| r);
    // From here on the game thread checks and drives the puppet once per frame.
    gt::set_frame_callback(Some(frame));
    Some(r)
}

/// Actor target flags alone did not stop hits. Ask the engine to update its collision
/// structures, then turn off traces on the actor's own primitives.
fn disable_collision(r: &Resolved, actor: usize) -> bool {
    let (Some(set_collision), Some(set_trace)) = (r.set_collision, r.set_trace) else {
        return false;
    };
    if !gt::is_game_thread()
        || !obj::is_valid(actor)
        || r.no_collision == 0
        || set_collision.native_index != 0
        || set_trace.native_index != 0
        || !obj::is_valid(r.primitive)
        || r.components.offset < 0
        || r.components.type_name != "ArrayProperty"
    {
        return false;
    }
    let mut mode = Params::new(set_collision);
    if !mode.set("NewCollisionType", r.no_collision) || !call::invoke(actor, &mut mode) {
        return false;
    }
    if !obj::is_valid(actor) {
        return false;
    }
    let Some(list) = safe_read::<TArrayRaw>(field(actor, &r.components)) else {
        return false;
    };
    if list.num == 0 || list.num > 128 || list.num > list.max {
        return false;
    }
    let Some(items) = read_ptrs::<128>(list.data as usize, list.num as usize) else {
        return false;
    };
    let mut changed = 0u32;
    for &item in &items[..list.num as usize] {
        if !obj::is_valid(item)
            || obj::outer_of(item) != actor
            || !reflection::is_a(obj::class_of(item), r.primitive)
        {
            continue;
        }
        let mut trace = Params::new(set_trace);
        if !trace.set("NewBlockZeroExtent", 0u32)
            || !trace.set("NewBlockNonZeroExtent", 0u32)
            || !call::invoke(item, &mut trace)
        {
            return false;
        }
        changed += 1;
    }
    log_info!(
        "Puppet: COLLIDE_NoCollision={}, trace blocking disabled on {changed} primitives",
        r.no_collision
    );
    changed > 0
}

/// `count` pointers (32-bit) from `addr`, guarded.
fn read_ptrs<const N: usize>(addr: usize, count: usize) -> Option<[usize; N]> {
    let mut raw = [0u32; N];
    let n = count.min(N);
    // SAFETY: viewing the u32 array as bytes; `n * 4` bytes lie within it.
    let bytes = unsafe { std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<u8>(), n * 4) };
    if !safe_copy(bytes, addr) {
        return None;
    }
    Some(raw.map(|p| p as usize))
}

/// Both Actor flags share one DWORD on CL 29795. Validate the reflected layout before touching
/// our new instance. Never write the template or any other bits in the word.
fn ignore_projectiles(actor: usize, cls: usize) -> bool {
    if !gt::is_game_thread() || !obj::is_valid(cls) {
        return false;
    }
    let (Some((target, a)), Some((blocks, b))) = (
        bool_prop(cls, "bProjTarget"),
        bool_prop(cls, "bBlocksBullets"),
    ) else {
        return false;
    };
    if target.offset != blocks.offset
        || a == b
        || !obj::is_valid(actor)
        || obj::class_of(actor) != cls
    {
        return false;
    }
    let addr = field(actor, &target);
    let Some(before) = safe_read::<u32>(addr) else {
        return false;
    };
    let desired = before & !(a | b);
    if before != desired && !safe_write(addr, desired) {
        return false;
    }
    let after = safe_read::<u32>(addr);
    if after != Some(desired) {
        return false;
    }
    log_info!(
        "Puppet: bProjTarget={a:08X} bBlocksBullets={b:08X} masks @+0x{:X}: {before:08X} -> {desired:08X}",
        target.offset
    );
    true
}

/// Calls a no-argument getter that returns a struct (game thread).
fn get_via<T: Pod + Default>(f: &'static Function, actor: usize) -> T {
    let mut p = Params::new(f);
    if call::invoke(actor, &mut p) {
        p.get("ReturnValue").unwrap_or_default()
    } else {
        T::default()
    }
}

fn spaces(r: &Resolved, who: &str, actor: usize, loc_off: usize) -> String {
    let p = safe_read::<Vec3>(actor.wrapping_add(loc_off)).unwrap_or_default();
    let l: Vec3 = get_via(r.get_local, actor);
    let f: Vec3 = get_via(r.get_floating, actor);
    let w: Vec3 = get_via(r.get_world, actor);
    format!(
        "{who}: private ({:.1} {:.1} {:.1}) local ({:.1} {:.1} {:.1}) floating ({:.1} {:.1} {:.1}) world ({:.1} {:.1} {:.1})",
        p.x, p.y, p.z, l.x, l.y, l.z, f.x, f.y, f.z, w.x, w.y, w.z
    )
}

fn expire(r: &Resolved, p: &Puppet) {
    for part in [&p.head, &p.body] {
        // Actor.Destroy is a numbered native (not callable): a tiny LifeSpan makes the engine
        // destroy the actor itself on its next tick.
        if same(r, part) && !safe_write(field(part.ptr, &r.lifespan), 0.001f32) {
            log_error!("Puppet: LifeSpan write failed");
        }
    }
}

/// Game thread: what the overlay shows.
fn publish(gs: &Gt) {
    let cur = &gs.current;
    let alive = cur.serial != 0;
    let name = if alive {
        obj::full_name(cur.body.ptr)
    } else {
        String::new()
    };
    let mut sh = shared();
    sh.status.alive = alive;
    sh.status.net = alive && cur.net;
    sh.status.actor = name;
    sh.status.anim.clear();
    if alive && cur.anim.node != 0 && cur.anim.gait >= 0 {
        sh.status.anim = format!(
            "{} x{:.2} at {:.0} u/s",
            GAIT_NAMES[cur.anim.gait as usize],
            cur.anim.rate,
            cur.anim.vel[0].hypot(cur.anim.vel[1])
        );
    }
}

/// Game thread: forget the puppet (after expiring it, or when the engine destroyed it).
fn drop_puppet(gs: &mut Gt, why: &str) {
    gs.current = Puppet::default();
    gs.walk_gen = gs.walk_gen.wrapping_add(1);
    gs.track.clear();
    publish(gs);
    set_last(why);
}

fn place(r: &Resolved, actor: usize, loc: Vec3, rot: Rot) -> bool {
    let mut l = Params::new(r.set_loc);
    let mut q = Params::new(r.set_rot);
    l.set_at(0, loc)
        && q.set_at(0, rot)
        && call::invoke(actor, &mut l)
        && call::invoke(actor, &mut q)
}

const UNITS_TO_RAD: f64 = 2.0 * std::f64::consts::PI / 65536.0;

/// Rotation matrices the way UE3 builds them: row i is where local axis i points.
type M3 = [[f64; 3]; 3];

/// FRotationMatrix
fn from_rot(rot: Rot) -> M3 {
    let p = f64::from(rot.pitch) * UNITS_TO_RAD;
    let y = f64::from(rot.yaw) * UNITS_TO_RAD;
    let o = f64::from(rot.roll) * UNITS_TO_RAD;
    let (sp, cp, sy, cy, sr, cr) = (p.sin(), p.cos(), y.sin(), y.cos(), o.sin(), o.cos());
    [
        [cp * cy, cp * sy, sp],
        [sr * sp * cy - cr * sy, sr * sp * sy + cr * cy, -sr * cp],
        [-(cr * sp * cy + sr * sy), cy * sr - cr * sp * sy, cr * cp],
    ]
}

/// FQuatRotationTranslationMatrix; q = X, Y, Z, W
fn from_quat(q: [f32; 4]) -> M3 {
    let q = q.map(f64::from);
    let (x2, y2, z2) = (q[0] + q[0], q[1] + q[1], q[2] + q[2]);
    let (xx, xy, xz, yy, yz, zz) = (
        q[0] * x2,
        q[0] * y2,
        q[0] * z2,
        q[1] * y2,
        q[1] * z2,
        q[2] * z2,
    );
    let (wx, wy, wz) = (q[3] * x2, q[3] * y2, q[3] * z2);
    [
        [1.0 - (yy + zz), xy + wz, xz - wy],
        [xy - wz, 1.0 - (xx + zz), yz + wx],
        [xz + wy, yz - wx, 1.0 - (xx + yy)],
    ]
}

fn mul(a: &M3, b: &M3) -> M3 {
    let mut c = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            for k in 0..3 {
                c[i][j] += a[i][k] * b[k][j];
            }
        }
    }
    c
}

/// Radians to UE rotation units, wrapped to 0..65535 (lround: halves away from zero).
fn units(rad: f64) -> i32 {
    ((rad / UNITS_TO_RAD).round() as i64 & 0xFFFF) as i32
}

/// FMatrix::Rotator
fn to_rot(a: &M3) -> Rot {
    let yaw = a[0][1].atan2(a[0][0]);
    let pitch = a[0][2].atan2(a[0][0].hypot(a[0][1]));
    let sy = [-yaw.sin(), yaw.cos()]; // the Y axis of (pitch, yaw, 0); its Z is 0
    let roll = (a[2][0] * sy[0] + a[2][1] * sy[1]).atan2(a[1][0] * sy[0] + a[1][1] * sy[1]);
    Rot {
        pitch: units(pitch),
        yaw: units(yaw),
        roll: units(roll),
    }
}

/// Rotate about the up axis.
fn turn(v: Vec3, yaw: i32) -> Vec3 {
    let a = f64::from(yaw & 0xFFFF) * UNITS_TO_RAD;
    let (s, c) = (a.sin(), a.cos());
    let (x, y) = (f64::from(v.x), f64::from(v.y));
    Vec3 {
        x: (x * c - y * s) as f32,
        y: (x * s + y * c) as f32,
        z: v.z,
    }
}

fn body_comp(r: &Resolved, p: &Puppet) -> usize {
    let prop = match &r.anim {
        Some(a) if a.cls != 0 && p.body.cls == a.cls => &a.comp,
        _ => &r.comp,
    };
    let comp = rptr(field(p.body.ptr, prop));
    if obj::is_valid(comp) && obj::outer_of(comp) == p.body.ptr {
        comp
    } else {
        0
    }
}

/// Where the head socket is now, in world space: the socket's bone in its current (animated)
/// pose, then the socket's relative transform. Called right after the body was placed, so the
/// bone reflects the new placement (and the pose of the last animation update).
fn socket_world(r: &Resolved, p: &Puppet) -> Option<(Vec3, Rot)> {
    let comp = body_comp(r, p);
    if comp == 0 {
        return None;
    }
    let (bone_loc, bone_quat) = (r.bone_loc?, r.bone_quat?);
    let mut bl = Params::new(bone_loc); // Space 0 (the default) = world
    let mut bq = Params::new(bone_quat);
    if !bl.set_at(0, p.fit.bone) || !call::invoke(comp, &mut bl) {
        return None;
    }
    let bone_at: Vec3 = bl.get("ReturnValue")?;
    if !bq.set_at(0, p.fit.bone) || !call::invoke(comp, &mut bq) {
        return None;
    }
    let quat: [f32; 4] = bq.get("ReturnValue")?;
    let norm: f64 = quat.iter().map(|&c| f64::from(c * c)).sum();
    if !(norm > 0.98 && norm < 1.02) {
        return None;
    }
    let b = from_quat(quat);
    let l = p.fit.rel_loc;
    let (lx, ly, lz) = (f64::from(l.x), f64::from(l.y), f64::from(l.z));
    let out = Vec3 {
        x: (f64::from(bone_at.x) + lx * b[0][0] + ly * b[1][0] + lz * b[2][0]) as f32,
        y: (f64::from(bone_at.y) + lx * b[0][1] + ly * b[1][1] + lz * b[2][1]) as f32,
        z: (f64::from(bone_at.z) + lx * b[0][2] + ly * b[1][2] + lz * b[2][2]) as f32,
    };
    Some((out, to_rot(&mul(&from_rot(p.fit.rel_rot), &b))))
}

/// Reads the body mesh's head socket (bone + relative transform) and checks that the skeleton
/// has a pose. The game attaches its head meshes to that socket; a head mesh actor of ours has
/// no such link (Actor.SetBase is a numbered native), so move_puppet() puts the head there
/// itself, every time, from the bone's current pose. All through script functions and reflected
/// fields. False while the skeleton has no usable pose yet.
fn fit_head(r: &Resolved, p: &mut Puppet) -> bool {
    let (Some(get_socket), Some(bone_loc), Some(bone_quat)) =
        (r.get_socket, r.bone_loc, r.bone_quat)
    else {
        return false;
    };
    if r.head_socket < 0
        || r.sock_bone.offset < 0
        || r.sock_loc.offset < 0
        || r.sock_rot.offset < 0
        || get_socket.native_index != 0
        || bone_loc.native_index != 0
        || bone_quat.native_index != 0
    {
        return false;
    }
    let body = p.body.ptr;
    let comp = body_comp(r, p);
    if comp == 0 {
        return false;
    }
    let socket_name = [r.head_socket, 0];
    let mut gs = Params::new(get_socket);
    if !gs.set_at(0, socket_name) || !call::invoke(comp, &mut gs) {
        return false;
    }
    let socket = gs.get::<u32>("ReturnValue").map_or(0, |v| v as usize);
    if !obj::is_valid(socket) {
        return false;
    }
    let (Some(bone), Some(rel_loc), Some(rel_rot)) = (
        safe_read::<[i32; 2]>(field(socket, &r.sock_bone)),
        safe_read::<Vec3>(field(socket, &r.sock_loc)),
        safe_read::<Rot>(field(socket, &r.sock_rot)),
    ) else {
        return false;
    };
    p.fit.bone = bone;
    p.fit.rel_loc = rel_loc;
    p.fit.rel_rot = rel_rot;
    let Some((world, mut rot)) = socket_world(r, p) else {
        return false;
    };
    let at: Vec3 = get_via(r.get_floating, body);
    let facing: Rot = get_via(r.get_floating_rot, body);
    let up = world.z - at.z;
    if !(up > 60.0 && up < 400.0) {
        return false; // no pose yet
    }
    p.fit.offset = turn(
        Vec3 {
            x: world.x - at.x,
            y: world.y - at.y,
            z: world.z - at.z,
        },
        -facing.yaw,
    );
    rot.yaw = (rot.yaw - facing.yaw) & 0xFFFF;
    p.fit.rot = rot;
    p.fit.ready = true;
    log_info!(
        "Puppet: head socket {HEAD_SOCKET} is {up:.1} units up (offset {:.1} {:.1} {:.1}, rotation {} {} {})",
        p.fit.offset.x,
        p.fit.offset.y,
        p.fit.offset.z,
        rot.pitch,
        rot.yaw,
        rot.roll
    );
    true
}

/// Moves the whole puppet: `feet` is the body's origin, `yaw` where it faces.
fn move_puppet(r: &Resolved, p: &mut Puppet, feet: Vec3, yaw: i32) -> bool {
    let face = Rot {
        pitch: 0,
        yaw: yaw & 0xFFFF,
        roll: 0,
    };
    if !alive(r, p) || !place(r, p.body.ptr, feet, face) {
        return false;
    }
    p.feet = feet;
    p.yaw = yaw & 0xFFFF;
    if p.head.ptr == 0 {
        return true;
    }
    if !p.fit.ready {
        return place(r, p.head.ptr, feet, face);
    }
    if let Some((at, rot)) = socket_world(r, p) {
        return place(r, p.head.ptr, at, rot);
    }
    let off = turn(p.fit.offset, yaw);
    place(
        r,
        p.head.ptr,
        Vec3 {
            x: feet.x + off.x,
            y: feet.y + off.y,
            z: feet.z + off.z,
        },
        Rot {
            pitch: p.fit.rot.pitch,
            yaw: (p.fit.rot.yaw + yaw) & 0xFFFF,
            roll: p.fit.rot.roll,
        },
    )
}

// ---- body animation (game thread) -------------------------------------------------------------

fn seq_length(a: &AnimRes, node: usize) -> f32 {
    let seq = rptr(field(node, &a.node_seq));
    if !obj::is_valid(seq) {
        return 0.0;
    }
    match safe_read::<f32>(field(seq, &a.seq_len)) {
        Some(len) if len > 0.01 && len < 600.0 => len,
        _ => 0.0,
    }
}

/// Switches the node to a gait's clip, keeping the step phase between moving clips (each cycle
/// is two steps; assumed to start on the same foot).
fn set_gait(ar: &AnimRes, a: &mut Anim, gait: usize, rate: f32) -> bool {
    if !obj::is_valid(a.node) {
        return false;
    }
    let mut phase = 0.0f32;
    if a.gait > IDLE as i32 && gait > IDLE {
        let len = seq_length(ar, a.node);
        if len > 0.0
            && let Some(t) = safe_read::<f32>(field(a.node, &ar.node_time))
        {
            phase = (t.max(0.0) / len) % 1.0;
        }
    }
    let clip = [CLIP_NAME[gait].load(Ordering::Relaxed), 0];
    let mut sa = Params::new(ar.set_anim);
    if !sa.set("Sequence", clip) || !call::invoke(a.node, &mut sa) {
        return false;
    }
    let len = seq_length(ar, a.node);
    if len <= 0.0 {
        return false; // the clip is not in the component's AnimSets
    }
    let mut pa = Params::new(ar.play_anim);
    if !pa.set("bLoop", 1u32)
        || !pa.set("InRate", rate)
        || !pa.set("StartTime", phase * len)
        || !call::invoke(a.node, &mut pa)
    {
        return false;
    }
    a.gait = gait as i32;
    a.rate = rate;
    true
}

/// Gives the anim body its clips, finds the node, discards root motion in X/Y (we place the body
/// ourselves) and starts idling. False: no animation (the caller falls back).
fn init_anim(r: &Resolved, p: &mut Puppet, loco_set: usize) -> bool {
    p.anim.comp = body_comp(r, p);
    let Some(ar) = &r.anim else {
        return false;
    };
    let a = &mut p.anim;
    if a.comp == 0 || !obj::is_valid(loco_set) {
        return false;
    }
    // Our instance's AnimSets: an engine-allocated array the spawn copied from the archetype.
    // Only an empty slot of our own copy is written; the archetype is never touched.
    let arr = field(a.comp, &ar.sets);
    let sets = safe_read::<TArrayRaw>(arr)
        .filter(|s| s.data != 0 && s.num != 0 && s.num <= 16 && s.max >= s.num);
    let Some((sets, items)) =
        sets.and_then(|s| Some((s, read_ptrs::<16>(s.data as usize, s.num as usize)?)))
    else {
        log_warn!("Puppet: anim body has no usable AnimSets array");
        return false;
    };
    let mut slot: Option<usize> = None;
    for (i, &item) in items[..sets.num as usize].iter().enumerate() {
        if item == loco_set {
            slot = Some(i);
            break;
        }
        if item == 0 && slot.is_none() {
            slot = Some(i);
        }
    }
    let written = slot.is_some_and(|s| {
        items[s] == loco_set || safe_write(sets.data as usize + s * 4, loco_set as u32)
    });
    let (Some(slot), true) = (slot, written) else {
        log_warn!("Puppet: no free AnimSets slot on the anim body");
        return false;
    };
    let node_name = [NODE_NAME.load(Ordering::Relaxed), 0];
    let mut fnode = Params::new(ar.find_node);
    let node = if fnode.set("InNodeName", node_name) && call::invoke(a.comp, &mut fnode) {
        fnode.get::<u32>("ReturnValue").map_or(0, |v| v as usize)
    } else {
        0
    };
    if !obj::is_valid(node) || !reflection::is_a(obj::class_of(node), ar.seq_node_cls) {
        log_warn!("Puppet: anim node '{ANIM_NODE}' not found on the anim body");
        return false;
    }
    a.node = node;
    if let Some(root_axis) = ar.root_axis
        && root_axis.native_index == 0
        && ar.rba_discard != 0
    {
        let mut ra = Params::new(root_axis);
        if !ra.set("AxisX", ar.rba_discard)
            || !ra.set("AxisY", ar.rba_discard)
            || !ra.set("AxisZ", ar.rba_default)
            || !call::invoke(node, &mut ra)
        {
            log_warn!("Puppet: SetRootBoneAxisOption failed");
        }
    }
    if !set_gait(ar, a, IDLE, 1.0) {
        log_warn!("Puppet: clip {} not playable on the anim body", CLIPS[IDLE]);
        a.node = 0;
        return false;
    }
    log_info!(
        "Puppet: anim body ready: {LOCO_SET} in AnimSets slot {slot} of {}, node {}",
        sets.num,
        obj::full_name(node)
    );
    true
}

/// Tuning aid, in the mesh's own (component) space: while a foot is planted in the world, the
/// clip moves it backwards relative to the body at the clip's ground speed times the play rate.
/// So the planted foot's speed in component space over the rate is the clip's ground speed. The
/// pelvis's horizontal range shows whether root motion is really discarded (it should stay put;
/// a drift that snaps back each loop means the motion is on another bone). Averaged per gait,
/// logged every 2 s.
fn probe_feet(r: &Resolved, p: &mut Puppet, now: u32) {
    static NAMED: AtomicBool = AtomicBool::new(false);
    let comp = body_comp(r, p);
    let feet = [
        FOOT_NAME[0].load(Ordering::Relaxed),
        FOOT_NAME[1].load(Ordering::Relaxed),
    ];
    let pelvis_name = PELVIS_NAME.load(Ordering::Relaxed);
    let Some(bone_loc) = r.bone_loc else {
        return;
    };
    if comp == 0 || feet[0] < 0 || feet[1] < 0 || pelvis_name < 0 {
        return;
    }
    let bone_at = |name: i32| -> Option<Vec3> {
        let mut bl = Params::new(bone_loc);
        if bl.set_at(0, [name, 0]) && bl.set("Space", 1i32) && call::invoke(comp, &mut bl) {
            bl.get("ReturnValue")
        } else {
            None
        }
    };
    if let Some(bone_name) = r.bone_name
        && bone_name.native_index == 0
        && !NAMED.swap(true, Ordering::Relaxed)
    {
        let mut bn = Params::new(bone_name);
        if bn.set("BoneIndex", 0i32)
            && call::invoke(comp, &mut bn)
            && let Some(root) = bn.get::<[i32; 2]>("ReturnValue")
        {
            log_info!("Puppet: foot probe: body bone 0 is {}", names::get(root[0]));
        }
    }
    let (Some(f0), Some(f1), Some(pelvis)) =
        (bone_at(feet[0]), bone_at(feet[1]), bone_at(pelvis_name))
    else {
        return;
    };
    let f = [f0, f1];
    let a = &mut p.anim;
    let planted: usize = if f[0].z <= f[1].z { 0 } else { 1 };
    let dt = now.wrapping_sub(a.prev_ms) as f32 / 1000.0;
    if a.prev_ms != 0
        && planted as i32 == a.planted
        && dt > 0.0
        && dt < 0.1
        && a.gait > IDLE as i32
        && a.rate > 0.0
        && (f[planted].z - f[1 - planted].z).abs() > 4.0
    {
        let g = a.gait as usize;
        let d = (f[planted].x - a.foot[planted].x).hypot(f[planted].y - a.foot[planted].y);
        a.est_sum[g] += f64::from(d / dt / a.rate);
        a.est_n[g] += 1;
        if a.est_n[g] == 1 {
            a.pelvis_min = [pelvis.x, pelvis.y];
            a.pelvis_max = [pelvis.x, pelvis.y];
        }
        a.pelvis_min[0] = a.pelvis_min[0].min(pelvis.x);
        a.pelvis_max[0] = a.pelvis_max[0].max(pelvis.x);
        a.pelvis_min[1] = a.pelvis_min[1].min(pelvis.y);
        a.pelvis_max[1] = a.pelvis_max[1].max(pelvis.y);
    }
    a.foot = f;
    a.planted = planted as i32;
    if now.wrapping_sub(a.est_log_ms) >= 2000 {
        a.est_log_ms = now;
        for g in WALK..GAITS {
            if a.est_n[g] < 10 {
                continue;
            }
            log_info!(
                "Puppet: foot probe: {} clip ground speed ~{:.0} u/s ({} frames; setting {:.0}); pelvis range {:.0} x {:.0}",
                GAIT_NAMES[g],
                a.est_sum[g] / f64::from(a.est_n[g]),
                a.est_n[g],
                CLIP_SPEED[g].get(),
                a.pelvis_max[0] - a.pelvis_min[0],
                a.pelvis_max[1] - a.pelvis_min[1]
            );
            a.est_sum[g] = 0.0;
            a.est_n[g] = 0;
        }
    }
}

/// Once per frame after the puppet was (or was not) moved: measure its ground speed and pick the
/// clip and play rate that match it.
fn animate(r: &Resolved, gs: &mut Gt, now: u32) {
    let Some(ar) = &r.anim else {
        return;
    };
    if gs.current.anim.node == 0 {
        return;
    }
    if FOOT_PROBE.load(Ordering::Relaxed) {
        probe_feet(r, &mut gs.current, now);
    }
    let feet = gs.current.feet;
    let a = &mut gs.current.anim;
    if a.prev_ms != 0 && now != a.prev_ms {
        let dt = now.wrapping_sub(a.prev_ms) as f32 / 1000.0;
        let (mut vx, mut vy) = ((feet.x - a.prev.x) / dt, (feet.y - a.prev.y) / dt);
        if dt > 0.5 || vx.hypot(vy) > 3000.0 {
            // a stall or a teleport
            vx = 0.0;
            vy = 0.0;
        }
        let k = 1.0 - (-dt / 0.12).exp();
        a.vel[0] += (vx - a.vel[0]) * k;
        a.vel[1] += (vy - a.vel[1]) * k;
    }
    a.prev = feet;
    a.prev_ms = now;
    let speed = a.vel[0].hypot(a.vel[1]);
    let (walk, run, sprint) = (
        CLIP_SPEED[WALK].get(),
        CLIP_SPEED[RUN].get(),
        CLIP_SPEED[SPRINT].get(),
    );
    // Thresholds between gaits, with hysteresis so that a steady speed doesn't flicker.
    let mut gait = IDLE;
    if speed > if a.gait > IDLE as i32 { 25.0 } else { 45.0 } {
        gait = WALK;
        if speed > (walk + run) * if a.gait >= RUN as i32 { 0.47 } else { 0.53 } {
            gait = RUN;
        }
        if speed > (run + sprint) * if a.gait >= SPRINT as i32 { 0.47 } else { 0.53 } {
            gait = SPRINT;
        }
    }
    let rate = if gait == IDLE {
        1.0
    } else {
        (speed / CLIP_SPEED[gait].get().max(1.0)).clamp(0.5, 1.8)
    };
    if gait as i32 != a.gait {
        crash::set_last(c"puppet.anim");
        if !set_gait(ar, a, gait, rate) {
            log_warn!(
                "Puppet: could not switch the body to {}; animation off",
                CLIPS[gait]
            );
            a.node = 0;
        }
        publish(gs);
        return;
    }
    if (rate - a.rate).abs() > 0.01
        && obj::is_valid(a.node)
        && safe_write(field(a.node, &ar.node_rate), rate)
    {
        a.rate = rate;
    }
}

/// Spawns one mesh actor: a plain SkeletalMeshActorSpawnable, or (with `tmpl`) a copy of an
/// archetype, whose class is then the archetype's class. Our mesh replaces the archetype's.
/// `part` is set as soon as the actor exists, also when a later step fails (the caller expires
/// it).
fn spawn_part(
    r: &Resolved,
    pc: usize,
    mesh: usize,
    tmpl: usize,
    at: Vec3,
    face: Rot,
    part: &mut ActorRef,
) -> bool {
    let (cls, comp_prop) = match (&r.anim, tmpl) {
        (_, 0) => (r.cls, &r.comp),
        (Some(a), _) => (a.cls, &a.comp),
        (None, _) => return false,
    };
    if !obj::is_valid(mesh)
        || obj::name_of(obj::class_of(mesh)) != "SkeletalMesh"
        || !obj::is_valid(cls)
        || (tmpl != 0 && (!obj::is_valid(tmpl) || obj::class_of(tmpl) != cls))
    {
        return false;
    }
    let mut p = Params::new(r.spawn);
    if !p.set("SpawnClass", cls as u32)
        || !p.set("SpawnLocation", at)
        || !p.set("SpawnRotation", face)
        || !p.set("bNoCollisionFail", 1u32)
        || !p.set("FloatingSectionIndex", 0i32)
        || (tmpl != 0 && !p.set("ActorTemplate", tmpl as u32))
        || !call::invoke(pc, &mut p)
    {
        return false;
    }
    let Some(actor) = p.get::<u32>("ReturnValue").map(|v| v as usize) else {
        return false;
    };
    *part = capture(actor, cls);
    if part.ptr == 0 {
        return false;
    }
    let comp = rptr(field(actor, comp_prop));
    let mut m = Params::new(r.set_mesh);
    obj::is_valid(comp)
        && obj::outer_of(comp) == actor
        && m.set("NewMesh", mesh as u32)
        && call::invoke(comp, &mut m)
        && disable_collision(r, actor)
        && ignore_projectiles(actor, cls)
}

/// A controllerless XHuman has no initialized Kynapse bot, and any shot fired near one
/// dereferences that missing bot (PLAN.md open question 7). So the puppet is two plain mesh
/// actors (body + head), which are in no pawn list. `centre` is where a pawn's location would be
/// (the middle of its collision cylinder); the meshes go one half-height lower.
fn post_spawn(
    r: &'static Resolved,
    s: &PlayerSnapshot,
    spec: &SpawnSpec,
    net_owned: bool,
    mut centre: Vec3,
    yaw: i32,
) {
    let body = obj::find_by_path(&spec.body_mesh, Some("SkeletalMesh"));
    let head = if spec.head_mesh.is_empty() {
        0
    } else {
        obj::find_by_path(&spec.head_mesh, Some("SkeletalMesh"))
    };
    if body == 0 || (head == 0 && !spec.head_mesh.is_empty()) {
        return set_last("mesh not loaded in this map");
    }
    // The animated body's archetype and clips live in packages that come and go with the map:
    // looked up again for every spawn (here, on the sampler thread), never cached.
    let (mut tmpl, mut loco) = (0, 0);
    if r.anim.is_some() && resolve_anim_names() {
        tmpl = obj::find_by_path(ANIM_TEMPLATE, Some("XReactiveSkeletalMeshActor"));
        loco = obj::find_by_path(LOCO_SET, Some("MorphemeAnimSet"));
        if tmpl == 0 || loco == 0 {
            log_warn!(
                "Puppet: {ANIM_TEMPLATE} or {LOCO_SET} not loaded; the body will not animate"
            );
            tmpl = 0;
            loco = 0;
        }
    }
    let face = Rot {
        pitch: 0,
        yaw: yaw & 0xFFFF,
        roll: 0,
    };
    let (pc, pawn) = (s.pc, s.pawn);
    gt::post(move || {
        crash::set_last(c"puppet.spawn");
        with_gt(|gs| {
            if gs.current.serial != 0 {
                if !net_owned {
                    set_last("already spawned: Remove first");
                }
                return;
            }
            if net_owned && !FOLLOW.load(Ordering::Relaxed) {
                return;
            }
            if !obj::is_valid(pc)
                || !obj::is_valid(pawn)
                || r.pawn_cyl.offset < 0
                || r.cyl_height.offset < 0
            {
                return set_last("spawn skipped: player gone");
            }
            let mut next = Puppet::default();
            let cyl = rptr(field(pawn, &r.pawn_cyl));
            match safe_read::<f32>(field(cyl, &r.cyl_height)) {
                Some(h) if obj::is_valid(cyl) && h > 0.0 && h < 500.0 => next.height = h,
                _ => return set_last("missing player height"),
            }
            centre.z -= next.height;
            let mut animated = false;
            if tmpl != 0 {
                if spawn_part(r, pc, body, tmpl, centre, face, &mut next.body)
                    && init_anim(r, &mut next, loco)
                {
                    animated = true;
                } else {
                    log_warn!("Puppet: animated body failed; falling back to the inert body");
                    expire(r, &next);
                    next.body = ActorRef::default();
                    next.anim = Anim::default();
                }
            }
            if (!animated && !spawn_part(r, pc, body, 0, centre, face, &mut next.body))
                || (head != 0 && !spawn_part(r, pc, head, 0, centre, face, &mut next.head))
            {
                expire(r, &next);
                return set_last("mesh spawn or collision setup failed");
            }
            next.feet = centre;
            next.yaw = face.yaw;
            // A head mesh on its own would stay at the body's origin, on the floor (seen
            // 2026-12-11).
            if next.head.ptr != 0 && fit_head(r, &mut next) {
                move_puppet(r, &mut next, centre, face.yaw);
            }
            gs.serial = gs.serial.wrapping_add(1);
            next.serial = gs.serial;
            next.net = net_owned;
            gs.current = next;
            gs.walk_gen = gs.walk_gen.wrapping_add(1);
            gs.track.clear();
            publish(gs);
            set_last(&format!(
                "spawned {} #{}: {} (GObjects {}){}{}",
                if net_owned {
                    "the other player's puppet"
                } else {
                    "test puppet"
                },
                next.serial,
                obj::name_of(next.body.ptr),
                next.body.index,
                if next.head.ptr != 0 { " + head" } else { "" },
                if next.anim.node != 0 {
                    ", animated"
                } else {
                    ", not animated"
                }
            ));
        });
    });
}

fn do_spawn(r: &'static Resolved, s: &PlayerSnapshot, spec: &SpawnSpec) {
    if !s.has_pawn || s.map != HUB_MAP || s.floating_section != 0 {
        return set_last("load the CitC hub (section 0) first");
    }
    // 200 units in front of the player, facing them.
    let yaw = f64::from(s.rotation[1] & 0xFFFF) * UNITS_TO_RAD;
    let at = Vec3 {
        x: s.location[0] + (200.0 * yaw.cos()) as f32,
        y: s.location[1] + (200.0 * yaw.sin()) as f32,
        z: s.location[2],
    };
    post_spawn(r, s, spec, false, at, s.rotation[1] ^ 32768);
}

fn do_nudge(r: &'static Resolved, s: &PlayerSnapshot) {
    let pawn = s.pawn;
    gt::post(move || {
        crash::set_last(c"puppet.nudge");
        with_gt(|gs| {
            if !alive(r, &gs.current) || gs.current.net {
                return set_last("no test puppet");
            }
            let loc_off = r.loc.offset as usize;
            if obj::is_valid(pawn) {
                log_info!("Puppet: {}", spaces(r, "player", pawn, loc_off));
            }
            let body = gs.current.body.ptr;
            let mut at: Vec3 = get_via(r.get_floating, body);
            let mut rot: Rot = get_via(r.get_floating_rot, body);
            at.x += 100.0;
            rot.yaw = ((rot.yaw & 65535) + 16384) & 65535;
            if !move_puppet(r, &mut gs.current, at, rot.yaw) {
                return set_last("nudge failed");
            }
            set_last(&spaces(r, "puppet after nudge", body, loc_off));
        });
    });
}

#[derive(Clone, Copy)]
struct Walk {
    /// The puppet and the walk request this chain belongs to.
    serial: u32,
    generation: u32,
    start: Vec3,
    dir: Vec3,
    yaw: i32,
    /// Units/s.
    speed: f32,
    start_ms: u64,
    frames: i32,
}

fn tick_ms() -> u64 {
    // SAFETY: no preconditions.
    unsafe { GetTickCount64() }
}

/// One step per frame; re-posts itself until the time is up. A newer walk request, a remove or
/// a respawn changes walk_gen / the serial, and this chain then ends without touching anything:
/// only one walk ever moves the puppet.
fn walk_step(r: &'static Resolved, gs: &mut Gt, mut w: Walk) {
    if w.generation != gs.walk_gen || w.serial != gs.current.serial || !alive(r, &gs.current) {
        return;
    }
    let elapsed = tick_ms().wrapping_sub(w.start_ms);
    let along = if elapsed >= 4000 {
        0
    } else if elapsed < 2000 {
        elapsed
    } else {
        4000 - elapsed
    };
    let distance = along as f32 * w.speed / 1000.0;
    let at = Vec3 {
        x: w.start.x + w.dir.x * distance,
        y: w.start.y + w.dir.y * distance,
        z: w.start.z,
    };
    if !move_puppet(
        r,
        &mut gs.current,
        at,
        w.yaw ^ if elapsed >= 2000 { 32768 } else { 0 },
    ) {
        return set_last("walk failed");
    }
    w.frames += 1;
    if elapsed >= 4000 {
        return set_last(&format!(
            "walk #{} ended after {} frames",
            w.generation, w.frames
        ));
    }
    gt::post(move || with_gt(|gs| walk_step(r, gs, w)));
}

fn do_walk_test(r: &'static Resolved, s: &PlayerSnapshot) {
    if !s.has_pawn {
        return set_last("no pawn");
    }
    // 500 units ahead of the view, then right for 2 s and back for 2 s, facing where it goes.
    let speed = WALK_TEST_SPEED.get().clamp(10.0, 2000.0);
    let yaw = f64::from(s.rotation[1] & 65535) * UNITS_TO_RAD;
    let fwd = Vec3 {
        x: yaw.cos() as f32,
        y: yaw.sin() as f32,
        z: 0.0,
    };
    let mut start = Vec3 {
        x: s.location[0] + fwd.x * 500.0,
        y: s.location[1] + fwd.y * 500.0,
        z: s.location[2],
    };
    let right = ((s.rotation[1] & 65535) + 16384) & 65535;
    gt::post(move || {
        crash::set_last(c"puppet.walk");
        with_gt(|gs| {
            if !alive(r, &gs.current) || gs.current.net {
                return set_last("no test puppet");
            }
            start.z -= gs.current.height;
            gs.walk_gen = gs.walk_gen.wrapping_add(1); // cancels a walk that is still running
            let generation = gs.walk_gen;
            set_last(&format!("walk #{generation} running"));
            let w = Walk {
                serial: gs.current.serial,
                generation,
                start,
                dir: Vec3 {
                    x: -fwd.y,
                    y: fwd.x,
                    z: 0.0,
                },
                yaw: right,
                speed,
                start_ms: tick_ms(),
                frames: 0,
            };
            walk_step(r, gs, w);
        });
    });
}

fn do_remove(r: &'static Resolved) {
    gt::post(move || {
        crash::set_last(c"puppet.remove");
        with_gt(|gs| {
            if gs.current.serial == 0 {
                return set_last("nothing spawned");
            }
            expire(r, &gs.current);
            drop_puppet(gs, "removed puppet");
        });
    });
}

/// The other player is in the hub (section 0) and their state is fresh.
fn remote_in_hub(st: &it_net::Status, now: u32) -> bool {
    let rs = &st.remote;
    st.phase == it_net::Phase::Connected
        && st.has_remote
        && rs.has_pawn
        && rs.map == HUB_MAP
        && rs.section == 0
        && now.wrapping_sub(st.remote_recv_ms) < STALE_MS
}

/// Game thread, every frame while a net puppet exists: place it where the other player was
/// Interp::DELAY_MS ago, between the two states around that moment.
fn drive_from_net(r: &Resolved, gs: &mut Gt) {
    let st = it_net::status();
    let now = it_net::now_ms();
    let rs = &st.remote;
    let show = FOLLOW.load(Ordering::Relaxed)
        && LOCAL_HUB.load(Ordering::Relaxed)
        && remote_in_hub(&st, now);
    if !show {
        crash::set_last(c"puppet.net_remove");
        expire(r, &gs.current);
        return drop_puppet(
            gs,
            "other player's puppet removed (they or you left the hub, or the link dropped)",
        );
    }
    if st.remote_recv_ms != gs.track_recv {
        gs.track_recv = st.remote_recv_ms;
        gs.track.push(
            rs.time_ms,
            st.remote_recv_ms,
            Pose {
                loc: rs.loc,
                yaw: rs.rot[1] & 0xFFFF,
            },
        );
    }
    let Some(p) = gs.track.sample(now) else {
        return;
    };
    // While it moves, an animated body faces where it goes (it only has forward clips); when it
    // stands, where the other player looks. It turns smoothly either way.
    let cur = &gs.current;
    let mut yaw = p.yaw;
    if cur.anim.node != 0 {
        let (vx, vy) = (cur.anim.vel[0], cur.anim.vel[1]);
        let mut target = p.yaw & 0xFFFF;
        if vx.hypot(vy) > 60.0 {
            target = units(f64::from(vy.atan2(vx)));
        }
        let diff = i32::from(target.wrapping_sub(cur.yaw) as u16 as i16);
        let max_turn = 200.max(diff.abs() / 6); // per frame; 200 = 1.1 deg
        yaw = (cur.yaw + diff.clamp(-max_turn, max_turn)) & 0xFFFF;
    }
    crash::set_last(c"puppet.net_move");
    let height = gs.current.height;
    if !move_puppet(
        r,
        &mut gs.current,
        Vec3 {
            x: p.loc[0],
            y: p.loc[1],
            z: p.loc[2] - height,
        },
        yaw,
    ) {
        expire(r, &gs.current);
        drop_puppet(gs, "other player's puppet: move failed, removed");
    }
}

/// Game thread, once per frame (game_thread::set_frame_callback), not during loading screens.
fn frame() {
    let Some(r) = RESOLVED.get() else {
        return;
    };
    with_gt(|gs| {
        if gs.current.serial == 0 {
            return;
        }
        if !alive(r, &gs.current) {
            expire(r, &gs.current); // whichever part is left
            return drop_puppet(gs, "actor gone (map change or destroyed)");
        }
        // The skeleton may need a frame before its bones have a pose: retry the head for a while.
        let cur = &mut gs.current;
        if cur.head.ptr != 0 && !cur.fit.ready && cur.fit.tries < 120 {
            crash::set_last(c"puppet.fit_head");
            if fit_head(r, cur) {
                let (feet, yaw) = (cur.feet, cur.yaw);
                move_puppet(r, cur, feet, yaw);
            } else {
                cur.fit.tries += 1;
                if cur.fit.tries == 120 {
                    log_warn!("Puppet: no head socket pose on the body mesh; removing the head");
                    let head_only = Puppet {
                        head: cur.head,
                        ..Puppet::default()
                    };
                    expire(r, &head_only);
                    cur.head = ActorRef::default();
                }
            }
        }
        if gs.current.net {
            drive_from_net(r, gs);
        }
        if gs.current.serial != 0 {
            animate(r, gs, it_net::now_ms());
        }
    });
}

/// Sampler thread: spawn the other player's puppet when both players stand in the hub.
fn maybe_spawn_net_puppet(s: &PlayerSnapshot) {
    static NEXT_TRY: AtomicU64 = AtomicU64::new(0);
    let now = tick_ms();
    if !FOLLOW.load(Ordering::Relaxed)
        || !LOCAL_HUB.load(Ordering::Relaxed)
        || now < NEXT_TRY.load(Ordering::Relaxed)
        || get_status().alive
    {
        return;
    }
    let st = it_net::status();
    if !remote_in_hub(&st, it_net::now_ms()) {
        return;
    }
    NEXT_TRY.store(now + 1000, Ordering::Relaxed);
    let Some(r) = resolve() else {
        NEXT_TRY.store(now + 5000, Ordering::Relaxed); // resolve scans every object: don't retry at 20 Hz
        return;
    };
    let rs = &st.remote;
    post_spawn(
        r,
        s,
        &SpawnSpec::default(),
        true,
        Vec3 {
            x: rs.loc[0],
            y: rs.loc[1],
            z: rs.loc[2],
        },
        rs.rot[1],
    );
}

fn request(req: Req, spec: Option<&SpawnSpec>) {
    let mut sh = shared();
    sh.req = req;
    if let Some(spec) = spec {
        sh.req_spec = spec.clone();
    }
}

/// ~200 units in front of the player, facing them.
pub fn request_spawn(spec: &SpawnSpec) {
    request(Req::Spawn, Some(spec));
}

/// Floating location +100 X, yaw +90 deg; logs all coordinate spaces.
pub fn request_nudge() {
    request(Req::Nudge, None);
}

pub fn request_remove() {
    request(Req::Remove, None);
}

/// Moves the test puppet to the right for 2 s and back for 2 s at walk_test_speed(), facing
/// where it goes. A new request cancels the one still running.
pub fn request_walk_test() {
    request(Req::Walk, None);
}

/// Tuning: the ground speed at which a clip's feet don't slide at play rate 1. gait 1 = walk,
/// 2 = run, 3 = sprint.
pub fn clip_speed(gait: i32) -> f32 {
    if gait > 0 && gait < GAITS as i32 {
        CLIP_SPEED[gait as usize].get()
    } else {
        0.0
    }
}

pub fn set_clip_speed(gait: i32, units_per_s: f32) {
    if gait > 0 && gait < GAITS as i32 {
        CLIP_SPEED[gait as usize].set(units_per_s.clamp(20.0, 3000.0));
    }
}

pub fn walk_test_speed() -> f32 {
    WALK_TEST_SPEED.get()
}

pub fn set_walk_test_speed(units_per_s: f32) {
    WALK_TEST_SPEED.set(units_per_s.clamp(10.0, 2000.0));
}

/// Logs each clip's measured ground speed (from the planted foot) every 2 s while it moves.
pub fn foot_probe() -> bool {
    FOOT_PROBE.load(Ordering::Relaxed)
}

pub fn set_foot_probe(on: bool) {
    FOOT_PROBE.store(on, Ordering::Relaxed);
}

/// Show the other player as a puppet while connected (default on; the overlay saves it).
pub fn follow_net() -> bool {
    FOLLOW.load(Ordering::Relaxed)
}

pub fn set_follow_net(on: bool) {
    FOLLOW.store(on, Ordering::Relaxed);
}

/// Sampler thread.
pub fn tick(s: &PlayerSnapshot) {
    static LOADED: AtomicBool = AtomicBool::new(false);
    if !LOADED.swap(true, Ordering::Relaxed) {
        FOLLOW.store(
            ini::get_int("Puppet", "ShowOtherPlayer", 1) != 0,
            Ordering::Relaxed,
        );
    }
    LOCAL_HUB.store(
        s.has_pawn && s.map == HUB_MAP && s.floating_section == 0,
        Ordering::Relaxed,
    );
    let (req, spec) = {
        let mut sh = shared();
        let req = std::mem::replace(&mut sh.req, Req::None);
        (req, sh.req_spec.clone())
    };
    if req != Req::None
        && let Some(r) = resolve()
    {
        match req {
            Req::Spawn => do_spawn(r, s, &spec),
            Req::Nudge => do_nudge(r, s),
            Req::Remove => do_remove(r),
            Req::Walk => do_walk_test(r, s),
            Req::None => {}
        }
    }
    maybe_spawn_net_puppet(s);
}

pub fn get_status() -> Status {
    shared().status.clone()
}
