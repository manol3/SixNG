//! OBSCURA fork patches (see `OBSCURA-PATCHES.md` in the repository root).
//!
//! Two opt-in switches, both off by default so upstream output stays
//! byte-identical unless a flag is given:
//!
//! - **Patch A**, `keep_secondary` (`sixng outfit --rig helpers
//!   --keep-secondary`): the baked-helpers rig keeps the four breast
//!   secondary joints (`SEC_{L,R}_{Full,Mid}_Breast`) with unit-scale binds.
//!   The body skin keeps its own weight on them. Bust-garment vertices that
//!   cover breast skin take that skin's interpolated weights, so the top
//!   follows the breast. Every other garment vertex is folded back to the
//!   joint the no-flag rig uses, so its deformation is unchanged.
//! - **Patch B**, `anim_morphs` (`sixng outfit --anim-only --anim-morphs`):
//!   an animation-only export keeps the meshes whose morph targets the clips
//!   animate (the head, and teeth when driven), with unique target names,
//!   valid normals and no empty top-level arrays, so facial morph-weight
//!   curves survive with their target names.
//!
//! The switches live in a thread-local scope opened with [`enter`]. The guard
//! is not `Send`, and the outfit exporter reads the switches once when it
//! starts, so another export or the shared drawable rig reducer never sees
//! them.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;

use glam::{Mat4, Quat, Vec3};

use crate::gltf::{AnimChannel, AnimPath, Animation, Joint, NodeGroup, TriPrim};

// ---------------------------------------------------------------------------
// Switches
// ---------------------------------------------------------------------------

/// The two OBSCURA switches of one outfit export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Switches {
    /// Patch A: `--keep-secondary` (only acts with `--rig helpers`).
    pub keep_secondary: bool,
    /// Patch B: `--anim-morphs` (only acts with `--anim-only`).
    pub anim_morphs: bool,
}

thread_local! {
    static SWITCHES: Cell<Switches> = const { Cell::new(Switches { keep_secondary: false, anim_morphs: false }) };
}

/// Scope of [`enter`]: restores the previous switches on drop. Not `Send`,
/// so it is always dropped on the thread whose switches it set.
#[must_use = "the switches are reset when the guard drops"]
pub struct SwitchGuard {
    prev: Switches,
    _not_send: PhantomData<*const ()>,
}

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        SWITCHES.with(|c| c.set(self.prev));
    }
}

// Compile-time proof that `SwitchGuard` is not `Send`: if it were, both
// impls below would apply and the call would be ambiguous.
const _: fn() = || {
    trait AmbiguousIfSend<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
    <SwitchGuard as AmbiguousIfSend<_>>::check();
};

/// Set the switches for outfit exports started on this thread until the
/// returned guard drops.
pub fn enter(sw: Switches) -> SwitchGuard {
    let prev = SWITCHES.with(|c| c.replace(sw));
    SwitchGuard { prev, _not_send: PhantomData }
}

/// The switches of this thread (read once per export by the outfit exporter).
pub(crate) fn current() -> Switches {
    SWITCHES.with(|c| c.get())
}

// ---------------------------------------------------------------------------
// Patch A: roles and joints
// ---------------------------------------------------------------------------

/// What a part is to patch A.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartRole {
    /// Upper-body skin (`hand_*`, `bodynipples*`; skin zone 1).
    BodySkin,
    /// A garment over the bust: a worn garment layer shaped by an
    /// `*_Upper_GarmentSurface_*` rig, not an accessory (bikini tops, bras, tops).
    BustGarment,
    /// Anything else (head, lower body, accessories such as necklaces, ...).
    Other,
}

/// The role of a part from its drawable name, its garment rigs
/// (`BuiltDrawable::garment_rigs`) and its wardrobe layer's `garment` flag
/// (`None` when the export has no layer data for it).
pub fn part_role(part: &str, garment_rigs: &[String], garment_layer: Option<bool>) -> PartRole {
    if crate::hairtone::part_skin_zone(part, "") == Some(1) {
        return PartRole::BodySkin;
    }
    let upper = garment_rigs.iter().any(|r| r.contains("_Upper_GarmentSurface_"));
    let accessory = garment_rigs.iter().any(|r| r.contains("/accessory/"));
    if garment_layer.unwrap_or(true) && upper && !accessory {
        PartRole::BustGarment
    } else {
        PartRole::Other
    }
}

/// The four breast secondary joints patch A keeps.
pub const BREAST_JOINTS: [&str; 4] = ["SEC_L_Full_Breast", "SEC_L_Mid_Breast", "SEC_R_Full_Breast", "SEC_R_Mid_Breast"];

fn base_name(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((h, t)) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => name,
    }
}

/// One of the four [`BREAST_JOINTS`] (a merged `.N` duplicate included).
pub fn is_breast_secondary(name: &str) -> bool {
    BREAST_JOINTS.contains(&base_name(name))
}

fn breast_side(name: &str) -> Option<char> {
    let b = base_name(name);
    if !BREAST_JOINTS.contains(&b) {
        None
    } else if b.starts_with("SEC_L_") {
        Some('L')
    } else {
        Some('R')
    }
}

/// What happens to a clip channel on a kept breast joint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChannelAction {
    /// Parent frame and own frame unchanged: the native keys apply as they are.
    Keep,
    /// The parent frame moved rigidly by this RAGE-space matrix `D` (new
    /// parent rest to old parent rest) and the joint's own frame is unchanged:
    /// rotation keys become `rot(D) * q`, translation keys `D * t`; scale keys
    /// stay as they are (`D * T * R * S = T' * R' * S` for a rigid `D`).
    Rebase([f32; 16]),
    /// The parent or own frame changed by a scale or shear (for example the
    /// pruned, scaled `BM_*_Breast` parent): the native keys cannot be
    /// expressed on the unit-scale rig, so the channel is dropped.
    Drop,
}

/// Patch A outcome, reported under `rig.keep_secondary` in the export report.
#[derive(Clone, Debug, Default)]
pub struct SecondaryReport {
    pub kept_joints: Vec<String>,
    pub body_parts: Vec<String>,
    pub garment_parts: Vec<String>,
    /// A bust garment and a body skin are both present.
    pub eligible_pair: bool,
    pub transfer: TransferReport,
    /// `(new joint index, action)` for every kept breast joint.
    pub channel_plan: Vec<(usize, ChannelAction)>,
}

/// Counts of the bust weight transfer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferReport {
    /// Vertices of bust-garment primitives. Each is counted once in
    /// `transferred`, `opposite_side`, `non_breast_skin` or `no_skin`.
    pub garment_vertices: usize,
    /// Took the interpolated weights of the breast skin they cover.
    pub transferred: usize,
    /// Closest skin carries breast weight of the other side only (left as no-flag).
    pub opposite_side: usize,
    /// Closest skin carries no breast weight, for example a strap over the
    /// sternum (left as no-flag).
    pub non_breast_skin: usize,
    /// No body skin within [`BUST_TRANSFER_MAX_DIST`] (left as no-flag).
    pub no_skin: usize,
    /// Of the bust-garment vertices not transferred, those that rode a breast
    /// joint natively (a `SEC_` weight in the game): the game moved them with
    /// the breast, but no breast skin of their side was found under them.
    /// They are folded back to no-flag weights.
    pub unmatched: usize,
    /// Non-skin vertices (garments, accessories) whose breast-joint weight was
    /// folded back to the joint the no-flag rig uses.
    pub folded: usize,
    /// Degenerate or non-finite skin triangles skipped.
    pub skipped_triangles: usize,
}

