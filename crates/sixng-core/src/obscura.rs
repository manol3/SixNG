//! OBSCURA fork patches (see `OBSCURA-PATCHES.md` in the repository root).
//!
//! Two opt-in switches, both off by default so upstream output stays
//! byte-identical unless a flag is given:
//!
//! - **Patch A**, [`keep_secondary`] (`sixng outfit --rig helpers
//!   --keep-secondary`): the baked-helpers rig keeps the `SEC_*` secondary
//!   (breast jiggle) joints with unit-scale binds, and pruned breast garment
//!   helpers (`GM_Bra_L_Breast02_C`, ...) hand their weights to the nearest
//!   same-side `SEC_*` joint, so a top follows the breast it covers.
//! - **Patch B**, [`anim_morphs`] (`sixng outfit --anim-only --anim-morphs`):
//!   an animation-only export keeps the meshes whose morph targets the clips
//!   animate (the head, and teeth when driven), so facial morph-weight curves
//!   survive with their target names instead of being dropped with the meshes.
//!
//! The switches follow the process-wide-plus-thread-override pattern of
//! [`crate::export::rig_mode`] so no exporter signature or struct changes.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::gltf::{AnimChannel, Animation, Joint, NodeGroup};

static KEEP_SECONDARY: AtomicBool = AtomicBool::new(false);
static ANIM_MORPHS: AtomicBool = AtomicBool::new(false);

thread_local! {
    static KEEP_SECONDARY_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    static ANIM_MORPHS_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Restores a thread-local switch override on drop.
pub struct SwitchGuard {
    which: Switch,
    prev: Option<bool>,
}

#[derive(Clone, Copy)]
enum Switch {
    KeepSecondary,
    AnimMorphs,
}

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        match self.which {
            Switch::KeepSecondary => KEEP_SECONDARY_OVERRIDE.with(|c| c.set(self.prev)),
            Switch::AnimMorphs => ANIM_MORPHS_OVERRIDE.with(|c| c.set(self.prev)),
        }
    }
}

/// Patch A: set the process-wide `--keep-secondary` switch.
pub fn set_keep_secondary(on: bool) {
    KEEP_SECONDARY.store(on, Ordering::Relaxed);
}

/// Patch A: whether `--rig helpers` keeps `SEC_*` joints (thread override first).
pub fn keep_secondary() -> bool {
    KEEP_SECONDARY_OVERRIDE.with(|c| c.get()).unwrap_or_else(|| KEEP_SECONDARY.load(Ordering::Relaxed))
}

/// Patch A: override [`keep_secondary`] on this thread until the guard drops.
pub fn enter_keep_secondary(on: bool) -> SwitchGuard {
    let prev = KEEP_SECONDARY_OVERRIDE.with(|c| c.replace(Some(on)));
    SwitchGuard { which: Switch::KeepSecondary, prev }
}

/// Patch B: set the process-wide `--anim-morphs` switch.
pub fn set_anim_morphs(on: bool) {
    ANIM_MORPHS.store(on, Ordering::Relaxed);
}

/// Patch B: whether `--anim-only` keeps the morph-animated meshes (thread override first).
pub fn anim_morphs() -> bool {
    ANIM_MORPHS_OVERRIDE.with(|c| c.get()).unwrap_or_else(|| ANIM_MORPHS.load(Ordering::Relaxed))
}

/// Patch B: override [`anim_morphs`] on this thread until the guard drops.
pub fn enter_anim_morphs(on: bool) -> SwitchGuard {
    let prev = ANIM_MORPHS_OVERRIDE.with(|c| c.replace(Some(on)));
    SwitchGuard { which: Switch::AnimMorphs, prev }
}

/// `SEC_*` secondary-motion joints (`SEC_L_Full_Breast`, `SEC_L_Mid_Breast`, ...).
pub fn is_secondary_bone(name: &str) -> bool {
    name.starts_with("SEC_")
}

/// Pruned garment-morph joints that shape a garment over the breast
/// (`GM_Bra_L_Breast02_C`, `GM_Bra_R_Breast04_I`, ...).
pub fn is_breast_garment_bone(name: &str) -> bool {
    name.starts_with("GM_") && !name.starts_with("GM_CULL_") && name.to_ascii_lowercase().contains("breast")
}

