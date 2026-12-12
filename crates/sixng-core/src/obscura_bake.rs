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

use crate::bodyshape::{self as bs, FullRig, FullRigError, Trs};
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

#[derive(Clone)]
struct Prog {
    dict: String,
    path: String,
    group: String,
    priority: i32,
    rig: &'static FullRig,
}

fn short(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

struct Shared {
    hashes: Vec<u32>,
    by_hash: HashMap<u32, usize>,
    binds: Vec<[f32; 16]>,
    clean: Vec<Trs>,
    parent: Vec<Option<usize>>,
    attached: HashMap<usize, Trs>,
}

struct PartPlan {
    name: String,
    /// Own joint name -> exported joint.
    own_index: HashMap<u32, usize>,
    own: Vec<Bone>,
    own_hashes: Vec<u32>,
    identity: Vec<Prog>,
    deform: Vec<Prog>,
    map: Vec<u16>,
}

/// Everything the bake needs for one export.
pub(crate) struct BakePlan {
    shared: Shared,
    inputs: HashMap<u32, f32>,
    body_identity: Vec<Prog>,
    body_deform: Vec<Prog>,
    parts: Vec<PartPlan>,
    /// Any part's own joint name -> exported joint (the first part's).
    global_own: HashMap<u32, usize>,
    /// Exported joints left out of the bake (attached accessories).
    excluded: Vec<bool>,
    /// The run-time rigs of the body and of every part in one order (group,
    /// priority, path): `None` runs `body_deform[i]`, `Some(p)` runs
    /// `parts[p].deform[i]`.
    schedule: Vec<(Option<usize>, usize)>,
    /// Merged joint -> its new parent (nearest `SKEL_` ancestor) when baked.
    bake_parent: Vec<Option<usize>>,
    /// Merged joint -> part of the kept `SKEL_` skeleton.
    kept: Vec<bool>,
    pub report: serde_json::Value,
    pub warnings: Vec<String>,
}

fn is_skel(name: &str) -> bool {
    name.starts_with("SKEL_")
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
        Ok(rig) => Ok(Some(Prog { dict: dict.into(), path: path.into(), group: group.into(), priority, rig })),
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

/// Build the plan from the captured parts and the merged skeleton.
pub(crate) fn plan(game: &Path, groups: &[NodeGroup], maps: &[Vec<u16>], joints: &[Joint], attached_roots: &[String], sw: BakeSwitches) -> Result<BakePlan, String> {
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
    let shared = Shared { hashes, by_hash, binds, clean, parent, attached };
    let table = bs::rig_sets(game)?;
    let assets = bs::asset_rigsets(game)?;
    let mut skipped = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut not_run: BTreeMap<String, usize> = BTreeMap::new();
    let mut legacy_off: Vec<String> = Vec::new();
    // Every rig a part's rig sets list in `identity` and the run-time groups
    // runs every frame in one priority order, as the game does: the legacy
    // core rigs (1003 to 1005) write absolute helper values and the body
    // shape rigs listed after them (1500 and up) shape those values again.
    // Per-LOD variants (`LOD2_...`, `..._LOD2_...`) are for lower detail
    // levels and are left out. A rig that writes joints of the shared
    // skeleton and none of its part's own runs once, on the shared skeleton.
    // rows: (priority, group index, path, dictionary, group, owner part or None)
    let mut rows: Vec<(i32, usize, usize, String, String, String, Option<usize>)> = Vec::new();
    let mut lod_variants: BTreeSet<String> = BTreeSet::new();
    let mut parts = Vec::new();
    let mut part_reports = Vec::new();
    let mut used = vec![false; groups.len()];
    let mut listed: HashSet<String> = HashSet::new();
    let mut rest_body: Vec<(String, String)> = Vec::new();
    for c in caps.drain(..) {
        let Some(gi) = groups.iter().enumerate().position(|(i, g)| !used[i] && g.name == c.name) else {
            errors.push(format!("captured part {} is not among the exported parts", c.name));
            continue;
        };
        used[gi] = true;
        if rest_body.is_empty() {
            rest_body = c.rest_body.clone();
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
                if lod_variant(&e.rig) {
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
        part_reports.push(serde_json::json!({"part": c.name, "rig_sets": hashes.len(), "rig_sets_missing": missing_sets, "inherited_from": inherited, "sixng_rest_rigs_not_in_rig_sets": rest_extra}));
        let own_hashes = c.own.iter().map(|b| joaat(&b.name)).collect();
        let own_index = c.own.iter().enumerate().map(|(k, b)| (joaat(&b.name), map[c.ped.len() + k] as usize)).collect();
        parts.push(PartPlan { name: c.name, own_index, own: c.own, own_hashes, identity: Vec::new(), deform: Vec::new(), map });
    }
    // the body rigs SixNG runs at rest, when no rig set lists them
    let mut body_extra = Vec::new();
    for (d, p) in &rest_body {
        if !listed.contains(p) {
            body_extra.push(short(p).to_string());
            rows.push((if p.contains("Body_Shapes") { 1500 } else { 0 }, 0, rows.len(), p.clone(), d.clone(), "identity (SixNG rest)".into(), None));
        }
    }
    // load, place, deduplicate: a rig listed twice for one owner runs once,
    // at its later place (the surface rigs listed in `identity` and again in
    // `deformation[2]`)
    // ties in priority keep the rig sets' listing order
    rows.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    let mut placed: Vec<(i32, usize, String, Option<usize>, Prog)> = Vec::new();
    for (pr, gix, _, path, dict, group, owner) in rows {
        let prog = match load(game, &dict, &path, &group, pr, &mut skipped) {
            Ok(Some(x)) => x,
            Ok(None) => continue,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let owner = match owner {
            Some(pi) => {
                let own_set: HashSet<u32> = parts[pi].own_hashes.iter().copied().collect();
                let bones = prog.rig.outputs.iter().filter(|o| o.t <= 2);
                let writes_own = bones.clone().any(|o| own_set.contains(&o.hash));
                let writes_shared = bones.clone().any(|o| shared.by_hash.contains_key(&o.hash));
                if path.contains("/body/") || (writes_shared && !writes_own) {
                    None
                } else {
                    Some(pi)
                }
            }
            None => None,
        };
        placed.retain(|x| !(x.3 == owner && x.2 == path));
        placed.push((pr, gix, path, owner, prog));
    }
    let mut body_identity: Vec<Prog> = Vec::new();
    let mut body_deform: Vec<Prog> = Vec::new();
    let mut schedule: Vec<(Option<usize>, usize)> = Vec::new();
    let mut schedule_report = Vec::new();
    for (_, _, path, owner, prog) in placed {
        schedule_report.push(serde_json::json!([prog.priority, prog.group, short(&path), owner.map_or("shared", |pi| parts[pi].name.as_str()), prog.dict]));
        match owner {
            None => {
                body_deform.push(prog);
                schedule.push((None, body_deform.len() - 1));
            }
            Some(pi) => {
                parts[pi].deform.push(prog);
                schedule.push((Some(pi), parts[pi].deform.len() - 1));
            }
        }
    }
    body_identity.clear();
    // a rig that reads a bone this person does not have: skipped, and
    // reported, only when nothing it writes reaches a skinned joint (or an
    // ancestor of one) or a later rig; otherwise the export stops
    let mut matters = vec![false; joints.len()];
    for g in groups {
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
    let shared_matters = |i: usize| parts.iter().any(|p| matters.get(p.map[i] as usize).copied().unwrap_or(false));
    let own_matters = |h: u32| parts.iter().any(|p| p.own_index.get(&h).is_some_and(|&m| matters.get(m).copied().unwrap_or(false)));
    let mut available: HashSet<u32> = shared.hashes.iter().copied().chain(parts.iter().flat_map(|p| p.own_index.keys().copied())).collect();
    let prog_of = |&(owner, i): &(Option<usize>, usize)| -> &Prog {
        match owner {
            None => &body_deform[i],
            Some(pi) => &parts[pi].deform[i],
        }
    };
    let mut keep = vec![true; schedule.len()];
    let mut missing_report = Vec::new();
    for si in 0..schedule.len() {
        let p = prog_of(&schedule[si]);
        let missing: Vec<u32> = p.rig.inputs.iter().filter(|e| e.kind == 3 && e.t <= 2 && !available.contains(&e.hash)).map(|e| e.hash).collect();
        let outs: Vec<u32> = p.rig.outputs.iter().filter(|e| e.t <= 2).map(|e| e.hash).collect();
        if !missing.is_empty() {
            let reaches_mesh = outs.iter().any(|&h| shared.by_hash.get(&h).is_some_and(|&i| shared_matters(i)) || own_matters(h));
            let read_later = schedule[si + 1..].iter().any(|st| prog_of(st).rig.inputs.iter().any(|e| e.kind == 3 && outs.contains(&e.hash)));
            let what = format!("{} reads absent bone(s) {}", short(&p.path), missing.iter().map(|h| format!("{h:08x}")).collect::<Vec<_>>().join(", "));
            if reaches_mesh || read_later {
                errors.push(format!("{what}, and its output moves skinned joints or later rigs"));
            } else {
                keep[si] = false;
                missing_report.push(format!("{what}; it moves no skinned joint and no later rig reads it: skipped"));
                continue;
            }
        }
        available.extend(outs);
    }
    let schedule: Vec<(Option<usize>, usize)> = schedule.iter().zip(&keep).filter(|(_, &k)| k).map(|(s, _)| *s).collect();
    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(format!("--bake-rigs: {} rig(s) cannot be run: {}", errors.len(), errors.join("; ")));
    }
    // the kept skeleton: `SKEL_` joints whose ancestors are all `SKEL_`
    // (a `SKEL_` joint under a helper, such as `SKEL_L_Acromion` under
    // `BM_L_Clavicle`, is baked like a helper); every other joint some part
    // bakes hangs from its nearest kept ancestor
    let mut baked = vec![false; joints.len()];
    for p in &parts {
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
    // a part's own joints (garment, accessory) are baked only where a rig
    // writes them or one of their ancestors; the others ride their parent in
    // bind pose, as SixNG poses untouched own joints at rest
    let shared_m: HashSet<usize> = parts.iter().flat_map(|p| p.map[..shared.hashes.len()].iter().map(|&m| m as usize)).collect();
    let mut driven = vec![false; joints.len()];
    for &(owner, i) in &schedule {
        let p = match owner {
            None => &body_deform[i],
            Some(pi) => &parts[pi].deform[i],
        };
        for e in p.rig.outputs.iter().filter(|e| e.t <= 2) {
            let m = owner.and_then(|pi| parts[pi].own_index.get(&e.hash).copied()).or_else(|| parts.iter().find_map(|q| q.own_index.get(&e.hash).copied()));
            if let Some(m) = m.filter(|&m| m < joints.len()) {
                driven[m] = true;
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
    let report = serde_json::json!({
        "legacy": sw.legacy,
        "schedule": schedule_report,
        "parts": part_reports,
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
        "unbaked_joints_under_helpers": loose,
    });
        let mut global_own: HashMap<u32, usize> = HashMap::new();
    for p in &parts {
        for (&h, &m) in &p.own_index {
            global_own.entry(h).or_insert(m);
        }
    }
    Ok(BakePlan { shared, inputs: first_inputs, body_identity, body_deform, parts, global_own, excluded, schedule, bake_parent, kept, report, warnings })
}

// ---------------------------------------------------------------------------
// Running a chain
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct State {
    locals: HashMap<u32, Trs>,
    floats: HashMap<u32, f32>,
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
}


/// Rotation angle between two unit quaternions, in degrees, from the chord
/// between them (precise for small angles, unlike `acos` of the dot).
fn angle_deg(a: [f32; 4], b: [f32; 4]) -> f32 {
    let sign = if a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>() < 0.0 { -1.0 } else { 1.0 };
    let chord = (0..4).map(|i| (a[i] - sign * b[i]).powi(2)).sum::<f32>().sqrt();
    4.0 * (0.5 * chord).min(1.0).asin().to_degrees()
}

/// Run one rig on a state. `known` says whether a hash is a joint of the
/// skeleton this chain poses (kind-3 outputs to other hashes, and the bone
/// outputs of other kinds, become virtual bones for later rigs).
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

/// The baked model transforms of one frame: merged joint -> (t, q, s).
struct Frame {
    world: Vec<Option<Trs>>,
    conflicts: Vec<String>,
    skel_written: BTreeSet<String>,
    /// Rigs of one priority writing one channel differently (they run in
    /// the rig sets' listing order).
    overlaps: BTreeSet<String>,
}

impl BakePlan {
    /// Evaluate one frame. `keys` are the clip's local values by bone hash
    /// (translation, rotation, scale; `None` where the clip has no channel).
    fn eval(&self, keys: &HashMap<u32, [Option<[f32; 4]>; 3]>, joints: &[Joint], tally: &mut Tally, probe: bool) -> Result<Frame, String> {
        let sh = &self.shared;
        let set = |trs: &mut Trs, k: &[Option<[f32; 4]>; 3]| {
            if let Some(v) = k[0] {
                trs.0 = [v[0], v[1], v[2]];
            }
            if let Some(v) = k[1] {
                trs.1 = v;
            }
            if let Some(v) = k[2] {
                trs.2 = [v[0], v[1], v[2]];
            }
        };
        let mut st = State { locals: sh.hashes.iter().zip(&sh.clean).map(|(&h, &t)| (h, t)).collect(), floats: self.inputs.clone() };
        for (h, k) in keys {
            if let Some(l) = st.locals.get_mut(h) {
                set(l, k);
            }
        }
        let shared_known = |h: u32| sh.by_hash.contains_key(&h);
        for p in &self.body_identity {
            run(p, &mut st, &shared_known, tally, false)?;
        }
        let mut world: Vec<Option<Trs>> = vec![None; joints.len()];
        let mut from: Vec<usize> = vec![usize::MAX; joints.len()];
        let mut conflicts = Vec::new();
        let mut skel_written = BTreeSet::new();
        // 1. one joint namespace, as on the game's one skeleton: the shared
        // joints, then every part's own joints stored per exported joint (two
        // garments' `GM_U01_` joints that merged are one joint), readable and
        // writable by any rig; a part's own joints come first for its rigs.
        // Outputs to names that are no joint stay per part (per stage for
        // the shared rigs) for later rigs.
        let n = sh.hashes.len();
        let mut own_store: HashMap<usize, Trs> = HashMap::new();
        for part in &self.parts {
            for (k, b) in part.own.iter().enumerate() {
                let m = part.map[n + k] as usize;
                let h = part.own_hashes[k];
                own_store.entry(m).or_insert_with(|| {
                    let mut l = (b.translation, b.rotation, b.scale);
                    if !sh.by_hash.contains_key(&h) {
                        if let Some(kv) = keys.get(&h) {
                            set(&mut l, kv);
                        }
                    }
                    l
                });
            }
        }
        let mut virt: Vec<HashMap<u32, Trs>> = vec![HashMap::new(); self.parts.len()];
        let mut shared_virtual: HashMap<u32, Trs> = HashMap::new();
        // 2. every run-time rig, body and parts, in one order; two rigs of
        // one priority that write one channel differently conflict (their
        // order is not defined)
        let mut last: HashMap<(bool, usize, u8), (i32, usize, [f32; 4])> = HashMap::new();
        let mut overlaps: BTreeSet<String> = BTreeSet::new();
        for (step, &(owner, i)) in self.schedule.iter().enumerate() {
            let p = match owner {
                None => &self.body_deform[i],
                Some(pi) => &self.parts[pi].deform[i],
            };
            // where a name lives for this rig: shared joint, own store slot, or virtual
            let slot = |h: u32| -> Option<usize> { owner.and_then(|pi| self.parts[pi].own_index.get(&h).copied()).or_else(|| self.global_own.get(&h).copied()) };
            let get = |h: u32| -> Option<Trs> {
                if let Some(v) = st.locals.get(&h) {
                    return Some(*v);
                }
                if let Some(m) = slot(h) {
                    return own_store.get(&m).copied();
                }
                match owner {
                    Some(pi) => virt[pi].get(&h).or_else(|| shared_virtual.get(&h)).copied(),
                    None => shared_virtual.get(&h).copied(),
                }
            };
            let mut tmp = State { locals: HashMap::new(), floats: std::mem::take(&mut st.floats) };
            for e in p.rig.inputs.iter().chain(&p.rig.outputs).filter(|e| e.t <= 2) {
                if let Some(v) = get(e.hash) {
                    tmp.locals.insert(e.hash, v);
                }
            }
            let known = |h: u32| sh.by_hash.contains_key(&h) || slot(h).is_some();
            let res = run(p, &mut tmp, &known, tally, probe);
            st.floats = std::mem::take(&mut tmp.floats);
            res?;
            for e in p.rig.outputs.iter().filter(|e| e.t <= 2) {
                let Some(&v) = tmp.locals.get(&e.hash) else { continue };
                let key = match (sh.by_hash.get(&e.hash), slot(e.hash)) {
                    (Some(&i), _) => Some((false, i, e.t)),
                    (None, Some(m)) => Some((true, m, e.t)),
                    _ => None,
                };
                if let Some(key) = key {
                    let val: [f32; 4] = match e.t {
                        0 => [v.0[0], v.0[1], v.0[2], 0.0],
                        1 => v.1,
                        _ => [v.2[0], v.2[1], v.2[2], 0.0],
                    };
                    if let Some(&(pr, st0, old)) = last.get(&key) {
                        let diff = if e.t == 1 { angle_deg(old, val) > 0.05 } else { (0..3).any(|k| (old[k] - val[k]).abs() > 1e-4) };
                        if pr == p.priority && st0 != step && diff {
                            let name = joints.iter().find(|j| joaat(&j.name) == e.hash).map_or(format!("{:08x}", e.hash), |j| j.name.clone());
                            overlaps.insert(format!("{name} channel {} at priority {}: {}", e.t, pr, short(&p.path)));
                        }
                    }
                    last.insert(key, (p.priority, step, val));
                }
                if sh.by_hash.contains_key(&e.hash) {
                    st.locals.insert(e.hash, v);
                } else if let Some(m) = slot(e.hash) {
                    own_store.insert(m, v);
                } else {
                    match owner {
                        Some(pi) => virt[pi].insert(e.hash, v),
                        None => shared_virtual.insert(e.hash, v),
                    };
                }
            }
        }
        let differ = |a: &Trs, b: &Trs| (0..3).any(|k| (a.0[k] - b.0[k]).abs() > 1e-4 || (a.2[k] - b.2[k]).abs() > 1e-4) || angle_deg(a.1, b.1) > 0.05;
        // 3. model transforms, as `pose_chain` and `garment_chain_full`
        for (pi, part) in self.parts.iter().enumerate() {
            let shared_local = |i: usize| -> Trs { st.locals[&sh.hashes[i]] };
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
                let local = own_store[&(part.map[n + k] as usize)];
                own_model[k] = match b.parent.map(|p| p as usize) {
                    None => b.parent_hash.and_then(|h| sh.by_hash.get(&h).copied()).map(|pi| bs::compose(model[pi], local)),
                    Some(p) if p < k => own_model[p].map(|pm| bs::compose(pm, local)),
                    Some(_) => None,
                };
            }
            for (k, &m) in part.map.iter().enumerate() {
                let m = m as usize;
                let Some(v) = (if k < n { Some(model[k]) } else { own_model[k - n] }) else { continue };
                if m >= joints.len() || self.excluded[m] {
                    continue;
                }
                if k < n && is_skel(&joints[m].name) && keys.get(&sh.hashes[k]).is_none() {
                    let c = sh.clean[k];
                    let l = shared_local(k);
                    if (0..3).any(|i| (c.0[i] - l.0[i]).abs() > 1e-5 || (c.2[i] - l.2[i]).abs() > 1e-5) || angle_deg(c.1, l.1) > 1e-3 {
                        skel_written.insert(joints[m].name.clone());
                    }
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
        Ok(Frame { world, conflicts, skel_written, overlaps })
    }

    /// The default-pose check of the plan's stop point 2: each run-time rig
    /// against its input, and the baked joints and vertices against the
    /// normal export's rest pose.
    pub(crate) fn bind_check(&self, joints: &[Joint], groups: &[NodeGroup]) -> Result<serde_json::Value, String> {
        let mut tally = Tally::default();
        let f = self.eval(&HashMap::new(), joints, &mut tally, true)?;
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
        let mut rigs: Vec<_> = tally.identity.iter().filter(|r| r.1 > 0.001 || r.2 > 0.01 || r.3 > 1e-4).map(|r| serde_json::json!({"rig": r.0, "mm": r.1, "deg": r.2, "scale": r.3})).collect();
        rigs.truncate(40);
        let worst_rig = tally.identity.iter().fold((0f32, 0f32, 0f32), |w, r| (w.0.max(r.1), w.1.max(r.2), w.2.max(r.3)));
        Ok(serde_json::json!({
            "run_time_rigs_checked": tally.identity.len(),
            "worst_rig_output_against_input": {"mm": worst_rig.0, "deg": worst_rig.1, "scale": worst_rig.2},
            "rigs_moving_their_input": rigs,
            "worst_joint_matrix_gap": worst_joint.0, "worst_joint": worst_joint.1,
            "worst_vertex_mm": worst_vertex * 1000.0,
            "vertex_mm_per_part": per_part,
            "conflicts": f.conflicts, "skel_joints_written": f.skel_written, "same_priority_overlaps": f.overlaps,
        }))
    }

    /// Hang every baked joint from its nearest `SKEL_` ancestor.
    pub(crate) fn reparent(&self, joints: &mut [Joint]) {
        for (j, p) in self.bake_parent.iter().enumerate() {
            if let Some(p) = p {
                joints[j].parent = Some(*p);
            }
        }
    }

    /// Bake one clip: evaluate every frame of `channels` (the clip's own
    /// channels, before the mover), replace the channels of baked
    /// non-`SKEL_` joints with full local channels relative to their new
    /// parent. `joints` is the skeleton as written (already reparented).
    pub(crate) fn bake_clip(&self, joints: &[Joint], channels: &mut Vec<AnimChannel>) -> Result<serde_json::Value, String> {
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
            .body_identity
            .iter()
            .chain(self.parts.iter().flat_map(|p| p.identity.iter()))
            .filter(|p| p.rig.inputs.iter().any(|e| e.kind == 3 && e.t <= 2 && keyed.contains(&e.hash)))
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
        let mut skel_written: BTreeSet<String> = BTreeSet::new();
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
            let f = self.eval(&keys, joints, &mut tally, false)?;
            conflicts.extend(f.conflicts);
            skel_written.extend(f.skel_written);
            overlaps.extend(f.overlaps);
            // glTF forward kinematics of the written skeleton for SKEL_ joints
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
            return Err(format!("--bake-rigs: parts write the same joint differently: {}", list.join("; ")));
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
        Ok(serde_json::json!({
            "frames": times.len(), "baked_joints": baked.len(), "channels_written": written, "constant_channels": constant, "keys": keys_n,
            "clip_channels_replaced": replaced,
            "skel_fk_gap_mm": skel_gap * 1000.0, "shear_residual": shear,
            "output_kinds": tally.kinds.iter().map(|(k, v)| (format!("kind{k}"), serde_json::json!({"applied_to_joints": v.0, "kept_as_values": v.1, "dropped": v.2}))).collect::<serde_json::Map<_, _>>(),
            "zero_float_inputs": zero_floats,
            "zero_facial_inputs": tally.zero_controls,
            "skel_joints_written_by_rigs": skel_written,
            "same_priority_overlaps": overlaps,
            "identity_rigs_reading_clip_keyed_bones": identity_reads_keyed,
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
        Prog { dict: "generated@source".into(), path: path.into(), group: "deformation".into(), priority: 1, rig }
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

    /// A shared root and spine and one garment helper `GM_X` in two parts,
    /// merged into one exported joint; each part's rig (priority 1) writes
    /// `GM_X`'s translation. `spine_b` hangs part b's `GM_X` from the spine.
    fn two_part_plan(a: [f32; 3], b: [f32; 3], spine_b: bool) -> (BakePlan, Vec<Joint>) {
        let gm = |i, parent: &str| bone(i, "GM_X", None, ID, ([0.0, 0.0, 0.1], [0.0, 0.0, 0.0, 1.0], [1.0; 3]), Some(joaat(parent)));
        let writer = |path: &str, v: [f32; 3]| prog(path, blob(&[], &[(0, 3, 0, joaat("GM_X"))], 4, &[vec3(0, v)]));
        let mut spine_bind = ID;
        spine_bind[14] = 0.2;
        let clean = |t: [f32; 3]| (t, [0.0, 0.0, 0.0, 1.0], [1.0; 3]);
        let shared = Shared {
            hashes: vec![joaat("SKEL_ROOT"), joaat("SKEL_Spine")],
            by_hash: [(joaat("SKEL_ROOT"), 0), (joaat("SKEL_Spine"), 1)].into_iter().collect(),
            binds: vec![ID, spine_bind],
            clean: vec![clean([0.0; 3]), clean([0.0, 0.0, 0.2])],
            parent: vec![None, Some(0)],
            attached: HashMap::new(),
        };
        let part = |name: &str, v: [f32; 3], parent: &str| PartPlan { name: name.into(), own_index: [(joaat("GM_X"), 2)].into_iter().collect(), own: vec![gm(0, parent)], own_hashes: vec![joaat("GM_X")], identity: vec![], deform: vec![writer(name, v)], map: vec![0, 1, 2] };
        let mut gmb = ID;
        gmb[14] = 0.1;
        let joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: ID, pose: None },
            Joint { name: "SKEL_Spine".into(), parent: Some(0), bind: spine_bind, pose: None },
            Joint { name: "GM_X".into(), parent: Some(0), bind: gmb, pose: None },
        ];
        let plan = BakePlan {
            shared,
            inputs: HashMap::new(),
            body_identity: vec![],
            body_deform: vec![],
            parts: vec![part("top", a, "SKEL_ROOT"), part("jacket", b, if spine_b { "SKEL_Spine" } else { "SKEL_ROOT" })],
            global_own: [(joaat("GM_X"), 2)].into_iter().collect(),
            excluded: vec![false; 3],
            schedule: vec![(Some(0), 0), (Some(1), 0)],
            bake_parent: vec![None, None, Some(0)],
            kept: vec![true, true, false],
            report: serde_json::Value::Null,
            warnings: vec![],
        };
        (plan, joints)
    }

    fn root_turn() -> Vec<AnimChannel> {
        let q = [0.0, 0.0, (0.25f32).sin(), (0.25f32).cos()]; // 30 degrees about z
        vec![AnimChannel { joint: 0, path: AnimPath::Rotation, times: vec![0.0, 1.0], values: vec![[0.0, 0.0, 0.0, 1.0], q] }]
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
    fn parts_placing_one_joint_differently_fail_loudly() {
        let (plan, joints) = two_part_plan([0.0, 0.0, 0.1], [0.0, 0.0, 0.1], true);
        let err = plan.bake_clip(&joints, &mut root_turn()).unwrap_err();
        assert!(err.contains("GM_X (top against jacket"), "{err}");
    }

    #[test]
    fn two_rigs_of_one_priority_on_one_joint_are_reported_and_run_in_order() {
        let (plan, joints) = two_part_plan([0.0, 0.0, 0.1], [0.0, 0.0, 0.2], false);
        let mut ch = root_turn();
        let rep = plan.bake_clip(&joints, &mut ch).unwrap();
        assert!(rep["same_priority_overlaps"][0].as_str().unwrap().contains("GM_X channel 0 at priority 1"), "{rep}");
        // the later rig in the listing wins, as on the game's one skeleton
        let t = ch.iter().find(|c| c.joint == 2 && c.path == AnimPath::Translation).unwrap();
        assert!((t.values[0][2] - 0.2).abs() < 1e-6, "{:?}", t.values);
    }

    #[test]
    fn baked_channels_reproduce_the_rig_result_under_the_skel_parent() {
        let (plan, joints) = two_part_plan([0.05, 0.0, 0.1], [0.05, 0.0, 0.1], false);
        let mut ch = root_turn();
        let rep = plan.bake_clip(&joints, &mut ch).unwrap();
        assert_eq!(rep["baked_joints"], 1);
        assert_eq!(rep["frames"], 2);
        // the root keeps the clip's channel; GM_X gets three, constant here
        assert_eq!(ch.iter().filter(|c| c.joint == 0).count(), 1);
        let t = ch.iter().find(|c| c.joint == 2 && c.path == AnimPath::Translation).unwrap();
        assert_eq!(t.values.len(), 1);
        assert!((0..3).all(|i| (t.values[0][i] - [0.05, 0.0, 0.1][i]).abs() < 1e-6), "{:?}", t.values);
        let s = ch.iter().find(|c| c.joint == 2 && c.path == AnimPath::Scale).unwrap();
        assert!((0..3).all(|i| (s.values[0][i] - 1.0).abs() < 1e-6));
        assert!(rep["shear_residual"].as_f64().unwrap() < 1e-5);
    }
}