impl SecondaryReport {
    pub fn to_json(&self) -> serde_json::Value {
        let t = &self.transfer;
        serde_json::json!({
            "kept_joints": self.kept_joints,
            "body_parts": self.body_parts,
            "garment_parts": self.garment_parts,
            "eligible_pair": self.eligible_pair,
            "transfer": {
                "garment_vertices": t.garment_vertices, "transferred": t.transferred,
                "opposite_side": t.opposite_side, "non_breast_skin": t.non_breast_skin, "no_skin": t.no_skin,
                "unmatched": t.unmatched, "folded": t.folded, "skipped_triangles": t.skipped_triangles,
                "max_distance_m": BUST_TRANSFER_MAX_DIST,
            },
            // the plan lists the kept breast joints in rig order, as `kept_joints` does
            "channel_plan": self.channel_plan.iter().enumerate().map(|(k, (j, a))| serde_json::json!({
                "joint": self.kept_joints.get(k).cloned().unwrap_or_else(|| j.to_string()),
                "action": match a { ChannelAction::Keep => "keep", ChannelAction::Rebase(_) => "rebase", ChannelAction::Drop => "drop" },
            })).collect::<Vec<_>>(),
        })
    }
}

fn near_identity(m: Mat4) -> bool {
    m.is_finite() && m.abs_diff_eq(Mat4::IDENTITY, 1e-4)
}

fn is_rigid(m: Mat4) -> bool {
    if !m.is_finite() {
        return false;
    }
    let (x, y, z) = (m.x_axis.truncate(), m.y_axis.truncate(), m.z_axis.truncate());
    let unit = [x, y, z].iter().all(|a| (a.length() - 1.0).abs() < 1e-4);
    unit && x.dot(y).abs() < 1e-4 && y.dot(z).abs() < 1e-4 && x.dot(z).abs() < 1e-4 && x.cross(y).dot(z) > 0.0
}

/// Patch A: decide for every kept breast joint whether its native clip keys
/// can be kept, rebased or must be dropped, from the real change of its parent
/// frame (`D = W_newparent^-1 * W_oldparent`, rest worlds) and its own frame
/// (`F = W_old^-1 * W_new`). `old` is the native skeleton (`pose` or `bind`
/// as world rest, as the glTF writer places nodes), `new` the baked rig,
/// `kept_old[n]` the native index of new joint `n`.
pub fn secondary_channel_plan(old: &[Joint], new: &[Joint], kept_old: &[usize]) -> Vec<(usize, ChannelAction)> {
    let w_old = |i: usize| Mat4::from_cols_array(&old[i].pose.unwrap_or(old[i].bind));
    let w_new = |i: usize| Mat4::from_cols_array(&new[i].bind);
    let mut plan = Vec::new();
    for (ni, nj) in new.iter().enumerate() {
        if !is_breast_secondary(&nj.name) {
            continue;
        }
        let Some(&oi) = kept_old.get(ni) else { continue };
        let wop = old[oi].parent.map(w_old).unwrap_or(Mat4::IDENTITY);
        let wnp = nj.parent.map(w_new).unwrap_or(Mat4::IDENTITY);
        let d = wnp.inverse() * wop;
        let f = w_old(oi).inverse() * w_new(ni);
        let action = if near_identity(d) && near_identity(f) {
            ChannelAction::Keep
        } else if is_rigid(d) && near_identity(f) {
            ChannelAction::Rebase(d.to_cols_array())
        } else {
            ChannelAction::Drop
        };
        plan.push((ni, action));
    }
    plan
}

/// Patch A: apply [`secondary_channel_plan`] to one clip's channels (RAGE
/// space, parent-relative). Channels of other joints are untouched. Returns
/// `(kept, rebased, dropped)` channel counts on breast joints.
pub fn apply_channel_plan(channels: &mut Vec<AnimChannel>, plan: &[(usize, ChannelAction)]) -> (usize, usize, usize) {
    let action: HashMap<usize, ChannelAction> = plan.iter().copied().collect();
    let (mut kept, mut rebased, mut dropped) = (0, 0, 0);
    channels.retain_mut(|ch| match action.get(&ch.joint) {
        None => true,
        Some(ChannelAction::Keep) => {
            kept += 1;
            true
        }
        Some(ChannelAction::Drop) => {
            dropped += 1;
            false
        }
        Some(ChannelAction::Rebase(d)) => {
            let d = Mat4::from_cols_array(d);
            match ch.path {
                AnimPath::Scale => {
                    kept += 1;
                    true
                }
                AnimPath::Rotation => {
                    let qd = Quat::from_mat4(&d).normalize();
                    for v in &mut ch.values {
                        let q = qd * Quat::from_xyzw(v[0], v[1], v[2], v[3]);
                        *v = [q.x, q.y, q.z, q.w];
                    }
                    rebased += 1;
                    true
                }
                AnimPath::Translation => {
                    for v in &mut ch.values {
                        let p = d.transform_point3(Vec3::new(v[0], v[1], v[2]));
                        *v = [p.x, p.y, p.z, v[3]];
                    }
                    rebased += 1;
                    true
                }
            }
        }
    });
    (kept, rebased, dropped)
}

// ---------------------------------------------------------------------------
// Patch A: bust weight transfer
// ---------------------------------------------------------------------------

/// Max distance (metres) from a bust-garment vertex to the breast skin it
/// covers for it to take that skin's weights.
pub const BUST_TRANSFER_MAX_DIST: f32 = 0.05;

struct BodyTri {
    gp: usize,
    idx: [usize; 3],
    pts: [Vec3; 3],
    centre: Vec3,
    radius: f32,
    left: bool,
    right: bool,
}

/// Closest point among `tris` (each `[a, b, c]`) to `q` within `max_d`:
/// `(index, barycentric, distance)`. Degenerate and non-finite triangles and
/// candidates are skipped, so a `NaN` can never become the best candidate.
fn closest_triangle<'a>(q: Vec3, tris: impl Iterator<Item = (usize, &'a [Vec3; 3])>, max_d: f32) -> Option<(usize, [f32; 3], f32)> {
    let mut best: Option<(usize, [f32; 3], f32)> = None;
    for (i, t) in tris {
        if triangle_degenerate(t) {
            continue;
        }
        let (cp, bary) = closest_point_on_triangle(q, t[0], t[1], t[2]);
        let d = q.distance(cp);
        if !d.is_finite() || !bary.iter().all(|b| b.is_finite()) || d > max_d {
            continue;
        }
        if best.is_none_or(|(_, _, bd)| d < bd) {
            best = Some((i, bary, d));
        }
    }
    best
}

fn triangle_degenerate(t: &[Vec3; 3]) -> bool {
    let n = (t[1] - t[0]).cross(t[2] - t[0]);
    !t.iter().all(|p| p.is_finite()) || !n.is_finite() || n.length_squared() < 1e-14
}

