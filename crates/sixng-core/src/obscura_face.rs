//! OBSCURA patch F (faces). Two `sixng outfit` switches for `--anim-only
//! --anim-morphs` face clips, both off by default (no output changes without
//! them):
//!
//! * `--face-layers <SPEC>`: merge several face clips at the level of the
//!   game's facial controls and run the merged controls through the head's
//!   expression solver once, so the correctives see the real combined
//!   expression. One glTF animation, `face_layers`, replaces the per-clip ones.
//! * `--anim-sibling-meshes`: make each skinned mesh node a child of the root
//!   joint's (non-joint) parent. Unreal 5.9's glTF reader keeps a skinned
//!   mesh's morph-weight channels only in that layout.
//!
//! SPEC is `;`-separated `role[:at]=<dictionary>/<clip>` items plus
//! `length=<seconds>` and optional `fps=<n>` (60 by default). Roles:
//! `base` (at most one: the mood; `at` = start time inside the clip; loops),
//! `gaze` (at most one: owns `face_l_eye` and `face_r_eye`; `at` = start time
//! inside the clip; loops) and `blink` (any number: `at` = the shot time the
//! blink starts). Every clip named must also be given with `--clip`.
//!
//! Merge policy (ours; the game's own blend priority is not decoded):
//! every control comes from the base layer; the gaze layer replaces the two
//! eye controls; during a blink each signed eyelid control (negative closes,
//! positive widens) blends from the base value toward the blink's value with
//! the weight `e = |blink| / max|blink|`, so the blink's authored close peak
//! is held exactly (e = 1) and the lid returns to the base as the blink opens.
//!
//! Lid recipe (ours, OBSCURA lids step): `lids=<l>,<r>` gives a per-eye
//! squint (`face_l_eye_squint`, `face_r_eye_squint`) for every blink, and
//! `blink:<start>@<l>,<r>=<clip>` gives one blink its own. Over each blink the
//! squint control blends from the base toward `max(base, amount)` with that
//! side's eyelid weight `e`, so at full close it reads `max(base, amount)`:
//! a mood that already squints that much gets nothing added, and outside the
//! blinks the control is the base's. It goes through the solver with the rest,
//! so the close-plus-squint correctives fire. No `lids` item and no per-blink
//! amount (or all amounts zero): the merge is unchanged.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;

use crate::anim::{Clip, ClipDictionary, ClipTrack};
use crate::gltf::{Animation, Joint, NodeGroup};

/// The patch F switches of one outfit export.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FaceSwitches {
    /// `--anim-sibling-meshes`.
    pub sibling_meshes: bool,
    /// `--face-layers <SPEC>`.
    pub layers: Option<String>,
}

thread_local! {
    static FACE: RefCell<FaceSwitches> = RefCell::new(FaceSwitches::default());
}

/// Scope of [`enter`]; restores the previous switches on drop. Not `Send`.
#[must_use = "the switches are reset when the guard drops"]
pub struct FaceGuard {
    prev: FaceSwitches,
    _not_send: PhantomData<*const ()>,
}

impl Drop for FaceGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.prev);
        FACE.with(|c| *c.borrow_mut() = prev);
    }
}

/// Set the patch F switches for outfit exports on this thread until the guard drops.
pub fn enter(sw: FaceSwitches) -> FaceGuard {
    let prev = FACE.with(|c| std::mem::replace(&mut *c.borrow_mut(), sw));
    FaceGuard { prev, _not_send: PhantomData }
}

