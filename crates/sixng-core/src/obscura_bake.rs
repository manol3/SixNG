//! OBSCURA patch C: `sixng outfit --bake-rigs` (OBSCURA-PATCHES.md, BAKE.md).
//!
//! The game moves a ped's helper joints (`BM_`, `MH_`, `RB_`, `SEC_`, the
//! garments' `GM_` and the rest) every frame with the `RIG0` programs of its
//! rig sets. The normal export runs those programs once, at the rest pose,
//! and its clips move only the joints the clip keys. The bake runs them on
//! every clip frame and writes the result as clip channels:
//!
//! 1. Start from clean native locals (the shared skeleton's bind-relative
//!    locals and the garments' stored locals), set every joint the clip keys.
//! 2. The body chain on the shared skeleton: the rest body rigs SixNG runs
//!    (`LOD0_Body_Shapes`, mouth, teeth), then the run-time (`deformation`,
//!    `deformation[1]`, `deformation[2]`) entries of the body rig sets in
//!    group and priority order, `canonical@legacy` included.
//! 3. Each part's chain on its copy: the rest garment chain SixNG runs, then
//!    the part's run-time entries in group and priority order, with every
//!    `GarmentSurface` rig run again after the body pose rigs.
//! 4. Model transforms with the game's per-axis scale rule
//!    (`bodyshape::compose`), per part, merged into the exported skeleton.
//!
//! The rig: every baked non-`SKEL_` joint hangs from its nearest `SKEL_`
//! ancestor and gets full local channels (translation, rotation, scale), so
//! no joint has a scaled parent and Blender, glTF and Unreal skin alike. The
//! inverse binds and the rest node transforms are the normal export's.
//! `SKEL_` channels are the clip's, untouched.
//!
//! Fails loudly: unknown block types (other than the listed collision and
//! look-at blocks, which skip their rig with a warning), unknown input
//! kinds, missing bone inputs, rig dictionaries it cannot read, and parts
//! that write the same merged joint differently.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::marker::PhantomData;
use std::path::Path;

use crate::bodyshape::{self as bs, FullRig, FullRigError, IoEntry, Trs};
use crate::drawable::{affine_inverse, Bone};
use crate::gltf::{AnimChannel, AnimPath, Joint, NodeGroup};
use crate::meta7a::joaat;

// ---------------------------------------------------------------------------
// Switches and the capture from `export::ped_skin`
// ---------------------------------------------------------------------------

/// The switches of patch C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BakeSwitches {
    /// `--bake-rigs`.
    pub bake: bool,
    /// Run the `canonical@legacy` rigs (`--bake-no-legacy` turns them off,
    /// for the comparison of the plan's stop point 3).
    pub legacy: bool,
}

impl Default for BakeSwitches {
    fn default() -> Self {
        BakeSwitches { bake: false, legacy: true }
    }
}

thread_local! {
    static SWITCHES: Cell<BakeSwitches> = const { Cell::new(BakeSwitches { bake: false, legacy: true }) };
    static CAPTURES: RefCell<Vec<PartCapture>> = const { RefCell::new(Vec::new()) };
}

/// Scope of [`enter`]; restores the previous switches and clears the
/// capture on drop. Not `Send`, like patch A's guard.
#[must_use = "the switches are reset when the guard drops"]
pub struct BakeGuard {
    prev: BakeSwitches,
    _not_send: PhantomData<*const ()>,
}

impl Drop for BakeGuard {
    fn drop(&mut self) {
        SWITCHES.with(|c| c.set(self.prev));
        CAPTURES.with(|c| c.borrow_mut().clear());
        VARIANT.with(|c| *c.borrow_mut() = None);
    }
}

/// Set the patch C switches for outfit exports started on this thread.
pub fn enter(sw: BakeSwitches) -> BakeGuard {
    let prev = SWITCHES.with(|c| c.replace(sw));
    CAPTURES.with(|c| c.borrow_mut().clear());
    BakeGuard { prev, _not_send: PhantomData }
}

pub(crate) fn current() -> BakeSwitches {
    SWITCHES.with(|c| c.get())
}

thread_local! {
    static VARIANT: RefCell<Option<Variant>> = const { RefCell::new(None) };
}

/// [`enter`] with a bake variant (`--bake-variant`, default `broad`).
pub fn enter_with(sw: BakeSwitches, variant: Variant) -> BakeGuard {
    VARIANT.with(|c| *c.borrow_mut() = Some(variant));
    enter(sw)
}

fn current_variant() -> Variant {
    VARIANT.with(|c| c.borrow().clone()).unwrap_or_else(Variant::broad)
}

/// What `export::ped_skin` knew about one ped part.
#[derive(Clone, Debug)]
pub(crate) struct PartCapture {
    pub name: String,
    pub ped: Vec<Bone>,
    pub own: Vec<Bone>,
    pub child: bool,
    pub inputs: HashMap<u32, f32>,
    /// Body rigs run on the shared skeleton at rest: (dictionary, path).
    pub rest_body: Vec<(String, String)>,
    /// The garment chain run at rest, in order.
    pub rest_garment: Vec<String>,
    pub upper_src: Option<String>,
    pub lower_src: Option<String>,
}

/// Record a part (only while `--bake-rigs` is on).
pub(crate) fn capture(c: PartCapture) {
    if current().bake {
        CAPTURES.with(|v| v.borrow_mut().push(c));
    }
}

pub(crate) fn take_captures() -> Vec<PartCapture> {
    CAPTURES.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// The rig-set groups the bake runs every frame (ties in priority break in
/// this order). Others (`pose.*`, `deformation.cloth.*`,
/// `deformation.secmotion.bound`) are reported and not run.
pub const RUN_GROUPS: [&str; 4] = ["identity", "deformation", "deformation[1]", "deformation[2]"];

/// A rig for a lower detail level: `LOD1_` to `LOD3_` before the name, or
/// `_LOD1_` to `_LOD3_` inside it. `LOD3Core`, `LOD2TwistAdd` and the like
/// (no underscore) build up to LOD0 and stay.
pub fn lod_variant(path: &str) -> bool {
    let s = short(path);
    ["LOD1_", "LOD2_", "LOD3_"].iter().any(|p| s.starts_with(p)) || ["_LOD1_", "_LOD2_", "_LOD3_"].iter().any(|p| s.contains(p))
}
/// Block types whose rigs are skipped with a warning (arm and chest
/// collision, look-at, handcuffs): their meaning is not decoded.
pub const SKIPPED_BLOCKS: [u8; 2] = [0x44, 0x47];

/// What a run-time rig does, read from its name (the stages of the staged
/// comparison in BAKE.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    BodyShape,
    BodyPose,
    Surface,
    GarmentPose,
    GarmentShape,
    Contextual,
    Accessory,
    Heels,
    Cull,
    Other,
}

impl Stage {
    pub const ALL: [Stage; 10] = [Stage::BodyShape, Stage::BodyPose, Stage::Surface, Stage::GarmentPose, Stage::GarmentShape, Stage::Contextual, Stage::Accessory, Stage::Heels, Stage::Cull, Stage::Other];
    pub fn name(self) -> &'static str {
        match self {
            Stage::BodyShape => "body_shape",
            Stage::BodyPose => "body_pose",
            Stage::Surface => "surface",
            Stage::GarmentPose => "garment_pose",
            Stage::GarmentShape => "garment_shape",
            Stage::Contextual => "contextual",
            Stage::Accessory => "accessory",
            Stage::Heels => "heels",
            Stage::Cull => "cull",
            Stage::Other => "other",
        }
    }
}

/// The stage of a rig from its path.
pub fn stage_of(path: &str) -> Stage {
    let s = short(path);
    if s.contains("Contextual") {
        return Stage::Contextual;
    }
    if s.contains("Heels") {
        return Stage::Heels;
    }
    // layer-2 surface copies (`RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_*`)
    if s.contains("Garment_BaseDeformation") && (s.contains("Upper02") || s.contains("Lower02")) {
        return Stage::Surface;
    }
    if s.contains("GarmentSurface") || s.contains("BandanaSurface") {
        return Stage::Surface;
    }
    if s.contains("Cull") || s.contains("Surfel") {
        return Stage::Cull;
    }
    if path.contains("/accessory/") {
        return Stage::Accessory;
    }
    if s.contains("Garment_PoseDeformation") {
        return Stage::GarmentPose;
    }
    if s.contains("Garment_Shapes") || s.contains("Garment_BaseDeformation") {
        return Stage::GarmentShape;
    }
    if s.contains("Body_Shapes") || s.starts_with("Mouth_Shapes") || s.starts_with("Teeth_Shapes") {
        return Stage::BodyShape;
    }
    if path.contains("/body/") || s.contains("Deformation") {
        return Stage::BodyPose;
    }
    Stage::Other
}

/// A bake variant (`--bake-variant`): where each frame starts and which
/// stages run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant {
    pub name: String,
    /// Rest-relative: write SixNG's fitted rest plus the difference between
    /// each frame's result and the default pose's (Fable's partial bake),
    /// instead of the result itself.
    pub rest_start: bool,
    pub stages: BTreeSet<Stage>,
    /// Ties in priority run in reverse listing order.
    pub reverse_ties: bool,
    /// Round 2 lead 1 (`+carry`): virtual names and rig-written floats carry
    /// from frame to frame, and time and frame-time inputs are fed.
    pub carry_state: bool,
    /// Lead 2: the clip's body-control tracks feed the rigs (1 `+tracks`,
    /// added to the look's values; 2 `+tracksset`, replacing them).
    pub body_tracks: u8,
    /// Lead 3 (`+garmentinputs`): each part's asset rig-preset floats feed the rigs.
    pub garment_inputs: bool,
    /// Lead 4: 0 one copy of each heel program (default), 1 `+heelsboth`
    /// (the full and the reduced-detail copy), 2 `+shoeheel` (one copy, and
    /// no bare-foot heel program when a shoe carries one).
    pub heels: u8,
}

impl Variant {
    pub fn broad() -> Variant {
        Variant { name: "broad".into(), rest_start: false, stages: Stage::ALL.into_iter().collect(), reverse_ties: false, carry_state: false, body_tracks: 0, garment_inputs: false, heels: 0 }
    }
}

/// Parse a variant: `broad`, `surface-pose` (body shape, body pose, surface
/// and garment pose rigs on clean locals), `surface-rest` (the same, written
/// as differences on the fitted rest), `surface-only-rest` (no garment pose
/// rigs), each optionally
/// followed by `+shapes`, `+context`, `+accessory`, `+heels`, `+cull`,
/// `+other` (add that stage) or `+ties` (reverse ties).
pub fn parse_variant(spec: &str) -> Result<Variant, String> {
    let mut it = spec.trim().split('+');
    let base = it.next().unwrap_or("");
    let (rest_start, mut stages): (bool, BTreeSet<Stage>) = match base {
        "broad" => (false, Stage::ALL.into_iter().collect()),
        "broad-rest" => (true, Stage::ALL.into_iter().collect()),
        "surface-rest" => (true, [Stage::BodyShape, Stage::BodyPose, Stage::Surface, Stage::GarmentPose].into_iter().collect()),
        "surface-only-rest" => (true, [Stage::BodyShape, Stage::BodyPose, Stage::Surface].into_iter().collect()),
        "surface-pose" => (false, [Stage::BodyShape, Stage::BodyPose, Stage::Surface, Stage::GarmentPose].into_iter().collect()),
        other => return Err(format!("--bake-variant: unknown base `{other}` (broad, broad-rest, surface-rest, surface-only-rest, surface-pose)")),
    };
    let mut reverse_ties = false;
    let (mut carry_state, mut body_tracks, mut garment_inputs, mut heels) = (false, 0u8, false, 0u8);
    for m in it {
        match m {
            "shapes" => {
                stages.insert(Stage::GarmentShape);
            }
            "context" => {
                stages.insert(Stage::Contextual);
            }
            "accessory" => {
                stages.insert(Stage::Accessory);
            }
            "heels" => {
                stages.insert(Stage::Heels);
            }
            "cull" => {
                stages.insert(Stage::Cull);
            }
            "other" => {
                stages.insert(Stage::Other);
            }
            "ties" => reverse_ties = true,
            "carry" => carry_state = true,
            "tracks" => body_tracks = 1,
            "tracksset" => body_tracks = 2,
            "garmentinputs" => garment_inputs = true,
            "heelsboth" => heels = 1,
            "shoeheel" => heels = 2,
            other => return Err(format!("--bake-variant: unknown addition `+{other}`")),
        }
    }
    Ok(Variant { name: spec.trim().to_string(), rest_start, stages, reverse_ties, carry_state, body_tracks, garment_inputs, heels })
}

#[derive(Clone)]
struct Prog {
    dict: String,
    path: String,
    group: String,
    priority: i32,
    rig: &'static FullRig,
    /// Every name the rig reads (any channel).
    reads: HashSet<u32>,
}

fn short(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

struct Shared {
    names: Vec<String>,
    hashes: Vec<u32>,
    by_hash: HashMap<u32, usize>,
    binds: Vec<[f32; 16]>,
    clean: Vec<Trs>,
    parent: Vec<Option<usize>>,
    attached: HashMap<usize, Trs>,
}

struct PartPlan {
    name: String,
    /// Index of the part's node group.
    group: usize,
    own: Vec<Bone>,
    own_hashes: Vec<u32>,
    /// Own joint name -> its index in `own`.
    own_k: HashMap<u32, usize>,
    /// The worn layer sources this part's rigs may read from (outfit layer data).
    layer_src: Vec<String>,
    /// SixNG's rest garment chain (for the rest start).
    rest_chain: Vec<Prog>,
    deform: Vec<Prog>,
    /// Part joint (shared, then own) -> exported joint.
    map: Vec<u16>,
}

/// Where a name lives for one rig.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Slot {
    Shared(usize),
    Own(usize, usize),
    Virt(Option<usize>, u32),
}

/// One step of the schedule: `None` runs `body_deform[i]`, `Some(p)` runs
/// `parts[p].deform[i]`.
type Step = (Option<usize>, usize);