/// Per vertex, its non-zero influences as `(joint, weight 0..1)`.
fn vertex_influences(p: &TriPrim) -> Vec<Vec<(u16, f32)>> {
    (0..p.positions.len())
        .map(|v| {
            let mut out = Vec::with_capacity(8);
            for (js, ws) in [(p.joints.as_ref(), p.weights.as_ref()), (p.joints1.as_ref(), p.weights1.as_ref())] {
                if let (Some(js), Some(ws)) = (js, ws) {
                    if let (Some(j), Some(w)) = (js.get(v), ws.get(v)) {
                        for k in 0..4 {
                            if w[k] > 0 {
                                out.push((j[k], w[k] as f32 / 255.0));
                            }
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// Patch A, after the helpers bake (`joints` is the baked rig):
/// - bust-garment vertices whose closest body-skin point (within
///   [`BUST_TRANSFER_MAX_DIST`], all body-skin primitives searched) lies on a
///   triangle carrying breast weight of the vertex's own side take that
///   point's interpolated skin weights, whether or not they had a breast
///   weight before;
/// - every other non-skin vertex that rides a breast joint is folded back to
///   the nearest kept non-breast ancestor, which is the joint the no-flag rig
///   merges it into, so its deformation equals the no-flag export.
///
/// Body-skin primitives keep their breast weights. Rest positions are untouched.
pub fn transfer_bust_weights(groups: &mut [NodeGroup], joints: &[Joint], roles: &[PartRole]) -> TransferReport {
    let mut rep = TransferReport::default();
    let side: Vec<Option<char>> = joints.iter().map(|j| breast_side(&j.name)).collect();
    if !side.iter().any(Option::is_some) {
        return rep;
    }
    // nearest kept non-breast ancestor of each breast joint
    let fold: Vec<u16> = (0..joints.len())
        .map(|i| {
            let mut cur = Some(i);
            let mut steps = 0;
            while let Some(c) = cur {
                if side[c].is_none() || steps > joints.len() {
                    return c as u16;
                }
                cur = joints[c].parent;
                steps += 1;
            }
            // a breast chain with no non-breast ancestor: leave the weight where it is
            i as u16
        })
        .collect();
    let world_x = |name: &str| joints.iter().find(|j| base_name(&j.name) == name).map(|j| Mat4::from_cols_array(&j.bind).w_axis.x);
    let (lx, rx) = (world_x("SEC_L_Full_Breast"), world_x("SEC_R_Full_Breast"));
    let side_of_point = |p: Vec3| -> Option<char> {
        match (lx, rx) {
            (Some(l), Some(r)) => Some(if (p.x - l).abs() <= (p.x - r).abs() { 'L' } else { 'R' }),
            _ => None,
        }
    };
    let role_of = |gi: usize| roles.get(gi).copied().unwrap_or(PartRole::Other);
    let eligible = groups.iter().enumerate().any(|(gi, _)| role_of(gi) == PartRole::BodySkin) && groups.iter().enumerate().any(|(gi, _)| role_of(gi) == PartRole::BustGarment);

    // body-skin triangles
    let mut body_inf: Vec<Vec<Vec<(u16, f32)>>> = Vec::new();
    let mut tris: Vec<BodyTri> = Vec::new();
    if eligible {
        for (gi, g) in groups.iter().enumerate() {
            if role_of(gi) != PartRole::BodySkin {
                continue;
            }
            for p in &g.prims {
                if p.joints.is_none() {
                    continue;
                }
                let inf = vertex_influences(p);
                let gp = body_inf.len();
                let n = p.positions.len();
                for t in p.indices.chunks_exact(3) {
                    let idx = [t[0] as usize, t[1] as usize, t[2] as usize];
                    if idx.iter().any(|&i| i >= n) {
                        rep.skipped_triangles += 1;
                        continue;
                    }
                    let pts = idx.map(|i| Vec3::from_array(p.positions[i]));
                    if triangle_degenerate(&pts) {
                        rep.skipped_triangles += 1;
                        continue;
                    }
                    let has = |s: char| idx.iter().any(|&i| inf[i].iter().any(|&(j, w)| w > 0.0 && side.get(j as usize).copied().flatten() == Some(s)));
                    let centre = (pts[0] + pts[1] + pts[2]) / 3.0;
                    let radius = pts.iter().map(|q| q.distance(centre)).fold(0.0, f32::max);
                    tris.push(BodyTri { gp, idx, pts, centre, radius, left: has('L'), right: has('R') });
                }
                body_inf.push(inf);
            }
        }
    }

    for (gi, g) in groups.iter_mut().enumerate() {
        let role = role_of(gi);
        if role == PartRole::BodySkin {
            continue;
        }
        for p in &mut g.prims {
            let n = p.positions.len();
            let (Some(js0), Some(ws0)) = (p.joints.as_ref(), p.weights.as_ref()) else { continue };
            if js0.len() != n || ws0.len() != n {
                continue;
            }
            let inf = vertex_influences(p);
            let mut new_w: Vec<(usize, Vec<(u16, f32)>)> = Vec::new();
            let mut fold_v: Vec<usize> = Vec::new();
            for v in 0..n {
                let rides = inf[v].iter().any(|&(j, _)| side.get(j as usize).copied().flatten().is_some());
                if role == PartRole::BustGarment && eligible {
                    rep.garment_vertices += 1;
                    let q = Vec3::from_array(p.positions[v]);
                    let cand = tris
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| q.distance(t.centre) - t.radius <= BUST_TRANSFER_MAX_DIST)
                        .map(|(i, t)| (i, &t.pts));
                    if let Some((ti, bary, _)) = closest_triangle(q, cand, BUST_TRANSFER_MAX_DIST) {
                        let t = &tris[ti];
                        let vs = side_of_point(q);
                        let ok = match vs {
                            Some('L') => t.left,
                            Some(_) => t.right,
                            None => t.left || t.right,
                        };
                        if ok {
                            let mut acc: Vec<(u16, f32)> = Vec::with_capacity(12);
                            for k in 0..3 {
                                for &(j, w) in &body_inf[t.gp][t.idx[k]] {
                                    let w = w * bary[k];
                                    if !(w > 0.0) {
                                        continue;
                                    }
                                    match acc.iter_mut().find(|x| x.0 == j) {
                                        Some(s) => s.1 += w,
                                        None => acc.push((j, w)),
                                    }
                                }
                            }
                            acc.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                            acc.truncate(8);
                            if quantize_8(&acc).is_some() {
                                new_w.push((v, acc));
                                continue;
                            }
                            // no usable skin weight at that point: treated like skin without breast weight
                            rep.non_breast_skin += 1;
                        } else if t.left || t.right {
                            rep.opposite_side += 1;
                        } else {
                            rep.non_breast_skin += 1;
                        }
                    } else {
                        rep.no_skin += 1;
                    }
                    if rides {
                        rep.unmatched += 1;
                    }
                }
                if rides {
                    fold_v.push(v);
                }
            }
            if new_w.is_empty() && fold_v.is_empty() {
                continue;
            }
            let mut j1 = p.joints1.take().filter(|x| x.len() == n).unwrap_or_else(|| vec![[0u16; 4]; n]);
            let mut w1 = p.weights1.take().filter(|x| x.len() == n).unwrap_or_else(|| vec![[0u8; 4]; n]);
            let js0 = p.joints.as_mut().unwrap();
            let ws0 = p.weights.as_mut().unwrap();
            for (v, acc) in new_w {
                if let Some((a, b, c, d)) = quantize_8(&acc) {
                    js0[v] = a;
                    ws0[v] = b;
                    j1[v] = c;
                    w1[v] = d;
                    rep.transferred += 1;
                }
            }
            for v in fold_v {
                // integer bytes: re-target breast joints, merge duplicates, keep the 255 total
                let mut acc: Vec<(u16, u32)> = Vec::with_capacity(8);
                for k in 0..8 {
                    let (j, w) = if k < 4 { (js0[v][k], ws0[v][k]) } else { (j1[v][k - 4], w1[v][k - 4]) };
                    if w == 0 {
                        continue;
                    }
                    let j = if side.get(j as usize).copied().flatten().is_some() { fold[j as usize] } else { j };
                    match acc.iter_mut().find(|x| x.0 == j) {
                        Some(s) => s.1 += w as u32,
                        None => acc.push((j, w as u32)),
                    }
                }
                acc.sort_by(|a, b| b.1.cmp(&a.1));
                let mut jj = [0u16; 8];
                let mut ww = [0u8; 8];
                for (k, &(j, w)) in acc.iter().take(8).enumerate() {
                    jj[k] = j;
                    ww[k] = w.min(255) as u8;
                }
                js0[v] = [jj[0], jj[1], jj[2], jj[3]];
                ws0[v] = [ww[0], ww[1], ww[2], ww[3]];
                j1[v] = [jj[4], jj[5], jj[6], jj[7]];
                w1[v] = [ww[4], ww[5], ww[6], ww[7]];
                rep.folded += 1;
            }
            if w1.iter().any(|w| w.iter().any(|&x| x > 0)) {
                p.joints1 = Some(j1);
                p.weights1 = Some(w1);
            }
        }
    }
    rep
}

/// Up to 8 sorted influences to bytes summing to 255 (largest remainder),
/// split across `JOINTS_0/WEIGHTS_0` and `JOINTS_1/WEIGHTS_1`. `None` when the
/// total is not a finite positive number (never a fallback onto joint 0).
fn quantize_8(raw: &[(u16, f32)]) -> Option<([u16; 4], [u8; 4], [u16; 4], [u8; 4])> {
    let k = raw.len().min(8);
    if raw[..k].iter().any(|x| !x.1.is_finite()) {
        return None;
    }
    let total: f32 = raw[..k].iter().map(|x| x.1.max(0.0)).sum();
    if !(total > 0.0) || !total.is_finite() {
        return None;
    }
    let mut js = [0u16; 8];
    let mut ws = [0u8; 8];
    let mut fl = [0u32; 8];
    let mut fr: Vec<(usize, f32)> = Vec::with_capacity(k);
    for i in 0..k {
        js[i] = raw[i].0;
        let s = raw[i].1.max(0.0) / total * 255.0;
        fl[i] = s.floor() as u32;
        fr.push((i, s - fl[i] as f32));
    }
    let rem = 255u32.saturating_sub(fl.iter().sum()) as usize;
    fr.sort_by(|a, b| b.1.total_cmp(&a.1));
    for &(i, _) in fr.iter().take(rem) {
        fl[i] += 1;
    }
    for i in 0..k {
        ws[i] = fl[i].min(255) as u8;
    }
    for i in 0..8 {
        if ws[i] == 0 {
            js[i] = 0;
        }
    }
    Some(([js[0], js[1], js[2], js[3]], [ws[0], ws[1], ws[2], ws[3]], [js[4], js[5], js[6], js[7]], [ws[4], ws[5], ws[6], ws[7]]))
}

/// Closest point on triangle `abc` to `p` and its barycentric weights
/// (Ericson, Real-Time Collision Detection, 5.1.5). Call only on a
/// non-degenerate triangle ([`triangle_degenerate`]).
fn closest_point_on_triangle(p: Vec3, a: Vec3, b: Vec3, c: Vec3) -> (Vec3, [f32; 3]) {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, [1.0, 0.0, 0.0]);
    }
    let bp = p - b;
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return (b, [0.0, 1.0, 0.0]);
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return (a + ab * v, [1.0 - v, v, 0.0]);
    }
    let cp = p - c;
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return (c, [0.0, 0.0, 1.0]);
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return (a + ac * w, [1.0 - w, 0.0, w]);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return (b + (c - b) * w, [0.0, 1.0 - w, w]);
    }
    let denom = va + vb + vc;
    let v = vb / denom;
    let w = vc / denom;
    (a + ab * v + ac * w, [1.0 - v - w, v, w])
}

// ---------------------------------------------------------------------------
// Patch B
// ---------------------------------------------------------------------------

/// Patch B: in an `--anim-only` export, empty every primitive that no
/// animation's morph channel drives (the writer skips empty primitives), so
/// the file keeps only the morph-animated meshes with their `targetNames`.
/// Group and primitive indices stay valid for the morph channels. Materials
/// are left to the caller. Returns the number of primitives kept.
pub fn retain_morph_driven(groups: &mut [NodeGroup], anims: &[Animation]) -> usize {
    let driven: HashSet<(usize, usize)> = anims.iter().flat_map(|a| a.morph_channels.iter().map(|mc| (mc.group, mc.prim))).collect();
    let mut kept = 0usize;
    for (gi, g) in groups.iter_mut().enumerate() {
        for (pi, p) in g.prims.iter_mut().enumerate() {
            if driven.contains(&(gi, pi)) && !p.positions.is_empty() && !p.indices.is_empty() {
                p.material = None;
                kept += 1;
                continue;
            }
            p.positions.clear();
            p.indices.clear();
            p.normals = None;
            p.tangents = None;
            p.uvs.clear();
            p.colors = None;
            p.colors1 = None;
            p.regions = None;
            p.tint = None;
            p.joints = None;
            p.weights = None;
            p.joints1 = None;
            p.weights1 = None;
            p.morphs.clear();
            p.material = None;
        }
    }
    kept
}

/// Patch B: make morph target names unique across the kept meshes. The kept
/// primitive with the most targets (the head) keeps every name exactly. Each
/// other kept primitive's targets get the prefix `<part>_`, where `<part>` is
/// its part name up to the first `_` (`teethmodular_face_039_jaw_open`); a
/// remaining clash gets `_<group>_<prim>` appended. Unreal's glTF reader
/// replaces every target name in the file when any two collide, so the head
/// names survive only if no auxiliary mesh repeats them. Returns
/// `(group, prim, old, new)` for every renamed target.
pub fn unique_aux_morph_names(groups: &mut [NodeGroup]) -> Vec<(usize, usize, String, String)> {
    let kept: Vec<(usize, usize)> = groups
        .iter()
        .enumerate()
        .flat_map(|(gi, g)| g.prims.iter().enumerate().filter(|(_, p)| !p.positions.is_empty() && !p.morphs.is_empty()).map(move |(pi, _)| (gi, pi)))
        .collect();
    let Some(&primary) = kept.iter().max_by_key(|&&(gi, pi)| (groups[gi].prims[pi].morphs.len(), std::cmp::Reverse((gi, pi)))) else {
        return Vec::new();
    };
    let mut used: HashSet<String> = groups[primary.0].prims[primary.1].morphs.iter().map(|m| m.0.clone()).collect();
    let mut renamed = Vec::new();
    for &(gi, pi) in &kept {
        if (gi, pi) == primary {
            continue;
        }
        let part = groups[gi].name.split('_').next().unwrap_or("aux").to_ascii_lowercase();
        for m in &mut groups[gi].prims[pi].morphs {
            let mut name = format!("{part}_{}", m.0);
            if used.contains(&name) {
                name = format!("{name}_{gi}_{pi}");
            }
            used.insert(name.clone());
            renamed.push((gi, pi, std::mem::replace(&mut m.0, name.clone()), name));
        }
    }
    renamed
}

/// Patch B: replace every zero-length or non-finite normal of the kept
/// primitives with the area-weighted normal of its triangles (or +Z when it
/// has none). Returns how many normals were repaired.
pub fn repair_normals(groups: &mut [NodeGroup]) -> usize {
    let mut fixed = 0;
    for g in groups.iter_mut() {
        for p in &mut g.prims {
            let n = p.positions.len();
            let Some(norms) = p.normals.as_mut().filter(|v| v.len() == n) else { continue };
            let bad: Vec<usize> = (0..n).filter(|&i| { let v = Vec3::from_array(norms[i]); !v.is_finite() || v.length_squared() < 1e-12 }).collect();
            if bad.is_empty() {
                continue;
            }
            let want: HashSet<usize> = bad.iter().copied().collect();
            let mut acc = vec![Vec3::ZERO; n];
            for t in p.indices.chunks_exact(3) {
                let idx = [t[0] as usize, t[1] as usize, t[2] as usize];
                if idx.iter().any(|&i| i >= n) || !idx.iter().any(|i| want.contains(i)) {
                    continue;
                }
                let pts = idx.map(|i| Vec3::from_array(p.positions[i]));
                let fnorm = (pts[1] - pts[0]).cross(pts[2] - pts[0]);
                if fnorm.is_finite() {
                    for &i in &idx {
                        acc[i] += fnorm;
                    }
                }
            }
            for i in bad {
                let v = acc[i];
                norms[i] = if v.is_finite() && v.length_squared() > 1e-20 { v.normalize().to_array() } else { [0.0, 0.0, 1.0] };
                fixed += 1;
            }
        }
    }
    fixed
}

/// Patch B: remove empty top-level arrays (`materials`, `images`, `textures`,
/// `samplers`) that glTF forbids from a GLB, re-packing its chunks. Any other
/// input is returned unchanged.
pub fn drop_empty_top_level_arrays(glb: Vec<u8>) -> Vec<u8> {
    let rd = |o: usize| glb.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let (Some(0x4654_6C67), Some(jlen), Some(0x4E4F_534A)) = (rd(0), rd(12), rd(16)) else { return glb };
    let Some(json) = glb.get(20..20 + jlen) else { return glb };
    let Ok(mut doc) = serde_json::from_slice::<serde_json::Value>(json) else { return glb };
    let Some(obj) = doc.as_object_mut() else { return glb };
    let before = obj.len();
    obj.retain(|k, v| !(matches!(k.as_str(), "materials" | "images" | "textures" | "samplers") && v.as_array().is_some_and(|a| a.is_empty())));
    if obj.len() == before {
        return glb;
    }
    let mut js = serde_json::to_vec(&doc).unwrap_or_default();
    while js.len() % 4 != 0 {
        js.push(b' ');
    }
    let rest = &glb[20 + jlen..];
    let total = 12 + 8 + js.len() + rest.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(js.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    out.extend_from_slice(&js);
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gltf::{AnimPath, MorphChannel};
    use crate::outfit::{simplify_rig_with, simplify_rig_with_secondary, RigMode};

    fn prim(name: &str, positions: Vec<[f32; 3]>, joints: Vec<[u16; 4]>, weights: Vec<[u8; 4]>, indices: Vec<u32>) -> TriPrim {
        TriPrim {
            name: name.into(),
            material: Some(0),
            positions,
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(joints),
            weights: Some(weights),
            joints1: None,
            weights1: None,
            indices,
            morphs: vec![],
            regions: None,
            tint: None,
        }
    }

    fn t(x: f32, y: f32, z: f32) -> Mat4 {
        Mat4::from_translation(Vec3::new(x, y, z))
    }

    /// A small bust rig shaped like the retail one: `BM_L_Breast` (scaled
    /// body-morph parent) -> `SEC_L_Full_Breast` -> `SEC_L_Mid_Breast`, plus
    /// `BM_L_Bot_Breast` under the full joint, a non-breast `SEC_C_Belly`, and
    /// garment helpers under `SKEL_Spine3`. Groups: 0 body skin (two
    /// triangles: breast and sternum), 1 bikini top (cup vertex with no
    /// breast weight, strap vertex), 2 necklace with a native SEC weight.
    fn bust() -> (Vec<Joint>, Vec<NodeGroup>, Vec<PartRole>) {
        let id = Mat4::IDENTITY.to_cols_array();
        let bm_bind = t(0.08, -0.10, 1.30);
        let bm_pose = t(0.08, -0.11, 1.30) * Mat4::from_scale(Vec3::new(1.1, 1.2, 1.0));
        let joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },                                                       // 0
            Joint { name: "SKEL_Spine3".into(), parent: Some(0), bind: t(0.0, 0.0, 1.30).to_cols_array(), pose: None },                   // 1
            Joint { name: "MH_RibMid".into(), parent: Some(1), bind: t(0.0, -0.05, 1.30).to_cols_array(), pose: None },                   // 2
            Joint { name: "BM_L_Breast".into(), parent: Some(2), bind: bm_bind.to_cols_array(), pose: Some(bm_pose.to_cols_array()) },     // 3
            Joint { name: "SEC_L_Full_Breast".into(), parent: Some(3), bind: bm_bind.to_cols_array(), pose: None },                     // 4
            Joint { name: "SEC_L_Mid_Breast".into(), parent: Some(4), bind: t(0.08, -0.16, 1.30).to_cols_array(), pose: None },           // 5
            Joint { name: "BM_L_Bot_Breast".into(), parent: Some(4), bind: t(0.08, -0.12, 1.26).to_cols_array(), pose: None },            // 6
            Joint { name: "GM_Bra_L_Breast02_C".into(), parent: Some(1), bind: t(0.08, -0.15, 1.31).to_cols_array(), pose: None },        // 7
            Joint { name: "GM_Bra_C_Spine4_C".into(), parent: Some(1), bind: t(0.0, -0.10, 1.32).to_cols_array(), pose: None },           // 8
            Joint { name: "SEC_C_Belly".into(), parent: Some(1), bind: t(0.0, -0.12, 1.05).to_cols_array(), pose: None },                 // 9
        ];
        // skin: a 1 cm breast triangle (0,1,2) on the SEC chain (BM_L_Bot_Breast merges into
        // its SEC_ parent), and a sternum triangle (5,3,4) on the spine with no breast weight
        let skin = prim(
            "skin",
            vec![[0.075, -0.176, 1.305], [0.085, -0.176, 1.305], [0.080, -0.176, 1.295], [0.0, -0.10, 1.34], [0.0, -0.10, 1.26], [0.07, -0.16, 1.26]],
            vec![[4, 5, 0, 0], [6, 4, 0, 0], [4, 2, 0, 0], [1, 0, 0, 0], [1, 0, 0, 0], [2, 0, 0, 0]],
            vec![[128, 127, 0, 0], [200, 55, 0, 0], [128, 127, 0, 0], [255, 0, 0, 0], [255, 0, 0, 0], [255, 0, 0, 0]],
            vec![0, 1, 2, 5, 3, 4],
        );
        // top: v0 cup 2 mm off the breast weighted only to GM_Bra (no breast joint), v1 strap over the sternum, v2 cup edge with a native SEC weight
        let top = prim(
            "top",
            vec![[0.08, -0.178, 1.30], [0.0, -0.105, 1.30], [0.09, -0.172, 1.29]],
            vec![[7, 0, 0, 0], [8, 0, 0, 0], [4, 7, 0, 0]],
            vec![[255, 0, 0, 0], [255, 0, 0, 0], [100, 155, 0, 0]],
            vec![0, 1, 2],
        );
        let necklace = prim("necklace", vec![[0.02, -0.16, 1.30]; 3], vec![[5, 2, 0, 0]; 3], vec![[128, 127, 0, 0]; 3], vec![0, 1, 2]);
        (
            joints,
            vec![
                NodeGroup { name: "hand_fr1_000_nude_cull".into(), prims: vec![skin] },
                NodeGroup { name: "brabikini_fr1_002".into(), prims: vec![top] },
                NodeGroup { name: "necklacependant_fr1_005".into(), prims: vec![necklace] },
            ],
            vec![PartRole::BodySkin, PartRole::BustGarment, PartRole::Other],
        )
    }

    fn names(joints: &[Joint]) -> Vec<&str> {
        joints.iter().map(|j| j.name.as_str()).collect()
    }

    fn infl(p: &TriPrim, v: usize) -> Vec<(u16, u8)> {
        let mut out: Vec<(u16, u8)> = (0..4).map(|k| (p.joints.as_ref().unwrap()[v][k], p.weights.as_ref().unwrap()[v][k])).collect();
        if let (Some(j), Some(w)) = (&p.joints1, &p.weights1) {
            out.extend((0..4).map(|k| (j[v][k], w[v][k])));
        }
        out.retain(|x| x.1 > 0);
        out.sort();
        out
    }

    fn run(on: bool) -> (Vec<Joint>, Vec<NodeGroup>, Option<SecondaryReport>) {
        let (mut j, mut g, roles) = bust();
        let (rep, sec) = simplify_rig_with_secondary(&mut g, &mut j, RigMode::BakedHelpers, on.then_some(roles.as_slice()));
        rep.expect("simplify");
        (j, g, sec)
    }

    #[test]
    fn switch_guard_scopes_and_restores() {
        assert_eq!(current(), Switches::default());
        {
            let _g = enter(Switches { keep_secondary: true, anim_morphs: false });
            assert!(current().keep_secondary);
            {
                let _h = enter(Switches { keep_secondary: false, anim_morphs: true });
                assert_eq!(current(), Switches { keep_secondary: false, anim_morphs: true });
            }
            assert!(current().keep_secondary && !current().anim_morphs);
        }
        assert_eq!(current(), Switches::default());
        // another thread never sees this thread's switches
        let _g = enter(Switches { keep_secondary: true, anim_morphs: true });
        assert_eq!(std::thread::spawn(current).join().unwrap(), Switches::default());
    }

    #[test]
    fn plain_simplify_never_keeps_secondary_joints() {
        let (mut j, mut g, _) = bust();
        let _g = enter(Switches { keep_secondary: true, anim_morphs: true });
        simplify_rig_with(&mut g, &mut j, RigMode::BakedHelpers).unwrap();
        assert!(!names(&j).iter().any(|n| n.starts_with("SEC_")), "the shared reducer ignores the switches");
    }

    #[test]
    fn keeps_only_the_breast_joints_with_unit_binds() {
        let (j, _, sec) = run(true);
        let sec = sec.unwrap();
        let full = j.iter().position(|x| x.name == "SEC_L_Full_Breast").expect("full kept");
        let mid = j.iter().position(|x| x.name == "SEC_L_Mid_Breast").expect("mid kept");
        assert!(!names(&j).contains(&"SEC_C_Belly"), "only the four breast joints");
        assert_eq!(sec.kept_joints, vec!["SEC_L_Full_Breast".to_string(), "SEC_L_Mid_Breast".to_string()]);
        let rib = j.iter().position(|x| x.name == "MH_RibMid").unwrap();
        assert_eq!(j[full].parent, Some(rib));
        assert_eq!(j[mid].parent, Some(full));
        for k in [full, mid] {
            let m = Mat4::from_cols_array(&j[k].bind);
            assert!(j[k].pose.is_none());
            for axis in [m.x_axis, m.y_axis, m.z_axis] {
                assert!((axis.truncate().length() - 1.0).abs() < 1e-5);
            }
        }
        // rest positions equal the no-flag bake
        let (_, g0, _) = run(false);
        let (_, g1, _) = run(true);
        for (a, b) in g0.iter().flat_map(|g| &g.prims).zip(g1.iter().flat_map(|g| &g.prims)) {
            assert_eq!(a.positions, b.positions);
        }
    }

    #[test]
    fn cup_over_breast_takes_skin_weights_and_everything_else_matches_no_flag() {
        let (j, g, sec) = run(true);
        let (j0, g0, _) = run(false);
        let tr = sec.unwrap().transfer;
        let is_breast = |k: u16| is_breast_secondary(&j[k as usize].name);
        let top = &g[1].prims[0];
        // v0 had no breast weight and now rides the breast like the skin under it
        assert!(infl(top, 0).iter().any(|&(k, _)| is_breast(k)), "cup vertex with no SEC weight is included");
        assert!(infl(top, 2).iter().any(|&(k, _)| is_breast(k)));
        // strap over non-breast skin and the necklace: same joints and bytes as without the flag (by name)
        let named = |j: &[Joint], p: &TriPrim, v: usize| { let mut x: Vec<(String, u8)> = infl(p, v).into_iter().map(|(k, w)| (j[k as usize].name.clone(), w)).collect(); x.sort(); x };
        assert_eq!(named(&j, top, 1), named(&j0, &g0[1].prims[0], 1));
        for v in 0..3 {
            assert_eq!(named(&j, &g[2].prims[0], v), named(&j0, &g0[2].prims[0], v), "necklace folded back");
        }
        // body skin keeps its breast weights
        assert!(infl(&g[0].prims[0], 0).iter().all(|&(k, _)| is_breast(k)));
        assert_eq!(tr.transferred, 2);
        assert_eq!(tr.garment_vertices, 3);
        assert_eq!((tr.opposite_side, tr.non_breast_skin, tr.no_skin), (0, 1, 0), "the strap is over the sternum");
        assert_eq!(tr.transferred + tr.opposite_side + tr.non_breast_skin + tr.no_skin, tr.garment_vertices);
        assert_eq!(tr.folded, 3);
        assert_eq!(tr.unmatched, 0);
    }

    #[test]
    fn searches_every_body_skin_primitive() {
        // the breast patch sits in a second body-skin part; the first part has
        // more breast-weighted vertices (unused by its triangles) but only the sternum
        let (mut j, mut g, mut roles) = bust();
        let skin = &g[0].prims[0];
        let mut patch = prim("patch", skin.positions[..3].to_vec(), skin.joints.as_ref().unwrap()[..3].to_vec(), skin.weights.as_ref().unwrap()[..3].to_vec(), vec![0, 1, 2]);
        patch.normals = None;
        g[0].prims[0].indices = vec![5, 3, 4];
        g.push(NodeGroup { name: "bodynipplesgen_fr1_000_regular_ws00_full".into(), prims: vec![patch] });
        roles.push(PartRole::BodySkin);
        let (_, sec) = simplify_rig_with_secondary(&mut g, &mut j, RigMode::BakedHelpers, Some(&roles));
        let tr = sec.unwrap().transfer;
        assert_eq!(tr.transferred, 2, "{tr:?}");
        let top = &g[1].prims[0];
        assert!(infl(top, 0).iter().any(|&(k, _)| is_breast_secondary(&j[k as usize].name)));
    }

    #[test]
    fn garment_far_from_skin_is_reported_and_left_alone() {
        let (mut j, mut g, roles) = bust();
        // move the whole top 20 cm forward: no body skin within 5 cm
        for p in &mut g[1].prims[0].positions {
            p[1] -= 0.20;
        }
        let (j0, g0, _) = {
            let (mut j0, mut g0, _) = bust();
            for p in &mut g0[1].prims[0].positions {
                p[1] -= 0.20;
            }
            simplify_rig_with(&mut g0, &mut j0, RigMode::BakedHelpers).unwrap();
            (j0, g0, ())
        };
        let (_, sec) = simplify_rig_with_secondary(&mut g, &mut j, RigMode::BakedHelpers, Some(&roles));
        let tr = sec.unwrap().transfer;
        assert_eq!((tr.transferred, tr.no_skin, tr.unmatched), (0, 3, 1), "{tr:?}");
        // every top vertex has the no-flag weights (by joint name)
        let named = |j: &[Joint], p: &TriPrim, v: usize| { let mut x: Vec<(String, u8)> = infl(p, v).into_iter().map(|(k, w)| (j[k as usize].name.clone(), w)).collect(); x.sort(); x };
        for v in 0..3 {
            assert_eq!(named(&j, &g[1].prims[0], v), named(&j0, &g0[1].prims[0], v));
        }
    }

    #[test]
    fn without_a_bust_garment_garments_fold_back_and_only_skin_rides() {
        let (mut j, mut g, mut roles) = bust();
        roles[1] = PartRole::Other;
        let (_, sec) = simplify_rig_with_secondary(&mut g, &mut j, RigMode::BakedHelpers, Some(&roles));
        let sec = sec.unwrap();
        assert!(!sec.eligible_pair);
        assert_eq!(sec.transfer.transferred, 0);
        let top = &g[1].prims[0];
        for v in 0..3 {
            assert!(infl(top, v).iter().all(|&(k, _)| !is_breast_secondary(&j[k as usize].name)));
        }
    }

    #[test]
    fn top_follows_a_turned_full_breast() {
        let (j, g, _) = run(true);
        let full = j.iter().position(|x| x.name == "SEC_L_Full_Breast").unwrap();
        let bind_full = Mat4::from_cols_array(&j[full].bind);
        let turn = bind_full * Mat4::from_quat(Quat::from_rotation_x(15f32.to_radians())) * bind_full.inverse();
        let moved = |k: usize| {
            let mut c = Some(k);
            while let Some(i) = c {
                if i == full {
                    return true;
                }
                c = j[i].parent;
            }
            false
        };
        let skin_pt = |p: &TriPrim, v: usize| {
            let mut out = Vec3::ZERO;
            for (k, w) in infl(p, v) {
                let m = if moved(k as usize) { turn } else { Mat4::IDENTITY };
                out += m.transform_point3(Vec3::from_array(p.positions[v])) * (w as f32 / 255.0);
            }
            out
        };
        let (s, top) = (&g[0].prims[0], &g[1].prims[0]);
        // the cup vertex vs the skin surface point it covers (barycentric over the breast triangle)
        let q = Vec3::from_array(top.positions[0]);
        let tri = [0usize, 1, 2].map(|i| Vec3::from_array(s.positions[i]));
        let (_, bary) = closest_point_on_triangle(q, tri[0], tri[1], tri[2]);
        let ds: Vec3 = (0..3).map(|i| (skin_pt(s, i) - tri[i]) * bary[i]).sum();
        let dt = skin_pt(top, 0) - q;
        assert!(ds.length() > 0.002, "the turn moves the skin");
        assert!((ds - dt).length() < 0.002, "top within 2 mm of the skin: {}", (ds - dt).length());
    }

    #[test]
    fn degenerate_first_triangle_never_wins_and_never_gives_joint_zero() {
        // collapsed first edge (a == b), then a valid triangle
        let tris = [[Vec3::ZERO, Vec3::ZERO, Vec3::X], [Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.1, 0.0, 0.0), Vec3::new(0.0, 0.1, 0.0)]];
        let q = Vec3::new(0.02, 0.02, 0.01);
        let (i, b, d) = closest_triangle(q, tris.iter().enumerate(), 0.05).expect("valid triangle found");
        assert_eq!(i, 1);
        assert!(b.iter().all(|x| x.is_finite()) && d.is_finite());
        assert!(closest_triangle(q, tris[..1].iter().enumerate(), 0.05).is_none());
        // NaN or zero totals never fall back onto joint 0
        assert!(quantize_8(&[(5, f32::NAN)]).is_none());
        assert!(quantize_8(&[(5, 0.0)]).is_none());
        // the whole transfer with a degenerate first body triangle
        let (mut j, mut g, roles) = bust();
        let s = &mut g[0].prims[0];
        let k = s.positions.len() as u32;
        s.positions.push([0.08, -0.178, 1.30]);
        s.joints.as_mut().unwrap().push([0, 0, 0, 0]);
        s.weights.as_mut().unwrap().push([255, 0, 0, 0]);
        s.indices = [vec![k, k, 0], s.indices.clone()].concat();
        let (_, sec) = simplify_rig_with_secondary(&mut g, &mut j, RigMode::BakedHelpers, Some(&roles));
        assert!(sec.unwrap().transfer.skipped_triangles >= 1);
        let top = &g[1].prims[0];
        assert!(infl(top, 0).iter().all(|&(k, _)| k != 0), "no weight on joint 0: {:?}", infl(top, 0));
    }

    #[test]
    fn channel_plan_keeps_rebases_or_drops_by_real_frame_change() {
        let id = Mat4::IDENTITY.to_cols_array();
        let old = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },
            Joint { name: "BM_L_Breast".into(), parent: Some(0), bind: t(0.0, 0.1, 0.0).to_cols_array(), pose: None },
            Joint { name: "SEC_L_Full_Breast".into(), parent: Some(1), bind: t(0.0, 0.2, 0.0).to_cols_array(), pose: None },
            Joint { name: "SEC_L_Mid_Breast".into(), parent: Some(2), bind: t(0.0, 0.3, 0.0).to_cols_array(), pose: None },
        ];
        // rigid pruned parent: Full rebased, Mid kept (its parent frame is unchanged)
        let new = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },
            Joint { name: "SEC_L_Full_Breast".into(), parent: Some(0), bind: t(0.0, 0.2, 0.0).to_cols_array(), pose: None },
            Joint { name: "SEC_L_Mid_Breast".into(), parent: Some(1), bind: t(0.0, 0.3, 0.0).to_cols_array(), pose: None },
        ];
        let plan = secondary_channel_plan(&old, &new, &[0, 2, 3]);
        assert!(matches!(plan[0], (1, ChannelAction::Rebase(_))));
        assert_eq!(plan[1], (2, ChannelAction::Keep));
        // scaled parent: dropped
        let mut old_s = old.clone_joints();
        old_s[1].pose = Some((t(0.0, 0.1, 0.0) * Mat4::from_scale(Vec3::new(1.1, 1.2, 1.0))).to_cols_array());
        let plan_s = secondary_channel_plan(&old_s, &new, &[0, 2, 3]);
        assert_eq!(plan_s[0], (1, ChannelAction::Drop));
        // apply: rebased translation lands where the native one did in world space
        let mut chans = vec![
            AnimChannel { joint: 1, path: AnimPath::Translation, times: vec![0.0], values: vec![[0.0, 0.1, 0.0, 0.0]] },
            AnimChannel { joint: 1, path: AnimPath::Scale, times: vec![0.0], values: vec![[1.0, 1.0, 1.0, 0.0]] },
            AnimChannel { joint: 2, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] },
            AnimChannel { joint: 0, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] },
        ];
        // (Full translation rebased; Full scale and Mid rotation kept as they are)
        assert_eq!(apply_channel_plan(&mut chans, &plan), (2, 1, 0));
        assert_eq!(chans.len(), 4);
        assert!((Vec3::new(chans[0].values[0][0], chans[0].values[0][1], chans[0].values[0][2]) - Vec3::new(0.0, 0.2, 0.0)).length() < 1e-6);
        assert_eq!(chans[1].path, AnimPath::Scale);
        // rebased rotation: the joint's world rotation equals the native one
        let qd = Quat::from_rotation_z(0.3);
        let d_rot = Mat4::from_quat(qd);
        let q_native = Quat::from_rotation_x(0.2);
        let mut rc = vec![AnimChannel { joint: 1, path: AnimPath::Rotation, times: vec![0.0], values: vec![[q_native.x, q_native.y, q_native.z, q_native.w]] }];
        apply_channel_plan(&mut rc, &[(1, ChannelAction::Rebase(d_rot.to_cols_array()))]);
        let q_new = Quat::from_xyzw(rc[0].values[0][0], rc[0].values[0][1], rc[0].values[0][2], rc[0].values[0][3]);
        assert!(q_new.angle_between(qd * q_native) < 1e-5);
        // dropped plan: every channel of that joint goes, other joints stay
        let mut cd = vec![
            AnimChannel { joint: 1, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] },
            AnimChannel { joint: 1, path: AnimPath::Translation, times: vec![0.0], values: vec![[0.0, 0.1, 0.0, 0.0]] },
            AnimChannel { joint: 0, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] },
        ];
        assert_eq!(apply_channel_plan(&mut cd, &plan_s), (0, 0, 2));
        assert_eq!(cd.len(), 1);
        // native fallback (no plan): nothing touched
        let mut c2 = vec![AnimChannel { joint: 1, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] }];
        assert_eq!(apply_channel_plan(&mut c2, &[]), (0, 0, 0));
        assert_eq!(c2.len(), 1);
    }

    trait CloneJoints {
        fn clone_joints(&self) -> Vec<Joint>;
    }
    impl CloneJoints for Vec<Joint> {
        fn clone_joints(&self) -> Vec<Joint> {
            self.iter().map(|j| Joint { name: j.name.clone(), parent: j.parent, bind: j.bind, pose: j.pose }).collect()
        }
    }

    #[test]
    fn part_roles_from_names_rigs_and_layers() {
        let bra = vec!["anim/rig/x/garment/surface/Bra_Upper_GarmentSurface_Female".to_string(), "anim/rig/x/garment/bras/Bikini_Bras_Garment_Shapes_Female".to_string()];
        let neck = vec!["anim/rig/x/garment/surface/ChestFront_Upper_GarmentSurface_Female".to_string(), "anim/rig/x/accessory/neckwear/Neckwear_Accessory_Shapes_Female".to_string()];
        let undies = vec!["anim/rig/x/garment/surface/HipsWaistband_Lower_GarmentSurface_Female".to_string()];
        assert_eq!(part_role("hand_fr1_000_nude_cull", &[], Some(false)), PartRole::BodySkin);
        assert_eq!(part_role("brabikini_fr1_002_small_ws00_full", &bra, Some(true)), PartRole::BustGarment);
        assert_eq!(part_role("necklacependant_fr1_005_small_ws02_full", &neck, Some(true)), PartRole::Other);
        assert_eq!(part_role("undiesswimming_fr1_024_compression_hw_full", &undies, Some(true)), PartRole::Other);
        assert_eq!(part_role("feet_fr1_000_nude_cull", &[], Some(false)), PartRole::Other);
        assert_eq!(part_role("brabikini_fr1_002_small_ws00_full", &bra, Some(false)), PartRole::Other, "not a garment layer");
    }

    fn head_and_teeth() -> (Vec<Joint>, Vec<NodeGroup>, Vec<Animation>) {
        let (j, _, _) = bust();
        let tri = |name: &str, morphs: &[&str]| {
            let mut p = prim(name, vec![[0.0, 0.0, 1.6], [0.1, 0.0, 1.6], [0.0, 0.1, 1.6]], vec![[1, 0, 0, 0]; 3], vec![[255, 0, 0, 0]; 3], vec![0, 1, 2]);
            p.normals = Some(vec![[0.0, 0.0, 1.0], [0.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
            p.morphs = morphs.iter().map(|m| (m.to_string(), vec![[0.0, 0.0, 0.01]; 3])).collect();
            p
        };
        let head = tri("head", &["face_000_l_innerbrow_raise", "face_037_jaw_forward", "face_039_jaw_open"]);
        let teeth = tri("teeth", &["face_037_jaw_forward", "face_039_jaw_open"]);
        let body = tri("body", &[]);
        let groups = vec![
            NodeGroup { name: "hand_fr1_000_nude_cull".into(), prims: vec![body] },
            NodeGroup { name: "teethmodular_fr1_000_regular_ws00_full".into(), prims: vec![teeth] },
            NodeGroup { name: "head_fr1_cau_085_m_full".into(), prims: vec![head] },
        ];
        let anims = vec![Animation {
            name: "face".into(),
            channels: vec![],
            morph_channels: vec![
                MorphChannel { group: 2, prim: 0, times: vec![0.0, 1.0], weights: vec![0.0, 0.0, 0.0, 1.0, 0.5, 0.2] },
                MorphChannel { group: 1, prim: 0, times: vec![0.0, 1.0], weights: vec![0.0, 0.0, 0.5, 0.2] },
            ],
        }];
        (j, groups, anims)
    }

    fn glb_json(glb: &[u8]) -> serde_json::Value {
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        assert_eq!(u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize, glb.len(), "GLB length header");
        assert_eq!(jlen % 4, 0);
        serde_json::from_slice(&glb[20..20 + jlen]).unwrap()
    }

    #[test]
    fn retain_morph_driven_keeps_only_animated_prims_and_indices() {
        let (_, mut g, anims) = head_and_teeth();
        assert_eq!(retain_morph_driven(&mut g, &anims), 2);
        assert!(g[0].prims[0].positions.is_empty());
        assert_eq!(g[2].prims[0].morphs[0].0, "face_000_l_innerbrow_raise");
        assert!(g[2].prims[0].material.is_none());
    }

    #[test]
    fn flagged_face_glb_has_unique_names_valid_normals_and_no_empty_arrays() {
        let (j, mut g, anims) = head_and_teeth();
        retain_morph_driven(&mut g, &anims);
        let renamed = unique_aux_morph_names(&mut g);
        assert_eq!(renamed.len(), 2);
        assert_eq!(repair_normals(&mut g), 2);
        let opt = crate::gltf::GlbOptions { animations: &anims, trs_joints: true, skinned_meshes_at_root: true, morph_weights: &[] };
        let raw = crate::gltf::mesh_glb_with("t", &g, &[], &j, serde_json::json!({}), &opt);
        assert!(glb_json(&raw)["materials"].as_array().is_some_and(|a| a.is_empty()), "the shared writer still writes [] (no-flag bytes unchanged)");
        let glb = drop_empty_top_level_arrays(raw.clone());
        let doc = glb_json(&glb);
        assert!(doc.get("materials").is_none());
        assert_eq!(&glb[20 + u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize..], &raw[20 + u32::from_le_bytes(raw[12..16].try_into().unwrap()) as usize..], "BIN chunk unchanged");
        // no duplicate target names across all meshes; head names exact
        let mut all: Vec<String> = Vec::new();
        for m in doc["meshes"].as_array().unwrap() {
            for n in m["extras"]["targetNames"].as_array().unwrap() {
                all.push(n.as_str().unwrap().to_string());
            }
        }
        let uniq: HashSet<&String> = all.iter().collect();
        assert_eq!(uniq.len(), all.len(), "duplicate target names: {all:?}");
        let head = doc["meshes"].as_array().unwrap().iter().find(|m| m["name"] == "head").unwrap();
        assert_eq!(head["extras"]["targetNames"], serde_json::json!(["face_000_l_innerbrow_raise", "face_037_jaw_forward", "face_039_jaw_open"]));
        let teeth = doc["meshes"].as_array().unwrap().iter().find(|m| m["name"] == "teeth").unwrap();
        assert_eq!(teeth["extras"]["targetNames"], serde_json::json!(["teethmodular_face_037_jaw_forward", "teethmodular_face_039_jaw_open"]));
        assert_eq!(doc["animations"][0]["channels"].as_array().unwrap().len(), 2);
        // every normal unit length
        for p in g.iter().flat_map(|g| &g.prims).filter(|p| !p.positions.is_empty()) {
            for n in p.normals.as_ref().unwrap() {
                assert!((Vec3::from_array(*n).length() - 1.0).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn drop_empty_arrays_leaves_other_glbs_alone() {
        let junk = vec![1u8, 2, 3];
        assert_eq!(drop_empty_top_level_arrays(junk.clone()), junk);
    }
}