/// Max bind-pose distance (metres) from a breast garment joint to the `SEC_*`
/// joint that takes its weight.
pub const SECONDARY_TARGET_MAX_DIST: f32 = 0.14;

fn side_of(name: &str) -> Option<char> {
    let base = match name.rsplit_once('.') {
        Some((h, t)) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => name,
    };
    if base.contains("_L_") {
        Some('L')
    } else if base.contains("_R_") {
        Some('R')
    } else {
        None
    }
}

/// Patch A: the kept joint (index into the new skeleton, i.e. into `kept_old`)
/// that takes the weights of pruned breast garment joint `old_idx`: the
/// nearest same-side kept `SEC_*` joint within [`SECONDARY_TARGET_MAX_DIST`].
/// `None` for any other joint, a centre joint, or when no `SEC_*` is near,
/// so the caller falls back to the upstream rule.
pub fn secondary_target_for(old_idx: usize, joints: &[Joint], kept_old: &[usize]) -> Option<usize> {
    let name = &joints[old_idx].name;
    if !is_breast_garment_bone(name) {
        return None;
    }
    let side = side_of(name)?;
    let pos = glam::Mat4::from_cols_array(&joints[old_idx].bind).w_axis.truncate();
    if !pos.is_finite() {
        return None;
    }
    let mut best: Option<(usize, f32)> = None;
    for (ni, &oi) in kept_old.iter().enumerate() {
        let j = &joints[oi];
        if !is_secondary_bone(&j.name) || side_of(&j.name) != Some(side) {
            continue;
        }
        let p = glam::Mat4::from_cols_array(&j.bind).w_axis.truncate();
        if !p.is_finite() {
            continue;
        }
        let d = pos.distance(p);
        if best.is_none_or(|(_, bd)| d < bd) {
            best = Some((ni, d));
        }
    }
    best.filter(|&(_, d)| d <= SECONDARY_TARGET_MAX_DIST).map(|(ni, _)| ni)
}

/// Patch A: the primitives that are garments, i.e. carry weight on any
/// garment-morph `GM_*` joint (the body skin carries none). Call with the
/// native skeleton, before the helpers bake remaps the joints.
pub fn garment_prims(groups: &[NodeGroup], joints: &[Joint]) -> HashSet<(usize, usize)> {
    let gm: Vec<bool> = joints.iter().map(|j| j.name.starts_with("GM_")).collect();
    let mut out = HashSet::new();
    for (gi, g) in groups.iter().enumerate() {
        for (pi, p) in g.prims.iter().enumerate() {
            if influences(p).any(|(_, js, ws)| js.iter().zip(ws).any(|(&j, &w)| w > 0 && gm.get(j as usize).copied().unwrap_or(false))) {
                out.insert((gi, pi));
            }
        }
    }
    out
}

/// Max distance (metres) from a garment vertex to the body skin for it to
/// take the skin's weights.
pub const BUST_TRANSFER_MAX_DIST: f32 = 0.05;