/// Everything the bake needs for one export.
pub(crate) struct BakePlan {
    shared: Shared,
    inputs: HashMap<u32, f32>,
    rest_body: Vec<Prog>,
    /// The look's inputs without lead 3's floats (SixNG's rest uses these).
    rest_inputs: HashMap<u32, f32>,
    /// Float names a scheduled rig reads.
    float_reads: HashSet<u32>,
    /// Lead 1: names of time and frame-time inputs the scheduled rigs read.
    time_inputs: Vec<(u32, &'static str)>,
    body_deform: Vec<Prog>,
    /// The part whose rig set listed each shared-stage rig.
    body_home: Vec<Option<usize>>,
    parts: Vec<PartPlan>,
    /// Per part: names it reads from another part (the named layer source,
    /// or the only part that has the joint) -> (part, own index).
    routes: Vec<HashMap<u32, (usize, usize)>>,
    /// The same for the shared stage (only parts that are the only owner).
    routes_shared: HashMap<u32, (usize, usize)>,
    schedule: Vec<Step>,
    variant: Variant,
    /// Rest-relative variants: SixNG's fitted rest and the schedule's
    /// result at the default pose.
    rest: Option<Live>,
    rest_default: Option<Live>,
    /// Exported joints left out of the bake (attached accessories, own
    /// joints no rig moves).
    excluded: Vec<bool>,
    /// Exported joint -> its new parent (nearest kept ancestor) when baked.
    bake_parent: Vec<Option<usize>>,
    /// Exported joint -> part of the kept all-`SKEL_` skeleton.
    kept: Vec<bool>,
    /// Shared joints and own joints at the hip and abdomen (traced).
    watch_shared: Vec<bool>,
    watch_own: Vec<Vec<bool>>,
    pub report: serde_json::Value,
    pub warnings: Vec<String>,
}

fn is_skel(name: &str) -> bool {
    name.starts_with("SKEL_")
}

/// Hip and abdomen helpers, traced per program.
fn watched(name: &str) -> bool {
    ["Pelvis", "Hip", "Spine0", "Spine1", "Waist", "Abdomen", "Belly", "Butt"].iter().any(|p| name.contains(p))
}

/// Joints whose name and every ancestor's name start with `SKEL_`.
fn kept_skeleton(joints: &[Joint]) -> Vec<bool> {
    let mut kept: Vec<Option<bool>> = vec![None; joints.len()];
    fn walk(j: usize, joints: &[Joint], kept: &mut Vec<Option<bool>>, depth: usize) -> bool {
        if let Some(k) = kept[j] {
            return k;
        }
        let k = is_skel(&joints[j].name)
            && match joints[j].parent.filter(|&p| p < joints.len() && p != j) {
                Some(p) if depth < joints.len() => walk(p, joints, kept, depth + 1),
                Some(_) => false,
                None => true,
            };
        kept[j] = Some(k);
        k
    }
    (0..joints.len()).map(|j| walk(j, joints, &mut kept, 0)).collect()
}

/// Load a rig for a chain: `Ok(Some)`, `Ok(None)` when it is skipped
/// explicitly (pushed to `skipped`), `Err` when the export must stop.
fn load(game: &Path, dict: &str, path: &str, group: &str, priority: i32, skipped: &mut Vec<serde_json::Value>) -> Result<Option<Prog>, String> {
    match bs::get_full_rig(game, dict, path) {
        Ok(rig) => Ok(Some(Prog { dict: dict.into(), path: path.into(), group: group.into(), priority, rig, reads: rig.inputs.iter().map(|e| e.hash).collect() })),
        Err(e) => {
            let reason = skip_or_fail(e).map_err(|e| format!("{path} ({dict}): {e}"))?;
            skipped.push(serde_json::json!({"rig": path, "dictionary": dict, "group": group, "priority": priority, "reason": reason}));
            Ok(None)
        }
    }
}

/// A rig the bake cannot parse: `Ok(reason)` when it is skipped explicitly
/// (only block types in `SKIPPED_BLOCKS`), `Err` when the export must stop.
fn skip_or_fail(e: FullRigError) -> Result<String, String> {
    match e {
        FullRigError::Unsupported(t) if !t.is_empty() && t.iter().all(|x| SKIPPED_BLOCKS.contains(x)) => Ok(FullRigError::Unsupported(t).to_string()),
        e => Err(e.to_string()),
    }
}

fn dict_of_rest_path(p: &str) -> &'static str {
    if p.starts_with("anim/rig/canonical/") {
        "canonical@source"
    } else {
        "generated@source"
    }
}

/// Route reads of names a part does not have: the named layer source's
/// joint, else the only part that has it; several owners and no layer
/// source: no route (the read fails loudly).
fn build_routes(parts: &[PartPlan]) -> (Vec<HashMap<u32, (usize, usize)>>, HashMap<u32, (usize, usize)>) {
    let mut owners: HashMap<u32, Vec<(usize, usize)>> = HashMap::new();
    for (pi, p) in parts.iter().enumerate() {
        for (k, &h) in p.own_hashes.iter().enumerate() {
            owners.entry(h).or_default().push((pi, k));
        }
    }
    let mut routes = vec![HashMap::new(); parts.len()];
    for (pi, p) in parts.iter().enumerate() {
        for (&h, list) in &owners {
            if p.own_k.contains_key(&h) {
                continue;
            }
            let others: Vec<(usize, usize)> = list.iter().copied().filter(|&(q, _)| q != pi).collect();
            let by_layer = others.iter().copied().find(|&(q, _)| p.layer_src.iter().any(|s| s.eq_ignore_ascii_case(&parts[q].name)));
            if let Some(r) = by_layer.or_else(|| (others.len() == 1).then(|| others[0])) {
                routes[pi].insert(h, r);
            }
        }
    }
    let shared = owners.iter().filter(|(_, l)| l.len() == 1).map(|(&h, l)| (h, l[0])).collect();
    (routes, shared)
}

impl BakePlan {
    /// Where `owner`'s rig reads `h` (the one lookup the planner and the
    /// evaluator share): a shared joint, the owner's own joint, the owner's
    /// private instance of a name it wrote earlier, a routed joint of
    /// another part (the named layer source, or the only owner), then (for
    /// a part) a virtual name of the shared stage.
    fn read_slot(&self, owner: Option<usize>, h: u32, virt_has: &dyn Fn(Option<usize>, u32) -> bool) -> Option<Slot> {
        self.read_slot_from(owner, None, h, virt_has)
    }

    /// `read_slot` for a step: a shared-stage rig keeps the part whose rig
    /// set listed it (`home`) for its own and routed joints.
    fn read_slot_from(&self, owner: Option<usize>, home: Option<usize>, h: u32, virt_has: &dyn Fn(Option<usize>, u32) -> bool) -> Option<Slot> {
        if let Some(&i) = self.shared.by_hash.get(&h) {
            return Some(Slot::Shared(i));
        }
        let part = owner.or(home);
        if let Some(pi) = part {
            if let Some(&k) = self.parts[pi].own_k.get(&h) {
                return Some(Slot::Own(pi, k));
            }
        }
        if virt_has(owner, h) {
            return Some(Slot::Virt(owner, h));
        }
        let route = match part {
            Some(pi) => self.routes[pi].get(&h),
            None => self.routes_shared.get(&h),
        };
        if let Some(&(q, k)) = route {
            return Some(Slot::Own(q, k));
        }
        if owner.is_some() && virt_has(None, h) {
            return Some(Slot::Virt(None, h));
        }
        None
    }

    /// Where `owner`'s rig writes `h` (the one rule for outputs): a shared
    /// joint, the owner's own joint, else a private instance in the
    /// writer's scope for a kind-3 output and nothing (dropped) for other
    /// kinds. A name another part owns gets a private instance too, so that
    /// part's value is never lost (SixNG's per-part copies at rest: the
    /// generic surface rig of the eyes writes every `GM_` name).
    fn write_slot(&self, owner: Option<usize>, h: u32, kind: u8, _rig: &str) -> Result<Option<Slot>, String> {
        if let Some(&i) = self.shared.by_hash.get(&h) {
            return Ok(Some(Slot::Shared(i)));
        }
        if let Some(pi) = owner {
            if let Some(&k) = self.parts[pi].own_k.get(&h) {
                return Ok(Some(Slot::Own(pi, k)));
            }
        }
        Ok((kind == 3).then_some(Slot::Virt(owner, h)))
    }

    fn home(&self, (owner, i): Step) -> Option<usize> {
        if owner.is_none() {
            self.body_home.get(i).copied().flatten()
        } else {
            None
        }
    }

    /// A rig reading a name before it writes it, when nothing else provides
    /// it: the name starts at identity (as SixNG reads it at rest).
    fn self_initialised(p: &Prog, h: u32) -> bool {
        p.rig.outputs.iter().any(|o| o.hash == h && o.kind == 3 && o.t <= 2)
    }

    fn prog(&self, (owner, i): Step) -> &Prog {
        match owner {
            None => &self.body_deform[i],
            Some(pi) => &self.parts[pi].deform[i],
        }
    }

    fn slot_name(&self, s: Slot) -> String {
        match s {
            Slot::Shared(i) => self.shared.names[i].clone(),
            Slot::Own(p, k) => format!("{} ({})", self.parts[p].own[k].name, self.parts[p].name),
            Slot::Virt(_, h) => format!("{h:08x}"),
        }
    }

    fn slot_watched(&self, s: Slot) -> bool {
        match s {
            Slot::Shared(i) => self.watch_shared[i],
            Slot::Own(p, k) => self.watch_own[p][k],
            Slot::Virt(..) => false,
        }
    }
}