/// The patch F switches of this thread.
pub(crate) fn current() -> FaceSwitches {
    FACE.with(|c| c.borrow().clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Base,
    Gaze,
    Blink,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub role: Role,
    pub clip: String,
    pub at: f32,
    /// A blink's own lid recipe `[left, right]` (`blink:<start>@<l>,<r>`).
    pub squint: Option<[f32; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayerSpec {
    pub layers: Vec<Layer>,
    pub length: f32,
    pub fps: f32,
    /// `lids=<l>,<r>`: the squint per eye at every blink's full close (0 = none).
    pub lids: [f32; 2],
}

/// `<l>,<r>`: two lid amounts, each finite and in 0..=2.
fn lid_pair(item: &str, v: &str) -> Result<[f32; 2], String> {
    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        return Err(format!("face layer `{item}`: expected <left>,<right>"));
    }
    let mut out = [0.0f32; 2];
    for (o, p) in out.iter_mut().zip(&parts) {
        *o = p.parse::<f32>().map_err(|e| format!("face layer `{item}`: `{p}`: {e}"))?;
        if !(o.is_finite() && (0.0..=2.0).contains(o)) {
            return Err(format!("face layer `{item}`: lid amounts must be in 0..=2"));
        }
    }
    Ok(out)
}

/// Parse a `--face-layers` SPEC (see the module docs).
pub fn parse_spec(s: &str) -> Result<LayerSpec, String> {
    let mut layers = Vec::new();
    let (mut length, mut fps, mut lids) = (None, 60.0f32, [0.0f32; 2]);
    for item in s.split(';').map(str::trim).filter(|i| !i.is_empty()) {
        let (key, value) = item.split_once('=').ok_or_else(|| format!("face layer `{item}`: expected role[:at]=<dictionary>/<clip>"))?;
        let (role, at, squint) = match key.trim().split_once(':') {
            Some((r, a)) => {
                let (a, sq) = match a.split_once('@') {
                    Some((a, sq)) => (a, Some(lid_pair(item, sq)?)),
                    None => (a, None),
                };
                (r.trim(), Some(a.trim().parse::<f32>().map_err(|e| format!("face layer `{item}`: time `{a}`: {e}"))?), sq)
            }
            None => (key.trim(), None, None),
        };
        if squint.is_some() && role != "blink" {
            return Err(format!("face layer `{item}`: only a blink takes its own lid amounts (@<l>,<r>)"));
        }
        let num = |v: &str| v.trim().parse::<f32>().map_err(|e| format!("face layer `{item}`: {e}"));
        match role {
            "length" => length = Some(num(value)?),
            "fps" => fps = num(value)?,
            "lids" => lids = lid_pair(item, value)?,
            "base" | "gaze" | "blink" => {
                let role = match role {
                    "base" => Role::Base,
                    "gaze" => Role::Gaze,
                    _ => Role::Blink,
                };
                let clip = value.trim().to_string();
                if !clip.contains('/') {
                    return Err(format!("face layer `{item}`: the clip must be <dictionary>/<clip>"));
                }
                layers.push(Layer { role, clip, at: at.unwrap_or(0.0), squint });
            }
            other => return Err(format!("face layer role `{other}`: use base, gaze, blink, lids, length or fps")),
        }
    }
    let length = length.ok_or("--face-layers needs length=<seconds>")?;
    if !(length > 0.0 && length.is_finite()) || !(fps > 0.0 && fps <= 240.0) {
        return Err(format!("--face-layers: length {length} and fps {fps} must be positive (fps at most 240)"));
    }
    if layers.is_empty() {
        return Err("--face-layers names no clip".into());
    }
    for role in [Role::Base, Role::Gaze] {
        if layers.iter().filter(|l| l.role == role).count() > 1 {
            return Err(format!("--face-layers: at most one {role:?} layer"));
        }
    }
    if layers.iter().any(|l| !(l.at.is_finite() && l.at >= 0.0)) {
        return Err("--face-layers: every time must be zero or more".into());
    }
    Ok(LayerSpec { layers, length, fps, lids })
}

fn h(name: &str) -> u32 {
    crate::meta7a::joaat(name)
}

/// The control's value at `t` (linear between keys, clamped at the ends).
fn sample(tr: &ClipTrack, t: f32) -> [f32; 2] {
    let n = tr.times.len().min(tr.values.len());
    if n == 0 {
        return [0.0, 0.0];
    }
    let i = tr.times[..n].partition_point(|&x| x <= t);
    if i == 0 {
        return [tr.values[0][0], tr.values[0][1]];
    }
    if i >= n {
        return [tr.values[n - 1][0], tr.values[n - 1][1]];
    }
    let k = ((t - tr.times[i - 1]) / (tr.times[i] - tr.times[i - 1]).max(1e-9)).clamp(0.0, 1.0);
    let (a, b) = (tr.values[i - 1], tr.values[i]);
    [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k]
}

fn looped(t: f32, duration: f32) -> f32 {
    if duration > 1e-6 { t.rem_euclid(duration) } else { 0.0 }
}

/// One layer's control tracks and its clip duration.
pub struct LayerTracks<'a> {
    pub layer: &'a Layer,
    pub tracks: Vec<ClipTrack>,
    pub duration: f32,
}

/// Merge the layers' controls on a uniform time line (see the module docs).
/// Returns the merged tracks and a report with the per-frame eye and eyelid controls.
pub fn merge_controls(spec: &LayerSpec, inputs: &[LayerTracks]) -> (Vec<ClipTrack>, serde_json::Value) {
    let eyes = [h("face_l_eye"), h("face_r_eye")];
    let lids = [h("face_l_eyelid"), h("face_r_eyelid")];
    let squints = [h("face_l_eye_squint"), h("face_r_eye_squint")];
    let n = (spec.length * spec.fps).round() as usize + 1;
    let times: Vec<f32> = (0..n).map(|i| i as f32 / spec.fps).collect();
    let base = inputs.iter().find(|l| l.layer.role == Role::Base);
    let gaze = inputs.iter().find(|l| l.layer.role == Role::Gaze);
    let blinks: Vec<&LayerTracks> = inputs.iter().filter(|l| l.layer.role == Role::Blink).collect();
    let mut hashes: BTreeSet<u32> = base.map(|b| b.tracks.iter().map(|t| t.bone).collect()).unwrap_or_default();
    if let Some(g) = gaze {
        hashes.extend(g.tracks.iter().map(|t| t.bone).filter(|b| eyes.contains(b)));
    }
    for b in &blinks {
        hashes.extend(b.tracks.iter().map(|t| t.bone).filter(|x| lids.contains(x)));
    }
    fn find<'t>(l: &'t LayerTracks, hash: u32) -> Option<&'t ClipTrack> {
        l.tracks.iter().find(|t| t.bone == hash)
    }
    // the lid recipe: each blink's squint amount per side (its own, else `lids`)
    let amount = |b: &LayerTracks, side: usize| b.layer.squint.map_or(spec.lids[side], |s| s[side]);
    let lid_recipe = blinks.iter().any(|b| amount(b, 0) > 0.0 || amount(b, 1) > 0.0);
    for side in 0..2 {
        if blinks.iter().any(|b| amount(b, side) > 0.0) {
            hashes.insert(squints[side]);
        }
    }
    // a blink's eyelid weight e at shot time t on one side (None outside it or without a close)
    let blink_e = |b: &LayerTracks, lid: u32, t: f32| -> Option<f32> {
        let local = t - b.layer.at;
        if !(0.0..=b.duration).contains(&local) {
            return None;
        }
        let bt = find(b, lid)?;
        let peak = bt.values.iter().map(|x| x[0].abs()).fold(0.0f32, f32::max);
        if peak < 1e-6 {
            return None;
        }
        Some((sample(bt, local)[0].abs() / peak).clamp(0.0, 1.0))
    };
    let mut out = Vec::new();
    let mut report_series: HashMap<&'static str, Vec<[f32; 2]>> = HashMap::new();
    let mut envelope = vec![0.0f32; n];
    for &hash in &hashes {
        let base_tr = base.and_then(|b| find(b, hash));
        let gaze_tr = gaze.filter(|_| eyes.contains(&hash)).and_then(|g| find(g, hash));
        let mut values = Vec::with_capacity(n);
        for (i, &t) in times.iter().enumerate() {
            let mut v = match (gaze_tr, base_tr) {
                (Some(g), _) => sample(g, looped(t + gaze.unwrap().layer.at, gaze.unwrap().duration)),
                (None, Some(b)) => sample(b, looped(t + base.unwrap().layer.at, base.unwrap().duration)),
                (None, None) => [0.0, 0.0],
            };
            if lids.contains(&hash) {
                for b in &blinks {
                    let Some(e) = blink_e(b, hash, t) else { continue };
                    let bv = sample(find(b, hash).unwrap(), t - b.layer.at);
                    v[0] = (1.0 - e) * v[0] + e * bv[0];
                    envelope[i] = envelope[i].max(e);
                }
            }
            if let Some(side) = squints.iter().position(|&s| s == hash) {
                for b in &blinks {
                    let s = amount(b, side);
                    if s <= 0.0 {
                        continue;
                    }
                    let Some(e) = blink_e(b, lids[side], t) else { continue };
                    v[0] = (1.0 - e) * v[0] + e * v[0].max(s);
                }
            }
            values.push([v[0], v[1], 0.0, 0.0]);
        }
        let key: Option<&'static str> = match hash {
            x if x == eyes[0] => Some("face_l_eye"),
            x if x == eyes[1] => Some("face_r_eye"),
            x if x == lids[0] => Some("face_l_eyelid"),
            x if x == lids[1] => Some("face_r_eyelid"),
            x if x == squints[0] => Some("face_l_eye_squint"),
            x if x == squints[1] => Some("face_r_eye_squint"),
            _ => None,
        };
        if let Some(k) = key {
            report_series.insert(k, values.iter().map(|v| [v[0], v[1]]).collect());
        }
        out.push(ClipTrack { bone: hash, kind: crate::facecontrols::FACIAL_TRANSLATION, times: times.clone(), values });
    }
    let round = |x: f32| (x * 1e5).round() / 1e5;
    let mut report = serde_json::json!({
        "policy": "base layer for every control; the gaze layer replaces face_l_eye and face_r_eye; during a blink each signed eyelid control blends from the base toward the blink with e = |blink| / max|blink| (the close peak is held, then the lid returns to the base)",
        "layers": spec.layers.iter().map(|l| serde_json::json!({"role": format!("{:?}", l.role).to_lowercase(), "clip": l.clip, "at": l.at})).collect::<Vec<_>>(),
        "length": spec.length, "fps": spec.fps, "frames": n, "controls": out.len(),
        "times": times.iter().map(|&t| round(t)).collect::<Vec<_>>(),
        "blink_envelope": envelope.iter().map(|&x| round(x)).collect::<Vec<_>>(),
    });
    if lid_recipe {
        report["policy"] = serde_json::json!(format!("{} Lid recipe (ours): over each blink each eye's squint control blends from the base toward max(base, amount) with that side's eyelid weight, so a full close holds max(base, amount) and a mood's own squint is never added twice.", report["policy"].as_str().unwrap_or_default()));
        report["lids"] = serde_json::json!({
            "default": spec.lids,
            "blinks": blinks.iter().map(|b| serde_json::json!({"at": b.layer.at, "squint": [amount(b, 0), amount(b, 1)], "own": b.layer.squint.is_some()})).collect::<Vec<_>>(),
        });
    }
    for (k, v) in report_series {
        report[k] = serde_json::json!(v.iter().map(|x| [round(x[0]), round(x[1])]).collect::<Vec<_>>());
    }
    (out, report)
}