/// Patch A, after the helpers bake: every garment vertex that rides a `SEC_*`
/// joint takes the interpolated skin weights of the closest point on the body
/// skin (the non-garment primitive with the most `SEC_*`-weighted vertices),
/// within [`BUST_TRANSFER_MAX_DIST`]. The game's garment helpers over the bust
/// carry part of the cup's weight; once they are pruned, copying the skin's
/// weights is what keeps the cup on the breast when the `SEC_*` joints move.
/// Rest positions are untouched. Returns the number of vertices changed.
pub fn transfer_bust_weights(groups: &mut [NodeGroup], joints: &[Joint], garments: &HashSet<(usize, usize)>) -> usize {
    use glam::Vec3;
    let sec: Vec<bool> = joints.iter().map(|j| is_secondary_bone(&j.name)).collect();
    let on_sec = |js: &[u16; 4], ws: &[u8; 4]| js.iter().zip(ws).any(|(&j, &w)| w > 0 && sec.get(j as usize).copied().unwrap_or(false));
    // the body skin: most SEC_-weighted vertices among non-garment primitives
    let mut source: Option<((usize, usize), usize)> = None;
    for (gi, g) in groups.iter().enumerate() {
        for (pi, p) in g.prims.iter().enumerate() {
            if garments.contains(&(gi, pi)) || p.indices.len() < 3 {
                continue;
            }
            let n = vertex_influences(p).filter(|inf| inf.iter().any(|&(j, w)| w > 0.0 && sec.get(j as usize).copied().unwrap_or(false))).count();
            if n > 0 && source.is_none_or(|(_, bn)| n > bn) {
                source = Some(((gi, pi), n));
            }
        }
    }
    let Some(((sg, sp), _)) = source else { return 0 };
    let src = &groups[sg].prims[sp];
    let src_pos: Vec<Vec3> = src.positions.iter().map(|&p| Vec3::from_array(p)).collect();
    let src_inf: Vec<Vec<(u16, f32)>> = vertex_influences(src).collect();
    let tris: Vec<[usize; 3]> = src
        .indices
        .chunks_exact(3)
        .map(|t| [t[0] as usize, t[1] as usize, t[2] as usize])
        .filter(|t| t.iter().all(|&i| i < src_pos.len()))
        .collect();
    let mut changed = 0usize;
    for (gi, g) in groups.iter_mut().enumerate() {
        for (pi, p) in g.prims.iter_mut().enumerate() {
            if !garments.contains(&(gi, pi)) {
                continue;
            }
            let (Some(js0), Some(ws0)) = (p.joints.as_ref(), p.weights.as_ref()) else { continue };
            let n = p.positions.len();
            if js0.len() != n || ws0.len() != n {
                continue;
            }
            let js1 = p.joints1.as_ref().filter(|v| v.len() == n);
            let ws1 = p.weights1.as_ref().filter(|v| v.len() == n);
            let targets: Vec<usize> = (0..n)
                .filter(|&v| on_sec(&js0[v], &ws0[v]) || js1.zip(ws1).is_some_and(|(j1, w1)| on_sec(&j1[v], &w1[v])))
                .collect();
            if targets.is_empty() {
                continue;
            }
            let mut new_w: Vec<(usize, Vec<(u16, f32)>)> = Vec::new();
            for v in targets {
                let q = Vec3::from_array(p.positions[v]);
                let mut best: Option<(f32, [usize; 3], [f32; 3])> = None;
                for t in &tris {
                    let (a, b, c) = (src_pos[t[0]], src_pos[t[1]], src_pos[t[2]]);
                    let (cp, bary) = closest_point_on_triangle(q, a, b, c);
                    let d = q.distance_squared(cp);
                    if best.is_none_or(|(bd, _, _)| d < bd) {
                        best = Some((d, *t, bary));
                    }
                }
                let Some((d2, t, bary)) = best else { continue };
                if d2.sqrt() > BUST_TRANSFER_MAX_DIST {
                    continue;
                }
                let mut acc: Vec<(u16, f32)> = Vec::with_capacity(12);
                for k in 0..3 {
                    for &(j, w) in &src_inf[t[k]] {
                        let w = w * bary[k];
                        if w <= 0.0 {
                            continue;
                        }
                        match acc.iter_mut().find(|x| x.0 == j) {
                            Some(s) => s.1 += w,
                            None => acc.push((j, w)),
                        }
                    }
                }
                if acc.is_empty() {
                    continue;
                }
                acc.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                acc.truncate(8);
                new_w.push((v, acc));
            }
            if new_w.is_empty() {
                continue;
            }
            let js0 = p.joints.as_mut().unwrap();
            let ws0 = p.weights.as_mut().unwrap();
            let mut j1 = p.joints1.take().filter(|x| x.len() == n).unwrap_or_else(|| vec![[0u16; 4]; n]);
            let mut w1 = p.weights1.take().filter(|x| x.len() == n).unwrap_or_else(|| vec![[0u8; 4]; n]);
            for (v, acc) in new_w {
                let (a, b, c, d) = quantize_8(&acc);
                js0[v] = a;
                ws0[v] = b;
                j1[v] = c;
                w1[v] = d;
                changed += 1;
            }
            if w1.iter().any(|w| w.iter().any(|&x| x > 0)) {
                p.joints1 = Some(j1);
                p.weights1 = Some(w1);
            }
        }
    }
    changed
}