/// Build the plan from the captured parts and the merged skeleton. Own
/// joints that two parts merged into one exported joint are split first
/// (one exported joint per part, the second part's influences remapped), so
/// each part's rigs drive their own instance.
pub(crate) fn plan(game: &Path, groups: &mut [NodeGroup], maps: &[Vec<u16>], joints: &mut Vec<Joint>, attached_roots: &[String], sw: BakeSwitches) -> Result<BakePlan, String> {
    let variant = current_variant();
    let mut caps = take_captures();
    if caps.is_empty() {
        return Err("--bake-rigs: no ped part with the shared skeleton in this outfit".into());
    }
    if caps.iter().any(|c| c.child) {
        return Err("--bake-rigs: kid and infant bodies have no body rig; not baked".into());
    }
    let first_inputs = caps[0].inputs.clone();
    let bones: Vec<Bone> = caps[0].ped.clone();
    if caps.iter().any(|c| c.ped.len() != bones.len() || c.ped.iter().zip(&bones).any(|(b, n)| b.name != n.name)) {
        return Err("--bake-rigs: the parts name different shared skeletons".into());
    }
    if caps.iter().any(|c| c.inputs != first_inputs) {
        return Err("--bake-rigs: the parts carry different body-shape inputs".into());
    }
    // the shared skeleton: clean locals from the binds, as `pose_chain`
    let binds: Vec<[f32; 16]> = bones.iter().map(|b| b.bind_matrix).collect::<Option<_>>().ok_or("--bake-rigs: a shared bone has no bind matrix")?;
    let hashes: Vec<u32> = bones.iter().map(|b| joaat(&b.name)).collect();
    let by_hash: HashMap<u32, usize> = hashes.iter().enumerate().map(|(i, &h)| (h, i)).collect();
    let clean: Vec<Trs> = bones
        .iter()
        .enumerate()
        .map(|(i, b)| bs::to_trs(&match b.parent {
            Some(p) => bs::mul(&affine_inverse(&binds[p as usize]), &binds[i]),
            None => binds[i],
        }))
        .collect();
    let mut parent: Vec<Option<usize>> = bones.iter().map(|b| b.parent.map(|p| p as usize)).collect();
    let mut attached = HashMap::new();
    if let Some(&h) = by_hash.get(&joaat("BM_Head")) {
        for i in ["FB_Earring_L_Root", "FB_Earring_R_Root"].iter().filter_map(|n| by_hash.get(&joaat(n)).copied()) {
            if h < i && parent[i] == bones[h].parent.map(|p| p as usize) {
                parent[i] = Some(h);
                attached.insert(i, bs::to_trs(&bs::mul(&affine_inverse(&binds[h]), &binds[i])));
            }
        }
    }
    let n = bones.len();
    let shared = Shared { names: bones.iter().map(|b| b.name.clone()).collect(), hashes, by_hash, binds, clean, parent, attached };
    let table = bs::rig_sets(game)?;
    let assets = bs::asset_rigsets(game)?;
    let mut skipped = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut not_run: BTreeMap<String, usize> = BTreeMap::new();
    let mut legacy_off: Vec<String> = Vec::new();
    // Every rig a part's rig sets list in `identity` and the run-time groups,
    // in one priority order (ties: group, then listing order, reversed by
    // `+ties`). Per-LOD variants are left out. A rig that writes joints of
    // the shared skeleton and none of its part's own runs once, on the
    // shared skeleton. The variant keeps only its stages.
    // rows: (priority, group index, listing order, path, dictionary, group, owner part or None)
    let mut rows: Vec<(i32, usize, usize, String, String, String, Option<usize>)> = Vec::new();
    let mut lod_variants: BTreeSet<String> = BTreeSet::new();
    let mut parts: Vec<PartPlan> = Vec::new();
    let mut part_sets: Vec<Vec<u32>> = Vec::new();
    let mut part_reports = Vec::new();
    let mut used = vec![false; groups.len()];
    let mut listed: HashSet<String> = HashSet::new();
    let mut rest_body_paths: Vec<(String, String)> = Vec::new();
    for c in caps.drain(..) {
        let Some(gi) = groups.iter().enumerate().position(|(i, g)| !used[i] && g.name == c.name) else {
            errors.push(format!("captured part {} is not among the exported parts", c.name));
            continue;
        };
        used[gi] = true;
        if rest_body_paths.is_empty() {
            rest_body_paths = c.rest_body.clone();
        }
        let map = maps.get(gi).cloned().unwrap_or_default();
        if map.is_empty() {
            part_reports.push(serde_json::json!({"part": c.name, "note": "not skinned; not baked"}));
            continue;
        }
        if map.len() != c.ped.len() + c.own.len() {
            errors.push(format!("{}: {} skin joints, the capture has {}", c.name, map.len(), c.ped.len() + c.own.len()));
            continue;
        }
        // the part's rig sets, or the worn layer-1 garment's (badges, ties)
        let mut hashes = bs::garment_rig_hashes(assets, &c.name);
        let mut inherited = None;
        if hashes.is_empty() {
            let src = if c.own.iter().any(|b| b.name.starts_with("GM_U01_")) {
                c.upper_src.clone()
            } else if c.own.iter().any(|b| b.name.starts_with("GM_L01_")) {
                c.lower_src.clone()
            } else {
                None
            };
            if let Some(s) = src.filter(|s| !s.eq_ignore_ascii_case(&c.name)) {
                hashes = bs::garment_rig_hashes(assets, &s);
                inherited = Some(s);
            }
        }
        let pi = parts.len();
        let mut missing_sets = 0;
        let mut mine: HashSet<String> = HashSet::new();
        for &h in &hashes {
            let Some(entries) = table.get(&h) else {
                missing_sets += 1;
                continue;
            };
            for e in entries {
                let Some(gix) = RUN_GROUPS.iter().position(|g| *g == e.group) else {
                    *not_run.entry(e.group.clone()).or_default() += 1;
                    continue;
                };
                if inherited.is_some() && e.rig.contains("Cull") {
                    continue;
                }
                if lod_variant(&e.rig) && !(variant.heels == 1 && short(&e.rig).contains("Heels")) {
                    lod_variants.insert(short(&e.rig).to_string());
                    continue;
                }
                if e.dictionary == "canonical@legacy" && !sw.legacy {
                    legacy_off.push(e.rig.clone());
                    continue;
                }
                mine.insert(e.rig.clone());
                listed.insert(e.rig.clone());
                rows.push((e.priority, gix, rows.len(), e.rig.clone(), e.dictionary.clone(), e.group.clone(), Some(pi)));
            }
        }
        // rigs SixNG runs at rest that the part's rig sets do not list (the
        // generic surface rig of a part with no rig set, a prepended
        // waistband surface): with the garment surfaces, before the shapes
        let mut rest_extra = Vec::new();
        for p in &c.rest_garment {
            if !mine.contains(p) {
                rest_extra.push(short(p).to_string());
                rows.push((if p.contains("Surface") { 1999 } else { 2499 }, 0, rows.len(), p.clone(), dict_of_rest_path(p).into(), "identity (SixNG rest)".into(), Some(pi)));
            }
        }
        let mut rest_chain = Vec::new();
        for p in &c.rest_garment {
            match load(game, dict_of_rest_path(p), p, "identity (SixNG rest)", 0, &mut skipped) {
                Ok(Some(x)) => rest_chain.push(x),
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }
        part_reports.push(serde_json::json!({"part": c.name, "rig_sets": hashes.len(), "rig_sets_missing": missing_sets, "inherited_from": inherited, "sixng_rest_rigs_not_in_rig_sets": rest_extra}));
        let own_hashes: Vec<u32> = c.own.iter().map(|b| joaat(&b.name)).collect();
        let own_k = own_hashes.iter().enumerate().map(|(k, &h)| (h, k)).collect();
        let layer_src = [c.upper_src.clone(), c.lower_src.clone()].into_iter().flatten().collect();
        part_sets.push(hashes);
        parts.push(PartPlan { name: c.name, group: gi, own: c.own, own_hashes, own_k, layer_src, rest_chain, deform: Vec::new(), map });
    }
    // split own joints that several parts merged into one exported joint
    let mut users: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    for (pi, p) in parts.iter().enumerate() {
        for k in 0..p.own.len() {
            users.entry(p.map[n + k] as usize).or_default().push((pi, k));
        }
    }
    let mut split_report = Vec::new();
    for (m, list) in users {
        let mut seen_parts: Vec<usize> = Vec::new();
        for (pi, k) in list {
            if seen_parts.is_empty() || seen_parts.contains(&pi) {
                seen_parts.push(pi);
                continue;
            }
            seen_parts.push(pi);
            let new = joints.len();
            if new >= u16::MAX as usize {
                return Err("--bake-rigs: too many joints after splitting shared own joints".into());
            }
            let src = &joints[m];
            let name = format!("{}.bake{}", src.name, parts[pi].group);
            joints.push(Joint { name: name.clone(), parent: src.parent, bind: src.bind, pose: src.pose });
            parts[pi].map[n + k] = new as u16;
            let g = &mut groups[parts[pi].group];
            for pr in &mut g.prims {
                for js in [pr.joints.as_mut(), pr.joints1.as_mut()].into_iter().flatten() {
                    for j in js.iter_mut().flatten() {
                        if *j as usize == m {
                            *j = new as u16;
                        }
                    }
                }
            }
            split_report.push(name);
        }
    }
    // the body rigs SixNG runs at rest, when no rig set lists them
    let mut body_extra = Vec::new();
    let mut rest_body = Vec::new();
    for (d, p) in &rest_body_paths {
        match load(game, d, p, "identity (SixNG rest)", 0, &mut skipped) {
            Ok(Some(x)) => rest_body.push(x),
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
        if !listed.contains(p) {
            body_extra.push(short(p).to_string());
            rows.push((if p.contains("Body_Shapes") { 1500 } else { 0 }, 0, rows.len(), p.clone(), d.clone(), "identity (SixNG rest)".into(), None));
        }
    }
    // lead 4: with a heel program on a shoe, leave out the bare-foot one
    let mut heel_dropped: Vec<String> = Vec::new();
    if variant.heels == 2 {
        let shoe_heel = rows.iter().any(|r| r.6.is_some_and(|pi| !parts[pi].name.contains("_nude")) && short(&r.3).starts_with("Heels_") && !r.3.contains("/body/"));
        if shoe_heel {
            rows.retain(|r| {
                let drop = short(&r.3).starts_with("Heels_BareFoot");
                if drop {
                    heel_dropped.push(short(&r.3).to_string());
                }
                !drop
            });
        }
    }
    // lead 3: each part's asset rig-preset floats (the GTA VI counterpart of
    // GTA V's per-drawable `expressionMods`), from the asset registry
    let rest_inputs = first_inputs.clone();
    let mut first_inputs = first_inputs;
    let mut garment_floats: BTreeMap<String, Vec<(u32, f32)>> = BTreeMap::new();
    if let Ok(presets) = bs::asset_rig_presets(game) {
        for p in &parts {
            let mut ids: Vec<u32> = presets.get(&crate::meta7a::asset_id(&p.name)).cloned().unwrap_or_default();
            if let Some((prefix, _)) = p.name.split_once("_cull_") {
                ids.extend(presets.get(&crate::meta7a::asset_id(&format!("{prefix}_full"))).cloned().unwrap_or_default());
            }
            let floats: Vec<(u32, f32)> = bs::rig_floats_for_presets(game, &ids)
                .into_iter()
                .filter_map(|(k, v)| Some((u32::from_str_radix(k.strip_prefix("rig:")?, 16).ok()?, v)))
                .collect();
            if !floats.is_empty() {
                garment_floats.insert(p.name.clone(), floats);
            }
        }
    }
    if variant.garment_inputs {
        // heads and eyes are fed already, in SixNG's order (head, then eyes)
        for (part, fl) in &garment_floats {
            if part.starts_with("head_") {
                continue;
            }
            for (h, v) in fl {
                first_inputs.insert(*h, *v);
            }
        }
    }
    // load, place, deduplicate: a rig listed twice for one owner runs once,
    // at its later place (the surface rigs listed in `identity` and again in
    // `deformation[2]`)
    if variant.reverse_ties {
        rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(b.2.cmp(&a.2)));
    } else {
        rows.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    }
    let mut placed: Vec<(String, Option<usize>, Option<usize>, Prog)> = Vec::new();
    for (pr, _, _, path, dict, group, listed_by) in rows {
        let prog = match load(game, &dict, &path, &group, pr, &mut skipped) {
            Ok(Some(x)) => x,
            Ok(None) => continue,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let owner = match listed_by {
            Some(pi) => {
                let bones = prog.rig.outputs.iter().filter(|o| o.t <= 2);
                let writes_own = bones.clone().any(|o| parts[pi].own_k.contains_key(&o.hash));
                let writes_shared = bones.clone().any(|o| shared.by_hash.contains_key(&o.hash));
                if path.contains("/body/") || (writes_shared && !writes_own) {
                    None
                } else {
                    Some(pi)
                }
            }
            None => None,
        };
        placed.retain(|x| !(x.1 == owner && x.0 == path));
        placed.push((path, owner, listed_by, prog));
    }
    let mut body_deform: Vec<Prog> = Vec::new();
    let mut body_home: Vec<Option<usize>> = Vec::new();
    let mut schedule: Vec<Step> = Vec::new();
    let mut schedule_report = Vec::new();
    let mut left_out: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for (path, owner, listed_by, prog) in placed {
        let stage = stage_of(&path);
        if !variant.stages.contains(&stage) {
            left_out.entry(stage.name()).or_default().push(short(&path).to_string());
            continue;
        }
        schedule_report.push(serde_json::json!([prog.priority, prog.group, short(&path), owner.map_or("shared", |pi| parts[pi].name.as_str()), prog.dict, stage.name()]));
        match owner {
            None => {
                body_deform.push(prog);
                body_home.push(listed_by);
                schedule.push((None, body_deform.len() - 1));
            }
            Some(pi) => {
                parts[pi].deform.push(prog);
                schedule.push((Some(pi), parts[pi].deform.len() - 1));
            }
        }
    }
    let (routes, routes_shared) = build_routes(&parts);
    let watch_shared = shared.names.iter().map(|s| watched(s)).collect();
    let watch_own = parts.iter().map(|p| p.own.iter().map(|b| watched(&b.name)).collect()).collect();
    let float_reads: HashSet<u32> = schedule
        .iter()
        .flat_map(|&(o, i)| match o {
            None => &body_deform[i],
            Some(pi) => &parts[pi].deform[i],
        }.rig.inputs.iter())
        .filter(|e| e.kind == 1 || (e.kind == 3 && e.t == 3))
        .map(|e| e.hash)
        .collect();
    let time_inputs: Vec<(u32, &'static str)> = TIME_NAMES.iter().map(|n| (joaat(n), *n)).filter(|(h, _)| float_reads.contains(h)).collect();
    let mut plan = BakePlan {
        shared,
        inputs: first_inputs,
        rest_inputs,
        float_reads,
        time_inputs,
        rest_body,
        body_deform,
        body_home,
        parts,
        routes,
        routes_shared,
        schedule,
        variant,
        rest: None,
        rest_default: None,
        excluded: Vec::new(),
        bake_parent: Vec::new(),
        kept: Vec::new(),
        watch_shared,
        watch_own,
        report: serde_json::Value::Null,
        warnings: Vec::new(),
    };
    // the planner walks the schedule with the evaluator's lookup and output
    // rule. A rig that reads a name nothing provides is skipped, and
    // reported, only when nothing it writes reaches a skinned joint (or an
    // ancestor of one) or a later rig; otherwise the export stops, with the
    // rigs of this person's rig sets (every group) that write that name.
    let mut matters = vec![false; joints.len()];
    for g in groups.iter() {
        for pr in &g.prims {
            for (js, ws) in [(&pr.joints, &pr.weights), (&pr.joints1, &pr.weights1)].into_iter().filter_map(|(j, w)| j.as_ref().zip(w.as_ref())) {
                for (j, w) in js.iter().zip(ws).flat_map(|(a, b)| a.iter().zip(b)) {
                    let mut k = Some(*j as usize);
                    while let Some(x) = k.filter(|&x| *w > 0 && x < joints.len() && !matters[x]) {
                        matters[x] = true;
                        k = joints[x].parent;
                    }
                }
            }
        }
    }
    let slot_matters = |plan: &BakePlan, s: Slot| -> bool {
        match s {
            Slot::Shared(i) => plan.parts.iter().any(|p| matters.get(p.map[i] as usize).copied().unwrap_or(false)),
            Slot::Own(p, k) => matters.get(plan.parts[p].map[n + k] as usize).copied().unwrap_or(false),
            Slot::Virt(..) => false,
        }
    };
    let mut virt: HashSet<(Option<usize>, u32)> = HashSet::new();
    let mut self_init: BTreeSet<String> = BTreeSet::new();
    let mut keep = vec![true; plan.schedule.len()];
    let mut missing_report = Vec::new();
    for si in 0..plan.schedule.len() {
        let step = plan.schedule[si];
        let p = plan.prog(step);
        let home = plan.home(step);
        let unresolved = |e: &&IoEntry| e.kind == 3 && e.t <= 2 && plan.read_slot_from(step.0, home, e.hash, &|s, h| virt.contains(&(s, h))).is_none();
        for e in p.rig.inputs.iter().filter(unresolved).filter(|e| BakePlan::self_initialised(p, e.hash)) {
            self_init.insert(format!("{} ({}) {:08x}", short(&p.path), step.0.map_or("shared stage", |pi| plan.parts[pi].name.as_str()), e.hash));
        }
        let missing: Vec<u32> = p.rig.inputs.iter().filter(unresolved).filter(|e| !BakePlan::self_initialised(p, e.hash)).map(|e| e.hash).collect();
        let mut outs: Vec<Slot> = Vec::new();
        for e in p.rig.outputs.iter().filter(|e| e.t <= 2) {
            match plan.write_slot(step.0, e.hash, e.kind, short(&p.path)) {
                Ok(Some(s)) => outs.push(s),
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }
        if !missing.is_empty() {
            let out_hashes: Vec<u32> = p.rig.outputs.iter().filter(|e| e.t <= 2).map(|e| e.hash).collect();
            let reaches_mesh = outs.iter().any(|&s| slot_matters(&plan, s));
            let read_later = plan.schedule[si + 1..].iter().any(|&st| plan.prog(st).rig.inputs.iter().any(|e| e.kind == 3 && out_hashes.contains(&e.hash)));
            let trace: Vec<String> = missing.iter().map(|&h| trace_name(game, table, &part_sets, &plan.parts, h)).collect();
            let what = format!("{} ({}) reads {}", short(&p.path), step.0.map_or("shared stage", |pi| plan.parts[pi].name.as_str()), trace.join("; "));
            if reaches_mesh || read_later {
                errors.push(format!("{what}; its output moves skinned joints or later rigs"));
            } else {
                keep[si] = false;
                missing_report.push(format!("{what}; it moves no skinned joint and no later rig reads it: skipped"));
                continue;
            }
        }
        for s in outs {
            if let Slot::Virt(sc, h) = s {
                virt.insert((sc, h));
            }
        }
    }
    plan.schedule = plan.schedule.iter().zip(&keep).filter(|(_, &k)| k).map(|(s, _)| *s).collect();
    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(format!("--bake-rigs: {} rig(s) cannot be run: {}", errors.len(), errors.join("; ")));
    }
    // which exported joints are baked
    let mut baked = vec![false; joints.len()];
    for p in &plan.parts {
        for &m in &p.map {
            if let Some(b) = baked.get_mut(m as usize) {
                *b = true;
            }
        }
    }
    // accessories `attach_accessories` hung on a ped joint after the merge
    // (watches) follow it rigidly, as in the normal export
    let mut excluded = vec![false; joints.len()];
    for j in 0..joints.len() {
        let mut a = Some(j);
        let mut guard = 0;
        while let Some(x) = a.filter(|&x| x < joints.len() && guard <= joints.len()) {
            if attached_roots.iter().any(|r| *r == joints[x].name) {
                excluded[j] = true;
                break;
            }
            a = joints[x].parent;
            guard += 1;
        }
        if excluded[j] {
            baked[j] = false;
        }
    }
    // a part's own joints are baked only where a rig writes them or one of
    // their own ancestors; the others ride their parent in bind pose, as
    // SixNG poses untouched own joints at rest
    let shared_m: HashSet<usize> = plan.parts.iter().flat_map(|p| p.map[..n].iter().map(|&m| m as usize)).collect();
    let mut driven = vec![false; joints.len()];
    for &step in &plan.schedule {
        for e in plan.prog(step).rig.outputs.iter().filter(|e| e.t <= 2) {
            if let (Some(pi), Some(k)) = (step.0, step.0.and_then(|pi| plan.parts[pi].own_k.get(&e.hash).copied())) {
                driven[plan.parts[pi].map[n + k] as usize] = true;
            }
        }
    }
    if plan.variant.rest_start {
        for p in &plan.parts {
            for prog in &p.rest_chain {
                for e in prog.rig.outputs.iter().filter(|e| e.t <= 2) {
                    if let Some(&k) = p.own_k.get(&e.hash) {
                        driven[p.map[n + k] as usize] = true;
                    }
                }
            }
        }
    }
    let mut rigid_own = 0;
    for j in 0..joints.len() {
        if !baked[j] || shared_m.contains(&j) {
            continue;
        }
        let mut a = Some(j);
        let mut hit = false;
        let mut guard = 0;
        while let Some(x) = a.filter(|&x| x < joints.len() && !shared_m.contains(&x) && guard <= joints.len()) {
            if driven[x] {
                hit = true;
                break;
            }
            a = joints[x].parent;
            guard += 1;
        }
        if !hit {
            baked[j] = false;
            excluded[j] = true;
            rigid_own += 1;
        }
    }
    let kept = kept_skeleton(joints);
    let mut bake_parent = vec![None; joints.len()];
    for (j, jt) in joints.iter().enumerate() {
        if kept[j] || !baked[j] {
            continue;
        }
        let mut a = jt.parent;
        let mut guard = 0;
        while let Some(p) = a.filter(|&p| p < joints.len()) {
            if kept[p] {
                bake_parent[j] = Some(p);
                break;
            }
            a = joints[p].parent;
            guard += 1;
            if guard > joints.len() {
                break;
            }
        }
    }
    let skel_baked: Vec<&str> = joints.iter().enumerate().filter(|(j, jt)| is_skel(&jt.name) && !kept[*j] && bake_parent[*j].is_some()).map(|(_, jt)| jt.name.as_str()).collect();
    let loose: Vec<&str> = joints
        .iter()
        .enumerate()
        .filter(|(j, jt)| !baked[*j] && !kept[*j] && jt.parent.is_some_and(|p| p < joints.len() && !kept[p]))
        .map(|(_, jt)| jt.name.as_str())
        .collect();
    let mut warnings = Vec::new();
    for s in &skipped {
        warnings.push(format!("--bake-rigs: skipped {} ({})", s["rig"].as_str().unwrap_or(""), s["reason"].as_str().unwrap_or("")));
    }
    for m in &missing_report {
        warnings.push(format!("--bake-rigs: {m}"));
    }
    plan.report = serde_json::json!({
        "legacy": sw.legacy,
        "variant": {"name": plan.variant.name, "rest_start": plan.variant.rest_start, "stages": plan.variant.stages.iter().map(|s| s.name()).collect::<Vec<_>>(), "reverse_ties": plan.variant.reverse_ties},
        "schedule": schedule_report,
        "stages_left_out": left_out,
        "parts": part_reports,
        "split_joints": split_report,
        "sixng_rest_body_rigs_not_in_rig_sets": body_extra,
        "skipped_rigs": skipped,
        "lod_variants_left_out": lod_variants,
        "groups_not_run": not_run,
        "legacy_rigs_off": legacy_off,
        "reparented_joints": bake_parent.iter().filter(|p| p.is_some()).count(),
        "kept_skel_joints": kept.iter().filter(|&&k| k).count(),
        "skel_joints_baked_as_helpers": skel_baked,
        "joints_left_rigid": {"attached_accessories_and_own_joints_no_rig_moves": excluded.iter().filter(|&&x| x).count(), "own_joints_no_rig_moves": rigid_own},
        "rigs_reading_absent_bones": missing_report,
        "leads": {
            "garment_floats": garment_floats.iter().map(|(k, v)| (k.clone(), v.iter().map(|(h, x)| serde_json::json!([format!("{h:08x}"), x, plan.schedule.iter().map(|&st| plan.prog(st)).filter(|p| p.rig.inputs.iter().any(|e| e.hash == *h && (e.kind == 1 || e.t == 3))).map(|p| short(&p.path).to_string()).collect::<Vec<_>>()])).collect::<Vec<_>>().into())).collect::<serde_json::Map<String, serde_json::Value>>(),
            "garment_floats_fed": plan.variant.garment_inputs,
            "heel_programs_dropped": heel_dropped,
            "time_inputs_read": plan.time_inputs.iter().map(|t| t.1).collect::<Vec<_>>(),
            "float_inputs_read": plan.float_reads.len(),
        },
        "self_initialised_reads": self_init,
        "unbaked_joints_under_helpers": loose,
    });
    plan.warnings = warnings;
    plan.excluded = excluded;
    plan.bake_parent = bake_parent;
    plan.kept = kept;
    if plan.variant.rest_start {
        plan.rest = Some(plan.rest_state()?);
        let (dflt, _, _) = plan.advance(&HashMap::new(), &mut Tally::default(), false, false, &HashMap::new(), None)?;
        plan.rest_default = Some(dflt);
    }
    Ok(plan)
}

/// Who writes a name nothing provides: the rigs of this person's rig sets
/// (every group, the left-out detail levels too) that list it as an
/// output, and the parts whose own joints carry it.
fn trace_name(game: &Path, table: &HashMap<u32, Vec<bs::RigSetEntry>>, part_sets: &[Vec<u32>], parts: &[PartPlan], h: u32) -> String {
    let mut producers: BTreeSet<String> = BTreeSet::new();
    for (pi, sets) in part_sets.iter().enumerate() {
        for s in sets {
            for e in table.get(s).into_iter().flatten() {
                if let Ok(r) = bs::get_full_rig(game, &e.dictionary, &e.rig) {
                    for o in r.outputs.iter().filter(|o| o.hash == h) {
                        producers.insert(format!("{} [{} {}, kind {}, channel {}, set of {}]", short(&e.rig), e.group, e.priority, o.kind, o.t, parts.get(pi).map_or("?", |p| p.name.as_str())));
                    }
                }
            }
        }
    }
    let owners: Vec<&str> = parts.iter().filter(|p| p.own_k.contains_key(&h)).map(|p| p.name.as_str()).collect();
    format!(
        "{h:08x}: no part has it{}; written by {}",
        if owners.is_empty() { String::new() } else { format!(" (own joint of {}, no route)", owners.join(", ")) },
        if producers.is_empty() { "no rig of this person's rig sets".to_string() } else { producers.into_iter().collect::<Vec<_>>().join(", ") }
    )
}

// ---------------------------------------------------------------------------
// Running a chain
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct State {
    locals: HashMap<u32, Trs>,
    floats: HashMap<u32, f32>,
}

/// Per-program trace at the hip and abdomen helpers, over moving frames.
#[derive(Default, Clone)]
struct TraceRow {
    max_mm: f32,
    max_deg: f32,
    max_scale: f32,
    writes: usize,
    /// Who wrote the watched joints this program read.
    read_from: BTreeSet<String>,
}

/// Counters over all rig runs of one evaluation.
#[derive(Default)]
struct Tally {
    /// rig -> float inputs no one set (read as zero).
    zero_floats: BTreeMap<String, BTreeSet<u32>>,
    /// rig -> facial control inputs (read as zero).
    zero_controls: BTreeMap<String, usize>,
    /// output kind -> (applied to a joint, kept as a value, dropped).
    kinds: BTreeMap<u8, (usize, usize, usize)>,
    /// rig -> bones its outputs moved on the default pose (mm, deg, scale).
    identity: Vec<(String, f32, f32, f32)>,
    /// rig -> its trace at the hip and abdomen helpers.
    trace: BTreeMap<String, TraceRow>,
    /// writes over another stage's value of one channel (counted, allowed).
    overwrites_body: BTreeMap<String, usize>,
}

/// Rotation angle between two unit quaternions, in degrees, from the chord
/// between them (precise for small angles, unlike `acos` of the dot).
fn angle_deg(a: [f32; 4], b: [f32; 4]) -> f32 {
    let sign = if a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>() < 0.0 { -1.0 } else { 1.0 };
    let chord = (0..4).map(|i| (a[i] - sign * b[i]).powi(2)).sum::<f32>().sqrt();
    4.0 * (0.5 * chord).min(1.0).asin().to_degrees()
}

/// Run one rig on a state holding its inputs and outputs by name. `known`
/// says whether a name is a joint the rig may write (bone outputs of other
/// kinds to other names are dropped; kind-3 outputs to other names are
/// kept as virtual names).
fn run(p: &Prog, st: &mut State, known: &dyn Fn(u32) -> bool, tally: &mut Tally, probe: bool) -> Result<(), String> {
    let rig = &p.rig.rig;
    let mut regs = vec![0f32; rig.register_count()];
    let put = |regs: &mut Vec<f32>, r: u16, v: &[f32]| {
        for (i, x) in v.iter().enumerate() {
            if let Some(d) = regs.get_mut(r as usize + i) {
                *d = *x;
            }
        }
    };
    for e in p.rig.inputs.iter().filter(|e| e.kind == 1) {
        let v = st.floats.get(&e.hash).copied();
        if v.is_none() {
            tally.zero_floats.entry(short(&p.path).to_string()).or_default().insert(e.hash);
        }
        put(&mut regs, e.reg, &[v.unwrap_or(0.0)]);
    }
    for e in p.rig.inputs.iter().filter(|e| e.kind != 1) {
        if e.kind != 3 {
            return Err(format!("{}: input kind {} (channel {}, {:08x}) is not decoded", p.path, e.kind, e.t, e.hash));
        }
        match e.t {
            0..=2 => {
                let (t, q, s) = st.locals.get(&e.hash).copied().ok_or_else(|| format!("{}: reads bone {:08x}, which this skeleton does not have", p.path, e.hash))?;
                match e.t {
                    0 => put(&mut regs, e.reg, &t),
                    1 => put(&mut regs, e.reg, &q),
                    _ => put(&mut regs, e.reg, &s),
                }
            }
            3 => {
                let v = st.floats.get(&e.hash).copied();
                if v.is_none() {
                    tally.zero_floats.entry(short(&p.path).to_string()).or_default().insert(e.hash);
                }
                put(&mut regs, e.reg, &[v.unwrap_or(0.0)]);
            }
            4 | 5 => {
                *tally.zero_controls.entry(short(&p.path).to_string()).or_default() += 1;
            }
            t => return Err(format!("{}: input channel type {t} is not decoded", p.path)),
        }
    }
    let regs = rig.exec_regs(regs, true);
    let g = |r: u16, n: usize| -> [f32; 4] { std::array::from_fn(|i| if i < n { regs.get(r as usize + i).copied().unwrap_or(0.0) } else { 0.0 }) };
    let mut worst = (0f32, 0f32, 0f32);
    for e in &p.rig.outputs {
        let k = tally.kinds.entry(e.kind).or_default();
        match e.t {
            0..=2 => {
                let v = g(e.reg, if e.t == 1 { 4 } else { 3 });
                let joint = known(e.hash);
                if e.kind == 3 || joint {
                    if joint {
                        k.0 += 1;
                    } else {
                        k.1 += 1;
                    }
                    let cur = st.locals.entry(e.hash).or_insert(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
                    if probe && joint {
                        match e.t {
                            0 => worst.0 = worst.0.max((0..3).map(|i| (cur.0[i] - v[i]).abs()).fold(0.0, f32::max)),
                            1 => worst.1 = worst.1.max(angle_deg(cur.1, v)),
                            _ => worst.2 = worst.2.max((0..3).map(|i| (cur.2[i] - v[i]).abs()).fold(0.0, f32::max)),
                        }
                    }
                    match e.t {
                        0 => cur.0 = [v[0], v[1], v[2]],
                        1 => cur.1 = v,
                        _ => cur.2 = [v[0], v[1], v[2]],
                    }
                } else {
                    k.2 += 1;
                }
            }
            3 => {
                k.1 += 1;
                st.floats.insert(e.hash, g(e.reg, 1)[0]);
            }
            _ => k.2 += 1,
        }
    }
    if probe {
        tally.identity.push((short(&p.path).to_string(), worst.0 * 1000.0, worst.1, worst.2));
    }
    Ok(())
}

/// The live state of one frame: one shared skeleton, one instance of each
/// part's own joints, per-part instances of shared joints (rest start
/// only: what a part's rest chain left different), virtual names per scope.
#[derive(Clone)]
struct Live {
    shared: Vec<Trs>,
    own: Vec<Vec<Trs>>,
    overrides: Vec<HashMap<usize, Trs>>,
    virt: HashMap<(Option<usize>, u32), Trs>,
    floats: HashMap<u32, f32>,
}

impl Live {
    fn get(&self, s: Slot, reader: Option<usize>) -> Option<Trs> {
        match s {
            Slot::Shared(i) => Some(reader.and_then(|p| self.overrides[p].get(&i).copied()).unwrap_or(self.shared[i])),
            Slot::Own(p, k) => Some(self.own[p][k]),
            Slot::Virt(sc, h) => self.virt.get(&(sc, h)).copied(),
        }
    }
    fn put(&mut self, s: Slot, writer: Option<usize>, v: Trs) {
        match s {
            Slot::Shared(i) => match writer.and_then(|p| self.overrides[p].get_mut(&i)) {
                Some(o) => *o = v,
                None => self.shared[i] = v,
            },
            Slot::Own(p, k) => self.own[p][k] = v,
            Slot::Virt(sc, h) => {
                self.virt.insert((sc, h), v);
            }
        }
    }
}

fn set_keys(trs: &mut Trs, k: &[Option<[f32; 4]>; 3]) {
    if let Some(v) = k[0] {
        trs.0 = [v[0], v[1], v[2]];
    }
    if let Some(v) = k[1] {
        trs.1 = v;
    }
    if let Some(v) = k[2] {
        trs.2 = [v[0], v[1], v[2]];
    }
}

/// The fitted rest `r` moved by what the chain did between the default
/// pose `d` and this frame `l`: translation offset, rotation `r * d^-1 * l`
/// (in local terms), scale ratio.
fn rest_delta(r: Trs, d: Trs, l: Trs) -> Trs {
    let q = bs::qmul(r.1, bs::qmul(bs::conj(d.1), l.1));
    let n = q.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    (
        std::array::from_fn(|i| r.0[i] + l.0[i] - d.0[i]),
        q.map(|x| x / n),
        std::array::from_fn(|i| if d.2[i].abs() > 1e-9 { r.2[i] * l.2[i] / d.2[i] } else { r.2[i] }),
    )
}

fn differ(a: &Trs, b: &Trs) -> bool {
    (0..3).any(|k| (a.0[k] - b.0[k]).abs() > 1e-4 || (a.2[k] - b.2[k]).abs() > 1e-4) || angle_deg(a.1, b.1) > 0.05
}

/// The baked model transforms of one frame: exported joint -> (t, q, s).
struct Frame {
    world: Vec<Option<Trs>>,
    conflicts: Vec<String>,
    /// Kept `SKEL_` joints whose local a rig changed (their exported
    /// channel would lose it).
    kept_written: BTreeSet<String>,
    /// Rigs of one priority writing one channel differently (they run in
    /// the rig sets' listing order).
    overlaps: BTreeSet<String>,
    /// Virtual names and floats after this frame (lead 1 carries them).
    carry: Carry,
}

/// Virtual names and floats carried from one frame to the next.
type Carry = (HashMap<(Option<usize>, u32), Trs>, HashMap<u32, f32>);

/// Lead 1: names a time or frame-time input could have (as GTA V's
/// `PushTime` and `PushDeltaTime`); fed when a scheduled rig reads one.
const TIME_NAMES: [&str; 18] = ["time", "deltatime", "delta_time", "dt", "timestep", "time_step", "frametime", "frame_time", "gametime", "game_time", "animtime", "anim_time", "clock", "elapsed", "elapsedtime", "timedelta", "time_delta", "seconds"];

fn is_delta_name(n: &str) -> bool {
    n.contains("delta") || n == "dt" || n.contains("step") || n.contains("frame")
}

impl BakePlan {
    /// SixNG's fitted rest as a live state: the rest body rigs on the clean
    /// shared skeleton, then each part's rest garment chain on its own
    /// instance (shared joints it leaves different become its overrides).
    fn rest_state(&self) -> Result<Live, String> {
        let sh = &self.shared;
        let mut tally = Tally::default();
        let mut st = State { locals: sh.hashes.iter().zip(&sh.clean).map(|(&h, &t)| (h, t)).collect(), floats: self.rest_inputs.clone() };
        let shared_known = |h: u32| sh.by_hash.contains_key(&h);
        for p in &self.rest_body {
            run(p, &mut st, &shared_known, &mut tally, false)?;
        }
        let shared: Vec<Trs> = sh.hashes.iter().map(|h| st.locals[h]).collect();
        let mut own = Vec::new();
        let mut overrides = Vec::new();
        for part in &self.parts {
            let mut ps = State { locals: sh.hashes.iter().zip(&shared).map(|(&h, &t)| (h, t)).collect(), floats: st.floats.clone() };
            for (k, b) in part.own.iter().enumerate() {
                ps.locals.entry(part.own_hashes[k]).or_insert((b.translation, b.rotation, b.scale));
            }
            let known = |h: u32| sh.by_hash.contains_key(&h) || part.own_k.contains_key(&h);
            for p in &part.rest_chain {
                for e in p.rig.inputs.iter().filter(|e| e.kind == 3 && e.t <= 2 && BakePlan::self_initialised(p, e.hash)) {
                    ps.locals.entry(e.hash).or_insert(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
                }
                run(p, &mut ps, &known, &mut tally, false)?;
            }
            own.push(part.own_hashes.iter().map(|h| ps.locals[h]).collect::<Vec<_>>());
            let mut ov = HashMap::new();
            for (i, h) in sh.hashes.iter().enumerate() {
                if ps.locals[h] != shared[i] {
                    ov.insert(i, ps.locals[h]);
                }
            }
            overrides.push(ov);
        }
        Ok(Live { shared, own, overrides, virt: HashMap::new(), floats: st.floats })
    }

    /// Evaluate one frame. `keys` are the clip's local values by bone hash
    /// (translation, rotation, scale; `None` where the clip has no channel).
    /// A rest-relative variant writes the fitted rest plus the difference
    /// between this frame's result and the default pose's.
    fn eval(&self, keys: &HashMap<u32, [Option<[f32; 4]>; 3]>, joints: &[Joint], tally: &mut Tally, probe: bool, trace: bool, frame_floats: &HashMap<u32, f32>, carry: Option<&Carry>) -> Result<Frame, String> {
        let (mut live, start_shared, overlaps) = self.advance(keys, tally, probe, trace, frame_floats, carry)?;
        let carried: Carry = (live.virt.clone(), live.floats.clone());
        let n = self.shared.hashes.len();
        // kept SKEL_ joints a rig changed: their channel stays the clip's
        let mut kept_written = BTreeSet::new();
        for i in 0..n {
            if differ(&live.shared[i], &start_shared[i]) && self.parts.iter().any(|p| self.kept.get(p.map[i] as usize).copied().unwrap_or(false)) {
                kept_written.insert(self.shared.names[i].clone());
            }
        }
        if let (Some(rest), Some(dflt)) = (&self.rest, &self.rest_default) {
            for i in 0..n {
                let l = live.shared[i];
                for (pi, ov) in rest.overrides.iter().enumerate() {
                    if let Some(r) = ov.get(&i) {
                        live.overrides[pi].insert(i, rest_delta(*r, dflt.shared[i], l));
                    }
                }
                live.shared[i] = rest_delta(rest.shared[i], dflt.shared[i], l);
            }
            for (pi, own) in live.own.iter_mut().enumerate() {
                for (k, l) in own.iter_mut().enumerate() {
                    *l = rest_delta(rest.own[pi][k], dflt.own[pi][k], *l);
                }
            }
        }
        let mut f = self.compose(&live, joints, kept_written, overlaps)?;
        f.carry = carried;
        Ok(f)
    }

    /// Run the schedule on one frame from clean native locals and the keys.
    fn advance(&self, keys: &HashMap<u32, [Option<[f32; 4]>; 3]>, tally: &mut Tally, probe: bool, trace: bool, frame_floats: &HashMap<u32, f32>, carry: Option<&Carry>) -> Result<(Live, Vec<Trs>, BTreeSet<String>), String> {
        let sh = &self.shared;
        let mut live = Live {
            shared: sh.clean.clone(),
            own: self.parts.iter().map(|p| p.own.iter().map(|b| (b.translation, b.rotation, b.scale)).collect()).collect(),
            overrides: vec![HashMap::new(); self.parts.len()],
            virt: carry.map(|c| c.0.clone()).unwrap_or_default(),
            floats: {
                let mut f = self.inputs.clone();
                if let Some(c) = carry {
                    for (h, v) in &c.1 {
                        f.entry(*h).or_insert(*v);
                    }
                }
                f.extend(frame_floats.iter().map(|(h, v)| (*h, *v)));
                f
            },
        };
        for (i, h) in sh.hashes.iter().enumerate() {
            if let Some(k) = keys.get(h) {
                set_keys(&mut live.shared[i], k);
            }
        }
        for (pi, part) in self.parts.iter().enumerate() {
            for (k, h) in part.own_hashes.iter().enumerate() {
                if !sh.by_hash.contains_key(h) {
                    if let Some(kv) = keys.get(h) {
                        set_keys(&mut live.own[pi][k], kv);
                    }
                }
            }
        }
        let start_shared = live.shared.clone();
        // the last writer of each channel: (owner, step)
        let mut last: HashMap<(Slot, u8), (Option<usize>, usize, [f32; 4])> = HashMap::new();
        let mut overlaps: BTreeSet<String> = BTreeSet::new();
        for (step_i, &step) in self.schedule.iter().enumerate() {
            let owner = step.0;
            let p = self.prog(step);
            let rig_name = short(&p.path).to_string();
            let mut tmp = State { locals: HashMap::new(), floats: std::mem::take(&mut live.floats) };
            let virt_has = |s: Option<usize>, h: u32| live.virt.contains_key(&(s, h));
            let mut read_slots: Vec<Slot> = Vec::new();
            let home = self.home(step);
            for e in p.rig.inputs.iter().filter(|e| e.kind == 3 && e.t <= 2) {
                match self.read_slot_from(owner, home, e.hash, &virt_has) {
                    Some(s) => {
                        if let Some(v) = live.get(s, owner) {
                            tmp.locals.insert(e.hash, v);
                            read_slots.push(s);
                        }
                    }
                    None if BakePlan::self_initialised(p, e.hash) => {
                        tmp.locals.entry(e.hash).or_insert(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
                    }
                    None => {}
                }
            }
            let mut out_slots: Vec<(u32, u8, Slot)> = Vec::new();
            for e in p.rig.outputs.iter().filter(|e| e.t <= 2) {
                if let Some(s) = self.write_slot(owner, e.hash, e.kind, &rig_name)? {
                    if !tmp.locals.contains_key(&e.hash) {
                        if let Some(v) = live.get(s, owner) {
                            tmp.locals.insert(e.hash, v);
                        }
                    }
                    out_slots.push((e.hash, e.t, s));
                }
            }
            let known = |h: u32| out_slots.iter().any(|&(oh, _, s)| oh == h && !matches!(s, Slot::Virt(..)));
            let res = run(p, &mut tmp, &known, tally, probe);
            live.floats = std::mem::take(&mut tmp.floats);
            res.map_err(|e| format!("{e} ({})", owner.map_or("shared stage", |pi| self.parts[pi].name.as_str())))?;
            if trace {
                for &s in &read_slots {
                    if self.slot_watched(s) {
                        for t in 0..3u8 {
                            if let Some(&(o, st0, _)) = last.get(&(s, t)) {
                                let w = self.prog(self.schedule[st0]);
                                let row = tally.trace.entry(rig_name.clone()).or_default();
                                row.read_from.insert(format!("{} ({})", short(&w.path), o.map_or("shared", |pi| self.parts[pi].name.as_str())));
                            }
                        }
                    }
                }
            }
            for &(h, t, s) in &out_slots {
                let Some(&v) = tmp.locals.get(&h) else { continue };
                let before = live.get(s, owner).unwrap_or(v);
                let val: [f32; 4] = match t {
                    0 => [v.0[0], v.0[1], v.0[2], 0.0],
                    1 => v.1,
                    _ => [v.2[0], v.2[1], v.2[2], 0.0],
                };
                if !matches!(s, Slot::Virt(..)) {
                    if let Some(&(o, st0, old)) = last.get(&(s, t)) {
                        let diff = if t == 1 { angle_deg(old, val) > 0.05 } else { (0..3).any(|k| (old[k] - val[k]).abs() > 1e-4) };
                        let prev = self.prog(self.schedule[st0]);
                        if diff && o != owner && !p.reads.contains(&h) {
                            match (o, owner) {
                                // a part's write that loses another part's value
                                (Some(a), Some(b)) if a != b => {
                                    return Err(format!("{} ({}) overwrites {} channel {t}, which {} ({}) wrote, without reading it", rig_name, self.parts[b].name, self.slot_name(s), short(&prev.path), self.parts[a].name));
                                }
                                _ => *tally.overwrites_body.entry(format!("{} over {}", rig_name, short(&prev.path))).or_default() += 1,
                            }
                        }
                        if diff && prev.priority == p.priority && st0 != step_i {
                            overlaps.insert(format!("{} channel {t} at priority {}: {} after {}", self.slot_name(s), p.priority, rig_name, short(&prev.path)));
                        }
                    }
                    last.insert((s, t), (owner, step_i, val));
                }
                if trace && self.slot_watched(s) {
                    let row = tally.trace.entry(rig_name.clone()).or_default();
                    row.writes += 1;
                    match t {
                        0 => row.max_mm = row.max_mm.max(1000.0 * (0..3).map(|i| (before.0[i] - v.0[i]).abs()).fold(0.0, f32::max)),
                        1 => row.max_deg = row.max_deg.max(angle_deg(before.1, v.1)),
                        _ => row.max_scale = row.max_scale.max((0..3).map(|i| (before.2[i] - v.2[i]).abs()).fold(0.0, f32::max)),
                    }
                }
                let mut cur = before;
                match t {
                    0 => cur.0 = v.0,
                    1 => cur.1 = v.1,
                    _ => cur.2 = v.2,
                }
                live.put(s, owner, cur);
            }
        }
        Ok((live, start_shared, overlaps))
    }

    /// Model transforms, as `pose_chain` and `garment_chain_full`, merged
    /// into the exported joints.
    fn compose(&self, live: &Live, joints: &[Joint], kept_written: BTreeSet<String>, overlaps: BTreeSet<String>) -> Result<Frame, String> {
        let sh = &self.shared;
        let n = sh.hashes.len();
        let mut conflicts = Vec::new();
        let mut world: Vec<Option<Trs>> = vec![None; joints.len()];
        let mut from: Vec<usize> = vec![usize::MAX; joints.len()];
        for (pi, part) in self.parts.iter().enumerate() {
            let shared_local = |i: usize| -> Trs { live.overrides[pi].get(&i).copied().unwrap_or(live.shared[i]) };
            let mut model: Vec<Trs> = Vec::with_capacity(n);
            for i in 0..n {
                let local = sh.attached.get(&i).copied().unwrap_or_else(|| shared_local(i));
                let m = match sh.parent[i] {
                    Some(p) if p < i => bs::compose(model[p], local),
                    Some(_) => bs::to_trs(&sh.binds[i]),
                    None => local,
                };
                model.push(m);
            }
            let mut own_model: Vec<Option<Trs>> = vec![None; part.own.len()];
            for (k, b) in part.own.iter().enumerate() {
                let local = live.own[pi][k];
                own_model[k] = match b.parent.map(|p| p as usize) {
                    None => b.parent_hash.and_then(|h| sh.by_hash.get(&h).copied()).map(|q| bs::compose(model[q], local)),
                    Some(p) if p < k => own_model[p].map(|pm| bs::compose(pm, local)),
                    Some(_) => None,
                };
            }
            for (k, &m) in part.map.iter().enumerate() {
                let m = m as usize;
                let Some(v) = (if k < n { Some(model[k]) } else { own_model[k - n] }) else { continue };
                if m >= joints.len() || self.excluded.get(m).copied().unwrap_or(false) {
                    continue;
                }
                match world[m] {
                    None => {
                        world[m] = Some(v);
                        from[m] = pi;
                    }
                    Some(w) => {
                        if differ(&w, &v) {
                            let dt = (0..3).map(|i| (w.0[i] - v.0[i]).abs()).fold(0.0, f32::max);
                            conflicts.push(format!("{} ({} against {}: {:.3} mm, {:.3} deg)", joints[m].name, self.parts[from[m]].name, part.name, dt * 1000.0, angle_deg(w.1, v.1)));
                        }
                    }
                }
            }
        }
        Ok(Frame { world, conflicts, kept_written, overlaps, carry: (HashMap::new(), HashMap::new()) })
    }

    /// The default-pose check: each run-time rig against its input, and the
    /// baked joints and vertices against SixNG's rest pose.
    pub(crate) fn bind_check(&self, joints: &[Joint], groups: &[NodeGroup]) -> Result<serde_json::Value, String> {
        let mut tally = Tally::default();
        let f = self.eval(&HashMap::new(), joints, &mut tally, true, false, &HashMap::new(), None)?;
        let rest: Vec<[f32; 16]> = joints.iter().map(|j| j.pose.unwrap_or(j.bind)).collect();
        let baked: Vec<[f32; 16]> = joints.iter().enumerate().map(|(i, _)| f.world[i].map_or(rest[i], |w| bs::from_trs(w.0, w.1, w.2))).collect();
        let mut worst_joint = (0f32, String::new());
        for (i, j) in joints.iter().enumerate() {
            if f.world[i].is_none() {
                continue;
            }
            let d = (0..16).map(|k| (baked[i][k] - rest[i][k]).abs()).fold(0.0, f32::max);
            if d > worst_joint.0 {
                worst_joint = (d, j.name.clone());
            }
        }
        let skin_r: Vec<[f32; 16]> = joints.iter().enumerate().map(|(i, j)| bs::mul(&rest[i], &affine_inverse(&j.bind))).collect();
        let skin_b: Vec<[f32; 16]> = joints.iter().enumerate().map(|(i, j)| bs::mul(&baked[i], &affine_inverse(&j.bind))).collect();
        let mut per_part = serde_json::Map::new();
        let mut worst_vertex = 0f32;
        for g in groups {
            let mut worst = 0f32;
            for p in &g.prims {
                let sets = [(&p.joints, &p.weights), (&p.joints1, &p.weights1)];
                for (vi, v) in p.positions.iter().enumerate() {
                    let mut a = [0f32; 3];
                    let mut b = [0f32; 3];
                    let mut total = 0f32;
                    for (js, ws) in sets.iter().filter_map(|(j, w)| j.as_ref().zip(w.as_ref())) {
                        let (Some(jv), Some(wv)) = (js.get(vi), ws.get(vi)) else { continue };
                        for (&j, &w) in jv.iter().zip(wv) {
                            if w == 0 || j as usize >= joints.len() {
                                continue;
                            }
                            let w = w as f32;
                            total += w;
                            for (m, acc) in [(&skin_r[j as usize], &mut a), (&skin_b[j as usize], &mut b)] {
                                for r in 0..3 {
                                    acc[r] += w * (m[r] * v[0] + m[4 + r] * v[1] + m[8 + r] * v[2] + m[12 + r]);
                                }
                            }
                        }
                    }
                    if total > 0.0 {
                        let d = (0..3).map(|r| (a[r] - b[r]).abs() / total).fold(0.0, f32::max);
                        worst = worst.max(d);
                    }
                }
            }
            worst_vertex = worst_vertex.max(worst);
            per_part.insert(g.name.clone(), serde_json::json!((worst * 1e5).round() / 1e2));
        }
        let by_stage = |pred: &dyn Fn(Stage) -> bool| tally.identity.iter().filter(|r| pred(stage_of(&r.0))).fold((0f32, 0f32, 0f32), |w, r| (w.0.max(r.1), w.1.max(r.2), w.2.max(r.3)));
        let pose_stages = by_stage(&|s| matches!(s, Stage::BodyPose | Stage::GarmentPose));
        let mut rigs: Vec<_> = tally.identity.iter().filter(|r| r.1 > 0.001 || r.2 > 0.01 || r.3 > 1e-4).map(|r| serde_json::json!({"rig": r.0, "stage": stage_of(&r.0).name(), "mm": r.1, "deg": r.2, "scale": r.3})).collect();
        rigs.truncate(60);
        Ok(serde_json::json!({
            "run_time_rigs_checked": tally.identity.len(),
            "pose_rigs_worst_output_against_input": {"mm": pose_stages.0, "deg": pose_stages.1, "scale": pose_stages.2},
            "rigs_moving_their_input": rigs,
            "worst_joint_matrix_gap": worst_joint.0, "worst_joint": worst_joint.1,
            "worst_vertex_mm": worst_vertex * 1000.0,
            "vertex_mm_per_part": per_part,
            "conflicts": f.conflicts, "kept_joints_written": f.kept_written, "same_priority_overlaps": f.overlaps,
        }))
    }

    /// Hang every baked joint from its nearest kept ancestor.
    pub(crate) fn reparent(&self, joints: &mut [Joint]) {
        for (j, p) in self.bake_parent.iter().enumerate() {
            if let Some(p) = p {
                joints[j].parent = Some(*p);
            }
        }
    }

    /// Bake one clip: evaluate every frame of `channels` (the clip's own
    /// channels, before the mover), replace the channels of baked joints with
    /// full local channels relative to their new parent. `joints` is the
    /// skeleton as written (already reparented). Fails when a rig writes a
    /// kept `SKEL_` joint, when a baked local needs shear (above 1e-4) or
    /// when the written `SKEL_` chain leaves the bake by more than 0.05 mm.
    pub(crate) fn bake_clip(&self, joints: &[Joint], channels: &mut Vec<AnimChannel>, float_tracks: &[crate::anim::ClipTrack]) -> Result<serde_json::Value, String> {
        // lead 2: the clip's float tracks, matched to body controls or to
        // float inputs the scheduled rigs read
        let control_of: HashMap<u32, &'static str> = bs::CONTROLS.iter().map(|c| (joaat(c.0), c.0)).collect();
        let mut track_report: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        for tr in float_tracks {
            let (lo, hi) = tr.values.iter().fold((f32::MAX, f32::MIN), |(a, b), v| (a.min(v[0]), b.max(v[0])));
            let what = match control_of.get(&tr.bone) {
                Some(n) => format!("control {n}"),
                None if self.float_reads.contains(&tr.bone) => "rig input".to_string(),
                None => "unread".to_string(),
            };
            track_report.insert(format!("{:08x}/{:08x}", tr.bone, tr.kind), serde_json::json!({"what": what, "min": lo, "max": hi, "keys": tr.values.len()}));
        }
        let sample_track = |tr: &crate::anim::ClipTrack, t: f32| -> f32 {
            let n = tr.times.len();
            if n == 0 {
                return 0.0;
            }
            let i = tr.times.partition_point(|&x| x <= t);
            if i == 0 {
                return tr.values[0][0];
            }
            if i >= n {
                return tr.values[n - 1][0];
            }
            let (t0, t1) = (tr.times[i - 1], tr.times[i]);
            let k = if t1 > t0 { ((t - t0) / (t1 - t0)).clamp(0.0, 1.0) } else { 0.0 };
            tr.values[i - 1][0] + k * (tr.values[i][0] - tr.values[i - 1][0])
        };
        let mut carry: Option<Carry> = None;
        let mut prev_t: Option<f32> = None;
        let hashes: Vec<u32> = joints.iter().map(|j| joaat(&j.name)).collect();
        // the frames: every key time of the clip
        let mut times: Vec<f32> = channels.iter().flat_map(|c| c.times.iter().copied()).collect();
        times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        times.dedup_by(|a, b| (*a - *b).abs() < 1e-5);
        if times.is_empty() {
            return Err("--bake-rigs: the clip has no keys".into());
        }
        let keyed: HashSet<u32> = channels.iter().map(|c| hashes[c.joint]).collect();
        let identity_reads_keyed = self
            .schedule
            .iter()
            .map(|&s| self.prog(s))
            .filter(|p| p.group.starts_with("identity") && p.rig.inputs.iter().any(|e| e.kind == 3 && e.t <= 2 && keyed.contains(&e.hash)))
            .map(|p| short(&p.path).to_string())
            .collect::<BTreeSet<_>>();
        // rest locals as written (glTF node TRS in RAGE space)
        let rest: Vec<[f32; 16]> = joints.iter().map(|j| j.pose.unwrap_or(j.bind)).collect();
        let rest_local: Vec<([f32; 3], [f32; 4], [f32; 3])> = joints
            .iter()
            .enumerate()
            .map(|(i, j)| crate::gltf::decompose(&match j.parent.filter(|&p| p < joints.len()) {
                Some(p) => bs::mul(&affine_inverse(&rest[p]), &rest[i]),
                None => rest[i],
            }))
            .collect();
        let mut order: Vec<usize> = Vec::with_capacity(joints.len());
        let mut placed = vec![false; joints.len()];
        while order.len() < joints.len() {
            let before = order.len();
            for (k, j) in joints.iter().enumerate() {
                if !placed[k] && j.parent.filter(|&p| p < joints.len()).map_or(true, |p| placed[p]) {
                    placed[k] = true;
                    order.push(k);
                }
            }
            if order.len() == before {
                return Err("--bake-rigs: the skeleton has a parent cycle".into());
            }
        }
        let baked: Vec<usize> = (0..joints.len()).filter(|&j| self.bake_parent[j].is_some()).collect();
        let mut out_t: Vec<Vec<[f32; 4]>> = vec![Vec::with_capacity(times.len()); baked.len()];
        let mut out_r: Vec<Vec<[f32; 4]>> = vec![Vec::with_capacity(times.len()); baked.len()];
        let mut out_s: Vec<Vec<[f32; 4]>> = vec![Vec::with_capacity(times.len()); baked.len()];
        let mut tally = Tally::default();
        let (mut skel_gap, mut shear) = (0f32, 0f32);
        let mut conflicts: BTreeSet<String> = BTreeSet::new();
        let mut kept_written: BTreeSet<String> = BTreeSet::new();
        let mut overlaps: BTreeSet<String> = BTreeSet::new();
        for &t in &times {
            // the clip's values at t, by bone and by joint
            let mut keys: HashMap<u32, [Option<[f32; 4]>; 3]> = HashMap::new();
            let mut by_joint: HashMap<usize, [Option<[f32; 4]>; 3]> = HashMap::new();
            for c in channels.iter() {
                let v = sample(c, t);
                let slot = match c.path {
                    AnimPath::Translation => 0,
                    AnimPath::Rotation => 1,
                    AnimPath::Scale => 2,
                };
                keys.entry(hashes[c.joint]).or_insert([None; 3])[slot] = Some(v);
                by_joint.entry(c.joint).or_insert([None; 3])[slot] = Some(v);
            }
            let mut frame_floats: HashMap<u32, f32> = HashMap::new();
            if self.variant.body_tracks > 0 {
                for tr in float_tracks {
                    let v = sample_track(tr, t);
                    if let Some(name) = control_of.get(&tr.bone) {
                        let c = bs::CONTROLS.iter().find(|c| c.0 == *name).unwrap();
                        let ins = bs::input_values(&[(name.to_string(), v)]);
                        if self.variant.body_tracks == 2 {
                            frame_floats.insert(c.1, 0.0);
                            if let Some(neg) = c.2 {
                                frame_floats.insert(neg, 0.0);
                            }
                        }
                        for (h, x) in ins {
                            let base = if self.variant.body_tracks == 1 { self.inputs.get(&h).copied().unwrap_or(0.0) } else { 0.0 };
                            frame_floats.insert(h, base + x);
                        }
                    } else if self.float_reads.contains(&tr.bone) {
                        frame_floats.insert(tr.bone, v);
                    }
                }
            }
            if self.variant.carry_state {
                let dt = prev_t.map_or(1.0 / 30.0, |p| (t - p).max(0.0));
                for &(h, name) in &self.time_inputs {
                    frame_floats.insert(h, if is_delta_name(name) { dt } else { t });
                }
            }
            prev_t = Some(t);
            let f = self.eval(&keys, joints, &mut tally, false, true, &frame_floats, carry.as_ref())?;
            conflicts.extend(f.conflicts);
            kept_written.extend(f.kept_written);
            overlaps.extend(f.overlaps);
            if self.variant.carry_state {
                carry = Some(f.carry);
            }
            // glTF forward kinematics of the written skeleton for kept joints
            let mut gw: Vec<Option<[f32; 16]>> = vec![None; joints.len()];
            for &j in &order {
                if !self.kept[j] {
                    continue;
                }
                let (mut tt, mut q, mut s) = rest_local[j];
                if let Some(k) = by_joint.get(&j) {
                    if let Some(v) = k[0] {
                        tt = [v[0], v[1], v[2]];
                    }
                    if let Some(v) = k[1] {
                        q = v;
                    }
                    if let Some(v) = k[2] {
                        s = [v[0], v[1], v[2]];
                    }
                }
                let local = bs::from_trs(tt, q, s);
                gw[j] = Some(match joints[j].parent.and_then(|p| gw.get(p).copied().flatten()) {
                    Some(pw) => bs::mul(&pw, &local),
                    None => local,
                });
                if let (Some(w), Some(b)) = (gw[j], f.world[j]) {
                    skel_gap = skel_gap.max((0..3).map(|i| (w[12 + i] - b.0[i]).abs()).fold(0.0, f32::max));
                }
            }
            for (bi, &j) in baked.iter().enumerate() {
                let a = self.bake_parent[j].unwrap();
                let Some(pw) = gw[a] else { return Err(format!("--bake-rigs: no transform for {}", joints[a].name)) };
                let Some(w) = f.world[j] else { return Err(format!("--bake-rigs: no baked transform for {}", joints[j].name)) };
                let l = bs::mul(&affine_inverse(&pw), &bs::from_trs(w.0, w.1, w.2));
                let (lt, lq, ls) = crate::gltf::decompose(&l);
                let back = bs::from_trs(lt, lq, ls);
                shear = shear.max((0..12).map(|k| (back[k] - l[k]).abs()).fold(0.0, f32::max));
                let mut q = lq;
                if let Some(prev) = out_r[bi].last() {
                    if prev.iter().zip(&q).map(|(x, y)| x * y).sum::<f32>() < 0.0 {
                        q = q.map(|x| -x);
                    }
                }
                out_t[bi].push([lt[0], lt[1], lt[2], 0.0]);
                out_r[bi].push(q);
                out_s[bi].push([ls[0], ls[1], ls[2], 0.0]);
            }
        }
        if !conflicts.is_empty() {
            let list: Vec<String> = conflicts.into_iter().take(20).collect();
            return Err(format!("--bake-rigs: parts place one exported joint differently: {}", list.join("; ")));
        }
        if !kept_written.is_empty() {
            return Err(format!("--bake-rigs: rigs change kept SKEL_ joints, whose channels stay the clip's: {}", kept_written.into_iter().collect::<Vec<_>>().join(", ")));
        }
        if shear > 1e-4 {
            return Err(format!("--bake-rigs: a baked local needs shear ({shear:.6}); a parent is not rigid"));
        }
        if skel_gap > 5e-5 {
            return Err(format!("--bake-rigs: the written SKEL_ chain is {:.4} mm from the bake", skel_gap * 1000.0));
        }
        let before = channels.len();
        channels.retain(|c| self.bake_parent[c.joint].is_none());
        let replaced = before - channels.len();
        let (mut written, mut constant, mut keys_n) = (0usize, 0usize, 0usize);
        for (bi, &j) in baked.iter().enumerate() {
            for (path, vals) in [(AnimPath::Translation, &out_t[bi]), (AnimPath::Rotation, &out_r[bi]), (AnimPath::Scale, &out_s[bi])] {
                let still = vals.iter().all(|v| (0..4).all(|k| (v[k] - vals[0][k]).abs() < 1e-7));
                let (tt, vv) = if still { (vec![times[0]], vec![vals[0]]) } else { (times.clone(), vals.clone()) };
                constant += usize::from(still);
                written += 1;
                keys_n += tt.len();
                channels.push(AnimChannel { joint: j, path, times: tt, values: vv });
            }
        }
        let zero_floats: BTreeMap<&String, Vec<String>> = tally.zero_floats.iter().map(|(k, v)| (k, v.iter().map(|h| format!("{h:08x}")).collect())).collect();
        let trace: serde_json::Map<String, serde_json::Value> = tally
            .trace
            .iter()
            .map(|(k, r)| (k.clone(), serde_json::json!({"max_mm": r.max_mm, "max_deg": r.max_deg, "max_scale": r.max_scale, "writes": r.writes, "read_from": r.read_from})))
            .collect();
        Ok(serde_json::json!({
            "frames": times.len(), "baked_joints": baked.len(), "channels_written": written, "constant_channels": constant, "keys": keys_n,
            "clip_channels_replaced": replaced,
            "skel_fk_gap_mm": skel_gap * 1000.0, "shear_residual": shear,
            "output_kinds": tally.kinds.iter().map(|(k, v)| (format!("kind{k}"), serde_json::json!({"applied_to_joints": v.0, "kept_as_values": v.1, "dropped": v.2}))).collect::<serde_json::Map<_, _>>(),
            "zero_float_inputs": zero_floats,
            "zero_facial_inputs": tally.zero_controls,
            "same_priority_overlaps": overlaps,
            "writes_over_shared_stage_values": tally.overwrites_body,
            "identity_rigs_reading_clip_keyed_bones": identity_reads_keyed,
            "float_tracks": track_report,
            "hip_abdomen_trace": trace,
        }))
    }
}

/// A channel's value at time `t`: linear for translation and scale,
/// normalised linear on the short arc for rotation; held at the ends.
fn sample(c: &AnimChannel, t: f32) -> [f32; 4] {
    let n = c.times.len();
    if n == 0 {
        return [0.0; 4];
    }
    if t <= c.times[0] || n == 1 {
        return c.values[0];
    }
    if t >= c.times[n - 1] {
        return c.values[n - 1];
    }
    let i = c.times.partition_point(|&x| x <= t).max(1) - 1;
    let (t0, t1) = (c.times[i], c.times[(i + 1).min(n - 1)]);
    let (a, mut b) = (c.values[i], c.values[(i + 1).min(n - 1)]);
    let k = if t1 > t0 { ((t - t0) / (t1 - t0)).clamp(0.0, 1.0) } else { 0.0 };
    if (t - t0).abs() < 1e-6 {
        return a;
    }
    if c.path == AnimPath::Rotation {
        if a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>() < 0.0 {
            b = b.map(|x| -x);
        }
        let q: [f32; 4] = std::array::from_fn(|i| a[i] + k * (b[i] - a[i]));
        let l = q.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
        return q.map(|x| x / l);
    }
    std::array::from_fn(|i| a[i] + k * (b[i] - a[i]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC_BLOCKS: u32 = 0xe636c3e9;
    const SEC_INPUTS: u32 = 0x2316833f;
    const SEC_OUTPUTS: u32 = 0x7224f987;
    const SEC_PROGRAM: u32 = 0xb00f0959;

    type Io = (u8, u8, u16, u32);

    /// A RIG0 blob: inputs and outputs (channel, kind, register, hash),
    /// a register count and blocks (type, bytes) laid out back to back.
    fn blob(inputs: &[Io], outputs: &[Io], registers: u32, blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let list = |l: &[Io]| {
            let mut v = Vec::new();
            v.extend((l.len() as u32).to_le_bytes());
            for &(t, k, r, h) in l {
                v.push(t);
                v.push(k);
                v.extend(r.to_le_bytes());
                v.extend(h.to_le_bytes());
            }
            v
        };
        let mut table = Vec::new();
        table.extend((blocks.len() as u32).to_le_bytes());
        table.extend(registers.to_le_bytes());
        let mut code = Vec::new();
        for (t, b) in blocks {
            table.extend((((*t as u32) << 24) | code.len() as u32).to_le_bytes());
            code.extend(b);
        }
        let secs: [(u32, Vec<u8>); 4] = [(SEC_INPUTS, list(inputs)), (SEC_OUTPUTS, list(outputs)), (SEC_BLOCKS, table), (SEC_PROGRAM, code)];
        let mut out = Vec::new();
        out.extend(b"RIG0");
        out.extend([0u8; 12]);
        out.extend(4u32.to_le_bytes());
        let mut off = 0x14 + 4 * secs.len();
        for (_, b) in &secs {
            out.extend((off as u32).to_le_bytes());
            off += 8 + b.len();
        }
        for (tag, b) in &secs {
            out.extend(tag.to_le_bytes());
            out.extend(((8 + b.len()) as u32).to_le_bytes());
            out.extend(b);
        }
        out
    }

    fn u16s(v: &[u16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }
    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }
    fn konst(reg: u16, v: f32) -> (u8, Vec<u8>) {
        let mut b = u16s(&[reg]);
        b.extend(f32s(&[v]));
        (0x20, b)
    }
    fn vec3(reg: u16, v: [f32; 3]) -> (u8, Vec<u8>) {
        let mut b = u16s(&[reg]);
        b.extend(f32s(&v));
        (0x21, b)
    }
    fn prog(path: &str, b: Vec<u8>) -> Prog {
        let rig: &'static FullRig = Box::leak(Box::new(bs::parse_rig_full(&b).expect("synthetic rig parses")));
        Prog { dict: "generated@source".into(), path: path.into(), group: "deformation".into(), priority: 1, rig, reads: rig.inputs.iter().map(|e| e.hash).collect() }
    }
    fn bone(index: u16, name: &str, parent: Option<u16>, bind: [f32; 16], local: Trs, parent_hash: Option<u32>) -> Bone {
        Bone { index, name: name.into(), parent, next_sibling: None, flags: 0, hash16: 0, rotation: local.1, translation: local.0, scale: local.2, bind_matrix: Some(bind), pivot: None, parent_hash }
    }
    const ID: [f32; 16] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

    #[test]
    fn distance_block_0x57_runs_only_in_the_bake() {
        let (a, b, out) = (joaat("SKEL_A"), joaat("SKEL_B"), joaat("dist_out"));
        let raw = blob(&[(0, 3, 0, a), (0, 3, 4, b)], &[(3, 5, 8, out)], 12, &[(0x57, u16s(&[0, 4, 8]))]);
        assert!(bs::parse_rig(&raw).is_none(), "the default parser still refuses 0x57");
        let p = prog("dist", raw);
        let mut st = State::default();
        st.locals.insert(a, ([0.1, 0.2, 0.3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
        st.locals.insert(b, ([0.4, -0.2, 0.3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
        run(&p, &mut st, &|_| false, &mut Tally::default(), false).unwrap();
        assert!((st.floats[&out] - 0.5).abs() < 1e-6, "distance of (0.3, -0.4, 0) is 0.5, got {}", st.floats[&out]);
    }

    /// counts (1, 0, 0, 2): one translation entry and two scalar entries,
    /// all entries first, then the deltas.
    fn additive(n4: u16) -> Vec<u8> {
        let mut b = u16s(&[1, 0, 0, n4]);
        b.extend(u16s(&[0, 20, 0])); // translation: src 0, weight 20, dst 0
        if n4 > 0 {
            b.extend(u16s(&[10, 20, 11, 12, 20, 13]));
        }
        b.extend(f32s(&[1.0, 2.0, 3.0]));
        if n4 > 0 {
            b.extend(f32s(&[0.5, -1.0]));
        }
        b
    }

    #[test]
    fn additive_block_reads_its_fourth_list() {
        let raw = blob(&[], &[], 24, &[konst(20, 1.0), konst(10, 2.0), konst(12, 4.0), (0x86, additive(2))]);
        let full = bs::parse_rig_full(&raw).unwrap();
        assert_eq!(full.additive_layout, (1, 1, 1));
        let regs = full.rig.exec_regs(vec![0.0; full.rig.register_count()], true);
        assert_eq!(&regs[0..3], &[1.0, 2.0, 3.0]);
        assert_eq!(regs[11], 2.5);
        assert_eq!(regs[13], 3.0);
        // the old reading skips the scalar list and takes its deltas 12 bytes early
        let old = full.rig.exec_regs(vec![0.0; full.rig.register_count()], false);
        assert_eq!(old[11], 0.0);
        assert_ne!(&old[0..3], &[1.0, 2.0, 3.0]);
        // without a fourth count both readings agree
        let plain = bs::parse_rig_full(&blob(&[], &[], 24, &[konst(20, 1.0), (0x86, additive(0))])).unwrap();
        assert_eq!(plain.rig.exec_regs(vec![0.0; 32], true), plain.rig.exec_regs(vec![0.0; 32], false));
    }

    #[test]
    fn additive_block_with_the_wrong_span_fails_loudly() {
        let mut short = additive(2);
        short.truncate(short.len() - 8);
        let err = bs::parse_rig_full(&blob(&[], &[], 24, &[(0x86, short), konst(1, 0.0)])).unwrap_err();
        assert!(matches!(err, FullRigError::Layout(ref s) if s.contains("0x86")), "{err}");
    }

    #[test]
    fn legacy_dictionary_is_routed_and_probed_next_to_canonical() {
        assert_eq!(bs::dict_route("canonical@legacy"), Ok(bs::DictRoute::Legacy));
        assert_eq!(bs::dict_route("canonical@source"), Ok(bs::DictRoute::Canonical));
        assert_eq!(bs::dict_route("generated@source"), Ok(bs::DictRoute::Generated));
        assert_eq!(bs::dict_route("pipelined@source"), Ok(bs::DictRoute::Pipelined));
        assert!(bs::dict_route("other@source").is_err());
        let v: Vec<u32> = (0..20).collect();
        assert_eq!(bs::around(&v, 10, 8), &v[2..19]);
        assert_eq!(bs::around(&v, 1, 8), &v[0..10]);
        assert_eq!(bs::around(&v, 19, 8), &v[11..20]);
        assert!(bs::around::<u32>(&[], 0, 8).is_empty());
    }

    #[test]
    fn collision_blocks_skip_their_rig_and_other_unknown_blocks_fail() {
        let collide = bs::parse_rig_full(&blob(&[], &[], 4, &[(0x44, u16s(&[0, 1, 2]))])).unwrap_err();
        assert!(skip_or_fail(collide).unwrap().contains("0x44"));
        let both = bs::parse_rig_full(&blob(&[], &[], 4, &[(0x44, u16s(&[0, 1, 2])), (0x47, u16s(&[0, 1, 2]))])).unwrap_err();
        assert!(skip_or_fail(both).is_ok());
        let unknown = bs::parse_rig_full(&blob(&[], &[], 4, &[(0x44, u16s(&[0, 1, 2])), (0x99, u16s(&[0]))])).unwrap_err();
        assert!(skip_or_fail(unknown).unwrap_err().contains("0x99"));
        assert!(skip_or_fail(FullRigError::Layout("bad".into())).is_err());
    }

    #[test]
    fn missing_bone_input_and_unknown_input_kind_fail_loudly() {
        let p = prog("reads_missing", blob(&[(0, 3, 0, joaat("MH_Missing"))], &[], 4, &[konst(3, 0.0)]));
        let err = run(&p, &mut State::default(), &|_| true, &mut Tally::default(), false).unwrap_err();
        assert!(err.contains("does not have"), "{err}");
        let p = prog("odd_kind", blob(&[(0, 7, 0, joaat("SKEL_A"))], &[], 4, &[konst(3, 0.0)]));
        let mut st = State::default();
        st.locals.insert(joaat("SKEL_A"), ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
        let err = run(&p, &mut st, &|_| true, &mut Tally::default(), false).unwrap_err();
        assert!(err.contains("input kind 7"), "{err}");
    }

    /// A shared root, spine and helper `MH_X` and one garment helper `GM_X`
    /// in two parts (each part's own instance, exported as `GM_X` and, for
    /// the second part, `gm_b`); `rigs[p]` run for part p at priority 1.
    fn two_part_plan(rigs: [Vec<Prog>; 2], spine_b: bool, gm_b: usize) -> (BakePlan, Vec<Joint>) {
        let gm = |parent: &str| bone(0, "GM_X", None, ID, ([0.0, 0.0, 0.1], [0.0, 0.0, 0.0, 1.0], [1.0; 3]), Some(joaat(parent)));
        let mut spine_bind = ID;
        spine_bind[14] = 0.2;
        let clean = |t: [f32; 3]| (t, [0.0, 0.0, 0.0, 1.0], [1.0; 3]);
        let names = ["SKEL_ROOT", "SKEL_Spine", "MH_X"];
        let shared = Shared {
            names: names.iter().map(|s| s.to_string()).collect(),
            hashes: names.iter().map(|s| joaat(s)).collect(),
            by_hash: names.iter().enumerate().map(|(i, s)| (joaat(s), i)).collect(),
            binds: vec![ID, spine_bind, ID],
            clean: vec![clean([0.0; 3]), clean([0.0, 0.0, 0.2]), clean([0.0; 3])],
            parent: vec![None, Some(0), Some(0)],
            attached: HashMap::new(),
        };
        let [ra, rb] = rigs;
        let part = |name: &str, parent: &str, deform: Vec<Prog>, m: usize| PartPlan {
            name: name.into(),
            group: 0,
            own: vec![gm(parent)],
            own_hashes: vec![joaat("GM_X")],
            own_k: [(joaat("GM_X"), 0)].into_iter().collect(),
            layer_src: vec![],
            rest_chain: vec![],
            deform,
            map: vec![0, 1, 2, m as u16],
        };
        let mut gmb = ID;
        gmb[14] = 0.1;
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: ID, pose: None },
            Joint { name: "SKEL_Spine".into(), parent: Some(0), bind: spine_bind, pose: None },
            Joint { name: "MH_X".into(), parent: Some(0), bind: ID, pose: None },
            Joint { name: "GM_X".into(), parent: Some(0), bind: gmb, pose: None },
        ];
        if gm_b == 4 {
            joints.push(Joint { name: "GM_X.bake1".into(), parent: Some(0), bind: gmb, pose: None });
        }
        let parts = vec![part("top", "SKEL_ROOT", ra, 3), part("jacket", if spine_b { "SKEL_Spine" } else { "SKEL_ROOT" }, rb, gm_b)];
        let schedule = (0..parts[0].deform.len()).map(|i| (Some(0), i)).chain((0..parts[1].deform.len()).map(|i| (Some(1), i))).collect();
        let (routes, routes_shared) = build_routes(&parts);
        let nj = joints.len();
        let plan = BakePlan {
            shared,
            inputs: HashMap::new(),
            rest_inputs: HashMap::new(),
            float_reads: HashSet::new(),
            time_inputs: vec![],
            rest_body: vec![],
            body_deform: vec![],
            body_home: vec![],
            watch_own: parts.iter().map(|p| vec![false; p.own.len()]).collect(),
            parts,
            routes,
            routes_shared,
            schedule,
            variant: Variant::broad(),
            rest: None,
            rest_default: None,
            excluded: vec![false; nj],
            bake_parent: (0..nj).map(|j| (j >= 2).then_some(0)).collect(),
            kept: (0..nj).map(|j| j < 2).collect(),
            watch_shared: vec![false; 3],
            report: serde_json::Value::Null,
            warnings: vec![],
        };
        (plan, joints)
    }

    fn writer(path: &str, name: &str, v: [f32; 3]) -> Prog {
        prog(path, blob(&[], &[(0, 3, 0, joaat(name))], 4, &[vec3(0, v)]))
    }

    /// reads `name`'s translation, adds `v`, writes it back
    fn adder(path: &str, name: &str, v: [f32; 3]) -> Prog {
        prog(path, blob(&[(0, 3, 0, joaat(name))], &[(0, 3, 0, joaat(name))], 8, &[vec3(4, v), (0x41, u16s(&[0, 4, 0]))]))
    }

    fn root_turn() -> Vec<AnimChannel> {
        let q = [0.0, 0.0, (0.25f32).sin(), (0.25f32).cos()]; // 30 degrees about z
        vec![AnimChannel { joint: 0, path: AnimPath::Rotation, times: vec![0.0, 1.0], values: vec![[0.0, 0.0, 0.0, 1.0], q] }]
    }

    #[test]
    fn parts_placing_one_exported_joint_differently_fail_loudly() {
        // both parts' GM_X exported as one joint, hung from different parents
        let (plan, joints) = two_part_plan([vec![writer("a", "GM_X", [0.0, 0.0, 0.1])], vec![writer("b", "GM_X", [0.0, 0.0, 0.1])]], true, 3);
        let err = plan.bake_clip(&joints, &mut root_turn(), &[]).unwrap_err();
        assert!(err.contains("GM_X (top against jacket"), "{err}");
    }

    #[test]
    fn each_part_drives_its_own_instance_of_a_same_named_joint() {
        // the merged GM_X split into two exported joints: no value is lost
        let (plan, joints) = two_part_plan([vec![writer("a", "GM_X", [0.0, 0.0, 0.1])], vec![writer("b", "GM_X", [0.0, 0.0, 0.2])]], false, 4);
        let mut ch = root_turn();
        plan.bake_clip(&joints, &mut ch, &[]).unwrap();
        let t = |j: usize| ch.iter().find(|c| c.joint == j && c.path == AnimPath::Translation).unwrap().values[0];
        assert!((t(3)[2] - 0.1).abs() < 1e-6 && (t(4)[2] - 0.2).abs() < 1e-6, "{:?} {:?}", t(3), t(4));
    }

    #[test]
    fn a_part_overwriting_another_parts_value_fails_and_a_chained_write_passes() {
        let (plan, joints) = two_part_plan([vec![writer("a", "MH_X", [0.0, 0.0, 0.1])], vec![writer("b", "MH_X", [0.0, 0.0, 0.3])]], false, 4);
        let err = plan.bake_clip(&joints, &mut root_turn(), &[]).unwrap_err();
        assert!(err.contains("overwrites MH_X channel 0") && err.contains("without reading it"), "{err}");
        // the second part reads the joint before writing it: both values count
        let (plan, joints) = two_part_plan([vec![writer("a", "MH_X", [0.0, 0.0, 0.1])], vec![adder("b", "MH_X", [0.0, 0.0, 0.05])]], false, 4);
        let mut ch = root_turn();
        plan.bake_clip(&joints, &mut ch, &[]).unwrap();
        let t = ch.iter().find(|c| c.joint == 2 && c.path == AnimPath::Translation).unwrap().values[0];
        assert!((t[2] - 0.15).abs() < 1e-6, "{t:?}");
    }

    #[test]
    fn writes_to_another_parts_joint_stay_private_to_the_writer() {
        let (plan, _) = two_part_plan([vec![], vec![]], false, 4);
        // a third name only part 0 has is routed for reading, never for writing
        assert!(plan.write_slot(Some(1), joaat("GM_X"), 3, "x").unwrap() == Some(Slot::Own(1, 0)));
        let mut p = plan;
        p.parts[0].own_hashes.push(joaat("GM_Only_A"));
        p.parts[0].own_k.insert(joaat("GM_Only_A"), 1);
        p.parts[0].own.push(bone(1, "GM_Only_A", None, ID, ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]), Some(joaat("SKEL_ROOT"))));
        let (r, _) = build_routes(&p.parts);
        p.routes = r;
        assert_eq!(p.read_slot(Some(1), joaat("GM_Only_A"), &|_, _| false), Some(Slot::Own(0, 1)));
        // a write to it goes to the writer's private instance, which the
        // writer then reads back; the owner's value is untouched
        assert_eq!(p.write_slot(Some(1), joaat("GM_Only_A"), 3, "rig").unwrap(), Some(Slot::Virt(Some(1), joaat("GM_Only_A"))));
        assert_eq!(p.read_slot(Some(1), joaat("GM_Only_A"), &|s, h| s == Some(1) && h == joaat("GM_Only_A")), Some(Slot::Virt(Some(1), joaat("GM_Only_A"))));
        assert_eq!(p.read_slot(Some(0), joaat("GM_Only_A"), &|s, h| s == Some(1) && h == joaat("GM_Only_A")), Some(Slot::Own(0, 1)));
        // unknown names: kind 3 becomes virtual in the writer's scope, other kinds drop
        assert_eq!(p.write_slot(Some(1), 0x1234, 3, "rig").unwrap(), Some(Slot::Virt(Some(1), 0x1234)));
        assert_eq!(p.write_slot(Some(1), 0x1234, 5, "rig").unwrap(), None);
        // a virtual name of one part is invisible to another part
        assert_eq!(p.read_slot(Some(0), 0x1234, &|s, h| s == Some(1) && h == 0x1234), None);
        assert_eq!(p.read_slot(Some(1), 0x1234, &|s, h| s == Some(1) && h == 0x1234), Some(Slot::Virt(Some(1), 0x1234)));
    }

    #[test]
    fn reads_of_a_joint_several_parts_have_go_to_the_named_layer_only() {
        let (mut plan, _) = two_part_plan([vec![], vec![]], false, 4);
        let badge = PartPlan { name: "badge".into(), group: 0, own: vec![], own_hashes: vec![], own_k: HashMap::new(), layer_src: vec!["jacket".into()], rest_chain: vec![], deform: vec![], map: vec![] };
        let loose = PartPlan { name: "loose".into(), group: 0, own: vec![], own_hashes: vec![], own_k: HashMap::new(), layer_src: vec![], rest_chain: vec![], deform: vec![], map: vec![] };
        plan.parts.push(badge);
        plan.parts.push(loose);
        let (routes, shared) = build_routes(&plan.parts);
        assert_eq!(routes[2].get(&joaat("GM_X")), Some(&(1, 0)), "the badge reads the jacket's");
        assert_eq!(routes[3].get(&joaat("GM_X")), None, "two owners and no layer: no route");
        assert!(!shared.contains_key(&joaat("GM_X")));
    }

    #[test]
    fn baked_channels_reproduce_the_rig_result_under_the_kept_parent() {
        let (plan, joints) = two_part_plan([vec![writer("a", "GM_X", [0.05, 0.0, 0.1])], vec![writer("b", "GM_X", [0.05, 0.0, 0.1])]], false, 4);
        let mut ch = root_turn();
        let rep = plan.bake_clip(&joints, &mut ch, &[]).unwrap();
        assert_eq!(rep["frames"], 2);
        assert_eq!(ch.iter().filter(|c| c.joint == 0).count(), 1);
        let t = ch.iter().find(|c| c.joint == 3 && c.path == AnimPath::Translation).unwrap();
        assert_eq!(t.values.len(), 1);
        assert!((0..3).all(|i| (t.values[0][i] - [0.05, 0.0, 0.1][i]).abs() < 1e-6), "{:?}", t.values);
        assert!(rep["shear_residual"].as_f64().unwrap() < 1e-5);
    }

    #[test]
    fn a_rig_writing_a_kept_skel_joint_fails() {
        let (plan, joints) = two_part_plan([vec![writer("a", "SKEL_Spine", [0.0, 0.0, 0.3])], vec![]], false, 4);
        let err = plan.bake_clip(&joints, &mut root_turn(), &[]).unwrap_err();
        assert!(err.contains("kept SKEL_ joints") && err.contains("SKEL_Spine"), "{err}");
    }

    #[test]
    fn lower_detail_variants_are_left_out() {
        for p in ["a/b/LOD2_Body_Shapes_Female", "a/b/LOD3_Body_Shapes_Female", "x/Heels_FH_Close_LOD2_Female"] {
            assert!(lod_variant(p), "{p}");
        }
        for p in ["a/LOD3Core_Body_BaseDeformation_Female", "a/LOD2TwistAdd_Body_BaseDeformation_Female", "a/LOD0_Body_Shapes_Female", "a/Heels_FH_Close_Female"] {
            assert!(!lod_variant(p), "{p}");
        }
    }

    #[test]
    fn skel_joint_under_a_helper_is_not_kept() {
        let j = |n: &str, p: Option<usize>| Joint { name: n.into(), parent: p, bind: ID, pose: None };
        let joints = vec![j("SKEL_ROOT", None), j("SKEL_L_Clavicle", Some(0)), j("BM_L_Clavicle", Some(1)), j("SKEL_L_Acromion", Some(2)), j("SKEL_L_UpperArm", Some(1))];
        assert_eq!(kept_skeleton(&joints), vec![true, true, false, false, true]);
    }

    #[test]
    fn rest_relative_output_is_the_rest_at_the_default_pose() {
        let r = ([0.1, 0.2, 0.3], [0.0, 0.0, (0.1f32).sin(), (0.1f32).cos()], [1.1, 0.9, 1.0]);
        let d = ([0.0, 0.05, 0.0], [(0.2f32).sin(), 0.0, 0.0, (0.2f32).cos()], [1.0, 1.0, 1.2]);
        let same = rest_delta(r, d, d);
        assert!(!differ(&same, &r), "{same:?}");
        let moved = rest_delta(r, d, ([0.0, 0.06, 0.0], d.1, [1.0, 1.0, 1.2]));
        assert!((moved.0[1] - 0.21).abs() < 1e-6);
    }

    #[test]
    fn carried_state_accumulates_across_frames_and_fresh_frames_do_not() {
        // a rig that reads a name only it writes, adds 1 cm and writes it
        // back, then copies it onto GM_X
        let v = joaat("acc_virtual");
        let counter = prog("counter", blob(&[(0, 3, 0, v)], &[(0, 3, 0, v), (0, 3, 0, joaat("GM_X"))], 8, &[vec3(4, [0.0, 0.0, 0.01]), (0x41, u16s(&[0, 4, 0]))]));
        for carry in [false, true] {
            let (mut plan, joints) = two_part_plan([vec![counter.clone()], vec![writer("b", "GM_X", [0.0, 0.0, 0.1])]], false, 4);
            plan.variant.carry_state = carry;
            let mut ch = root_turn();
            plan.bake_clip(&joints, &mut ch, &[]).unwrap();
            let t = ch.iter().find(|c| c.joint == 3 && c.path == AnimPath::Translation).unwrap();
            let z: Vec<f32> = t.values.iter().map(|x| x[2]).collect();
            if carry {
                assert!(z.len() == 2 && (z[0] - 0.01).abs() < 1e-6 && (z[1] - 0.02).abs() < 1e-6, "{z:?}");
            } else {
                assert!(z.len() == 1 && (z[0] - 0.01).abs() < 1e-6, "{z:?}");
            }
        }
    }

    #[test]
    fn stages_and_variants() {
        assert_eq!(stage_of("a/garment/surface/HipsWaistband_Lower_GarmentSurface_Female"), Stage::Surface);
        assert_eq!(stage_of("a/garment/cullVolumes/RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_Female"), Stage::Surface);
        assert_eq!(stage_of("a/garment/cullVolumes/SurfelWaist_CullVolumes_Garment_BaseDeformation_Female"), Stage::Cull);
        assert_eq!(stage_of("a/garment/tShirts/TorsoShort_TShirts_Garment_PoseDeformation_Female"), Stage::GarmentPose);
        assert_eq!(stage_of("a/garment/tShirts/RegularShortLengthLongSleeve_TShirts_Garment_Shapes_Female"), Stage::GarmentShape);
        assert_eq!(stage_of("a/garment/features/CompressionBack_Contextual_Features_Garment_Shapes_Female"), Stage::Contextual);
        assert_eq!(stage_of("a/body/LOD0_Body_Shapes_Female"), Stage::BodyShape);
        assert_eq!(stage_of("a/legacy/ped/human/female/LOD3Core_Body_BaseDeformation_Female"), Stage::BodyPose);
        let v = parse_variant("surface-pose+shapes+ties").unwrap();
        assert!(!v.rest_start && v.reverse_ties && v.stages.contains(&Stage::GarmentShape) && !v.stages.contains(&Stage::Contextual));
        assert!(parse_variant("surface-rest").unwrap().rest_start);
        assert_eq!(parse_variant("broad").unwrap().stages.len(), Stage::ALL.len());
        assert!(parse_variant("surface-pose+cloth").is_err());
        let l = parse_variant("broad-rest+carry+tracks+garmentinputs+shoeheel").unwrap();
        assert!(l.rest_start && l.carry_state && l.body_tracks == 1 && l.garment_inputs && l.heels == 2);
        assert_eq!(parse_variant("broad+tracksset+heelsboth").unwrap().body_tracks, 2);
    }

    #[test]
    fn additive_block_trailing_bytes_must_be_padding() {
        let mut tail = additive(2);
        tail.extend([0u8; 9]);
        assert!(bs::parse_rig_full(&blob(&[], &[], 24, &[(0x86, tail)])).is_ok(), "zero padding after the last block");
        let mut junk = additive(2);
        junk.extend([0u8, 0, 0, 0, 7, 0, 0, 0]);
        assert!(bs::parse_rig_full(&blob(&[], &[], 24, &[(0x86, junk)])).is_err(), "non-zero bytes after the last block");
    }
}