/// The `face_layers` animation: merged controls through the facial rigs (bone
/// channels) and the head's expression solver (morph-weight channels).
pub fn layered_animation(
    spec: &str,
    clips: &[(&ClipDictionary, &Clip)],
    joints: &[Joint],
    groups: &[NodeGroup],
    rigs: Option<&[&crate::bodyshape::Rig]>,
    solver: Option<&crate::facegraph::FaceSolver>,
) -> Result<(Animation, serde_json::Value), String> {
    let spec = parse_spec(spec)?;
    let mut inputs = Vec::new();
    for l in &spec.layers {
        let (d, c) = clips
            .iter()
            .find(|(d, c)| format!("{}/{}", d.name, c.short_name()) == l.clip)
            .ok_or_else(|| format!("face layer clip {} is not among the --clip clips", l.clip))?;
        let tracks = crate::anim::clip_facial_controls(d, c);
        if tracks.is_empty() {
            return Err(format!("face layer clip {} has no facial controls", l.clip));
        }
        inputs.push(LayerTracks { layer: l, tracks, duration: c.duration });
    }
    let solver = solver.ok_or("--face-layers: no expression solver for this head")?;
    let (controls, mut report) = merge_controls(&spec, &inputs);
    let mut channels = Vec::new();
    let mut morph_channels = Vec::new();
    if let Some(r) = rigs {
        if let Some(fr) = crate::outfit::add_facial_rigs_from(&mut channels, &controls, joints, r) {
            report["facial_rig"] = fr;
        }
    }
    let fe = crate::outfit::add_facial_expressions_from(&mut morph_channels, groups, &controls, solver, false)
        .ok_or("--face-layers: the solver read none of the merged controls")?;
    report["facial_expressions"] = fe;
    report["bone_channels"] = channels.len().into();
    report["morph_channels"] = morph_channels.len().into();
    Ok((Animation { name: "face_layers".into(), channels, morph_channels }, report))
}