/// All `(set, joints, weights)` rows of a primitive's two influence sets.
fn influences(p: &crate::gltf::TriPrim) -> impl Iterator<Item = (usize, &[u16; 4], &[u8; 4])> + '_ {
    let s0 = p.joints.iter().zip(p.weights.iter()).flat_map(|(j, w)| j.iter().zip(w.iter())).map(|(j, w)| (0usize, j, w));
    let s1 = p.joints1.iter().zip(p.weights1.iter()).flat_map(|(j, w)| j.iter().zip(w.iter())).map(|(j, w)| (1usize, j, w));
    s0.chain(s1)
}

/// Per vertex, its non-zero influences as `(joint, weight 0..1)`.
fn vertex_influences(p: &crate::gltf::TriPrim) -> impl Iterator<Item = Vec<(u16, f32)>> + '_ {
    let n = p.positions.len();
    (0..n).map(move |v| {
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
}

/// Up to 8 sorted influences to bytes summing to 255 (largest remainder),
/// split across `JOINTS_0/WEIGHTS_0` and `JOINTS_1/WEIGHTS_1`.
fn quantize_8(raw: &[(u16, f32)]) -> ([u16; 4], [u8; 4], [u16; 4], [u8; 4]) {
    let k = raw.len().min(8);
    let total: f32 = raw[..k].iter().map(|x| x.1.max(0.0)).sum();
    let mut js = [0u16; 8];
    let mut ws = [0u8; 8];
    if total <= 0.0 || k == 0 {
        ws[0] = 255;
    } else {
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
    }
    for i in 0..8 {
        if ws[i] == 0 {
            js[i] = 0;
        }
    }
    (
        [js[0], js[1], js[2], js[3]],
        [ws[0], ws[1], ws[2], ws[3]],
        [js[4], js[5], js[6], js[7]],
        [ws[4], ws[5], ws[6], ws[7]],
    )
}

/// Closest point on triangle `abc` to `p` and its barycentric weights
/// (Ericson, Real-Time Collision Detection, 5.1.5).
fn closest_point_on_triangle(p: glam::Vec3, a: glam::Vec3, b: glam::Vec3, c: glam::Vec3) -> (glam::Vec3, [f32; 3]) {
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
    if denom.abs() < 1e-20 {
        return (a, [1.0, 0.0, 0.0]);
    }
    let v = vb / denom;
    let w = vc / denom;
    (a + ab * v + ac * w, [1.0 - v - w, v, w])
}

/// Patch A: drop clip channels on `SEC_*` joints. Their keys are local to the
/// native parent (`BM_*_Breast`), which the helpers rig removes, so applied to
/// the re-parented unit-scale joint they would misplace it. Returns how many
/// channels were dropped.
pub fn drop_secondary_channels(channels: &mut Vec<AnimChannel>, joints: &[Joint]) -> usize {
    let before = channels.len();
    channels.retain(|ch| joints.get(ch.joint).is_none_or(|j| !is_secondary_bone(&j.name)));
    before - channels.len()
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gltf::{AnimPath, MorphChannel, TriPrim};
    use crate::outfit::bake_rig_with_helpers;
    use glam::{Mat4, Quat, Vec3};

    fn prim(name: &str, positions: Vec<[f32; 3]>, joints: Vec<[u16; 4]>, weights: Vec<[u8; 4]>) -> TriPrim {
        let n = positions.len();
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
            indices: (0..n as u32).collect(),
            morphs: vec![],
            regions: None,
            tint: None,
        }
    }

    /// A small bust rig shaped like the retail one: `BM_L_Breast` (scaled
    /// body-morph parent) -> `SEC_L_Full_Breast` -> `SEC_L_Mid_Breast`, plus
    /// `BM_L_Bot_Breast` under the full joint and a garment helper
    /// `GM_Bra_L_Breast02_C` under `SKEL_Spine3`.
    fn bust() -> (Vec<Joint>, Vec<NodeGroup>) {
        let id = Mat4::IDENTITY.to_cols_array();
        let t = |x: f32, y: f32, z: f32| Mat4::from_translation(Vec3::new(x, y, z));
        let bm_bind = t(0.08, -0.10, 1.30);
        let bm_pose = t(0.08, -0.11, 1.30) * Mat4::from_scale(Vec3::new(1.1, 1.2, 1.0));
        let joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },                                         // 0
            Joint { name: "SKEL_Spine3".into(), parent: Some(0), bind: t(0.0, 0.0, 1.30).to_cols_array(), pose: None },      // 1
            Joint { name: "MH_RibMid".into(), parent: Some(1), bind: t(0.0, -0.05, 1.30).to_cols_array(), pose: None },      // 2
            Joint { name: "BM_L_Breast".into(), parent: Some(2), bind: bm_bind.to_cols_array(), pose: Some(bm_pose.to_cols_array()) }, // 3
            Joint { name: "SEC_L_Full_Breast".into(), parent: Some(3), bind: bm_bind.to_cols_array(), pose: Some(bm_pose.to_cols_array()) }, // 4
            Joint { name: "SEC_L_Mid_Breast".into(), parent: Some(4), bind: t(0.08, -0.16, 1.30).to_cols_array(), pose: None }, // 5
            Joint { name: "BM_L_Bot_Breast".into(), parent: Some(4), bind: t(0.08, -0.12, 1.26).to_cols_array(), pose: None }, // 6
            Joint { name: "GM_Bra_L_Breast02_C".into(), parent: Some(1), bind: t(0.08, -0.15, 1.31).to_cols_array(), pose: None }, // 7
            Joint { name: "GM_Bra_C_Spine4_C".into(), parent: Some(1), bind: t(0.0, -0.10, 1.32).to_cols_array(), pose: None }, // 8
        ];
        let skin = prim(
            "skin",
            vec![[0.08, -0.16, 1.30], [0.08, -0.12, 1.26], [0.0, -0.10, 1.32]],
            vec![[4, 5, 0, 0], [6, 0, 0, 0], [1, 0, 0, 0]],
            vec![[128, 127, 0, 0], [255, 0, 0, 0], [255, 0, 0, 0]],
        );
        let top = prim(
            "top",
            vec![[0.08, -0.165, 1.30], [0.08, -0.125, 1.26], [0.0, -0.105, 1.32]],
            vec![[7, 0, 0, 0], [7, 6, 0, 0], [8, 0, 0, 0]],
            vec![[255, 0, 0, 0], [128, 127, 0, 0], [255, 0, 0, 0]],
        );
        (joints, vec![NodeGroup { name: "skin".into(), prims: vec![skin] }, NodeGroup { name: "top".into(), prims: vec![top] }])
    }

    fn names(joints: &[Joint]) -> Vec<&str> {
        joints.iter().map(|j| j.name.as_str()).collect()
    }

    #[test]
    fn default_helpers_rig_is_unchanged_without_the_switch() {
        let _g = enter_keep_secondary(false);
        let (mut j, mut g) = bust();
        bake_rig_with_helpers(&mut g, &mut j).expect("simplify");
        assert!(!names(&j).iter().any(|n| n.starts_with("SEC_")));
        // the pruned garment joint goes to the upstream target, not a SEC_ joint
        let top = &g[1].prims[0];
        let tgt = top.joints.as_ref().unwrap()[0][0] as usize;
        assert!(!j[tgt].name.starts_with("SEC_"));
    }

    #[test]
    fn keep_secondary_keeps_sec_joints_with_unit_binds_and_moves_bra_weights() {
        let _g = enter_keep_secondary(true);
        let (mut j, mut g) = bust();
        let skin_before = g[0].prims[0].positions.clone();
        bake_rig_with_helpers(&mut g, &mut j).expect("simplify");
        let full = j.iter().position(|x| x.name == "SEC_L_Full_Breast").expect("SEC_L_Full_Breast kept");
        let mid = j.iter().position(|x| x.name == "SEC_L_Mid_Breast").expect("SEC_L_Mid_Breast kept");
        let rib = j.iter().position(|x| x.name == "MH_RibMid").unwrap();
        assert_eq!(j[full].parent, Some(rib), "re-parented past the pruned BM_L_Breast");
        assert_eq!(j[mid].parent, Some(full));
        for k in [full, mid] {
            let m = Mat4::from_cols_array(&j[k].bind);
            assert!(j[k].pose.is_none());
            for axis in [m.x_axis, m.y_axis, m.z_axis] {
                assert!((axis.truncate().length() - 1.0).abs() < 1e-5, "{} not unit scale", j[k].name);
            }
        }
        // skin stays on the SEC_ chain (BM_L_Bot_Breast merges into its SEC_ parent)
        let skin = &g[0].prims[0];
        assert_eq!(skin.joints.as_ref().unwrap()[1][0] as usize, full);
        // the cup vertex rides the SEC_ chain with the skin's weights; the centre one does not
        let top = &g[1].prims[0];
        let tj = top.joints.as_ref().unwrap();
        let tw = top.weights.as_ref().unwrap();
        assert!((0..4).any(|k| tw[0][k] > 0 && j[tj[0][k] as usize].name.starts_with("SEC_")));
        assert_eq!(tw[0].iter().map(|&x| x as u32).sum::<u32>() + top.weights1.as_ref().map_or(0, |w| w[0].iter().map(|&x| x as u32).sum()), 255);
        assert!(j[tj[2][0] as usize].name.starts_with("SKEL_") || j[tj[2][0] as usize].name.starts_with("MH_"));
        // rest shape: the same bake as without the switch
        let (mut j2, mut g2) = bust();
        {
            let _off = enter_keep_secondary(false);
            bake_rig_with_helpers(&mut g2, &mut j2).unwrap();
        }
        for (a, b) in g[0].prims[0].positions.iter().zip(&g2[0].prims[0].positions) {
            assert!(Vec3::from_array(*a).distance(Vec3::from_array(*b)) < 1e-6);
        }
        assert_ne!(skin_before, g[0].prims[0].positions, "body shape baked");
    }

    #[test]
    fn keep_secondary_top_follows_a_turned_full_breast() {
        // Linear-blend skinning with unit binds: turn SEC_L_Full_Breast and
        // check the top vertex over the breast moves with the skin under it.
        let _g = enter_keep_secondary(true);
        let (mut j, mut g) = bust();
        bake_rig_with_helpers(&mut g, &mut j).unwrap();
        let full = j.iter().position(|x| x.name == "SEC_L_Full_Breast").unwrap();
        let bind_full = Mat4::from_cols_array(&j[full].bind);
        let turn = bind_full * Mat4::from_quat(Quat::from_rotation_x(15f32.to_radians())) * bind_full.inverse();
        // world skin matrix per joint: turn for the full joint and its descendants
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
            let js = p.joints.as_ref().unwrap()[v];
            let ws = p.weights.as_ref().unwrap()[v];
            let mut out = Vec3::ZERO;
            for k in 0..4 {
                let m = if moved(js[k] as usize) { turn } else { Mat4::IDENTITY };
                out += m.transform_point3(Vec3::from_array(p.positions[v])) * (ws[k] as f32 / 255.0);
            }
            out
        };
        let (s, t) = (&g[0].prims[0], &g[1].prims[0]);
        let ds = skin_pt(s, 0) - Vec3::from_array(s.positions[0]);
        let dt = skin_pt(t, 0) - Vec3::from_array(t.positions[0]);
        assert!(ds.length() > 0.002, "the turn moves the skin");
        assert!((ds - dt).length() < 0.002, "top within 2 mm of skin: {}", (ds - dt).length());
    }

    #[test]
    fn breast_garment_joint_targets_nearest_same_side_sec_joint() {
        let (j, _) = bust();
        let kept_old = vec![0, 1, 2, 4, 5];
        // GM_Bra_L_Breast02_C sits 1.4 cm from SEC_L_Mid_Breast (new index 4)
        assert_eq!(secondary_target_for(7, &j, &kept_old), Some(4));
        // centre and non-breast joints keep the upstream rule
        assert_eq!(secondary_target_for(8, &j, &kept_old), None);
        assert_eq!(secondary_target_for(2, &j, &kept_old), None);
        assert!(garment_prims(&bust().1, &j).contains(&(1, 0)));
        assert!(!garment_prims(&bust().1, &j).contains(&(0, 0)));
    }

    #[test]
    fn closest_point_barycentric_is_exact_inside_and_on_edges() {
        let (a, b, c) = (Vec3::ZERO, Vec3::X, Vec3::Y);
        let (p, w) = closest_point_on_triangle(Vec3::new(0.25, 0.25, 0.3), a, b, c);
        assert!(p.distance(Vec3::new(0.25, 0.25, 0.0)) < 1e-6);
        assert!((w[0] - 0.5).abs() < 1e-6 && (w[1] - 0.25).abs() < 1e-6 && (w[2] - 0.25).abs() < 1e-6);
        let (p, _) = closest_point_on_triangle(Vec3::new(2.0, -1.0, 0.0), a, b, c);
        assert!(p.distance(Vec3::X) < 1e-6);
        let (_, a8, _, b8) = quantize_8(&[(3, 0.5), (4, 0.25), (5, 0.25)]);
        assert_eq!(a8.iter().map(|&x| x as u32).sum::<u32>() + b8.iter().map(|&x| x as u32).sum::<u32>(), 255);
    }

    #[test]
    fn drop_secondary_channels_only_drops_sec_joints() {
        let (j, _) = bust();
        let ch = |joint| AnimChannel { joint, path: AnimPath::Rotation, times: vec![0.0], values: vec![[0.0, 0.0, 0.0, 1.0]] };
        let mut chans = vec![ch(1), ch(4), ch(5), ch(2)];
        assert_eq!(drop_secondary_channels(&mut chans, &j), 2);
        assert_eq!(chans.iter().map(|c| c.joint).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn retain_morph_driven_keeps_only_animated_prims_and_indices() {
        let (_, mut g) = bust();
        g[1].prims.push(prim("head", vec![[0.0, 0.0, 1.6]; 3], vec![[0, 0, 0, 0]; 3], vec![[255, 0, 0, 0]; 3]));
        g[1].prims[1].morphs = vec![("face_000_l_innerbrow_raise".into(), vec![[0.0, 0.0, 0.01]; 3])];
        let anims = vec![Animation {
            name: "face".into(),
            channels: vec![],
            morph_channels: vec![MorphChannel { group: 1, prim: 1, times: vec![0.0, 1.0], weights: vec![0.0, 1.0] }],
        }];
        assert_eq!(retain_morph_driven(&mut g, &anims), 1);
        assert!(g[0].prims[0].positions.is_empty() && g[1].prims[0].positions.is_empty());
        assert_eq!(g[1].prims.len(), 2, "indices stay valid");
        assert_eq!(g[1].prims[1].morphs[0].0, "face_000_l_innerbrow_raise");
        assert!(g[1].prims[1].material.is_none());
    }

    #[test]
    fn anim_only_glb_keeps_morph_channels_with_target_names() {
        let (j, mut g) = bust();
        g[1].prims.push(prim("head", vec![[0.0, 0.0, 1.6], [0.1, 0.0, 1.6], [0.0, 0.1, 1.6]], vec![[1, 0, 0, 0]; 3], vec![[255, 0, 0, 0]; 3]));
        g[1].prims[1].morphs = vec![
            ("face_000_l_innerbrow_raise".into(), vec![[0.0, 0.0, 0.01]; 3]),
            ("face_001_r_innerbrow_raise".into(), vec![[0.0, 0.0, 0.01]; 3]),
        ];
        let anims = vec![Animation {
            name: "face".into(),
            channels: vec![],
            morph_channels: vec![MorphChannel { group: 1, prim: 1, times: vec![0.0, 1.0], weights: vec![0.0, 0.2, 1.0, 0.5] }],
        }];
        retain_morph_driven(&mut g, &anims);
        let opt = crate::gltf::GlbOptions { animations: &anims, trs_joints: true, skinned_meshes_at_root: true, morph_weights: &[] };
        let glb = crate::gltf::mesh_glb_with("t", &g, &[], &j, serde_json::json!({}), &opt);
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        let meshes = doc["meshes"].as_array().unwrap();
        assert_eq!(meshes.len(), 1, "only the morph-driven mesh is written");
        assert_eq!(meshes[0]["extras"]["targetNames"][0], "face_000_l_innerbrow_raise");
        let chans = doc["animations"][0]["channels"].as_array().unwrap();
        assert_eq!(chans.len(), 1);
        assert_eq!(chans[0]["target"]["path"], "weights");
    }
}