fn rewrite_json(glb: Vec<u8>, f: impl FnOnce(&mut serde_json::Value) -> bool) -> Vec<u8> {
    let rd = |o: usize| glb.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let (Some(0x4654_6C67), Some(jlen), Some(0x4E4F_534A)) = (rd(0), rd(12), rd(16)) else { return glb };
    let Some(json) = glb.get(20..20 + jlen) else { return glb };
    let Ok(mut doc) = serde_json::from_slice::<serde_json::Value>(json) else { return glb };
    if !f(&mut doc) {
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

/// `--anim-sibling-meshes`: move every childless, transform-free skinned mesh
/// node that is a scene root under the parent of the skin's root joint (the
/// non-joint wrapper node). JSON chunk only; the BIN chunk and every channel
/// target are unchanged. A GLB without such a wrapper is returned unchanged.
pub fn siblings_of_root_joint(glb: Vec<u8>) -> Vec<u8> {
    rewrite_json(glb, |doc| {
        let Some(nodes) = doc.get("nodes").and_then(|n| n.as_array()).cloned() else { return false };
        let Some(joints) = doc.pointer("/skins/0/joints").and_then(|j| j.as_array()).map(|a| a.iter().filter_map(|x| x.as_u64()).map(|x| x as usize).collect::<BTreeSet<_>>()) else { return false };
        let mut parent: HashMap<usize, usize> = HashMap::new();
        for (i, n) in nodes.iter().enumerate() {
            for c in n.get("children").and_then(|c| c.as_array()).into_iter().flatten().filter_map(|c| c.as_u64()) {
                parent.insert(c as usize, i);
            }
        }
        let Some(&root) = joints.iter().find(|j| parent.get(j).is_none_or(|p| !joints.contains(p))) else { return false };
        let Some(&wrapper) = parent.get(&root) else { return false };
        if nodes[wrapper].get("mesh").is_some() || joints.contains(&wrapper) {
            return false;
        }
        let movable: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(i, n)| {
                n.get("mesh").is_some()
                    && n.get("skin").is_some()
                    && !parent.contains_key(i)
                    && n.get("children").and_then(|c| c.as_array()).is_none_or(|c| c.is_empty())
                    && ["translation", "rotation", "scale", "matrix"].iter().all(|k| n.get(*k).is_none())
            })
            .map(|(i, _)| i)
            .collect();
        if movable.is_empty() {
            return false;
        }
        if let Some(scenes) = doc.get_mut("scenes").and_then(|s| s.as_array_mut()) {
            for sc in scenes {
                if let Some(list) = sc.get_mut("nodes").and_then(|l| l.as_array_mut()) {
                    list.retain(|x| x.as_u64().is_none_or(|x| !movable.contains(&(x as usize))));
                }
            }
        }
        let w = &mut doc["nodes"][wrapper];
        if w.get("children").is_none() {
            w["children"] = serde_json::json!([]);
        }
        if let Some(ch) = w["children"].as_array_mut() {
            ch.extend(movable.iter().map(|&i| serde_json::json!(i)));
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, keys: &[(f32, f32)]) -> ClipTrack {
        ClipTrack { bone: h(name), kind: crate::facecontrols::FACIAL_TRANSLATION, times: keys.iter().map(|k| k.0).collect(), values: keys.iter().map(|k| [k.1, 0.0, 0.0, 0.0]).collect() }
    }

    #[test]
    fn spec_parses_roles_times_and_rejects_bad_input() {
        let s = parse_spec("base=face@a@b/mood; gaze:41=face@c/eyes; blink:1.2=face@d/blink; blink:3.4=face@d/blink; length=5").unwrap();
        assert_eq!(s.layers.len(), 4);
        assert_eq!(s.layers[1], Layer { role: Role::Gaze, clip: "face@c/eyes".into(), at: 41.0, squint: None });
        assert_eq!(s.fps, 60.0);
        assert_eq!(s.lids, [0.0, 0.0]);
        let l = parse_spec("blink:1.2@0.4,0.25=d/blink; lids=0.3,0.1; length=5").unwrap();
        assert_eq!(l.layers[0].squint, Some([0.4, 0.25]));
        assert_eq!(l.lids, [0.3, 0.1]);
        assert!(parse_spec("gaze:1@0.2,0.2=c/eyes;length=1").is_err(), "lid amounts only on a blink");
        assert!(parse_spec("lids=0.3;length=1").is_err(), "two lid amounts");
        assert!(parse_spec("lids=-0.1,0.2;length=1").is_err(), "negative lid amount");
        assert!(parse_spec("blink:1@0.2,x=d/b;length=1").is_err(), "bad lid amount");
        assert!(parse_spec("base=a/b").is_err(), "length is required");
        assert!(parse_spec("base=a/b;base=c/d;length=1").is_err(), "two bases");
        assert!(parse_spec("mood=a/b;length=1").is_err(), "unknown role");
        assert!(parse_spec("blink:-1=a/b;length=1").is_err(), "negative time");
        assert!(parse_spec("blink=nodict;length=1").is_err(), "clip without dictionary");
    }

    #[test]
    fn blink_holds_its_peak_over_a_wide_mood_and_hands_back() {
        let spec = parse_spec("base=m/mood;blink:1=b/blink;gaze=g/eyes;length=2;fps=10").unwrap();
        let mood = vec![track("face_l_eyelid", &[(0.0, 0.6), (10.0, 0.6)]), track("face_jaw", &[(0.0, 0.2), (10.0, 0.2)]), track("face_l_eye", &[(0.0, 0.1), (10.0, 0.1)])];
        let blink = vec![track("face_l_eyelid", &[(0.0, 0.0), (0.2, -1.0), (0.4, 0.0)]), track("face_jaw", &[(0.0, 0.9)])];
        let eyes = vec![track("face_l_eye", &[(0.0, -0.5), (10.0, -0.5)]), track("face_l_eyelid", &[(0.0, 0.9)])];
        let inputs = vec![
            LayerTracks { layer: &spec.layers[0], tracks: mood, duration: 10.0 },
            LayerTracks { layer: &spec.layers[1], tracks: blink, duration: 0.4 },
            LayerTracks { layer: &spec.layers[2], tracks: eyes, duration: 10.0 },
        ];
        let (out, rep) = merge_controls(&spec, &inputs);
        let get = |name: &str, i: usize| out.iter().find(|t| t.bone == h(name)).unwrap().values[i][0];
        assert!((get("face_l_eyelid", 0) - 0.6).abs() < 1e-6, "before the blink: the mood");
        assert!((get("face_l_eyelid", 12) + 1.0).abs() < 1e-6, "at the peak: the blink's close, not close plus wide");
        assert!((get("face_l_eyelid", 20) - 0.6).abs() < 1e-6, "after: the mood again");
        assert!((get("face_jaw", 12) - 0.2).abs() < 1e-6, "the blink owns only the eyelids");
        assert!((get("face_l_eye", 5) + 0.5).abs() < 1e-6, "the gaze owns the eyes");
        assert_eq!(rep["blink_envelope"][12].as_f64().unwrap(), 1.0);
    }

    #[test]
    fn lid_recipe_adds_squint_over_the_blink_once() {
        let spec = parse_spec("base=m/mood;blink:1=b/blink;blink:1.5@0.0,0.8=b/blink;lids=0.4,0.4;length=2;fps=10").unwrap();
        // the mood squints the right eye by 0.6 and the left not at all
        let mood = vec![track("face_l_eyelid", &[(0.0, 0.2), (10.0, 0.2)]), track("face_r_eye_squint", &[(0.0, 0.6), (10.0, 0.6)])];
        let blink = || vec![track("face_l_eyelid", &[(0.0, 0.0), (0.2, -1.0), (0.4, 0.0)]), track("face_r_eyelid", &[(0.0, 0.0), (0.2, -1.0), (0.4, 0.0)])];
        let inputs = vec![
            LayerTracks { layer: &spec.layers[0], tracks: mood, duration: 10.0 },
            LayerTracks { layer: &spec.layers[1], tracks: blink(), duration: 0.4 },
            LayerTracks { layer: &spec.layers[2], tracks: blink(), duration: 0.4 },
        ];
        let (out, rep) = merge_controls(&spec, &inputs);
        let get = |name: &str, i: usize| out.iter().find(|t| t.bone == h(name)).unwrap().values[i][0];
        assert!((get("face_l_eye_squint", 0)).abs() < 1e-6, "before the blink: the mood's (none)");
        assert!((get("face_l_eye_squint", 12) - 0.4).abs() < 1e-6, "full close: the recipe");
        assert!((get("face_l_eye_squint", 11) - 0.2).abs() < 1e-6, "half close: half the recipe");
        assert!((get("face_r_eye_squint", 12) - 0.6).abs() < 1e-6, "the mood already squints more: nothing added");
        assert!((get("face_r_eye_squint", 17) - 0.8).abs() < 1e-6, "a blink's own amount");
        assert!((get("face_l_eye_squint", 17)).abs() < 1e-6, "its own zero on the left");
        assert!((get("face_l_eye_squint", 20)).abs() < 1e-6, "after: the mood again");
        assert!((get("face_l_eyelid", 12) + 1.0).abs() < 1e-6, "the close peak is unchanged");
        assert_eq!(rep["lids"]["blinks"][1]["squint"][1].as_f64().unwrap() as f32, 0.8);
        // no recipe: no squint control is added and the merge is the plain one
        let plain = parse_spec("blink:1=b/blink;length=2;fps=10").unwrap();
        let blink = vec![track("face_l_eyelid", &[(0.0, 0.0), (0.2, -1.0), (0.4, 0.0)])];
        let (out, rep) = merge_controls(&plain, &[LayerTracks { layer: &plain.layers[0], tracks: blink, duration: 0.4 }]);
        assert!(out.iter().all(|t| t.bone != h("face_l_eye_squint")));
        assert!(rep.get("lids").is_none());
    }

    fn glb_with(json: &serde_json::Value, bin: &[u8]) -> Vec<u8> {
        let mut js = serde_json::to_vec(json).unwrap();
        while js.len() % 4 != 0 {
            js.push(b' ');
        }
        let mut out = Vec::new();
        out.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&((12 + 8 + js.len() + 8 + bin.len()) as u32).to_le_bytes());
        out.extend_from_slice(&(js.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        out.extend_from_slice(&js);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        out.extend_from_slice(bin);
        out
    }

    #[test]
    fn sibling_meshes_move_under_the_root_joints_parent_and_keep_the_bin() {
        let doc = serde_json::json!({
            "scenes": [{"nodes": [2, 3, 4]}],
            "nodes": [{"name": "SKEL_ROOT", "children": [1]}, {"name": "SKEL_Head"}, {"name": "outfit", "children": [0]}, {"name": "head", "mesh": 0, "skin": 0}, {"name": "teeth", "mesh": 1, "skin": 0}],
            "skins": [{"joints": [0, 1]}],
        });
        let bin = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let out = siblings_of_root_joint(glb_with(&doc, &bin));
        let jlen = u32::from_le_bytes(out[12..16].try_into().unwrap()) as usize;
        let got: serde_json::Value = serde_json::from_slice(&out[20..20 + jlen]).unwrap();
        assert_eq!(got["scenes"][0]["nodes"], serde_json::json!([2]));
        assert_eq!(got["nodes"][2]["children"], serde_json::json!([0, 3, 4]));
        assert_eq!(&out[out.len() - 8..], &bin);
        // already in that layout: unchanged bytes
        let again = siblings_of_root_joint(out.clone());
        assert_eq!(again, out);
    }

    #[test]
    fn switches_scope_and_restore() {
        assert_eq!(current(), FaceSwitches::default());
        {
            let _g = enter(FaceSwitches { sibling_meshes: true, layers: Some("x".into()) });
            assert!(current().sibling_meshes);
        }
        assert_eq!(current(), FaceSwitches::default());
    }
}
