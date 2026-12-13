//! Ped body shape: the game's body-shape and garment rigs, applied to the
//! shared ped skeleton and to clothing helper bones.
//!
//! Body shape (the `gcweight*` / `gcmuscle*` controls of the body-shape
//! presets) moves helper bones (`BM_*`, `MH_*`, `SEC_*`, `RB_*`) of the
//! shared ped skeleton; the clothing is skinned to them. The moves come from
//! RIG0 programs in the rig dictionary of `anim.rpf`
//! (`anim/rig/generated/source/ped/human/<female|male>/body/LOD0_Body_Shapes_*`).
//! Clothing with its own helper bones (`GM_U01_*`) is then posed by the
//! garment surface rig (`.../garment/GarmentSurface<Female|Male>`), which
//! reads the shaped body bones and writes the helper bones' local
//! translation and rotation.
//!
//! A rig program runs over a float register file. The input list loads
//! float controls and bone local (translation, rotation, scale) channels
//! into registers, the blocks compute (vector and quaternion arithmetic,
//! curves, cone readers, blend skinning, additive pose passes), and the
//! output list writes bone channels back. Rotations and translations are in
//! the game's Z-up bone frames, i.e. the frames of the bind matrices here.
//! The block semantics are those of the game's evaluator (rva 0x5141100);
//! see FORMATS.md §3.20.
use crate::drawable::{affine_inverse, Bone};
use crate::meta7a::{asset_id, joaat};
use crate::resource::Resource;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Process-wide cache that stores `Ok(T)` permanently but never caches `Err`,
/// so indexing `anim.rpf` or `common.rpf` mid-session takes effect on the next
/// call without restarting.
use crate::names::WorkCache as RetryOnce;

/// A bone channel of a rig's input or output list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    /// 0 translation (3 floats), 1 rotation (x, y, z, w), 2 scale (3 floats),
    /// 3 a scalar channel, 4 facial control axis 0, 5 facial control axis 1.
    pub t: u8,
    /// First register.
    pub reg: u16,
    /// joaat(bone or facial control name).
    pub hash: u32,
}

#[derive(Clone, Debug)]
pub struct Rig {
    pub registers: usize,
    /// Float input name hash -> register.
    pub inputs: HashMap<u32, u16>,
    /// Bone channels loaded into registers before the program runs.
    pub bone_in: Vec<Channel>,
    /// Bone channels written from registers after it.
    pub bone_out: Vec<Channel>,
    /// Program bytes and its blocks: (type, start, end) in `prog`.
    prog: Vec<u8>,
    blocks: Vec<(u8, usize, usize)>,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn f32_at(b: &[u8], o: usize) -> Option<f32> {
    u32_at(b, o).map(f32::from_bits)
}

const SEC_BLOCKS: u32 = 0xe636c3e9;
const SEC_INPUTS: u32 = 0x2316833f;
const SEC_OUTPUTS: u32 = 0x7224f987;
const SEC_PROGRAM: u32 = 0xb00f0959;

/// Block types the evaluator here runs. Others (57, 80) occur only in
/// cull-volume rigs and are not decoded.
const KNOWN_BLOCKS: &[u8] = &[
    0x20, 0x21, 0x22, 0x24, 0x25, 0x40, 0x41, 0x42, 0x43, 0x45, 0x46, 0x48, 0x4b, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x60, 0x61, 0x62, 0x70, 0x71, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86,
];

/// Parse a RIG0 blob (starts with "RIG0").
pub fn parse_rig(b: &[u8]) -> Option<Rig> {
    if b.get(0..4)? != b"RIG0" {
        return None;
    }
    let n = u32_at(b, 0x10)? as usize;
    let offs: Vec<usize> = (0..n).map(|i| u32_at(b, 0x14 + 4 * i).map(|x| x as usize)).collect::<Option<_>>()?;
    let sec = |t: u32| offs.iter().copied().find(|&o| u32_at(b, o) == Some(t));
    let (bt, inp, prog) = (sec(SEC_BLOCKS)?, sec(SEC_INPUTS)?, sec(SEC_PROGRAM)?);
    // lists: (u8 channel, u8 kind, u16 register, u32 hash); kind 1 = float,
    // 3 = bone channel
    let list = |at: usize| -> Option<Vec<(u8, u8, u16, u32)>> { (0..u32_at(b, at + 8)? as usize).map(|i| { let o = at + 12 + 8 * i; Some((*b.get(o)?, *b.get(o + 1)?, u16_at(b, o + 2)?, u32_at(b, o + 4)?)) }).collect() };
    let mut inputs = HashMap::new();
    let mut bone_in = Vec::new();
    for (t, kind, reg, hash) in list(inp)? {
        match kind {
            1 => {
                inputs.insert(hash, reg);
            }
            3 => bone_in.push(Channel { t, reg, hash }),
            _ => {}
        }
    }
    let bone_out = match sec(SEC_OUTPUTS) {
        Some(o) => list(o)?.into_iter().filter(|e| e.1 == 3).map(|(t, _, reg, hash)| Channel { t, reg, hash }).collect(),
        None => Vec::new(),
    };
    // block table: count, register count, then u32 (type << 24 | offset), 0xff ends
    let count = u32_at(b, bt + 8)? as usize;
    let registers = u32_at(b, bt + 12)? as usize;
    let body = prog + 8;
    let body_end = (prog + u32_at(b, prog + 4)? as usize).min(b.len());
    let code = b.get(body..body_end)?.to_vec();
    let mut starts: Vec<(u8, usize)> = Vec::new();
    for i in 0..count {
        let e = u32_at(b, bt + 16 + 4 * i)?;
        if e >> 24 == 0xff {
            break;
        }
        let t = (e >> 24) as u8;
        if !KNOWN_BLOCKS.contains(&t) {
            return None;
        }
        starts.push((t, (e & 0xff_ffff) as usize));
    }
    let blocks = starts.iter().enumerate().map(|(k, &(t, o))| (t, o, starts.get(k + 1).map_or(code.len(), |x| x.1).max(o))).collect();
    Some(Rig { registers, inputs, bone_in, bone_out, prog: code, blocks })
}

pub(crate) type Trs = ([f32; 3], Quat, [f32; 3]);

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn normed<const N: usize>(v: [f32; N]) -> [f32; N] {
    let l = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if l > 0.0 {
        v.map(|x| x / l)
    } else {
        v
    }
}
pub(crate) fn conj(q: Quat) -> Quat {
    [-q[0], -q[1], -q[2], q[3]]
}
fn dot4(a: Quat, b: Quat) -> f32 {
    a.iter().zip(&b).map(|(x, y)| x * y).sum()
}

struct Regs(Vec<f32>);
impl Regs {
    fn s(&self, r: u16) -> f32 {
        self.0.get(r as usize).copied().unwrap_or(0.0)
    }
    fn g<const N: usize>(&self, r: u16) -> [f32; N] {
        std::array::from_fn(|i| self.0.get(r as usize + i).copied().unwrap_or(0.0))
    }
    fn p(&mut self, r: u16, v: &[f32]) {
        for (i, x) in v.iter().enumerate() {
            if let Some(d) = self.0.get_mut(r as usize + i) {
                *d = *x;
            }
        }
    }
}

impl Rig {
    /// Distinct facial control hashes read via pseudo-bone channels 4 or 5.
    pub fn facial_control_hashes(&self) -> Vec<u32> {
        let mut h: Vec<u32> = self.bone_in.iter().filter(|c| matches!(c.t, 4 | 5)).map(|c| c.hash).collect();
        h.sort_unstable();
        h.dedup();
        h
    }

    /// Run the program. Bone channels of the input list are loaded from
    /// `locals` (bone hash -> local translation, rotation, scale; missing
    /// bones read zero), float inputs from `floats` (missing ones read zero).
    /// Returns the output list's channels with their values (rotation x, y,
    /// z, w; translation and scale in the first three).
    pub fn run(&self, locals: &HashMap<u32, Trs>, floats: &HashMap<u32, f32>) -> Vec<(Channel, [f32; 4])> {
        self.run_with_controls(locals, floats, &HashMap::new())
    }

    /// Run the program with facial control channels (`t == 4` reads axis 0,
    /// `t == 5` reads axis 1 of 2-D `FACIAL_TRANSLATION` controls).
    pub fn run_with_controls(&self, locals: &HashMap<u32, Trs>, floats: &HashMap<u32, f32>, controls: &HashMap<u32, [f32; 2]>) -> Vec<(Channel, [f32; 4])> {
        let mut r = Regs(vec![0f32; self.register_count()]);
        for (h, &reg) in &self.inputs {
            r.p(reg, &[floats.get(h).copied().unwrap_or(0.0)]);
        }
        for c in &self.bone_in {
            match c.t {
                0..=2 => {
                    if let Some((t, q, s)) = locals.get(&c.hash) {
                        match c.t {
                            0 => r.p(c.reg, t),
                            1 => r.p(c.reg, q),
                            2 => r.p(c.reg, s),
                            _ => {}
                        }
                    }
                }
                3 => r.p(c.reg, &[floats.get(&c.hash).copied().unwrap_or(0.0)]),
                4 => r.p(c.reg, &[controls.get(&c.hash).map_or(0.0, |v| v[0])]),
                5 => r.p(c.reg, &[controls.get(&c.hash).map_or(0.0, |v| v[1])]),
                _ => {}
            }
        }
        self.exec(&mut r, false);
        self.bone_out
            .iter()
            .map(|c| {
                let v: [f32; 4] = r.g(c.reg);
                (*c, if c.t == 1 { v } else { [v[0], v[1], v[2], 0.0] })
            })
            .collect()
    }

    /// OBSCURA patch C: run the blocks on a register file the caller filled.
    /// `fixed` reads the fourth (scalar) list of `0x86` and evaluates `0x57`;
    /// the default paths pass `false` and keep their old reading.
    pub(crate) fn exec_regs(&self, regs: Vec<f32>, fixed: bool) -> Vec<f32> {
        let mut r = Regs(regs);
        self.exec(&mut r, fixed);
        r.0
    }

    /// OBSCURA patch C: size of the register file `exec_regs` expects.
    pub(crate) fn register_count(&self) -> usize {
        self.registers + 8
    }

    fn exec(&self, r: &mut Regs, fixed: bool) {
        let p = &self.prog;
        let h = |o: usize| u16_at(p, o).unwrap_or(0);
        let w = |o: usize| u32_at(p, o).unwrap_or(0) as usize;
        let f = |o: usize| f32_at(p, o).unwrap_or(0.0);
        for &(t, o, _end) in &self.blocks {
            match t {
                0x20 => r.p(h(o), &[f(o + 2)]),
                0x21 => r.p(h(o), &[f(o + 2), f(o + 6), f(o + 10)]),
                0x22 => r.p(h(o), &[f(o + 2), f(o + 6), f(o + 10), f(o + 14)]),
                0x24 => {
                    let v: [f32; 3] = r.g(h(o));
                    r.p(h(o + 2), &v);
                }
                0x25 => {
                    let q: Quat = r.g(h(o));
                    r.p(h(o + 2), &q);
                }
                0x85 => {
                    let (first, n) = (h(o), h(o + 2) as usize);
                    let v: Vec<f32> = (0..n).map(|i| f(o + 4 + 4 * i)).collect();
                    r.p(first, &v);
                }
                0x40 => r.p(h(o + 4), &[r.s(h(o)) + r.s(h(o + 2))]),
                0x46 => r.p(h(o + 4), &[r.s(h(o)) * r.s(h(o + 2))]),
                0x42 => r.p(h(o + 6), &[r.s(h(o)) + r.s(h(o + 2)) * r.s(h(o + 4))]),
                0x41 | 0x45 | 0x48 | 0x4b => {
                    let (a, b): ([f32; 3], [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)));
                    let v: [f32; 3] = std::array::from_fn(|i| match t {
                        0x41 => a[i] + b[i],
                        0x45 => a[i] - b[i],
                        0x48 => a[i] * b[i],
                        _ if b[i] != 0.0 => a[i] / b[i],
                        _ => 0.0,
                    });
                    r.p(h(o + 4), &v);
                }
                0x43 => {
                    let (a, b, k): ([f32; 3], [f32; 3], f32) = (r.g(h(o)), r.g(h(o + 2)), r.s(h(o + 4)));
                    r.p(h(o + 6), &std::array::from_fn::<f32, 3, _>(|i| a[i] + b[i] * k));
                }
                0x55 => {
                    let (a, b, k): ([f32; 3], [f32; 3], f32) = (r.g(h(o)), r.g(h(o + 2)), r.s(h(o + 4)));
                    r.p(h(o + 6), &std::array::from_fn::<f32, 3, _>(|i| a[i] + (b[i] - a[i]) * k));
                }
                0x50 | 0x53 => {
                    let (q, v): (Quat, [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)));
                    r.p(h(o + 4), &qrot(if t == 0x53 { conj(q) } else { q }, v));
                }
                0x51 | 0x54 => {
                    let (a, b): (Quat, Quat) = (r.g(h(o)), r.g(h(o + 2)));
                    r.p(h(o + 4), &qmul(if t == 0x54 { conj(a) } else { a }, b));
                }
                0x52 => {
                    // a * nlerp(identity, b, k), b in the w >= 0 hemisphere
                    let (a, mut b, k): (Quat, Quat, f32) = (r.g(h(o)), r.g(h(o + 2)), r.s(h(o + 4)));
                    if b[3] < 0.0 {
                        b = b.map(|x| -x);
                    }
                    r.p(h(o + 6), &qmul(a, normed([k * b[0], k * b[1], k * b[2], k * (b[3] - 1.0) + 1.0])));
                }
                0x56 => {
                    let (a, mut b, k): (Quat, Quat, f32) = (r.g(h(o)), r.g(h(o + 2)), r.s(h(o + 4)));
                    if dot4(a, b) < 0.0 {
                        b = b.map(|x| -x);
                    }
                    r.p(h(o + 6), &normed(std::array::from_fn::<f32, 4, _>(|i| a[i] + k * (b[i] - a[i]))));
                }
                0x60 => {
                    let (a, b): ([f32; 3], [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)));
                    let v = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                    r.p(h(o + 4), &if dot3(v, v) > 1e-12 { normed(v) } else { [1.0, 0.0, 0.0] });
                }
                0x61 => {
                    // shortest arc from a to b
                    let (a, b): ([f32; 3], [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)));
                    let (a, b) = (normed(a), normed(b));
                    let d = dot3(a, b);
                    let q = if (d + 1.0).abs() < 1e-6 {
                        let ax = if a[0].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
                        let c = normed(cross(a, ax));
                        [c[0], c[1], c[2], 0.0]
                    } else {
                        let c = cross(a, b);
                        normed([c[0], c[1], c[2], 1.0 + d])
                    };
                    r.p(h(o + 4), &q);
                }
                0x62 => {
                    // frame from three points: x along b - a, y towards c
                    let (a, b, c): ([f32; 3], [f32; 3], [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)), r.g(h(o + 4)));
                    let x = normed([b[0] - a[0], b[1] - a[1], b[2] - a[2]]);
                    let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                    let d = dot3(x, v);
                    let y = normed([v[0] - d * x[0], v[1] - d * x[1], v[2] - d * x[2]]);
                    let z = cross(x, y);
                    r.p(h(o + 6), &normed(m2q([[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]])));
                }
                0x70 | 0x71 => {
                    // cone readers: u16 input direction, entries of
                    // (u16 dst, direction, k) from +0x16, 0x12 apart
                    let v: [f32; 3] = r.g(h(o));
                    for i in 0..w(o + 0x12) {
                        let e = o + 0x16 + 0x12 * i;
                        let d = dot3(v, [f(e + 2), f(e + 6), f(e + 10)]);
                        let k = f(e + 14);
                        let x = if t == 0x70 {
                            (1.0 - d) * k + 1.0
                        } else {
                            let s = (2.0 * d + 2.0).abs();
                            let s = if s > f32::MIN_POSITIVE { 2.0 - s.sqrt() } else { 2.0 };
                            let y = s.abs();
                            1.0 - k * if y > f32::MIN_POSITIVE { y.sqrt() } else { 0.0 }
                        };
                        r.p(h(e), &[x.max(0.0)]);
                    }
                }
                0x81..=0x83 => {
                    // piecewise-linear curve: u16 dst, u16 input, u8 flags
                    // (bit 0: wrap to the fraction), u32 n at +8, n knots,
                    // n value registers
                    let n = w(o + 8);
                    if n == 0 {
                        continue;
                    }
                    let mut x = r.s(h(o + 2));
                    if p.get(o + 4).is_some_and(|fl| fl & 1 != 0) {
                        x -= x.floor();
                    }
                    let kn = |i: usize| f(o + 12 + 4 * i);
                    let vr = |i: usize| h(o + 12 + 4 * n + 2 * i);
                    let (j, s) = if n == 1 {
                        (0, 0.0)
                    } else {
                        let mut j = 0;
                        while j + 2 < n && kn(j + 1) < x {
                            j += 1;
                        }
                        (j, ((x - kn(j)) / (kn(j + 1) - kn(j)).max(1e-10)).clamp(0.0, 1.0))
                    };
                    let j1 = (j + 1).min(n - 1);
                    match t {
                        0x81 => r.p(h(o), &[r.s(vr(j)) + s * (r.s(vr(j1)) - r.s(vr(j)))]),
                        0x82 => {
                            let (a, b): ([f32; 3], [f32; 3]) = (r.g(vr(j)), r.g(vr(j1)));
                            r.p(h(o), &std::array::from_fn::<f32, 3, _>(|i| a[i] + s * (b[i] - a[i])));
                        }
                        _ => {
                            let (a, mut b): (Quat, Quat) = (r.g(vr(j)), r.g(vr(j1)));
                            if dot4(a, b) < 0.0 {
                                b = b.map(|x| -x);
                            }
                            r.p(h(o), &normed(std::array::from_fn::<f32, 4, _>(|i| a[i] + s * (b[i] - a[i]))));
                        }
                    }
                }
                0x84 => {
                    // blend skinning: u32 n; register triples (T, Q, S) for 8
                    // influences per item; weights; offsets and rotations
                    // (structure of arrays); destination (position, rotation)
                    let n = w(o);
                    let (ix, wt) = (o + 4, o + 4 + 48 * n);
                    let (of, qq) = (wt + 32 * n, wt + 32 * n + 96 * n);
                    let ds = qq + 128 * n;
                    for i in 0..n {
                        let mut pos = [0f32; 3];
                        let mut acc: Option<Quat> = None;
                        for k in 0..8 {
                            let reg = |j: usize| h(ix + 2 * (24 * i + 3 * k + j));
                            let wk = f(wt + 4 * (8 * i + k));
                            let off: [f32; 3] = std::array::from_fn(|c| f(of + 4 * (24 * i + 8 * c + k)));
                            let lq: Quat = std::array::from_fn(|c| f(qq + 4 * (32 * i + 8 * c + k)));
                            let (tt, q, sc): ([f32; 3], Quat, [f32; 3]) = (r.g(reg(0)), r.g(reg(1)), r.g(reg(2)));
                            let rv = qrot(q, [sc[0] * off[0], sc[1] * off[1], sc[2] * off[2]]);
                            (0..3).for_each(|c| pos[c] += wk * (tt[c] + rv[c]));
                            let rk = qmul(q, lq).map(|x| wk * x);
                            acc = Some(match acc {
                                None => rk,
                                Some(a) => {
                                    let sg = if dot4(a, rk) < 0.0 { -1.0 } else { 1.0 };
                                    std::array::from_fn(|c| a[c] + sg * rk[c])
                                }
                            });
                        }
                        r.p(h(ds + 4 * i), &pos);
                        let a = acc.unwrap_or([0.0; 4]);
                        let l2 = dot4(a, a);
                        r.p(h(ds + 4 * i + 2), &if l2 > 1e-5 { a.map(|x| x / l2.sqrt()) } else { [0.0; 4] });
                    }
                }
                0x86 => {
                    // additive pass: (src, weight, dst) entries (6 bytes each),
                    // translations, then scales (dst = src + weight * delta),
                    // then rotations (dst = src * delta^weight). Even when
                    // weight == 0, dst still receives src (e.g. initializing
                    // garment accumulator registers from constant zero/identity
                    // registers without clobbering src).
                    // OBSCURA patch C: with `fixed`, a fourth count at +6
                    // adds scalar entries after the rotations (6 bytes each,
                    // before all deltas) and 4-byte deltas after the
                    // rotation deltas: dst = src + weight * delta.
                    let (nt, ns, nq) = (h(o) as usize, h(o + 2) as usize, h(o + 4) as usize);
                    let n4 = if fixed { h(o + 6) as usize } else { 0 };
                    let n = nt + ns + nq + n4;
                    let mut d = o + 8 + 6 * n;
                    for i in 0..n {
                        let (src, wr, dst) = (h(o + 8 + 6 * i), h(o + 8 + 6 * i + 2), h(o + 8 + 6 * i + 4));
                        let wv = r.s(wr);
                        if i >= nt + ns + nq {
                            let v = r.s(src);
                            r.p(dst, &[if wv != 0.0 { v + wv * f(d) } else { v }]);
                            d += 4;
                            continue;
                        }
                        let rot = i >= nt + ns;
                        if rot {
                            let q: Quat = r.g(src);
                            let out = if wv != 0.0 {
                                qmul(q, qpow([f(d), f(d + 4), f(d + 8), f(d + 12)], wv))
                            } else {
                                q
                            };
                            r.p(dst, &out);
                        } else {
                            let v: [f32; 3] = r.g(src);
                            let out = if wv != 0.0 {
                                std::array::from_fn::<f32, 3, _>(|j| v[j] + wv * f(d + 4 * j))
                            } else {
                                v
                            };
                            r.p(dst, &out);
                        }
                        d += if rot { 16 } else { 12 };
                    }
                }
                // OBSCURA patch C: distance between two points (a, b, dst);
                // `parse_rig` never admits it, so only the bake reaches it
                0x57 if fixed => {
                    let (a, b): ([f32; 3], [f32; 3]) = (r.g(h(o)), r.g(h(o + 2)));
                    let v = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                    r.p(h(o + 4), &[dot3(v, v).sqrt()]);
                }
                _ => {}
            }
        }
    }
}

/// A body control and the rig inputs it drives: (name, input for positive
/// values, input for negative values driven by |v|). From the game's
/// body-shape preset PSO, where each preset item pairs a control value
/// with rig input values.
pub const CONTROLS: &[(&str, u32, Option<u32>)] = &[
    ("gcweightback", 0x722b3991, Some(0xe79422cf)),
    ("gcweightbelly", 0xefc858c0, Some(0x74a5940e)),
    ("gcweightbutt", 0xb65f7951, Some(0x1d70bfc2)),
    ("gcweightcalf", 0x4c92b04a, Some(0xb3925c52)),
    ("gcweightchest", 0xfbc18785, Some(0x47164eb7)),
    ("gcweightforearm", 0x7e5f130b, Some(0x49c5ac98)),
    ("gcweighthip", 0x0978bf99, Some(0x596b89f1)),
    ("gcweightmuffin", 0xb0c81e7f, Some(0x9ffec641)),
    ("gcweightneck", 0x334633c1, Some(0xefc4dbff)),
    ("gcweightshoulder", 0x6d8264ca, Some(0xfb039566)),
    ("gcweightthigh", 0x525a6395, Some(0x7636ca63)),
    ("gcweightupperarm", 0xc8a41369, Some(0x5a7029e5)),
    ("gcmuscleback", 0x083e8443, None),
    ("gcmusclebelly", 0x860a629a, None),
    ("gcmusclebutt", 0x2267feeb, None),
    ("gcmusclecalf", 0x798aa11f, None),
    ("gcmusclechest", 0xf8ca1901, None),
    ("gcmuscleforearm", 0x33c4e1ea, None),
    ("gcmusclehip", 0xfc1aaed3, None),
    ("gcmusclemuffin", 0x3f088cd7, None),
    ("gcmuscleneck", 0x97d111cf, None),
    ("gcmuscleshoulder", 0xab82da7b, None),
    ("gcmusclethigh", 0x9e37dc2e, None),
    ("gcmuscleupperarm", 0x37657a6b, None),
    ("gcbutt", 0x5a502ae2, None),
    ("gcbreasts", 0x377b0101, Some(0x48f90678)),
    // Shape controls found in the same preset PSO (2026-11-26); names by
    // joaat of the control id (gcplasticbreasts = b0eae798, found by a word
    // search and checked by its look: large, round, high-set breasts at 1).
    ("gcbreastheight", 0xf9bc636e, Some(0x12b6dd5f)),
    ("gcbreastspacing", 0xb3e7142f, Some(0x36c800c8)),
    ("gcchestheight", 0xa064c82b, Some(0x9b89a2b0)),
    ("gcplasticbreasts", 0x8a7d0c78, Some(0xb2efcb7f)),
    ("gccleavage", 0xf9dc7b4c, Some(0xc7717edf)),
    ("gcbellyround", 0xa1aede2a, None),
    ("gchipwidth", 0x6c83d62b, None),
    ("gchipheight", 0xa64a2b22, Some(0xee16a69c)),
    // the rig scales BM_Head by 1 + v on both sides: 2.0 at 1 (9c978205),
    // 0.01 at -1 (5ebebbe7). Several wardrobe variations/items set positive
    // values (0.0225..0.25) via tag 179c8d5c. Negative values stop at
    // HEAD_SCALE_MIN (`control_min`).
    ("gcheadscale", 0x9c978205, Some(0x5ebebbe7)),
    ("gcmusclebiceps", 0xc0fd5915, None),
    ("gcmuscletriceps", 0xa981e727, None),
];

/// Lowest head scale (`gcheadscale`): the rig scales the head by 1 + v, so
/// -1 shrinks it to 1 % (out of sight) and +1 doubles it. The negative range
/// stops at half size, as far below normal as +1 is above it (x 0.5 against x 2).
pub const HEAD_SCALE_MIN: f32 = -0.5;

/// Lowest value of a shape control: -1, or 0 for controls with no input
/// for negative values (muscle, butt, belly roundness, hip width), and
/// `HEAD_SCALE_MIN` for head scale.
pub fn control_min(name: &str) -> f32 {
    match CONTROLS.iter().find(|c| c.0 == name) {
        _ if name == "gcheadscale" => HEAD_SCALE_MIN,
        Some((_, _, None)) => 0.0,
        _ => -1.0,
    }
}

/// Parse "gcweightbelly=1,gcmusclechest=0.5" into control values. Names are
/// case-insensitive; `allweight=v` / `allmuscle=v` set every weight / muscle
/// control. Named body controls are clamped to `control_min`..1; direct rig
/// float inputs (`rig:<8-hex>=<f32>`, e.g. mouth/teeth presets from `890b5009`)
/// pass through unclamped as finite floats.
pub fn parse_spec(spec: &str) -> Result<Vec<(String, f32)>, String> {
    let mut out: Vec<(String, f32)> = Vec::new();
    for kv in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').ok_or_else(|| format!("body shape: expected name=value, got `{kv}`"))?;
        let k = k.trim().to_ascii_lowercase();
        let v: f32 = v.trim().parse().map_err(|_| format!("body shape: bad value in `{kv}`"))?;
        if !v.is_finite() {
            return Err(format!("body shape: non-finite value in `{kv}`"));
        }
        if let Some(hex) = k.strip_prefix("rig:") {
            if hex.len() == 8 && u32::from_str_radix(hex, 16).is_ok() {
                out.retain(|x| x.0 != k);
                out.push((k, v));
                continue;
            }
        }
        let names: Vec<&str> = match k.as_str() {
            "allweight" => CONTROLS.iter().map(|c| c.0).filter(|n| n.starts_with("gcweight")).collect(),
            // the twelve regions; biceps and triceps are separate in the presets
            "allmuscle" => CONTROLS.iter().map(|c| c.0).filter(|n| n.starts_with("gcmuscle") && !n.ends_with("ceps")).collect(),
            _ => vec![CONTROLS.iter().find(|c| c.0 == k).map(|c| c.0).ok_or_else(|| format!("body shape: unknown control `{k}` (known: {}, allweight, allmuscle)", CONTROLS.iter().map(|c| c.0).collect::<Vec<_>>().join(", ")))?],
        };
        for n in names {
            out.retain(|x| x.0 != n);
            out.push((n.to_string(), v.clamp(control_min(n), 1.0)));
        }
    }
    Ok(out)
}

/// Control values of an outfit's body-shape preset tag (the variation's
/// `BodyShapePreset` word, e.g. `Average`), from `common.rpf`'s body-type
/// XML (`CPedVariationBodyTypeManager`): the profile `BODYSHAPE_<TAG>` lists
/// presets the game picks from (the first is taken), and a preset
/// `PED_BODYSHAPE_*` lists control values (the first of each value list).
/// Controls without a known rig input (`GCCleavage`) are left out. Needs
/// `common.rpf` indexed.
pub fn preset_controls(game_root: &Path, tag: &str) -> Result<Vec<(String, f32)>, String> {
    preset_from_xml(body_type_xml(game_root)?, tag)
}

/// `preset_controls` on the XML text. Accepts a full `PED_BODYSHAPE_*` key,
/// a `BODYSHAPE_*` profile word (or its 8-hex-digit joaat), or the stripped
/// suffix of either (case-insensitive, treating spaces/hyphens like underscores
/// or ignoring separators when matching).
pub fn preset_from_xml(xml: &str, tag: &str) -> Result<Vec<(String, f32)>, String> {
    let raw = tag.trim().to_ascii_uppercase();
    let norm = raw.replace([' ', '-'], "_");
    let key = |k: &str| format!("<Item key=\"{k}\">");
    // the item's text up to the next item key of the same kind
    let block = |k: &str, next: &str| -> Option<&str> {
        let at = xml.find(&key(k))? + key(k).len();
        let rest = &xml[at..];
        Some(&rest[..rest.find(next).unwrap_or(rest.len())])
    };
    let compact = |s: &str| s.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_uppercase()).collect::<Vec<u8>>();
    // an unnamed profile word comes as its joaat (8 hex digits): name it
    // from the profile keys of the XML
    let resolved_tag = match u32::from_str_radix(&norm, 16) {
        Ok(h) if norm.len() == 8 => xml
            .split("<Item key=\"BODYSHAPE_")
            .skip(1)
            .filter_map(|r| r.split('"').next())
            .find(|n| crate::meta7a::joaat(n) == h)
            .map(str::to_string)
            .ok_or_else(|| format!("body-shape profile word {norm} is not a profile of the body-type XML"))?,
        _ => norm.clone(),
    };
    let direct_preset = |name: &str| -> Option<String> {
        let bare = name.strip_prefix("PED_BODYSHAPE_").unwrap_or(name);
        let exact = format!("PED_BODYSHAPE_{bare}");
        if xml.contains(&key(&exact)) {
            return Some(exact);
        }
        let want = compact(bare);
        xml.split("<Item key=\"PED_BODYSHAPE_")
            .skip(1)
            .filter_map(|r| r.split('"').next())
            .find(|k| compact(k) == want)
            .map(|k| format!("PED_BODYSHAPE_{k}"))
    };
    let preset = if resolved_tag.starts_with("PED_BODYSHAPE_") {
        direct_preset(&resolved_tag).unwrap_or(resolved_tag)
    } else {
        let prof_name = resolved_tag.strip_prefix("BODYSHAPE_").unwrap_or(&resolved_tag);
        if let Some(p) = block(&format!("BODYSHAPE_{prof_name}"), "<Item key=\"BODYSHAPE_") {
            let a = p.find("<BodyShapePreset>").ok_or_else(|| format!("body-shape profile BODYSHAPE_{prof_name} names no preset"))? + "<BodyShapePreset>".len();
            p[a..p[a..].find('<').map_or(p.len(), |e| a + e)].trim().to_string()
        } else if let Some(dp) = direct_preset(prof_name) {
            dp
        } else {
            return Err(format!("body-shape preset or profile `{}` is not in the body-type XML", tag.trim()));
        }
    };
    let b = block(&preset, "</Expressions>").ok_or_else(|| format!("body-shape preset {preset} is not in the body-type XML"))?;
    let mut spec = Vec::new();
    for item in b.split("<Id>").skip(1) {
        let Some((id, rest)) = item.split_once("</Id>") else { continue };
        let id = id.trim().to_ascii_lowercase();
        let Some(v) = rest.split_once('>').and_then(|(_, r)| r.split('<').next()).and_then(|r| r.split_whitespace().next()).and_then(|x| x.parse::<f32>().ok()) else { continue };
        if CONTROLS.iter().any(|c| c.0 == id) {
            spec.push(format!("{id}={v}"));
        }
    }
    parse_spec(&spec.join(","))
}

/// Format a raw XML body-shape preset key (e.g. `PED_BODYSHAPE_EXAMPLE_MAX`
/// or `EXAMPLE_MAX`) as a clean title-cased display label (`Example Max`).
pub fn preset_display_name(raw_key: &str) -> String {
    let bare = raw_key
        .trim()
        .strip_prefix("PED_BODYSHAPE_")
        .or_else(|| raw_key.trim().strip_prefix("BODYSHAPE_"))
        .unwrap_or(raw_key.trim());
    bare.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), cs.as_str().to_ascii_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every `PED_BODYSHAPE_*` preset defined in `<BodyShapePresets>` of the
/// body-type XML, in stored order: `(key_without_prefix, controls)`.
pub fn list_presets_from_xml(xml: &str) -> Vec<(String, Vec<(String, f32)>)> {
    let section = match xml.find("<BodyShapePresets>") {
        Some(a) => {
            let rest = &xml[a..];
            &rest[..rest.find("</BodyShapePresets>").unwrap_or(rest.len())]
        }
        None => xml,
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for chunk in section.split("<Item key=\"PED_BODYSHAPE_").skip(1) {
        let Some(k) = chunk.split('"').next() else { continue };
        if !seen.insert(k.to_string()) {
            continue;
        }
        if let Ok(controls) = preset_from_xml(xml, &format!("PED_BODYSHAPE_{k}")) {
            out.push((k.to_string(), controls));
        }
    }
    out
}

/// All named `PED_BODYSHAPE_*` presets from `common.rpf`'s body-type XML
/// (`CPedVariationBodyTypeManager`), dynamically loaded in stored order.
pub fn list_presets(game_root: &Path) -> Result<Vec<(String, Vec<(String, f32)>)>, String> {
    Ok(list_presets_from_xml(body_type_xml(game_root)?))
}

/// Overlay `overrides` onto `base`, replacing any matching control names while
/// preserving order for untouched controls.
pub fn merge_controls(mut base: Vec<(String, f32)>, overrides: &[(String, f32)]) -> Vec<(String, f32)> {
    for (k, v) in overrides {
        base.retain(|(ek, _)| ek != k);
        base.push((k.clone(), *v));
    }
    base
}

/// Tag keys of a body-shape kit (wardrobe kits tagged `bodyshape`, included
/// by an outfit's `BodyShapePreset` variation) whose values name preset
/// items of the body-shape preset PSO in `anim.rpf`. The game reads these
/// five keys together (static list at .rdata 0x651eab4, gathered by fn
/// 0x3e47f90 along a kit's parent chain). The tag-key table in packs.rpf
/// (the PSO with struct 91315b01) gives the first four mode 0 (the values
/// of every record in the chain) and 63d3733d mode 1 (the first record that
/// has it).
pub const PRESET_ITEM_KEYS: [u32; 5] = [0x3631_3cc7, 0x0248_4ea6, 0x6b3f_b5a6, 0x179c_8d5c, 0x63d3_733d];

/// Control values of an outfit's body-shape preset items (hex hashes from
/// its body-shape kits' `PRESET_ITEM_KEYS` tags: kits in include order,
/// each kit's in key order, as the game gathers them per kit in fn
/// 0x3e47f90). Each item of the preset PSO
/// (struct 890b5009) lists control values and the rig input values they
/// give; the game stores each input's value over the old one (fn 0x4f95310),
/// so a later item's value for a control replaces an earlier one (Mandy's
/// preset sets every muscle region to 0.2, then thigh and calf back to 0).
/// Controls without a slot in `CONTROLS` are left out. Needs `anim.rpf`
/// indexed.
pub fn preset_items(game_root: &Path, items: &[String]) -> Result<Vec<(String, f32)>, String> {
    preset_from_items(preset_item_table(game_root)?, items)
}

/// Resolve an outfit's body-shape preset given closures for the `anim.rpf`
/// `890b5009` preset table and `common.rpf`'s body-type XML.
///
/// When the outfit names preset items (`!items.is_empty()`), only fall back to
/// the generic profile word (`word`) if the `anim.rpf` preset table itself was
/// readable (i.e. `anim.rpf` is indexed, just missing those hashes). If
/// `anim.rpf` is not indexed yet, propagate that error instead of silently
/// substituting `"Average"` (`0` weight / `0` muscle) and hiding the
/// `anim.rpf` indexing notice.
fn resolve_outfit_preset(
    word: Option<&str>,
    items: &[String],
    table: impl FnOnce() -> Result<&'static HashMap<u32, Vec<(u32, f32)>>, String>,
    xml_preset: impl FnOnce(&str) -> Result<Vec<(String, f32)>, String>,
) -> Option<Result<Vec<(String, f32)>, String>> {
    if !items.is_empty() {
        let tbl = match table() {
            Ok(t) => t,
            Err(e) => return Some(Err(e)),
        };
        match preset_from_items(tbl, items) {
            Ok(v) => Some(Ok(v)),
            Err(e) => match word.map(xml_preset) {
                Some(Ok(v)) => Some(Ok(v)),
                _ => Some(Err(e)),
            },
        }
    } else {
        word.map(xml_preset)
    }
}

/// An outfit's body-shape preset: its preset items (`Outfit::body_preset_items`)
/// when it has any (falling back to its profile word through the body-type XML
/// only if `anim.rpf` is indexed and none of the item hashes appear in the
/// preset PSO), else its profile word (`preset_controls`); `None` when it has
/// neither.
pub fn outfit_preset(game_root: &Path, word: Option<&str>, items: &[String]) -> Option<Result<Vec<(String, f32)>, String>> {
    resolve_outfit_preset(word, items, || preset_item_table(game_root), |w| preset_controls(game_root, w))
}

/// True when a preset item's control list sets at least one control in [`CONTROLS`].
pub fn item_list_sets_body_shape(controls: &[(u32, f32)]) -> bool {
    controls.iter().any(|(n, _)| CONTROLS.iter().any(|c| crate::meta7a::joaat(c.0) == *n))
}

/// True when the preset item hash (8-digit hex) in `anim.rpf`'s `890b5009` PSO
/// sets at least one control in [`CONTROLS`]. Returns `false` if `anim.rpf` is
/// not indexed or the item only drives non-body-shape (garment/accessory) rigs.
pub fn item_sets_body_shape(game_root: &Path, item_hex: &str) -> bool {
    let Ok(h) = u32::from_str_radix(item_hex, 16) else { return false };
    let Ok(table) = preset_item_table(game_root) else { return false };
    table.get(&h).is_some_and(|list| item_list_sets_body_shape(list))
}

/// `preset_items` on a table of item hash -> (control hash, value).
/// Controls not in `CONTROLS` are dropped, as the game's rig ignores them:
/// six athletic presets set `gcweighbelly` (5443facc), a misspelling of
/// `gcweightbelly` that no rig reads.
pub fn preset_from_items(table: &HashMap<u32, Vec<(u32, f32)>>, items: &[String]) -> Result<Vec<(String, f32)>, String> {
    let mut vals: Vec<(&str, f32)> = Vec::new();
    let mut found = false;
    for it in items {
        let Some(list) = u32::from_str_radix(it, 16).ok().and_then(|h| table.get(&h)) else { continue };
        found = true;
        for (n, v) in list {
            if let Some(c) = CONTROLS.iter().find(|c| crate::meta7a::joaat(c.0) == *n) {
                vals.retain(|x| x.0 != c.0);
                vals.push((c.0, *v));
            }
        }
    }
    if !found && !items.is_empty() {
        return Err(format!("body-shape preset items {} are not in the preset PSO", items.join(", ")));
    }
    parse_spec(&vals.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join(","))
}

/// Direct rig float-input type hash (`ef3665c9` in struct `e498d0f4` inside
/// `890b5009`'s `f8586c9e` array).
const RIG_INPUT_TYPE_FLOAT: u32 = 0x1856_a200;
/// Field hash of `890b5009`'s direct rig-input array (`e498d0f4` elements).
const FIELD_RIG_INPUTS: u32 = 0xf858_6c9e;
/// Field hash of `e498d0f4`'s value-type tag (`RIG_INPUT_TYPE_FLOAT` for floats).
const FIELD_RIG_INPUT_TYPE: u32 = 0xef36_65c9;

struct PresetTables {
    /// Preset item hash -> high-level slider controls (`Values`, e.g. `gcweight*`).
    controls: HashMap<u32, Vec<(u32, f32)>>,
    /// Preset item hash -> direct float rig inputs (`f8586c9e`, e.g. `Mouth_Shapes_*`, `Teeth_Shapes_Male`).
    rig_floats: HashMap<u32, Vec<(u32, f32)>>,
}

/// Both tables from the `890b5009` preset PSOs in `anim.rpf` (read once on success).
fn preset_tables(game_root: &Path) -> Result<&'static PresetTables, String> {
    static T: RetryOnce<PresetTables> = RetryOnce::new();
    T.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("anim.rpf index ({}): {e}; index anim.rpf first", ixp.display()))?;
        let arch = game_root.join("anim.rpf");
        // more than one PSO holds the struct (a small one comes first in the
        // index): items of all of them
        let tag = 0x890b_5009u32;
        let mut controls = HashMap::new();
        let mut rig_floats = HashMap::new();
        for e in ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::Pso) {
            let Ok(b) = crate::scan::read_entry(&arch, e) else { continue };
            if !b.windows(4).any(|w| w == tag.to_le_bytes() || w == tag.to_be_bytes()) {
                continue;
            }
            if let Some(p) = crate::pso::parse(&b) {
                preset_items_into(&p.to_json(), &mut controls, &mut rig_floats);
            }
        }
        if controls.is_empty() && rig_floats.is_empty() {
            return Err("body-shape preset PSO (struct 890b5009) not found in anim.rpf".into());
        }
        Ok(PresetTables { controls, rig_floats })
    })
}

/// Preset items of the body-shape preset PSO in `anim.rpf` (the PSO holding
/// struct 890b5009; read once on success): item hash -> (control hash, value).
fn preset_item_table(game_root: &Path) -> Result<&'static HashMap<u32, Vec<(u32, f32)>>, String> {
    Ok(&preset_tables(game_root)?.controls)
}

/// Direct float rig inputs of the `890b5009` preset PSOs in `anim.rpf`:
/// item hash -> (rig float input hash, value).
fn preset_rig_floats_table(game_root: &Path) -> Result<&'static HashMap<u32, Vec<(u32, f32)>>, String> {
    Ok(&preset_tables(game_root)?.rig_floats)
}

/// Read a field of a PSO JSON object by its PascalCase name or its case-sensitive
/// joaat hash (so fresh installs without a field-name dictionary still decode it).
fn pso_field<'a>(v: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    let h = crate::names::joaat_exact(name);
    v.get(name)
        .or_else(|| v.get(crate::meta7a::field_name(h)))
        .or_else(|| v.get(format!("{h:08x}")))
}

/// Read a field of a PSO JSON object by its raw 32-bit field hash.
fn pso_field_hash<'a>(v: &'a serde_json::Value, hash: u32) -> Option<&'a serde_json::Value> {
    v.get(crate::meta7a::field_name(hash))
        .or_else(|| v.get(format!("{hash:08x}")))
}

/// Map entries (`00000100` `Key`/`Item`, lowercase `key`/`value` PSO maps, or
/// standalone `890b5009` structs carrying self-hash `f49f3525`) whose item is a
/// preset (struct `890b5009`): collects both high-level slider `Values` and
/// direct float rig inputs (`f8586c9e`).
fn preset_items_into(
    v: &serde_json::Value,
    controls: &mut HashMap<u32, Vec<(u32, f32)>>,
    rig_floats: &mut HashMap<u32, Vec<(u32, f32)>>,
) {
    let record_preset = |k: u32,
                         it: &serde_json::Value,
                         controls: &mut HashMap<u32, Vec<(u32, f32)>>,
                         rig_floats: &mut HashMap<u32, Vec<(u32, f32)>>| {
        let vals = pso_field(it, "Values")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| Some((pso_field(x, "Name")?.as_u64()? as u32, pso_field(x, "Value")?.as_f64()? as f32)))
            .collect();
        controls.entry(k).or_insert(vals);
        let rfs: Vec<(u32, f32)> = pso_field_hash(it, FIELD_RIG_INPUTS)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| {
                let ty = pso_field(x, "Type")
                    .or_else(|| pso_field_hash(x, FIELD_RIG_INPUT_TYPE))?
                    .as_u64()? as u32;
                if ty != RIG_INPUT_TYPE_FLOAT {
                    return None;
                }
                let n = pso_field(x, "Name")?.as_u64()? as u32;
                let val_v = pso_field(x, "Value")?;
                let f = val_v
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(serde_json::Value::as_f64)
                    .or_else(|| val_v.as_f64())? as f32;
                f.is_finite().then_some((n, f))
            })
            .collect();
        rig_floats.entry(k).or_insert(rfs);
    };
    match v {
        serde_json::Value::Object(o) => {
            if let Some(it) = pso_field(v, "Item") {
                if v["_struct"] == "00000100" && it["_struct"] == "890b5009" {
                    if let Some(k) = pso_field(v, "Key").and_then(serde_json::Value::as_u64) {
                        record_preset(k as u32, it, controls, rig_floats);
                    }
                }
            } else if let Some(it) = v.get("value") {
                if it["_struct"] == "890b5009" {
                    if let Some(k) = v.get("key").and_then(serde_json::Value::as_u64) {
                        record_preset(k as u32, it, controls, rig_floats);
                    }
                }
            } else if v["_struct"] == "890b5009" {
                if let Some(k) = pso_field_hash(v, 0xf49f_3525).and_then(serde_json::Value::as_u64) {
                    record_preset(k as u32, v, controls, rig_floats);
                }
            }
            o.values().for_each(|x| preset_items_into(x, controls, rig_floats));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| preset_items_into(x, controls, rig_floats)),
        _ => {}
    }
}

/// Resolve direct `("rig:<8-hex>", value)` float inputs from `anim.rpf`'s
/// `890b5009` preset table for a list of preset hashes (later items win).
pub fn rig_floats_for_presets(game_root: &Path, preset_hashes: &[u32]) -> Vec<(String, f32)> {
    if preset_hashes.is_empty() {
        return Vec::new();
    }
    let Ok(rig_floats) = preset_rig_floats_table(game_root) else { return Vec::new() };
    let mut resolved: BTreeMap<u32, f32> = BTreeMap::new();
    for pid in preset_hashes {
        let Some(entries) = rig_floats.get(pid) else { continue };
        for &(h, v) in entries {
            if v.is_finite() {
                resolved.insert(h, v);
            }
        }
    }
    resolved
        .into_iter()
        .filter(|&(_, v)| v != 0.0)
        .map(|(h, v)| (format!("rig:{h:08x}"), v))
        .collect()
}

#[cfg(test)]
fn preset_items_of(v: &serde_json::Value, out: &mut HashMap<u32, Vec<(u32, f32)>>) {
    let mut ignored = HashMap::new();
    preset_items_into(v, out, &mut ignored);
}

/// The body-type XML of `common.rpf` (read once on success).
fn body_type_xml(game_root: &Path) -> Result<&'static str, String> {
    static X: RetryOnce<String> = RetryOnce::new();
    X.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "common.rpf");
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("common.rpf index ({}): {e}; index common.rpf first", ixp.display()))?;
        let arch = game_root.join("common.rpf");
        for e in ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::Xml) {
            if let Ok(b) = crate::scan::read_entry(&arch, e) {
                let s = String::from_utf8_lossy(&b);
                if s.contains("<CPedVariationBodyTypeManager") {
                    return Ok(s.into_owned());
                }
            }
        }
        Err("body-type XML (CPedVariationBodyTypeManager) not found in common.rpf".into())
    })
    .map(String::as_str)
}

/// Rig input values (hash -> value) for control values (named `CONTROLS` and
/// direct `rig:<8-hex>` float inputs from `890b5009` presets).
pub fn input_values(controls: &[(String, f32)]) -> HashMap<u32, f32> {
    let mut m = HashMap::new();
    for (name, v) in controls {
        if let Some(hex) = name.strip_prefix("rig:") {
            if hex.len() == 8 {
                if let Ok(h) = u32::from_str_radix(hex, 16) {
                    m.insert(h, *v);
                    continue;
                }
            }
        }
        if let Some(&(_, pos, neg)) = CONTROLS.iter().find(|c| c.0 == name) {
            match (*v >= 0.0, neg) {
                (true, _) => *m.entry(pos).or_insert(0.0) += v,
                (false, Some(n)) => *m.entry(n).or_insert(0.0) += -v,
                (false, None) => {}
            }
        }
    }
    m
}

pub(crate) type Quat = [f32; 4];
pub(crate) fn qmul(a: Quat, b: Quat) -> Quat {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [aw * bx + ax * bw + ay * bz - az * by, aw * by - ax * bz + ay * bw + az * bx, aw * bz + ax * by - ay * bx + az * bw, aw * bw - ax * bx - ay * by - az * bz]
}
fn qpow(q: Quat, w: f32) -> Quat {
    let s = q[3].clamp(-1.0, 1.0);
    let a = s.acos();
    let sn = a.sin();
    if sn.abs() < 1e-8 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let k = (a * w).sin() / sn;
    [q[0] * k, q[1] * k, q[2] * k, (a * w).cos()]
}
fn m2q(r: [[f32; 3]; 3]) -> Quat {
    let t = r[0][0] + r[1][1] + r[2][2];
    if t > 0.0 {
        let k = 0.5 / (t + 1.0).sqrt();
        return [(r[2][1] - r[1][2]) * k, (r[0][2] - r[2][0]) * k, (r[1][0] - r[0][1]) * k, 0.25 / k];
    }
    let i = if r[0][0] >= r[1][1] && r[0][0] >= r[2][2] { 0 } else if r[1][1] >= r[2][2] { 1 } else { 2 };
    let (j, k) = ((i + 1) % 3, (i + 2) % 3);
    let s = 2.0 * (1.0 + r[i][i] - r[j][j] - r[k][k]).sqrt();
    let mut q = [0f32; 4];
    q[i] = 0.25 * s;
    q[j] = (r[j][i] + r[i][j]) / s;
    q[k] = (r[k][i] + r[i][k]) / s;
    q[3] = (r[k][j] - r[j][k]) / s;
    q
}

/// Local transform as translation, rotation, scale (column-major 4x4 in).
pub(crate) fn to_trs(m: &[f32; 16]) -> ([f32; 3], Quat, [f32; 3]) {
    let a = |r: usize, c: usize| m[c * 4 + r];
    let mut s = [0f32; 3];
    for (c, sc) in s.iter_mut().enumerate() {
        *sc = (a(0, c).powi(2) + a(1, c).powi(2) + a(2, c).powi(2)).sqrt().max(1e-12);
    }
    let mut r = [[0f32; 3]; 3];
    for (i, row) in r.iter_mut().enumerate() {
        for (c, x) in row.iter_mut().enumerate() {
            *x = a(i, c) / s[c];
        }
    }
    let det = r[0][0] * (r[1][1] * r[2][2] - r[1][2] * r[2][1]) - r[0][1] * (r[1][0] * r[2][2] - r[1][2] * r[2][0]) + r[0][2] * (r[1][0] * r[2][1] - r[1][1] * r[2][0]);
    if det < 0.0 {
        s[0] = -s[0];
        for row in r.iter_mut() {
            row[0] = -row[0];
        }
    }
    ([a(0, 3), a(1, 3), a(2, 3)], m2q(r), s)
}
/// Rotate v by the unit quaternion q.
pub(crate) fn qrot(q: Quat, v: [f32; 3]) -> [f32; 3] {
    let [x, y, z, w] = q;
    // t = 2 (q.xyz x v); v' = v + w t + q.xyz x t
    let t = [2.0 * (y * v[2] - z * v[1]), 2.0 * (z * v[0] - x * v[2]), 2.0 * (x * v[1] - y * v[0])];
    [v[0] + w * t[0] + (y * t[2] - z * t[1]), v[1] + w * t[1] + (z * t[0] - x * t[2]), v[2] + w * t[2] + (x * t[1] - y * t[0])]
}
pub(crate) fn from_trs(t: [f32; 3], q: Quat, s: [f32; 3]) -> [f32; 16] {
    let n = (q.iter().map(|x| x * x).sum::<f32>()).sqrt().max(1e-12);
    let [x, y, z, w] = q.map(|v| v / n);
    let r = [[1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w)], [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w)], [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y)]];
    let mut m = [0f32; 16];
    for c in 0..3 {
        for i in 0..3 {
            m[c * 4 + i] = r[i][c] * s[c];
        }
    }
    m[12] = t[0];
    m[13] = t[1];
    m[14] = t[2];
    m[15] = 1.0;
    m
}
pub(crate) fn mul(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut o = [0f32; 16];
    for r in 0..4 {
        for c in 0..4 {
            o[c * 4 + r] = (0..4).map(|k| a[k * 4 + r] * b[c * 4 + k]).sum();
        }
    }
    o
}

/// A shaped skeleton.
#[derive(Clone, Debug)]
pub struct Posed {
    /// Bone -> model matrices (same space as `Bone::bind_matrix`). Bones the
    /// rig does not move keep their bind pose relative to their parent.
    pub matrices: Vec<[f32; 16]>,
    /// Bone channels the rig changed.
    pub moved: usize,
    /// Each bone's local (translation, rotation, scale) after the rig.
    locals: Vec<Trs>,
    /// Each bone's model (translation, rotation, scale).
    model: Vec<Trs>,
    by_hash: HashMap<u32, usize>,
}

fn changed(a: &[f32], b: &[f32]) -> bool {
    a.iter().zip(b).any(|(x, y)| (x - y).abs() > 1e-6)
}

/// Compose a model transform from the parent's and a local one, as the
/// game's skeleton update does: rotation = parent rotation * local rotation,
/// translation = parent translation + parent rotation applied to (parent
/// scale * local translation, per axis), scale = parent scale * local scale
/// (per axis). So a helper bone's scale reaches the bones under it, in each
/// bone's own axes, without the shear a matrix product would add. A vertex
/// is then rotation * (scale * (inverse bind * vertex)) + translation.
pub(crate) fn compose((pt, pq, ps): Trs, (lt, lq, ls): Trs) -> Trs {
    let r = qrot(pq, [ps[0] * lt[0], ps[1] * lt[1], ps[2] * lt[2]]);
    ([pt[0] + r[0], pt[1] + r[1], pt[2] + r[2]], qmul(pq, lq), [ps[0] * ls[0], ps[1] * ls[1], ps[2] * ls[2]])
}

fn apply(trs: &mut Trs, c: &Channel, v: &[f32; 4]) -> bool {
    let (old, new): (&mut [f32], &[f32]) = match c.t {
        0 => (&mut trs.0, &v[..3]),
        1 => (&mut trs.1, &v[..4]),
        2 => (&mut trs.2, &v[..3]),
        _ => return false,
    };
    let moved = changed(old, new);
    old.copy_from_slice(new);
    moved
}

/// Shaped pose of a skeleton by a single body-shape rig. `None` if a bone has no
/// bind matrix.
pub fn pose(bones: &[Bone], rig: &Rig, inputs: &HashMap<u32, f32>) -> Option<Posed> {
    pose_chain(bones, &[rig], inputs)
}

/// Shaped pose of a skeleton by a priority-ordered chain of rigs (e.g.
/// `LOD0_Body_Shapes_*` -> `Mouth_Shapes_*` -> `Teeth_Shapes_Male`). Each rig
/// reads the current bone local TRS map and writes its outputs back into it
/// before model matrices are propagated down the hierarchy. `None` if any bone
/// has no bind matrix.
pub fn pose_chain(bones: &[Bone], rigs: &[&Rig], inputs: &HashMap<u32, f32>) -> Option<Posed> {
    let binds: Vec<[f32; 16]> = bones.iter().map(|b| b.bind_matrix).collect::<Option<_>>()?;
    let by_hash: HashMap<u32, usize> = bones.iter().enumerate().map(|(i, b)| (joaat(&b.name), i)).collect();
    let mut locals: Vec<Trs> = bones
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let local = match b.parent {
                Some(p) => mul(&affine_inverse(&binds[p as usize]), &binds[i]),
                None => binds[i],
            };
            to_trs(&local)
        })
        .collect();
    let mut input: HashMap<u32, Trs> = by_hash.iter().map(|(&h, &i)| (h, locals[i])).collect();
    let mut touched = vec![false; bones.len()];
    let mut moved = 0;
    for rig in rigs {
        for (c, v) in rig.run(&input, inputs) {
            let Some(&bi) = by_hash.get(&c.hash) else { continue };
            if apply(&mut locals[bi], &c, &v) {
                touched[bi] = true;
                moved += 1;
            }
            input.insert(c.hash, locals[bi]);
        }
    }
    // The default earring roots hang from SKEL_Head, outside BM_Head, which
    // carries gcheadscale; the ears (and the alternative earring roots on
    // the ear lobes) are under BM_Head. So these follow BM_Head, or a
    // scaled head would leave its earrings floating or buried.
    let bm_head = by_hash.get(&joaat("BM_Head")).copied();
    let mut parent: Vec<Option<usize>> = bones.iter().map(|b| b.parent.map(|p| p as usize)).collect();
    let mut attached: HashMap<usize, Trs> = HashMap::new();
    if let Some(h) = bm_head {
        for i in ["FB_Earring_L_Root", "FB_Earring_R_Root"].iter().filter_map(|n| by_hash.get(&joaat(n)).copied()) {
            if h < i && parent[i] == bones[h].parent.map(|p| p as usize) {
                parent[i] = Some(h);
                attached.insert(i, to_trs(&mul(&affine_inverse(&binds[h]), &binds[i])));
            }
        }
    }
    let mut out = binds.clone();
    let mut model: Vec<Trs> = binds.iter().map(to_trs).collect();
    for i in 0..bones.len() {
        model[i] = match parent[i] {
            // parents come before children in RAGE skeletons; fall back to bind
            Some(p) if p < i => compose(model[p], attached.get(&i).copied().unwrap_or(locals[i])),
            Some(_) => continue,
            None => locals[i],
        };
        if touched[i] || parent[i].is_some_and(|p| p < i && out[p] != binds[p]) {
            out[i] = from_trs(model[i].0, model[i].1, model[i].2);
        }
    }
    Some(Posed { matrices: out, moved, locals, model, by_hash })
}

impl Posed {
    /// Pose clothing helper bones with a garment surface rig (single rig, zero
    /// float inputs). See `garment_chain` for the full per-garment rig chain.
    pub fn garment(&self, rig: &Rig, own: &[Bone]) -> Vec<Option<[f32; 16]>> {
        self.garment_chain(&[rig], &HashMap::new(), own)
    }

    /// Pose clothing or accessory helper bones AND any shared-skeleton bones
    /// written by the garment/accessory rig chain (e.g. `MH_Necklace_*` driven
    /// by `Layer1_Neckwear_Accessory_Shapes_*`).
    ///
    /// Returns `(updated_shared_matrices, own_matrices)`: `updated_shared_matrices`
    /// is `Some` when any rig modified a shared-skeleton bone in `bones`, and
    /// `own_matrices` gives each `own` bone's posed model-space matrix when
    /// moved by a rig or an `own`/shared ancestor.
    pub fn garment_chain_full(
        &self,
        bones: &[Bone],
        rigs: &[&Rig],
        inputs: &HashMap<u32, f32>,
        own: &[Bone],
    ) -> (Option<Vec<[f32; 16]>>, Vec<Option<[f32; 16]>>) {
        if rigs.is_empty() || (own.is_empty() && bones.is_empty()) {
            return (None, vec![None; own.len()]);
        }
        let stored = |b: &Bone| -> Trs { (b.translation, b.rotation, b.scale) };
        let own_hashes: Vec<u32> = own.iter().map(|b| joaat(&b.name)).collect();
        let own_by_hash: HashMap<u32, usize> = own_hashes.iter().enumerate().map(|(i, &h)| (h, i)).collect();
        let mut locals: HashMap<u32, Trs> = self.by_hash.iter().map(|(&h, &i)| (h, self.locals[i])).collect();
        for (i, b) in own.iter().enumerate() {
            locals.entry(own_hashes[i]).or_insert_with(|| stored(b));
        }
        let mut shared_locals = self.locals.clone();
        let mut shared_touched = vec![false; bones.len()];
        let mut touched = vec![false; own.len()];
        for rig in rigs {
            let outs = rig.run(&locals, inputs);
            for (c, v) in outs {
                if let Some(&k) = own_by_hash.get(&c.hash) {
                    let cur = locals.entry(c.hash).or_insert_with(|| stored(&own[k]));
                    if apply(cur, &c, &v) {
                        touched[k] = true;
                    }
                } else if let Some(&bi) = self.by_hash.get(&c.hash) {
                    if bi < shared_locals.len() && apply(&mut shared_locals[bi], &c, &v) {
                        shared_touched[bi] = true;
                    }
                    if bi < shared_locals.len() {
                        locals.insert(c.hash, shared_locals[bi]);
                    }
                } else if let Some(cur) = locals.get_mut(&c.hash) {
                    // intermediate virtual/surface bone read by later rigs in the chain
                    apply(cur, &c, &v);
                } else {
                    let mut cur = ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]);
                    apply(&mut cur, &c, &v);
                    locals.insert(c.hash, cur);
                }
            }
        }
        let any_shared = shared_touched.iter().any(|&x| x);
        let (shared_matrices, shared_model_owned) = if any_shared && bones.len() == self.locals.len() {
            if let Some(binds) = bones.iter().map(|b| b.bind_matrix).collect::<Option<Vec<[f32; 16]>>>() {
                let bm_head = self.by_hash.get(&joaat("BM_Head")).copied();
                let mut parent: Vec<Option<usize>> = bones.iter().map(|b| b.parent.map(|p| p as usize)).collect();
                let mut attached: HashMap<usize, Trs> = HashMap::new();
                if let Some(h) = bm_head {
                    for i in ["FB_Earring_L_Root", "FB_Earring_R_Root"].iter().filter_map(|n| self.by_hash.get(&joaat(n)).copied()) {
                        if h < i && parent[i] == bones[h].parent.map(|p| p as usize) {
                            parent[i] = Some(h);
                            attached.insert(i, to_trs(&mul(&affine_inverse(&binds[h]), &binds[i])));
                        }
                    }
                }
                let mut out = self.matrices.clone();
                let mut model: Vec<Trs> = binds.iter().map(to_trs).collect();
                for i in 0..bones.len() {
                    model[i] = match parent[i] {
                        Some(p) if p < i => compose(model[p], attached.get(&i).copied().unwrap_or(shared_locals[i])),
                        Some(_) => continue,
                        None => shared_locals[i],
                    };
                    if shared_touched[i] || parent[i].is_some_and(|p| p < i && out[p] != self.matrices[p]) {
                        out[i] = from_trs(model[i].0, model[i].1, model[i].2);
                    }
                }
                (Some(out), Some(model))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let parent_models: &[Trs] = shared_model_owned.as_deref().unwrap_or(&self.model);
        let mut own_model: Vec<Option<Trs>> = vec![None; own.len()];
        let mut moved = vec![false; own.len()];
        for (k, b) in own.iter().enumerate() {
            let local = locals.get(&own_hashes[k]).copied().unwrap_or_else(|| stored(b));
            let (parent_model, parent_moved) = match b.parent.map(|p| p as usize) {
                None => match b.parent_hash.and_then(|h| self.by_hash.get(&h).copied()) {
                    Some(pi) => (parent_models[pi], false),
                    None => continue,
                },
                Some(p) if p < k => match own_model[p] {
                    Some(pm) => (pm, moved[p]),
                    None => continue,
                },
                Some(_) => continue,
            };
            own_model[k] = Some(compose(parent_model, local));
            moved[k] = touched[k] || parent_moved;
        }
        let own_out = own_model
            .into_iter()
            .zip(moved)
            .map(|(m, mv)| m.filter(|_| mv).map(|(t, q, s)| from_trs(t, q, s)))
            .collect();
        (shared_matrices, own_out)
    }

    /// Pose clothing or accessory helper bones through a priority-ordered chain
    /// of garment rigs (`GarmentSurface*` -> `Garment_Shapes*` /
    /// `Accessory_Shapes*`): each rig reads the current bone locals (starting
    /// from the shaped shared skeleton plus `own`'s stored locals) and the
    /// body-shape float `inputs`, and writes its bone outputs back into the
    /// local map for subsequent rigs.
    ///
    /// Returns, per bone of `own`, its posed model-space matrix when any rig
    /// moved it or one of its `own` ancestors; `None` for bones left untouched
    /// (which follow their shared-skeleton parent rigidly).
    pub fn garment_chain(&self, rigs: &[&Rig], inputs: &HashMap<u32, f32>, own: &[Bone]) -> Vec<Option<[f32; 16]>> {
        if rigs.is_empty() || own.is_empty() {
            return vec![None; own.len()];
        }
        self.garment_chain_full(&[], rigs, inputs, own).1
    }
}

/// Rig path of the LOD0 body-shape rig.
pub fn rig_path(female: bool) -> &'static str {
    if female {
        "anim/rig/generated/source/ped/human/female/body/LOD0_Body_Shapes_Female"
    } else {
        "anim/rig/generated/source/ped/human/male/body/LOD0_Body_Shapes_Male"
    }
}

/// Look up a rig by path in a rig dictionary resource: header +0x48 pointer
/// to hash buckets, +0x50 bucket count; entry {u32 joaat(path), u64 wrapper,
/// u64 next}; wrapper +0x20 pointer to the rig ("RIG" + byte 2 + u32 size,
/// then the "RIG0" blob of that size at +0x100).
pub fn dict_rig<'a>(r: &'a Resource, path: &str) -> Option<&'a [u8]> {
    let target = joaat(path);
    let buckets = r.sys_off(r.u64(0x48))?;
    let n = r.u32(0x50) as usize;
    if n == 0 || n > 1 << 20 || buckets + 8 * n > r.sys.len() {
        return None;
    }
    for i in 0..n {
        let mut e = r.u64(buckets + 8 * i);
        let mut guard = 0;
        while e != 0 && guard < 4096 {
            let Some(o) = r.sys_off(e).filter(|o| o + 24 <= r.sys.len()) else { break };
            if r.u32(o) == target {
                let w = r.sys_off(r.u64(o + 8))?;
                let rig = r.sys_off(r.u64(w + 0x20))?;
                let blob = r.sys.get(rig..)?;
                if blob.get(0..4)? != b"RIG" {
                    return None;
                }
                // the size is the inner RIG0 blob's
                let size = u32::from_le_bytes(blob.get(4..8)?.try_into().ok()?) as usize;
                return blob.get(0x100..(0x100 + size).min(blob.len()));
            }
            e = r.u64(o + 16);
            guard += 1;
        }
    }
    None
}

/// The rig dictionary resource of `anim.rpf` (found once on success by probing
/// the large resources in the anim.rpf index; the id is cached in the work
/// directory as `index/anim.rigdict`).
fn rig_dict(game_root: &Path) -> Result<&'static Resource, String> {
    static D: RetryOnce<Resource> = RetryOnce::new();
    D.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("anim.rpf index ({}): {e}; index anim.rpf first", ixp.display()))?;
        let arch = game_root.join("anim.rpf");
        let cache = work.join("index").join("anim.rigdict");
        let ok = |r: &Resource| dict_rig(r, rig_path(true)).is_some();
        if let Some(id) = std::fs::read_to_string(&cache).ok() {
            if let Some(e) = ix.entries.iter().find(|e| e.id == id.trim()) {
                if let Ok(r) = Resource::load_sys(&arch, e) {
                    if ok(&r) {
                        return Ok(r);
                    }
                }
            }
        }
        let mut cand: Vec<_> = ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::RageObj && e.usize >= 1 << 20 && !e.streams.is_empty()).collect();
        cand.sort_by_key(|e| std::cmp::Reverse(e.usize));
        for e in cand {
            if let Ok(r) = Resource::load_sys(&arch, e) {
                if ok(&r) {
                    let _ = crate::atomic::write(&cache, &e.id);
                    return Ok(r);
                }
            }
        }
        Err("body-shape rig dictionary not found in anim.rpf (index it again with this version)".into())
    })
}

/// Rig path of the garment surface rig, which poses clothing helper bones
/// (`GM_U01_*`) from the body bones.
pub fn garment_rig_path(female: bool) -> &'static str {
    if female {
        "anim/rig/generated/source/ped/human/female/garment/GarmentSurfaceFemale"
    } else {
        "anim/rig/generated/source/ped/human/male/garment/GarmentSurfaceMale"
    }
}

fn load(game_root: &Path, path: &str) -> Result<Rig, String> {
    let d = rig_dict(game_root)?;
    let blob = dict_rig(d, path).ok_or_else(|| format!("{path} not in the rig dictionary"))?;
    parse_rig(blob).ok_or_else(|| format!("{path}: unexpected RIG0 layout"))
}

/// The LOD0 body-shape rig for a body (cached on success).
pub fn get(game_root: &Path, female: bool) -> Result<&'static Rig, String> {
    static F: RetryOnce<Rig> = RetryOnce::new();
    static M: RetryOnce<Rig> = RetryOnce::new();
    let cell = if female { &F } else { &M };
    cell.get_or_try_init(|| load(game_root, rig_path(female)))
}

/// The garment surface rig for a body (cached on success).
pub fn get_garment(game_root: &Path, female: bool) -> Result<&'static Rig, String> {
    static F: RetryOnce<Rig> = RetryOnce::new();
    static M: RetryOnce<Rig> = RetryOnce::new();
    let cell = if female { &F } else { &M };
    cell.get_or_try_init(|| load(game_root, garment_rig_path(female)))
}

/// Rig path of the canonical human mouth rig (`Mouth_Shapes_Male`), which
/// drives upper/lower teeth (`FB_Teeth_Main_Top`, `FB_Teeth_Main_Bot`,
/// `FB_Teeth_Additive_Bot`) and tongue (`FB_Tongue_*`) from 14 per-character
/// preset float inputs (`890b5009`) plus tongue/ear-canal `FACIAL_TRANSLATION`
/// controls (channels 4 and 5) on both male and female adult ped skeletons.
pub fn mouth_rig_path() -> &'static str {
    "anim/rig/canonical/source/ped/human/male/body/Mouth_Shapes_Male"
}

/// Rig path of the canonical kid mouth rig (`Mouth_Shapes_Kid`).
pub fn mouth_kid_rig_path() -> &'static str {
    "anim/rig/canonical/source/ped/human/Kid/body/Mouth_Shapes_Kid"
}

/// Rig path of the canonical infant mouth rig (`Mouth_Shapes_Infant`).
pub fn mouth_infant_rig_path() -> &'static str {
    "anim/rig/canonical/source/ped/human/Infant/body/Mouth_Shapes_Infant"
}

/// Rig path of the canonical individual-tooth shaping rig (`Teeth_Shapes_Male`),
/// which drives rotation and scale of all 12 individual front teeth
/// (`FB_Teeth_{L,R}_{Incisor00..11,Canine00..01}_{Top,Bot}`) from 48 float
/// inputs on both male and female adult ped skeletons.
pub fn teeth_rig_path() -> &'static str {
    "anim/rig/canonical/source/ped/human/male/body/Teeth_Shapes_Male"
}

/// Rig path of the canonical LOD0 face-shapes rig, which drives the
/// `FB_Retargeting_*` cheek/lip/nose bones from `FACIAL_TRANSLATION` controls.
pub fn face_shapes_rig_path(female: bool) -> &'static str {
    if female {
        "anim/rig/canonical/source/ped/human/female/facial/LOD0_Face_Shapes_Female"
    } else {
        "anim/rig/canonical/source/ped/human/male/facial/LOD0_Face_Shapes_Male"
    }
}

/// The canonical face/mouth rig dictionary resource of `anim.rpf` (cached on
/// success as `index/anim.facerigdict`).
fn face_rig_dict(game_root: &Path) -> Result<&'static Resource, String> {
    static D: RetryOnce<Resource> = RetryOnce::new();
    D.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("anim.rpf index ({}): {e}; index anim.rpf first", ixp.display()))?;
        let arch = game_root.join("anim.rpf");
        let cache = work.join("index").join("anim.facerigdict");
        let ok = |r: &Resource| dict_rig(r, mouth_rig_path()).is_some();
        if let Some(id) = std::fs::read_to_string(&cache).ok() {
            if let Some(e) = ix.entries.iter().find(|e| e.id == id.trim()) {
                if let Ok(r) = Resource::load_sys(&arch, e) {
                    if ok(&r) {
                        return Ok(r);
                    }
                }
            }
        }
        let mut cand: Vec<_> = ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::RageObj && e.usize >= 512 << 10 && !e.streams.is_empty()).collect();
        cand.sort_by_key(|e| std::cmp::Reverse(e.usize));
        for e in cand {
            if let Ok(r) = Resource::load_sys(&arch, e) {
                if ok(&r) {
                    let _ = crate::atomic::write(&cache, &e.id);
                    return Ok(r);
                }
            }
        }
        Err("face rig dictionary (anim.facerigdict) not found in anim.rpf".into())
    })
}

fn load_face(game_root: &Path, path: &str) -> Result<Rig, String> {
    let d = face_rig_dict(game_root)?;
    let blob = dict_rig(d, path).ok_or_else(|| format!("{path} not in the face rig dictionary"))?;
    parse_rig(blob).ok_or_else(|| format!("{path}: unexpected RIG0 layout"))
}

/// OBSCURA patch C: the mouth rig path `get_mouth_for` loads for a ped name.
pub fn mouth_rig_path_for(name: &str) -> &'static str {
    match crate::pedskel::source_for(name) {
        "ambient_kidbody" => mouth_kid_rig_path(),
        "ambient_infantbody" => mouth_infant_rig_path(),
        _ => mouth_rig_path(),
    }
}

/// The canonical human mouth rig (`Mouth_Shapes_Male`, cached on success).
pub fn get_mouth(game_root: &Path) -> Result<&'static Rig, String> {
    static R: RetryOnce<Rig> = RetryOnce::new();
    R.get_or_try_init(|| load_face(game_root, mouth_rig_path()))
}

/// The canonical human mouth rig for a ped drawable name (`Mouth_Shapes_Kid`
/// for kids, `Mouth_Shapes_Infant` for infants, `Mouth_Shapes_Male` for adults).
pub fn get_mouth_for(game_root: &Path, name: &str) -> Result<&'static Rig, String> {
    static K: RetryOnce<Rig> = RetryOnce::new();
    static I: RetryOnce<Rig> = RetryOnce::new();
    match crate::pedskel::source_for(name) {
        "ambient_kidbody" => K.get_or_try_init(|| load_face(game_root, mouth_kid_rig_path())),
        "ambient_infantbody" => I.get_or_try_init(|| load_face(game_root, mouth_infant_rig_path())),
        _ => get_mouth(game_root),
    }
}

/// The canonical individual-tooth shaping rig (`Teeth_Shapes_Male`, cached on success).
pub fn get_teeth(game_root: &Path) -> Result<&'static Rig, String> {
    static R: RetryOnce<Rig> = RetryOnce::new();
    R.get_or_try_init(|| load_face(game_root, teeth_rig_path()))
}

/// The canonical LOD0 face-shapes rig for a male or female ped (cached on success).
pub fn get_face_shapes(game_root: &Path, female: bool) -> Result<&'static Rig, String> {
    static F: RetryOnce<Rig> = RetryOnce::new();
    static M: RetryOnce<Rig> = RetryOnce::new();
    let cell = if female { &F } else { &M };
    cell.get_or_try_init(|| load_face(game_root, face_shapes_rig_path(female)))
}

/// Asset-registry property (`20e0f6ed` / wardrobe tag `12f85293`):
/// `joaat("rigsets")` = list of `joaat("anim/rigset/...")` rig-set keys owned
/// by a garment or accessory asset.
pub const PROP_RIGSETS: u32 = 0xa2c6_e7b9;

/// Asset-registry property (`20e0f6ed`, same key as `PRESET_ITEM_KEYS[3]`):
/// list of `890b5009` rig-preset item hashes attached to an asset (on ped
/// `*_eyes_full` and `*_head_*_full` assets, this carries each sculpted head's
/// `Mouth_Shapes_*` and `Teeth_Shapes_Male` float inputs).
pub const PROP_RIG_PRESETS: u32 = 0x179c_8d5c;

/// One rig entry inside a `RigSet` of `anim/rig_sets/rig_sets.zmt`
/// (`rage__crRigSetManager`, RBF0 in `anim.rpf`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSetEntry {
    pub dictionary: String,
    pub rig: String,
    pub group: String,
    pub priority: i32,
}

/// Parse decoded `rage__crRigSetManager` XML (`rig_sets.zmt`) into
/// `joaat(rigset_key) -> entries`.
pub fn parse_rig_sets_xml(xml: &str) -> HashMap<u32, Vec<RigSetEntry>> {
    let mut out: HashMap<u32, Vec<RigSetEntry>> = HashMap::new();
    let tag_val = |block: &str, tag: &str| -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let a = block.find(&open)? + open.len();
        let b = block[a..].find(&close)?;
        Some(block[a..a + b].trim().to_string())
    };
    let val_attr = |block: &str, tag: &str| -> Option<i32> {
        let open = format!("<{tag} value=\"");
        let a = block.find(&open)? + open.len();
        let b = block[a..].find('"')?;
        block[a..a + b].trim().parse::<i32>().ok()
    };
    for chunk in xml.split("<Item key=\"").skip(1) {
        let Some((key, rest)) = chunk.split_once('"') else { continue };
        let Some(entries_start) = rest.find("<Entries>") else { continue };
        let rest = &rest[entries_start + "<Entries>".len()..];
        let entries_block = &rest[..rest.find("</Entries>").unwrap_or(rest.len())];
        let mut entries = Vec::new();
        for item in entries_block.split("<Item>").skip(1) {
            let item = &item[..item.find("</Item>").unwrap_or(item.len())];
            let (Some(dictionary), Some(rig), Some(group)) = (tag_val(item, "Dictionary"), tag_val(item, "Rig"), tag_val(item, "Group")) else { continue };
            let priority = val_attr(item, "Priority").unwrap_or(0);
            entries.push(RigSetEntry { dictionary, rig, group, priority });
        }
        if !entries.is_empty() {
            out.insert(joaat(key.trim()), entries);
        }
    }
    out
}

/// The `rage__crRigSetManager` table from `anim.rpf` (`anim/rig_sets/rig_sets.zmt`,
/// RBF0; cached once).
pub fn rig_sets(game_root: &Path) -> Result<&'static HashMap<u32, Vec<RigSetEntry>>, String> {
    static R: RetryOnce<HashMap<u32, Vec<RigSetEntry>>> = RetryOnce::new();
    R.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("anim.rpf index ({}): {e}; index anim.rpf first", ixp.display()))?;
        let arch = game_root.join("anim.rpf");
        for e in ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::Rbf) {
            let Ok(b) = crate::scan::read_entry(&arch, e) else { continue };
            if !b.windows(21).any(|w| w == b"rage__crRigSetManager") {
                continue;
            }
            let (xml, _) = crate::rbf::to_xml(&b).map_err(|err| format!("rig_sets.zmt ({}): {err}", e.id))?;
            let m = parse_rig_sets_xml(&xml);
            if !m.is_empty() {
                return Ok(m);
            }
        }
        Err("rig_sets.zmt (rage__crRigSetManager) not found in anim.rpf".into())
    })
}

const RIGSETS_CACHE_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct AssetRigSetsCache {
    version: u32,
    /// Asset GUID (16 hex digits) -> `PROP_RIGSETS` (`0xa2c6e7b9`) rig-set hashes.
    sets: BTreeMap<String, Vec<u32>>,
}

/// Asset GUID -> `PROP_RIGSETS` (`0xa2c6e7b9`) rig-set hashes from `packs.rpf`'s
/// `20e0f6ed` asset registries (built once and cached in
/// `<work>/index/garment_rigsets.json`).
pub(crate) fn asset_rigsets(game_root: &Path) -> Result<&'static HashMap<u64, Vec<u32>>, String> {
    static T: RetryOnce<HashMap<u64, Vec<u32>>> = RetryOnce::new();
    T.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "packs.rpf");
        let cache = work.join("index").join("garment_rigsets.json");
        let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        if let Ok(b) = std::fs::read(&cache) {
            if let Ok(c) = serde_json::from_slice::<AssetRigSetsCache>(&b) {
                if c.version == RIGSETS_CACHE_VERSION && stamp(&cache) >= stamp(&ixp) {
                    let m = c.sets.into_iter().filter_map(|(k, v)| Some((u64::from_str_radix(&k, 16).ok()?, v))).collect();
                    return Ok(m);
                }
            }
        }
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("packs.rpf index ({}): {e}; index packs.rpf first", ixp.display()))?;
        let arch = game_root.join("packs.rpf");
        let props = crate::hairlink::registry_props_any(&arch, &ix.entries, &[PROP_RIGSETS]);
        let mut out: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut saved: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (g, mut p) in props {
            if let Some(mut v) = p.remove(&PROP_RIGSETS) {
                let mut seen = HashSet::new();
                v.retain(|x| seen.insert(*x));
                if !v.is_empty() {
                    saved.insert(format!("{g:016x}"), v.clone());
                    out.insert(g, v);
                }
            }
        }
        if !saved.is_empty() {
            let c = AssetRigSetsCache { version: RIGSETS_CACHE_VERSION, sets: saved };
            if let Ok(b) = serde_json::to_vec(&c) {
                let _ = crate::atomic::write(&cache, b);
            }
        }
        Ok(out)
    })
}

/// Select the bind-pose shaping rigs (`generated@source` and cull-surface
/// copy rigs from `canonical@source`) for a list of rig-set hashes, sorted by
/// `(priority, rig)` ascending and deduplicated.
///
/// Uses every `Group == "identity"` entry in `generated@source` (excluding
/// `Body_Shapes` rigs, which already ran on the shared ped skeleton). Also
/// includes bind-pose shaping rigs that game rig sets place only in
/// `deformation*`:
/// - `GarmentSurface` / `BandanaSurface` surface-transfer rigs (including
///   `canonical@source` `GarmentSurface*Cull*` / `BandanaSurface*Cull*`, which
///   copy posed `GM_U01_*` helper bones onto `GM_CULL_*` cull-volume bones);
/// - cull-volume `Garment_Shapes` rigs (`CullVolumes_Garment_Shapes`,
///   `CullCollar*`, `Cull*_Dress`, `CullHoodUp`, excluding runtime `SleeveRoll`);
/// - `Accessory_Shapes` (when a rig set has none in `identity`, e.g. watches,
///   bracelets, masks, straps, holsters) and `MuffinDrape`.
pub fn select_garment_rig_paths(table: &HashMap<u32, Vec<RigSetEntry>>, rigset_hashes: &[u32]) -> Vec<String> {
    let mut picks: Vec<(i32, String)> = Vec::new();
    for &h in rigset_hashes {
        let Some(entries) = table.get(&h) else { continue };
        let mut has_id_acc = false;
        for e in entries {
            if e.dictionary != "generated@source" {
                continue;
            }
            if e.group == "identity" {
                if e.rig.contains("Body_Shapes") || e.rig.contains("LOD1_") || e.rig.contains("LOD2_") || e.rig.contains("LOD3_") {
                    continue;
                }
                if e.rig.contains("Accessory_Shapes") {
                    has_id_acc = true;
                }
                picks.push((e.priority, e.rig.clone()));
            }
        }
        for e in entries {
            if !matches!(e.group.as_str(), "deformation" | "deformation[1]" | "deformation[2]") {
                continue;
            }
            if e.rig.contains("Bounds") || e.rig.contains("PoseDeformation") || e.rig.contains("Body_Shapes") {
                continue;
            }
            // Most `*_BaseDeformation*` rigs in `deformation*` are runtime
            // pose/attachment offsets (e.g. `GunAttach_Holsters_*`), which must
            // stay skipped; however, Layer-2 surface-copy `Garment_BaseDeformation`
            // rigs (`*Upper02*_Garment_BaseDeformation*` / `*Lower02*_Garment_BaseDeformation*`,
            // e.g. `RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_*`)
            // are pure `0x24`/`0x25` copies that propagate posed `GM_U01_*` onto
            // `GM_U02_*` before Layer-2 holster/belt `Accessory_Shapes` run.
            let layer2_surface_base = e.rig.contains("Garment_BaseDeformation")
                && (e.rig.contains("Upper02") || e.rig.contains("Lower02"));
            if e.rig.contains("BaseDeformation") && !layer2_surface_base {
                continue;
            }
            if e.dictionary == "canonical@source" {
                if e.rig.contains("GarmentSurface") || e.rig.contains("BandanaSurface") {
                    picks.push((e.priority, e.rig.clone()));
                }
                continue;
            }
            if e.dictionary != "generated@source" {
                continue;
            }
            let acc_only = !has_id_acc && e.rig.contains("Accessory_Shapes") && !e.rig.contains("LOD1_") && !e.rig.contains("LOD2_") && !e.rig.contains("LOD3_") && !e.rig.contains("Cull");
            let muffin = e.rig.contains("MuffinDrape");
            let surface = e.rig.contains("GarmentSurface");
            let cull_shapes = e.rig.contains("Garment_Shapes") && e.rig.contains("Cull") && !e.rig.contains("SleeveRoll");
            if acc_only || muffin || surface || cull_shapes || layer2_surface_base {
                picks.push((e.priority, e.rig.clone()));
            }
        }
    }
    picks.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = HashSet::new();
    picks.into_iter().map(|(_, r)| r).filter(|r| seen.insert(r.clone())).collect()
}

/// Collect the rig-set hashes for `drawable_name`. For `_cull_NN` variants,
/// merges the `_full` twin's rig-set hashes as well: cull variants carry
/// `GarmentCull*` rig sets whose `GarmentSurface*Cull*` rigs copy `GM_U01_*`
/// helper bones (populated by the `_full` twin's `*_Upper_GarmentSurface_*`
/// rigs) onto the drawable's `GM_CULL_*` bones.
pub(crate) fn garment_rig_hashes(assets: &HashMap<u64, Vec<u32>>, drawable_name: &str) -> Vec<u32> {
    let mut hashes = assets.get(&asset_id(drawable_name)).cloned().unwrap_or_default();
    if let Some((prefix, _)) = drawable_name.split_once("_cull_") {
        let full = format!("{prefix}_full");
        if let Some(v) = assets.get(&asset_id(&full)) {
            for &h in v {
                if !hashes.contains(&h) {
                    hashes.push(h);
                }
            }
        }
    }
    hashes
}

/// If a rig chain contains a `canonical@source` cull-surface copy rig
/// (`GarmentSurface*Cull*` or `BandanaSurface*Cull*`, which copies `GM_U01_*`
/// into `GM_CULL_*`) without any base `GarmentSurface` rig populating
/// `GM_U01_*` first, prepend the generic `GarmentSurface<Female|Male>` rig.
fn ensure_cull_surface_source(paths: &mut Vec<String>, female: bool) {
    let needs_u01 = paths.iter().any(|p| p.contains("SurfaceMaleCull") || p.contains("SurfaceFemaleCull"));
    let has_u01 = paths
        .iter()
        .any(|p| p.contains("_Upper_GarmentSurface_") || p.contains("_Lower_GarmentSurface_") || p.ends_with("/GarmentSurfaceMale") || p.ends_with("/GarmentSurfaceFemale"));
    if needs_u01 && !has_u01 {
        paths.insert(0, garment_rig_path(female).to_string());
    }
}

/// Load and cache any rig in `anim.rigdict` (`generated@source`) or
/// `anim.facerigdict` (`canonical@source`) by its full path.
pub fn get_rig_by_path(game_root: &Path, path: &str) -> Result<&'static Rig, String> {
    static CACHE: OnceLock<Mutex<HashMap<String, &'static Rig>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&r) = map.lock().unwrap().get(path) {
        return Ok(r);
    }
    let rig = if path.starts_with("anim/rig/canonical/") { load_face(game_root, path)? } else { load(game_root, path)? };
    let leaked: &'static Rig = Box::leak(Box::new(rig));
    let mut g = map.lock().unwrap();
    Ok(*g.entry(path.to_string()).or_insert(leaked))
}

/// Lower-body hips/waistband garment surface rig path
/// (`HipsWaistband_Lower_GarmentSurface_<Female|Male>`).
pub fn hips_waistband_rig_path(female: bool) -> &'static str {
    if female {
        "anim/rig/generated/source/ped/human/female/garment/surface/HipsWaistband_Lower_GarmentSurface_Female"
    } else {
        "anim/rig/generated/source/ped/human/male/garment/surface/HipsWaistband_Lower_GarmentSurface_Male"
    }
}

/// If a garment's own helper skeleton carries lower-body waistband bones
/// (`GM_L01_*`, e.g. tucked-in tops `_tu_` whose hem follows the pants/shorts
/// waistband) without any `*_Lower_GarmentSurface_*` rig in its own rig sets,
/// prepend `HipsWaistband_Lower_GarmentSurface_<Female|Male>` so the tucked
/// waist expands with body weight instead of staying pinned at neutral bind.
fn ensure_lower_surface_source(paths: &mut Vec<String>, has_l01: bool, female: bool) {
    if !has_l01 {
        return;
    }
    let has_lower = paths
        .iter()
        .any(|p| p.contains("_Lower_GarmentSurface_") || p.ends_with("/GarmentSurfaceMale") || p.ends_with("/GarmentSurfaceFemale"));
    if !has_lower {
        paths.insert(0, hips_waistband_rig_path(female).to_string());
    }
}

/// Like [`garment_rigs_for_skeleton`], also inheriting the worn Layer-1 upper
/// (`top`/`full`) or lower (`bottom`/`full`) garment's non-cull `GarmentSurface`
/// + `Garment_Shapes` rig chain when `drawable_name` carries `GM_U01_*` or
/// `GM_L01_*` helper bones but has no own `PROP_RIGSETS` entry (e.g. shirt
/// badges, ties, and name tags that ride on the worn shirt's shared `GM_U01_*`
/// skeleton in RAGE).
pub fn garment_rigs_for_skeleton_with_fallback(
    game_root: &Path,
    drawable_name: &str,
    own_bones: &[Bone],
    upper_source: Option<&str>,
    lower_source: Option<&str>,
) -> Result<Vec<(String, &'static Rig)>, String> {
    let own_rigs = garment_rigs_for_skeleton(game_root, drawable_name, own_bones)?;
    if !own_rigs.is_empty() || own_bones.is_empty() {
        return Ok(own_rigs);
    }
    let has_u01 = own_bones.iter().any(|b| b.name.starts_with("GM_U01_"));
    let has_l01 = own_bones.iter().any(|b| b.name.starts_with("GM_L01_"));
    let src = if has_u01 {
        upper_source
    } else if has_l01 {
        lower_source
    } else {
        None
    };
    let Some(src) = src.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(drawable_name)) else {
        return Ok(Vec::new());
    };
    let assets = asset_rigsets(game_root)?;
    let hashes = garment_rig_hashes(assets, src);
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let table = rig_sets(game_root)?;
    let mut paths: Vec<String> = select_garment_rig_paths(table, &hashes)
        .into_iter()
        .filter(|p| !p.contains("Cull"))
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let female = crate::pedskel::is_female_name(drawable_name) || paths.iter().any(|p| p.contains("Female"));
    ensure_lower_surface_source(&mut paths, has_l01, female);
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if let Ok(r) = get_rig_by_path(game_root, &p) {
            out.push((p, r));
        }
    }
    Ok(out)
}

/// Pick the worn Layer-1 `(upper, lower)` garment drawable names from an
/// outfit's `(slot, drawable_name)` list so `GM_U01_*` / `GM_L01_*` accessories
/// with no own `PROP_RIGSETS` (e.g. badges, ties, name tags) can inherit the
/// worn Layer-1 shirt/pants rig chain.
pub fn outfit_layer_rig_sources(parts: &[(&str, &str)]) -> (Option<String>, Option<String>) {
    let valid = |d: &str| {
        let l = d.to_ascii_lowercase();
        !d.is_empty() && !l.contains("_nude_") && !l.starts_with("head_")
    };
    let upper = parts
        .iter()
        .find(|&&(s, d)| s == "top" && valid(d))
        .or_else(|| parts.iter().find(|&&(s, d)| s == "full" && valid(d)))
        .map(|&(_, d)| d.to_string());
    let lower = parts
        .iter()
        .find(|&&(s, d)| s == "bottom" && valid(d))
        .or_else(|| parts.iter().find(|&&(s, d)| s == "full" && valid(d)))
        .map(|&(_, d)| d.to_string());
    (upper, lower)
}

/// Whether `rig` reads any float input key in `inputs` (either via its float
/// `inputs` map or via a scalar type-3 channel in `bone_in`).
pub fn rig_uses_inputs(rig: &Rig, inputs: &HashMap<u32, f32>) -> bool {
    rig.inputs.keys().any(|h| inputs.contains_key(h))
        || rig.bone_in.iter().any(|c| c.t == 3 && inputs.contains_key(&c.hash))
}

/// Resolve the garment / accessory shaping rigs for a drawable name from
/// `packs.rpf`'s `20e0f6ed` asset registries (`PROP_RIGSETS`) and
/// `anim/rig_sets/rig_sets.zmt`. For `_cull_NN` variants, merges the `_full`
/// twin's rig sets so `GM_U01_*` helper bones are posed before the cull-volume
/// rigs copy and shape `GM_CULL_*`. Returns `(rig_path, rig)` pairs in
/// execution priority order.
pub fn garment_rigs_for(game_root: &Path, drawable_name: &str) -> Result<Vec<(String, &'static Rig)>, String> {
    garment_rigs_for_skeleton(game_root, drawable_name, &[])
}

/// Like [`garment_rigs_for`], also inspecting the drawable's own helper
/// `skeleton` so tucked garments carrying `GM_L01_*` waistband bones receive
/// `HipsWaistband_Lower_GarmentSurface_<Female|Male>` when their own rig sets
/// only list upper-body surface rigs.
pub fn garment_rigs_for_skeleton(game_root: &Path, drawable_name: &str, own_bones: &[Bone]) -> Result<Vec<(String, &'static Rig)>, String> {
    if drawable_name.is_empty() {
        return Ok(Vec::new());
    }
    let assets = asset_rigsets(game_root)?;
    let hashes = garment_rig_hashes(assets, drawable_name);
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let table = rig_sets(game_root)?;
    let mut paths = select_garment_rig_paths(table, &hashes);
    let female = crate::pedskel::is_female_name(drawable_name) || paths.iter().any(|p| p.contains("Female"));
    ensure_cull_surface_source(&mut paths, female);
    ensure_lower_surface_source(&mut paths, own_bones.iter().any(|b| b.name.starts_with("GM_L01_")), female);
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if let Ok(r) = get_rig_by_path(game_root, &p) {
            out.push((p, r));
        }
    }
    Ok(out)
}

const RIG_PRESETS_CACHE_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct AssetRigPresetsCache {
    version: u32,
    /// Asset GUID (16 hex digits) -> `PROP_RIG_PRESETS` (`0x179c8d5c`) preset item hashes.
    presets: BTreeMap<String, Vec<u32>>,
}

/// Asset GUID -> `PROP_RIG_PRESETS` (`0x179c8d5c`) `890b5009` preset hashes
/// from `packs.rpf`'s `20e0f6ed` asset registries (built once and cached in
/// `<work>/index/asset_rig_presets.json`).
pub(crate) fn asset_rig_presets(game_root: &Path) -> Result<&'static HashMap<u64, Vec<u32>>, String> {
    static T: RetryOnce<HashMap<u64, Vec<u32>>> = RetryOnce::new();
    T.get_or_try_init(|| {
        let work = crate::names::work_dir().ok_or("no work directory")?;
        let ixp = crate::scan::index_path(&work.join("index"), "packs.rpf");
        let cache = work.join("index").join("asset_rig_presets.json");
        let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        if let Ok(b) = std::fs::read(&cache) {
            if let Ok(c) = serde_json::from_slice::<AssetRigPresetsCache>(&b) {
                if c.version == RIG_PRESETS_CACHE_VERSION && stamp(&cache) >= stamp(&ixp) {
                    let m = c.presets.into_iter().filter_map(|(k, v)| Some((u64::from_str_radix(&k, 16).ok()?, v))).collect();
                    return Ok(m);
                }
            }
        }
        let ix = crate::scan::load_index(&ixp).map_err(|e| format!("packs.rpf index ({}): {e}; index packs.rpf first", ixp.display()))?;
        let arch = game_root.join("packs.rpf");
        let props = crate::hairlink::registry_props_any(&arch, &ix.entries, &[PROP_RIG_PRESETS]);
        let mut out: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut saved: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (g, mut p) in props {
            if let Some(mut v) = p.remove(&PROP_RIG_PRESETS) {
                let mut seen = HashSet::new();
                v.retain(|x| seen.insert(*x));
                if !v.is_empty() {
                    saved.insert(format!("{g:016x}"), v.clone());
                    out.insert(g, v);
                }
            }
        }
        if !saved.is_empty() {
            let c = AssetRigPresetsCache { version: RIG_PRESETS_CACHE_VERSION, presets: saved };
            if let Ok(b) = serde_json::to_vec(&c) {
                let _ = crate::atomic::write(&cache, b);
            }
        }
        Ok(out)
    })
}

/// Pure resolver for `head_mouth_teeth_controls`: given an outfit's drawable
/// names, the `20e0f6ed` `PROP_RIG_PRESETS` map, the `890b5009` direct float
/// rig-input table, and the set of accepted `Mouth_Shapes_*` / `Teeth_Shapes_*`
/// float input hashes, returns deterministic `("rig:<8-hex>", value)` controls.
///
/// Head presets are applied first and `*_eyes_full` presets second, so sculpted
/// per-head eye-asset mouth/teeth presets override generic head defaults while
/// head-only assets (which carry no eye-asset preset) keep their full preset.
/// If a head drawable is listed without its `*_eyes_full` twin (e.g. partial
/// `--parts head,teeth` exports), the paired `*_eyes_full` asset id is probed
/// automatically as well.
pub(crate) fn head_mouth_teeth_controls_from(
    drawable_names: &[&str],
    asset_presets: &HashMap<u64, Vec<u32>>,
    rig_floats: &HashMap<u32, Vec<(u32, f32)>>,
    allowed_inputs: &HashSet<u32>,
) -> Vec<(String, f32)> {
    let mut head_guids: Vec<u64> = Vec::new();
    let mut eye_guids: Vec<u64> = Vec::new();
    let push_uniq = |dst: &mut Vec<u64>, g: u64| {
        if !dst.contains(&g) {
            dst.push(g);
        }
    };
    for &raw in drawable_names {
        let low = raw.to_ascii_lowercase();
        let is_eyes = low.contains("_eyes_") || low.ends_with("_eyes") || low.ends_with("_eyes_full");
        if is_eyes {
            push_uniq(&mut eye_guids, asset_id(&low));
        } else if crate::headskin::is_head(&low) || low.contains("head_") {
            push_uniq(&mut head_guids, asset_id(&low));
            if let Some(stem) = low.strip_suffix("_full") {
                push_uniq(&mut eye_guids, asset_id(&format!("{stem}_eyes_full")));
            } else {
                push_uniq(&mut eye_guids, asset_id(&format!("{low}_eyes")));
                push_uniq(&mut eye_guids, asset_id(&format!("{low}_eyes_full")));
            }
        }
    }
    let mut resolved: BTreeMap<u32, f32> = BTreeMap::new();
    for g in head_guids.into_iter().chain(eye_guids) {
        let Some(preset_ids) = asset_presets.get(&g) else { continue };
        for pid in preset_ids {
            let Some(entries) = rig_floats.get(pid) else { continue };
            for &(h, v) in entries {
                if allowed_inputs.contains(&h) && v.is_finite() {
                    resolved.insert(h, v);
                }
            }
        }
    }
    resolved
        .into_iter()
        .filter(|&(_, v)| v != 0.0)
        .map(|(h, v)| (format!("rig:{h:08x}"), v))
        .collect()
}

/// Resolve per-character `Mouth_Shapes_*` and `Teeth_Shapes_Male` float inputs
/// for an outfit's head / eyes drawables from `packs.rpf`'s `20e0f6ed` asset
/// registries (`PROP_RIG_PRESETS`) and `anim.rpf`'s `890b5009` preset PSOs.
/// Returns an empty list if `anim.rpf` or `packs.rpf` is not indexed or none
/// of the drawables carry mouth/teeth presets.
pub fn head_mouth_teeth_controls(game_root: &Path, drawable_names: &[&str]) -> Vec<(String, f32)> {
    if drawable_names.is_empty() {
        return Vec::new();
    }
    let Ok(asset_presets) = asset_rig_presets(game_root) else { return Vec::new() };
    let Ok(rig_floats) = preset_rig_floats_table(game_root) else { return Vec::new() };
    let mut allowed: HashSet<u32> = HashSet::new();
    if let Ok(m) = get_mouth(game_root) {
        allowed.extend(m.inputs.keys().copied());
    }
    if let Ok(t) = get_teeth(game_root) {
        allowed.extend(t.inputs.keys().copied());
    }
    if allowed.is_empty() {
        return Vec::new();
    }
    head_mouth_teeth_controls_from(drawable_names, asset_presets, rig_floats, &allowed)
}

/// Pure resolver for [`outfit_accessory_controls`]: given worn outfit drawable
/// names, state-level `PROP_RIG_PRESETS` hashes (`0x179c8d5c`), state auxiliary
/// deform/rig asset GUIDs (`Asset.b70a22c1` key `0x46e1a048`), the `20e0f6ed`
/// `asset_rig_presets` map, the `890b5009` direct float rig-input table, and
/// the set of allowed accessory-rig float input hashes, returns deterministic
/// `("rig:<8-hex>", value)` controls.
pub(crate) fn outfit_accessory_controls_from(
    drawable_names: &[&str],
    state_rig_presets: &[u32],
    state_asset_guids: &[u64],
    asset_presets: &HashMap<u64, Vec<u32>>,
    rig_floats: &HashMap<u32, Vec<(u32, f32)>>,
    allowed_inputs: &HashSet<u32>,
) -> Vec<(String, f32)> {
    if allowed_inputs.is_empty() {
        return Vec::new();
    }
    // Apply presets from lowest to highest precedence so active wardrobe-state
    // tags and child deform assets override generic `_full` / parent defaults:
    //   1. Drawable-name `20e0f6ed` `PROP_RIG_PRESETS` (lowest precedence)
    //   2. State auxiliary deform asset GUIDs (`Asset.b70a22c1[0x46e1a048]`,
    //      parent -> child order, i.e. reversed from `wardrobe.rs` chain order)
    //   3. Direct state `PropertyTags[PROP_RIG_PRESETS]` (highest precedence)
    let mut preset_ids: Vec<u32> = Vec::new();
    for &raw in drawable_names {
        let low = raw.to_ascii_lowercase();
        if let Some((stem, _)) = low.split_once("_cull_") {
            if let Some(v) = asset_presets.get(&asset_id(&format!("{stem}_full"))) {
                preset_ids.extend_from_slice(v);
            }
        } else if let Some(stem) = low.strip_suffix("_full") {
            if let Some(v) = asset_presets.get(&asset_id(&format!("{stem}_cull_00"))) {
                preset_ids.extend_from_slice(v);
            }
        }
        if let Some(v) = asset_presets.get(&asset_id(&low)) {
            preset_ids.extend_from_slice(v);
        }
    }
    for &g in state_asset_guids.iter().rev() {
        if let Some(v) = asset_presets.get(&g) {
            preset_ids.extend_from_slice(v);
        }
    }
    preset_ids.extend_from_slice(state_rig_presets);
    let mut resolved: BTreeMap<u32, f32> = BTreeMap::new();
    for pid in preset_ids {
        let Some(entries) = rig_floats.get(&pid) else { continue };
        for &(h, v) in entries {
            if allowed_inputs.contains(&h) && v.is_finite() {
                resolved.insert(h, v);
            }
        }
    }
    resolved
        .into_iter()
        .filter(|&(_, v)| v != 0.0)
        .map(|(h, v)| (format!("rig:{h:08x}"), v))
        .collect()
}

/// Resolve cross-layer accessory shaping rig controls (e.g. `Layer1_Neckwear`
/// lifting necklaces over closed-collar tops) from worn items' wardrobe state
/// `PROP_RIG_PRESETS` (`0x179c8d5c`), auxiliary rig asset GUIDs
/// (`Asset.b70a22c1[0x46e1a048]`), and `packs.rpf`'s `20e0f6ed` asset-registry
/// `PROP_RIG_PRESETS` tags.
///
/// Only emits float inputs consumed by an `Accessory_Shapes` rig on one of the
/// outfit's drawables (excluding standard body-shape slider hashes), so outfits
/// without shaped accessories do zero work and body sliders are never overridden.
pub fn outfit_accessory_controls(
    game_root: &Path,
    drawable_names: &[&str],
    state_rig_presets: &[u32],
    state_asset_guids: &[u64],
) -> Vec<(String, f32)> {
    if drawable_names.is_empty() || (state_rig_presets.is_empty() && state_asset_guids.is_empty()) {
        return Vec::new();
    }
    let Ok(assets) = asset_rigsets(game_root) else { return Vec::new() };
    let Ok(table) = rig_sets(game_root) else { return Vec::new() };
    let mut body_hashes: HashSet<u32> = HashSet::new();
    for &(_, pos, neg) in CONTROLS {
        body_hashes.insert(pos);
        if let Some(n) = neg {
            body_hashes.insert(n);
        }
    }
    let mut allowed: HashSet<u32> = HashSet::new();
    for &dname in drawable_names {
        let hashes = garment_rig_hashes(assets, dname);
        if hashes.is_empty() {
            continue;
        }
        for path in select_garment_rig_paths(table, &hashes) {
            if !path.contains("Accessory_Shapes") && !path.contains("Accessory_BaseDeformation") {
                continue;
            }
            if let Ok(r) = get_rig_by_path(game_root, &path) {
                for &h in r.inputs.keys() {
                    if !body_hashes.contains(&h) {
                        allowed.insert(h);
                    }
                }
                for c in &r.bone_in {
                    if c.t == 3 && !body_hashes.contains(&c.hash) {
                        allowed.insert(c.hash);
                    }
                }
            }
        }
    }
    if allowed.is_empty() {
        return Vec::new();
    }
    let Ok(asset_presets) = asset_rig_presets(game_root) else { return Vec::new() };
    let Ok(rig_floats) = preset_rig_floats_table(game_root) else { return Vec::new() };
    outfit_accessory_controls_from(drawable_names, state_rig_presets, state_asset_guids, asset_presets, rig_floats, &allowed)
}

/// Whether `drawable_name`'s garment/accessory rig chain consumes any float
/// input in `controls` (used to pose shaped accessories like `Layer1_Neckwear`
/// even on neutral bodies).
pub fn drawable_uses_extra_controls(game_root: &Path, drawable_name: &str, controls: &[(String, f32)]) -> bool {
    if drawable_name.is_empty() || controls.is_empty() {
        return false;
    }
    let inputs = input_values(controls);
    if inputs.is_empty() {
        return false;
    }
    let Ok(rigs) = garment_rigs_for(game_root, drawable_name) else { return false };
    rigs.iter().any(|(_, r)| rig_uses_inputs(r, &inputs))
}

// ---------------------------------------------------------------------------
// OBSCURA patch C (`sixng outfit --bake-rigs`, `obscura_bake.rs`): a rig
// parsed with every list entry and every block the bake evaluates, and the
// third human rig dictionary (`canonical@legacy`). `parse_rig`, `Rig::run*`
// and the dictionaries above are unchanged, so exports without the flag
// keep their bytes.
// ---------------------------------------------------------------------------

/// One entry of a rig's input or output list as stored: channel type (0
/// translation, 1 rotation, 2 scale, 3 scalar, 4 and 5 facial axes), list
/// kind (inputs: 1 float, 3 bone; outputs: 3 bone and others), register and
/// name hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoEntry {
    pub t: u8,
    pub kind: u8,
    pub reg: u16,
    pub hash: u32,
}

/// A rig parsed for the bake: the program, its full input and output lists,
/// its block types and the size check of its `0x86` blocks.
#[derive(Clone, Debug)]
pub struct FullRig {
    pub rig: Rig,
    pub inputs: Vec<IoEntry>,
    pub outputs: Vec<IoEntry>,
    pub block_types: Vec<u8>,
    /// `0x86` blocks whose span matches the four-list layout / all `0x86`
    /// blocks / those with a fourth count.
    pub additive_layout: (usize, usize, usize),
}

/// Block types the bake evaluates: the default set plus `0x57` (distance).
pub const BAKE_BLOCKS: &[u8] = &[
    0x20, 0x21, 0x22, 0x24, 0x25, 0x40, 0x41, 0x42, 0x43, 0x45, 0x46, 0x48, 0x4b, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x60, 0x61, 0x62, 0x70, 0x71, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86,
];

/// Why the bake cannot run a rig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FullRigError {
    /// Block types the bake does not evaluate (sorted, distinct).
    Unsupported(Vec<u8>),
    /// The blob is not a RIG0 the parser understands, or a block breaks its layout.
    Layout(String),
}

impl std::fmt::Display for FullRigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FullRigError::Unsupported(t) => write!(f, "unsupported block types {}", t.iter().map(|x| format!("0x{x:02x}")).collect::<Vec<_>>().join(", ")),
            FullRigError::Layout(s) => write!(f, "{s}"),
        }
    }
}

/// Parse a RIG0 blob for the bake: every input and output entry with its
/// kind, every block, and a fail-loud size check of each `0x86` block
/// against the four-list layout (header of four u16 counts, 6-byte entries
/// for all four lists, then 12-byte translation and scale, 16-byte
/// rotation and 4-byte scalar deltas; up to 3 bytes of padding).
pub fn parse_rig_full(b: &[u8]) -> Result<FullRig, FullRigError> {
    let bad = |s: &str| FullRigError::Layout(s.to_string());
    if b.get(0..4) != Some(b"RIG0".as_slice()) {
        return Err(bad("not a RIG0 blob"));
    }
    let n = u32_at(b, 0x10).ok_or_else(|| bad("truncated header"))? as usize;
    let offs: Vec<usize> = (0..n).map(|i| u32_at(b, 0x14 + 4 * i).map(|x| x as usize)).collect::<Option<_>>().ok_or_else(|| bad("truncated section table"))?;
    let sec = |t: u32| offs.iter().copied().find(|&o| u32_at(b, o) == Some(t));
    let (bt, inp, prog) = match (sec(SEC_BLOCKS), sec(SEC_INPUTS), sec(SEC_PROGRAM)) {
        (Some(a), Some(c), Some(d)) => (a, c, d),
        _ => return Err(bad("missing block, input or program section")),
    };
    let list = |at: usize| -> Option<Vec<IoEntry>> {
        (0..u32_at(b, at + 8)? as usize)
            .map(|i| {
                let o = at + 12 + 8 * i;
                Some(IoEntry { t: *b.get(o)?, kind: *b.get(o + 1)?, reg: u16_at(b, o + 2)?, hash: u32_at(b, o + 4)? })
            })
            .collect()
    };
    let inputs = list(inp).ok_or_else(|| bad("truncated input list"))?;
    let outputs = match sec(SEC_OUTPUTS) {
        Some(o) => list(o).ok_or_else(|| bad("truncated output list"))?,
        None => Vec::new(),
    };
    let count = u32_at(b, bt + 8).ok_or_else(|| bad("truncated block table"))? as usize;
    let registers = u32_at(b, bt + 12).ok_or_else(|| bad("truncated block table"))? as usize;
    let body = prog + 8;
    let body_end = (prog + u32_at(b, prog + 4).ok_or_else(|| bad("truncated program"))? as usize).min(b.len());
    let code = b.get(body..body_end).ok_or_else(|| bad("program outside the blob"))?.to_vec();
    let mut starts: Vec<(u8, usize)> = Vec::new();
    let mut unsupported: Vec<u8> = Vec::new();
    for i in 0..count {
        let e = u32_at(b, bt + 16 + 4 * i).ok_or_else(|| bad("truncated block table"))?;
        if e >> 24 == 0xff {
            break;
        }
        let t = (e >> 24) as u8;
        if !BAKE_BLOCKS.contains(&t) && !unsupported.contains(&t) {
            unsupported.push(t);
        }
        starts.push((t, (e & 0xff_ffff) as usize));
    }
    if !unsupported.is_empty() {
        unsupported.sort_unstable();
        return Err(FullRigError::Unsupported(unsupported));
    }
    let blocks: Vec<(u8, usize, usize)> = starts.iter().enumerate().map(|(k, &(t, o))| (t, o, starts.get(k + 1).map_or(code.len(), |x| x.1).max(o))).collect();
    let mut layout = (0, 0, 0);
    for &(t, o, end) in &blocks {
        if t != 0x86 {
            continue;
        }
        let h = |k: usize| u16_at(&code, o + k).unwrap_or(0) as usize;
        let (nt, ns, nq, n4) = (h(0), h(2), h(4), h(6));
        let want = 8 + 6 * (nt + ns + nq + n4) + 12 * (nt + ns) + 16 * nq + 4 * n4;
        layout.1 += 1;
        layout.2 += usize::from(n4 > 0);
        // up to 3 bytes of padding; after the last block only zero bytes
        let last = end == code.len();
        if end - o >= want && (end - o < want + 4 || (last && code[o + want..end].iter().all(|&b| b == 0))) {
            layout.0 += 1;
        } else {
            return Err(FullRigError::Layout(format!("0x86 block at {o:#x}: counts {nt}, {ns}, {nq}, {n4} need {want} bytes, the block spans {}", end - o)));
        }
    }
    let mut block_types: Vec<u8> = blocks.iter().map(|x| x.0).collect();
    block_types.sort_unstable();
    block_types.dedup();
    let rig = Rig {
        registers,
        inputs: inputs.iter().filter(|e| e.kind == 1).map(|e| (e.hash, e.reg)).collect(),
        bone_in: inputs.iter().filter(|e| e.kind == 3).map(|e| Channel { t: e.t, reg: e.reg, hash: e.hash }).collect(),
        bone_out: outputs.iter().filter(|e| e.kind == 3).map(|e| Channel { t: e.t, reg: e.reg, hash: e.hash }).collect(),
        prog: code,
        blocks,
    };
    Ok(FullRig { rig, inputs, outputs, block_types, additive_layout: layout })
}

/// The `canonical@legacy` rig dictionary of `anim.rpf` (the core body and
/// neck rigs). It is stored next to the other rig dictionaries, so the
/// resources around `canonical@source` in archive order are probed for
/// `probe_path` (found once per process; nothing is written to the index).
fn legacy_rig_dict(game_root: &Path, probe_path: &str) -> Result<&'static Resource, String> {
    static D: RetryOnce<Resource> = RetryOnce::new();
    D.get_or_try_init(|| {
        face_rig_dict(game_root)?;
        neighbour_rig_dict(game_root, "anim.facerigdict", "canonical@legacy", probe_path)
    })
}

/// The `pipelined@source` rig dictionary (vehicles, weapons and a few
/// shared garment bindings), stored next to `generated@source`.
fn pipelined_rig_dict(game_root: &Path, probe_path: &str) -> Result<&'static Resource, String> {
    static D: RetryOnce<Resource> = RetryOnce::new();
    D.get_or_try_init(|| {
        rig_dict(game_root)?;
        neighbour_rig_dict(game_root, "anim.rigdict", "pipelined@source", probe_path)
    })
}

/// Probe the resources around a known rig dictionary (its id cached in
/// `index/<anchor_cache>`) in archive order for one holding `probe_path`.
fn neighbour_rig_dict(game_root: &Path, anchor_cache: &str, what: &str, probe_path: &str) -> Result<Resource, String> {
    let work = crate::names::work_dir().ok_or("no work directory")?;
    let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
    let ix = crate::scan::load_index(&ixp).map_err(|e| format!("anim.rpf index ({}): {e}; index anim.rpf first", ixp.display()))?;
    let arch = game_root.join("anim.rpf");
    let anchor = std::fs::read_to_string(work.join("index").join(anchor_cache)).map_err(|e| format!("{what}: no {anchor_cache} cache to start from ({e})"))?;
    let mut objs: Vec<_> = ix.entries.iter().filter(|e| e.kind == crate::classify::Kind::RageObj && !e.streams.is_empty()).collect();
    objs.sort_by_key(|e| e.off);
    let at = objs.iter().position(|e| e.id == anchor.trim()).ok_or_else(|| format!("{what}: the dictionary in {anchor_cache} is not in the anim.rpf index"))?;
    for e in around(&objs, at, 8) {
        if let Ok(r) = Resource::load_sys(&arch, e) {
            if dict_rig(&r, probe_path).is_some() {
                return Ok(r);
            }
        }
    }
    Err(format!("{what} rig dictionary (holding {probe_path}) not found next to the one in {anchor_cache}"))
}

/// Which resource holds a rig-set dictionary, for the bake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictRoute {
    /// `generated@source` (`index/anim.rigdict`).
    Generated,
    /// `canonical@source` (`index/anim.facerigdict`).
    Canonical,
    /// `canonical@legacy`, found next to `canonical@source`.
    Legacy,
    /// `pipelined@source`, found next to `generated@source`.
    Pipelined,
}

/// Route a rig-set dictionary name; anything else is refused.
pub fn dict_route(dictionary: &str) -> Result<DictRoute, String> {
    match dictionary {
        "generated@source" => Ok(DictRoute::Generated),
        "canonical@source" => Ok(DictRoute::Canonical),
        "canonical@legacy" => Ok(DictRoute::Legacy),
        "pipelined@source" => Ok(DictRoute::Pipelined),
        other => Err(format!("rig dictionary {other} is not loaded by the bake")),
    }
}

/// The resources probed for `canonical@legacy`: up to `k` on each side of
/// `at` in archive order.
pub fn around<T>(sorted: &[T], at: usize, k: usize) -> &[T] {
    if sorted.is_empty() {
        return sorted;
    }
    let at = at.min(sorted.len() - 1);
    &sorted[at.saturating_sub(k)..(at + k + 1).min(sorted.len())]
}

/// A rig blob by its rig-set dictionary name and path, for the bake.
pub fn rig_blob_in(game_root: &Path, dictionary: &str, path: &str) -> Result<&'static [u8], String> {
    let d = match dict_route(dictionary).map_err(|e| format!("{path}: {e}"))? {
        DictRoute::Generated => rig_dict(game_root)?,
        DictRoute::Canonical => face_rig_dict(game_root)?,
        DictRoute::Legacy => legacy_rig_dict(game_root, path)?,
        DictRoute::Pipelined => pipelined_rig_dict(game_root, path)?,
    };
    dict_rig(d, path).ok_or_else(|| format!("{path} not in the {dictionary} rig dictionary"))
}

/// The bake's parse of a rig (cached per process; errors are not cached).
pub fn get_full_rig(game_root: &Path, dictionary: &str, path: &str) -> Result<&'static FullRig, FullRigError> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), &'static FullRig>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (dictionary.to_string(), path.to_string());
    if let Some(&r) = map.lock().unwrap().get(&key) {
        return Ok(r);
    }
    let blob = rig_blob_in(game_root, dictionary, path).map_err(FullRigError::Layout)?;
    let rig: &'static FullRig = Box::leak(Box::new(parse_rig_full(blob)?));
    Ok(*map.lock().unwrap().entry(key).or_insert(rig))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_and_inputs() {
        let c = parse_spec("GCWeightBelly=-0.5, gcmusclechest=2").unwrap();
        assert_eq!(c, vec![("gcweightbelly".to_string(), -0.5), ("gcmusclechest".to_string(), 1.0)]);
        let m = input_values(&c);
        assert_eq!(m.get(&0x74a5940e), Some(&0.5));
        assert_eq!(m.get(&0xf8ca1901), Some(&1.0));
        assert_eq!(parse_spec("allweight=1").unwrap().len(), 12);
        assert_eq!(parse_spec("allmuscle=1").unwrap().len(), 12);
        assert!(parse_spec("nope=1").is_err());
        // controls from the preset PSO: negative side by |v|, one-sided ones clamp at 0
        let m = input_values(&parse_spec("gcbreastheight=-0.6,gccleavage=0.5,gcheadscale=-1,gchipwidth=0.9").unwrap());
        assert_eq!(m.get(&0x12b6dd5f), Some(&0.6));
        assert_eq!(m.get(&0xf9dc7b4c), Some(&0.5));
        assert_eq!(m.get(&0x6c83d62b), Some(&0.9));
        assert!(!m.contains_key(&0x9c978205) || m[&0x9c978205] == 0.0);
        // head scale stops at half size: -1 would shrink the head to 1 %
        assert_eq!(m.get(&0x5ebebbe7), Some(&-HEAD_SCALE_MIN));
        assert_eq!(parse_spec("gcheadscale=-0.3").unwrap(), vec![("gcheadscale".to_string(), -0.3)]);
        assert_eq!(control_min("gcheadscale"), HEAD_SCALE_MIN);
        assert_eq!(control_min("gcmusclechest"), 0.0);
        assert_eq!(control_min("gcweightbelly"), -1.0);
        let m = input_values(&parse_spec("gcmusclebiceps=-1").unwrap());
        assert!(!m.contains_key(&0xc0fd5915) || m[&0xc0fd5915] == 0.0);
    }

    #[test]
    fn plastic_breasts_name_matches_preset_hash() {
        assert_eq!(crate::meta7a::joaat("gcplasticbreasts"), 0xb0eae798);
        assert_eq!(crate::meta7a::joaat("gcweighbelly"), 0x5443facc);
    }

    #[test]
    fn preset_items_later_replace_earlier() {
        let j = crate::meta7a::joaat;
        let mut t = HashMap::new();
        // every muscle region 0.2, then thigh back to 0, then an unknown control
        t.insert(0x1d61_da02, CONTROLS.iter().filter(|c| c.0.starts_with("gcmuscle")).map(|c| (j(c.0), 0.2)).collect());
        t.insert(0xa693_fe91, vec![(j("gcmusclethigh"), 0.0)]);
        t.insert(0x5cd3_731a, vec![(0x1234_5678, 0.5), (j("GCBreasts"), 0.4)]);
        let c = preset_from_items(&t, &["1d61da02".into(), "a693fe91".into(), "5cd3731a".into(), "00000001".into()]).unwrap();
        let get = |n: &str| c.iter().find(|x| x.0 == n).map(|x| x.1);
        assert_eq!(get("gcmuscleback"), Some(0.2));
        assert_eq!(get("gcmusclethigh"), Some(0.0));
        assert_eq!(get("gcbreasts"), Some(0.4));
        assert!(preset_from_items(&t, &["00000001".into()]).is_err());
        assert!(preset_from_items(&t, &[]).unwrap().is_empty());
    }

    #[test]
    fn preset_from_body_type_xml() {
        let xml = r#"<BodyShapePresets>
    <Item key="PED_BODYSHAPE_REGULAR"><Expressions><Item><Id>gcweightback</Id><Values content="float_array">0.0</Values></Item></Expressions></Item>
    <Item key="PED_BODYSHAPE_BELLY">
      <Expressions>
        <Item><Id>GCCleavage</Id><Values content="float_array">0.5</Values></Item>
        <Item><Id>GCButt</Id><Values content="float_array">0.75</Values></Item>
        <Item><Id>gcweightbelly</Id><Values content="float_array">0.5 0.75 1.0</Values></Item>
      </Expressions>
    </Item>
  </BodyShapePresets>
  <BodyShapeVariationProfiles>
    <Item key="BODYSHAPE_AVERAGE"><BodyShapeVariations><Item><BodyShapePreset>PED_BODYSHAPE_REGULAR</BodyShapePreset></Item></BodyShapeVariations></Item>
    <Item key="BODYSHAPE_BEACHBELLIES"><BodyShapeVariations><Item><BodyShapePreset>PED_BODYSHAPE_BELLY</BodyShapePreset></Item></BodyShapeVariations></Item>
  </BodyShapeVariationProfiles>"#;
        assert_eq!(preset_from_xml(xml, "Average").unwrap(), vec![("gcweightback".to_string(), 0.0)]);
        assert_eq!(preset_from_xml(xml, "BeachBellies").unwrap(), vec![("gccleavage".to_string(), 0.5), ("gcbutt".to_string(), 0.75), ("gcweightbelly".to_string(), 0.5)]);
        assert!(preset_from_xml(xml, "Nope").is_err());
        // an unnamed profile word, as its joaat
        let h = format!("{:08x}", crate::meta7a::joaat("BeachBellies"));
        assert_eq!(preset_from_xml(xml, &h).unwrap(), preset_from_xml(xml, "BeachBellies").unwrap());
        assert!(preset_from_xml(xml, &format!("{:08x}", crate::meta7a::joaat("Skinny"))).is_err());
    }

    #[test]
    fn trs_round_trip() {
        let m = from_trs([0.1, -0.2, 0.3], [0.1, 0.2, 0.3, 0.927_362], [1.0, 1.5, 0.5]);
        let (t, q, s) = to_trs(&m);
        let m2 = from_trs(t, q, s);
        assert!(m.iter().zip(&m2).all(|(a, b)| (a - b).abs() < 1e-4));
    }

    #[test]
    fn scale_carries_to_children_per_axis() {
        // child rotated by `cq` relative to its parent
        let bone = |i: u16, name: &str, parent: Option<u16>, z: f32, q: Quat| {
            let mut b: Bone = serde_json::from_value(serde_json::json!({"index": i, "name": name, "parent": parent, "next_sibling": null, "flags": 0, "hash16": 0, "rotation": q, "translation": [0.0, 0.0, z], "scale": [1.0, 1.0, 1.0]})).unwrap();
            b.bind_matrix = Some(from_trs([0.0, 0.0, z], q, [1.0; 3]));
            b
        };
        let id = [0.0, 0.0, 0.0, 1.0];
        let h = std::f32::consts::FRAC_1_SQRT_2;
        // root at 0, parent at 1 m, child 0.1 m above the parent and turned 90 degrees about x
        let bones = vec![bone(0, "root", None, 0.0, id), bone(1, "parent", Some(0), 1.0, id), bone(2, "child", Some(1), 1.1, [h, 0.0, 0.0, h])];
        // one additive pass: scale of "parent" (registers 1..3) += weight (register 0) * (0, 0, 2)
        let mut prog = Vec::new();
        for x in [0u16, 1, 0, 0, 1, 0, 1] {
            prog.extend(x.to_le_bytes());
        }
        for x in [0f32, 0.0, 2.0] {
            prog.extend(x.to_le_bytes());
        }
        let ch = Channel { t: 2, reg: 1, hash: joaat("parent") };
        let rig = Rig { registers: 4, inputs: HashMap::from([(7, 0)]), bone_in: vec![ch], bone_out: vec![ch], blocks: vec![(0x86, 0, prog.len())], prog };
        let posed = pose(&bones, &rig, &HashMap::from([(7, 1.0)])).unwrap();
        assert_eq!(posed.moved, 1);
        let m = &posed.matrices;
        // the parent is scaled 3x along z
        assert!((m[1][10] - 3.0).abs() < 1e-5);
        // the child's offset is scaled with it: 1 + 3 * 0.1
        assert!((m[2][14] - 1.3).abs() < 1e-5);
        // and its own z axis (pointing along -y in the model) is 3 long, its
        // y axis (along z in the model) stays 1 long: no shear
        let len = |c: usize| (m[2][c * 4].powi(2) + m[2][c * 4 + 1].powi(2) + m[2][c * 4 + 2].powi(2)).sqrt();
        assert!((len(2) - 3.0).abs() < 1e-5);
        assert!((len(1) - 1.0).abs() < 1e-5);
        assert!((m[2][9] + 3.0).abs() < 1e-5);
    }

    #[test]
    fn earrings_follow_head_scale() {
        let bone = |i: u16, name: &str, parent: Option<u16>, z: f32| {
            let mut b: Bone = serde_json::from_value(serde_json::json!({"index": i, "name": name, "parent": parent, "next_sibling": null, "flags": 0, "hash16": 0, "rotation": [0.0, 0.0, 0.0, 1.0], "translation": [0.0, 0.0, z], "scale": [1.0, 1.0, 1.0]})).unwrap();
            b.bind_matrix = Some(from_trs([0.0, 0.0, z], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            b
        };
        // the earring root hangs from SKEL_Head, a sibling of BM_Head
        let bones = vec![bone(0, "root", None, 0.0), bone(1, "SKEL_Head", Some(0), 1.0), bone(2, "BM_Head", Some(1), 1.0), bone(3, "FB_Earring_R_Root", Some(1), 1.1), bone(4, "TGT_R_Earring", Some(3), 1.2)];
        // scale of BM_Head += weight * (0, 0, 2)
        let mut prog = Vec::new();
        for x in [0u16, 1, 0, 0, 1, 0, 1] {
            prog.extend(x.to_le_bytes());
        }
        for x in [0f32, 0.0, 2.0] {
            prog.extend(x.to_le_bytes());
        }
        let ch = Channel { t: 2, reg: 1, hash: joaat("BM_Head") };
        let rig = Rig { registers: 4, inputs: HashMap::from([(7, 0)]), bone_in: vec![ch], bone_out: vec![ch], blocks: vec![(0x86, 0, prog.len())], prog };
        let m = pose(&bones, &rig, &HashMap::from([(7, 1.0)])).unwrap().matrices;
        // the earring root and its child move and scale with BM_Head
        assert!((m[3][14] - 1.3).abs() < 1e-5);
        assert!((m[3][10] - 3.0).abs() < 1e-5);
        assert!((m[4][14] - 1.6).abs() < 1e-5);
        // unshaped, it stays in its bind pose
        let n = pose(&bones, &rig, &HashMap::new()).unwrap().matrices;
        assert!((n[3][14] - 1.1).abs() < 1e-6 && (n[3][10] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn facial_channels_4_and_5_drive_bones() {
        // Additive block 0x86 with 2 translation entries on bone "FB_Tongue00"
        // (reg 2..5): axis 0 (ch 4, reg 0) shifts X by +0.1, axis 1 (ch 5, reg 1)
        // shifts Z by +0.2.
        let mut prog = Vec::new();
        for x in [2u16, 0, 0, 0, 2, 0, 2, 2, 1, 2] {
            prog.extend(x.to_le_bytes());
        }
        for x in [0.1f32, 0.0, 0.0, 0.0, 0.0, 0.2] {
            prog.extend(x.to_le_bytes());
        }
        let ctrl = joaat("face_tongue00");
        let bone = joaat("FB_Tongue00");
        let ch_t = Channel { t: 0, reg: 2, hash: bone };
        let rig = Rig {
            registers: 6,
            inputs: HashMap::new(),
            bone_in: vec![
                Channel { t: 4, reg: 0, hash: ctrl },
                Channel { t: 5, reg: 1, hash: ctrl },
                ch_t,
            ],
            bone_out: vec![ch_t],
            blocks: vec![(0x86, 0, prog.len())],
            prog,
        };
        assert_eq!(rig.facial_control_hashes(), vec![ctrl]);
        let locals = HashMap::from([(bone, ([1.0, 2.0, 3.0], [0.0, 0.0, 0.0, 1.0], [1.0; 3]))]);
        let controls = HashMap::from([(ctrl, [0.5, -0.5])]);
        let out = rig.run_with_controls(&locals, &HashMap::new(), &controls);
        assert_eq!(out.len(), 1);
        let v = out[0].1;
        assert!((v[0] - 1.05).abs() < 1e-5 && (v[1] - 2.0).abs() < 1e-5 && (v[2] - 2.9).abs() < 1e-5, "{v:?}");
    }

    #[test]
    fn prop_rigsets_matches_joaat() {
        assert_eq!(PROP_RIGSETS, joaat("rigsets"));
    }

    #[test]
    fn ensure_lower_surface_source_prepends_hips_waistband_only_when_needed() {
        let mut p = vec!["anim/rig/generated/source/ped/human/male/garment/surface/ChestFront_Upper_GarmentSurface_Male".to_string()];
        ensure_lower_surface_source(&mut p, false, false);
        assert_eq!(p.len(), 1);
        ensure_lower_surface_source(&mut p, true, false);
        assert_eq!(p[0], hips_waistband_rig_path(false));
        assert_eq!(p.len(), 2);
        // Calling again does not duplicate
        ensure_lower_surface_source(&mut p, true, false);
        assert_eq!(p.len(), 2);
        // Female path
        let mut pf = vec!["anim/rig/generated/source/ped/human/female/garment/surface/ChestFront_Upper_GarmentSurface_Female".to_string()];
        ensure_lower_surface_source(&mut pf, true, true);
        assert_eq!(pf[0], hips_waistband_rig_path(true));
    }

    #[test]
    fn preset_items_into_parses_lowercase_map_and_type_field() {
        let j = serde_json::json!([
            {
                "key": 0xaaaa_0001u32,
                "value": {
                    "_struct": "890b5009",
                    "Values": [],
                    "f8586c9e": [
                        { "Name": 0xbbbb_0001u32, "Type": RIG_INPUT_TYPE_FLOAT, "Value": [1.0] }
                    ]
                }
            }
        ]);
        let mut controls = HashMap::new();
        let mut floats = HashMap::new();
        preset_items_into(&j, &mut controls, &mut floats);
        assert_eq!(floats.get(&0xaaaa_0001), Some(&vec![(0xbbbb_0001, 1.0)]));
    }

    #[test]
    fn outfit_accessory_controls_resolves_state_and_deform_asset_presets() {
        let mut asset_presets = HashMap::new();
        // Generic drawable fallback clears 0xbbbb0003, while child active state sets it to 1.0
        asset_presets.insert(asset_id("top_a_full"), vec![0xdead_0001]);
        asset_presets.insert(0x1111_2222_3333_4444u64, vec![0xaaaa_0002]);
        let mut rig_floats = HashMap::new();
        rig_floats.insert(0xdead_0001, vec![(0xbbbb_0003, 0.0)]);
        rig_floats.insert(0xaaaa_0001, vec![(0xbbbb_0001, 1.0)]);
        rig_floats.insert(0xaaaa_0002, vec![(0xbbbb_0003, 1.0), (0xbbbb_0002, 1.0), (0x9999_9999, 2.0)]);
        let allowed = HashSet::from([0xbbbb_0001, 0xbbbb_0002, 0xbbbb_0003]);
        let got = outfit_accessory_controls_from(
            &["top_a_full", "neck_a_full"],
            &[0xaaaa_0001],
            &[0x1111_2222_3333_4444],
            &asset_presets,
            &rig_floats,
            &allowed,
        );
        assert_eq!(
            got,
            vec![("rig:bbbb0001".to_string(), 1.0), ("rig:bbbb0002".to_string(), 1.0), ("rig:bbbb0003".to_string(), 1.0)]
        );
        // Without state/asset presets that match, nothing leaks
        let empty = outfit_accessory_controls_from(&["top_b_full", "neck_a_full"], &[], &[], &asset_presets, &rig_floats, &allowed);
        assert!(empty.is_empty());
    }

    #[test]
    fn parse_rig_sets_xml_and_select() {
        let xml = r#"<rage__crRigSetManager>
  <RigSets>
    <Item key="anim/rigset/garment/tops/test_tank">
      <Entries>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/body/LOD0_Body_Shapes_Female</Rig><Group>identity</Group><Priority value="1500"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/garment/shapes/Tank_Garment_Shapes_Female</Rig><Group>identity</Group><Priority value="2500"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/garment/surface/ChestFront_Upper_GarmentSurface_Female</Rig><Group>identity</Group><Priority value="2001"/></Item>
        <Item><Dictionary>canonical@source</Dictionary><Rig>anim/rig/canonical/source/ped/human/female/garment/Heels_Low</Rig><Group>identity</Group><Priority value="1700"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/garment/features/MuffinDrape_Features_Garment_Shapes_Female</Rig><Group>deformation[2]</Group><Priority value="2540"/></Item>
      </Entries>
    </Item>
    <Item key="anim/rigset/accessory/watches/test_watch">
      <Entries>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/accessory/watches/Left_Watches_Accessory_Shapes_Male</Rig><Group>deformation[2]</Group><Priority value="2500"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/accessory/neckwear/secMoBounds/SecMoBounds_Neckwear_Accessory_Shapes_Male</Rig><Group>deformation.secmotion.bound</Group><Priority value="1000"/></Item>
      </Entries>
    </Item>
  </RigSets>
</rage__crRigSetManager>"#;
        let table = parse_rig_sets_xml(xml);
        let k1 = joaat("anim/rigset/garment/tops/test_tank");
        let k2 = joaat("anim/rigset/accessory/watches/test_watch");
        assert_eq!(table.len(), 2);
        let p1 = select_garment_rig_paths(&table, &[k1, k1]);
        assert_eq!(
            p1,
            vec![
                "anim/rig/generated/source/ped/human/female/garment/surface/ChestFront_Upper_GarmentSurface_Female",
                "anim/rig/generated/source/ped/human/female/garment/shapes/Tank_Garment_Shapes_Female",
                "anim/rig/generated/source/ped/human/female/garment/features/MuffinDrape_Features_Garment_Shapes_Female",
            ]
        );
        let p2 = select_garment_rig_paths(&table, &[k2]);
        assert_eq!(p2, vec!["anim/rig/generated/source/ped/human/male/accessory/watches/Left_Watches_Accessory_Shapes_Male"]);
    }

    #[test]
    fn cull_garment_selects_surface_copy_and_cull_shapes() {
        let xml = r#"<rage__crRigSetManager>
  <RigSets>
    <Item key="anim/rigset/test/full_torso">
      <Entries>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/surface/ChestFront_Upper_GarmentSurface_Male</Rig><Group>identity</Group><Priority value="2001"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/shirts/TorsoRegular_Shirts_Garment_Shapes_Male</Rig><Group>identity</Group><Priority value="2530"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/shirts/ChestRegular_Shirts_Garment_PoseDeformation_Male</Rig><Group>deformation[2]</Group><Priority value="2540"/></Item>
      </Entries>
    </Item>
    <Item key="anim/rigset/test/cull_chest">
      <Entries>
        <Item><Dictionary>canonical@source</Dictionary><Rig>anim/rig/canonical/source/ped/human/male/garment/GarmentSurfaceMaleCullChest</Rig><Group>deformation[2]</Group><Priority value="2100"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/cullVolumes/RegularUpperCullChest_CullVolumes_Garment_Shapes_Male</Rig><Group>deformation[2]</Group><Priority value="2530"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/cullVolumes/RegularUpperCullChest_CullVolumes_Garment_PoseDeformation_Male</Rig><Group>deformation[2]</Group><Priority value="2535"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/features/SleeveRollCull_Features_Garment_Shapes_Male</Rig><Group>deformation[2]</Group><Priority value="3100"/></Item>
      </Entries>
    </Item>
    <Item key="anim/rigset/test/cull_collar">
      <Entries>
        <Item><Dictionary>canonical@source</Dictionary><Rig>anim/rig/canonical/source/ped/human/male/garment/GarmentSurfaceMaleCullCollar</Rig><Group>deformation[2]</Group><Priority value="2101"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/shirts/BlockCullCollarRotations_Shirts_Garment_BaseDeformation_Male</Rig><Group>deformation[2]</Group><Priority value="2102"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/shirts/CullCollarClosed_Shirts_Garment_Shapes_Male</Rig><Group>deformation[2]</Group><Priority value="2103"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/male/garment/shirts/CullCollarClosed_Shirts_Garment_Shapes_Male</Rig><Group>identity</Group><Priority value="2532"/></Item>
      </Entries>
    </Item>
  </RigSets>
</rage__crRigSetManager>"#;
        let table = parse_rig_sets_xml(xml);
        let kf = joaat("anim/rigset/test/full_torso");
        let kc = joaat("anim/rigset/test/cull_chest");
        let kn = joaat("anim/rigset/test/cull_collar");

        let mut assets = HashMap::new();
        assets.insert(asset_id("shirt_mr1_000_full"), vec![kf]);
        assets.insert(asset_id("shirt_mr1_000_cull_00"), vec![kc, kn]);
        let hashes = garment_rig_hashes(&assets, "shirt_mr1_000_cull_00");
        assert_eq!(hashes, vec![kc, kn, kf]);

        let mut paths = select_garment_rig_paths(&table, &hashes);
        ensure_cull_surface_source(&mut paths, false);
        assert_eq!(
            paths,
            vec![
                "anim/rig/generated/source/ped/human/male/garment/surface/ChestFront_Upper_GarmentSurface_Male",
                "anim/rig/canonical/source/ped/human/male/garment/GarmentSurfaceMaleCullChest",
                "anim/rig/canonical/source/ped/human/male/garment/GarmentSurfaceMaleCullCollar",
                "anim/rig/generated/source/ped/human/male/garment/shirts/CullCollarClosed_Shirts_Garment_Shapes_Male",
                "anim/rig/generated/source/ped/human/male/garment/cullVolumes/RegularUpperCullChest_CullVolumes_Garment_Shapes_Male",
                "anim/rig/generated/source/ped/human/male/garment/shirts/TorsoRegular_Shirts_Garment_Shapes_Male",
            ]
        );

        // Standalone cull asset without a _full twin backfills GarmentSurfaceMale
        // so GarmentSurfaceMaleCullChest has posed GM_U01_* inputs to copy.
        let mut standalone = select_garment_rig_paths(&table, &[kc]);
        ensure_cull_surface_source(&mut standalone, false);
        assert_eq!(
            standalone,
            vec![
                garment_rig_path(false),
                "anim/rig/canonical/source/ped/human/male/garment/GarmentSurfaceMaleCullChest",
                "anim/rig/generated/source/ped/human/male/garment/cullVolumes/RegularUpperCullChest_CullVolumes_Garment_Shapes_Male",
            ]
        );
    }

    #[test]
    fn opcodes_0x24_and_0x25_register_copies() {
        // 0x24: copy vec3 from reg 0 to reg 3; 0x25: copy quat from reg 6 to reg 10
        let mut prog = Vec::new();
        for x in [0u16, 3, 6, 10] {
            prog.extend(x.to_le_bytes());
        }
        let h_in = joaat("SRC_BONE");
        let h_out = joaat("DST_BONE");
        let rig = Rig {
            registers: 14,
            inputs: HashMap::new(),
            bone_in: vec![Channel { t: 0, reg: 0, hash: h_in }, Channel { t: 1, reg: 6, hash: h_in }],
            bone_out: vec![Channel { t: 0, reg: 3, hash: h_out }, Channel { t: 1, reg: 10, hash: h_out }],
            blocks: vec![(0x24, 0, 4), (0x25, 4, 8)],
            prog,
        };
        let q = [0.0, 0.0, std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2];
        let locals = HashMap::from([(h_in, ([1.5, -2.5, 3.5], q, [1.0; 3]))]);
        let out = rig.run(&locals, &HashMap::new());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].1, [1.5, -2.5, 3.5, 0.0]);
        assert_eq!(out[1].1, q);
    }

    #[test]
    fn garment_chain_feeds_surface_into_shapes_and_children() {
        let bone = |i: u16, name: &str, parent: Option<u16>, z: f32| {
            let mut b: Bone = serde_json::from_value(serde_json::json!({"index": i, "name": name, "parent": parent, "next_sibling": null, "flags": 0, "hash16": 0, "rotation": [0.0, 0.0, 0.0, 1.0], "translation": [0.0, 0.0, z], "scale": [1.0, 1.0, 1.0]})).unwrap();
            b.bind_matrix = Some(from_trs([0.0, 0.0, z], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            b
        };
        let ped = vec![bone(0, "root", None, 0.0), bone(1, "SKEL_Spine3", Some(0), 1.0)];
        let id_rig = Rig { registers: 0, inputs: HashMap::new(), bone_in: vec![], bone_out: vec![], blocks: vec![], prog: vec![] };
        let posed = pose(&ped, &id_rig, &HashMap::new()).unwrap();

        // Garment skeleton: GM_Chest (parent_hash = SKEL_Spine3, local z=0.1) -> GM_Chest_Child (parent = Some(0), local z=0.2)
        let mut gm0 = bone(0, "GM_Chest", None, 0.1);
        gm0.parent_hash = Some(joaat("SKEL_Spine3"));
        let gm1 = bone(1, "GM_Chest_Child", Some(0), 0.2);
        let own = vec![gm0, gm1];

        // Rig 1 (GarmentSurface): writes GM_Chest.translation += input(7) * (0, 0.05, 0)
        let make_add = |in_hash: u32, bone_name: &str, dv: [f32; 3]| {
            let mut prog = Vec::new();
            for x in [1u16, 0, 0, 0, 1, 0, 1] {
                prog.extend(x.to_le_bytes());
            }
            for x in dv {
                prog.extend(x.to_le_bytes());
            }
            let ch = Channel { t: 0, reg: 1, hash: joaat(bone_name) };
            Rig { registers: 4, inputs: HashMap::from([(in_hash, 0)]), bone_in: vec![ch], bone_out: vec![ch], blocks: vec![(0x86, 0, prog.len())], prog }
        };
        let rig1 = make_add(7, "GM_Chest", [0.0, 0.05, 0.0]);
        // Rig 2 (Garment_Shapes): reads GM_Chest.translation from rig1 and adds input(7) * (0, 0.10, 0)
        let rig2 = make_add(7, "GM_Chest", [0.0, 0.10, 0.0]);
        let mats = posed.garment_chain(&[&rig1, &rig2], &HashMap::from([(7, 1.0)]), &own);
        // GM_Chest moved by 0.05 + 0.10 = 0.15 in Y, at Z = 1.0 + 0.1 = 1.1
        let m0 = mats[0].expect("GM_Chest moved");
        assert!((m0[13] - 0.15).abs() < 1e-5 && (m0[14] - 1.1).abs() < 1e-5);
        // GM_Chest_Child inherited Y = 0.15 and sits at Z = 1.1 + 0.2 = 1.3
        let m1 = mats[1].expect("GM_Chest_Child inherited movement");
        assert!((m1[13] - 0.15).abs() < 1e-5 && (m1[14] - 1.3).abs() < 1e-5);
    }

    #[test]
    fn additive_0x86_writes_to_dst_without_clobbering_src() {
        // Mirrors garment shape rigs (e.g. TorsoRegularOpen_Jackets_Garment_Shapes_Male):
        // reg 0..4 = constant identity quat [0, 0, 0, 1] loaded by 0x85;
        // reg 4 = weight 0.0, reg 5 = weight 1.0;
        // 0x86 copies/accumulates from src=0 into two separate destinations dst=6 and dst=10
        // without mutating constant src=0.
        let mut prog = Vec::new();
        // block 0: 0x85 loads [0, 0, 0, 1] into regs 0..4
        let b0 = prog.len();
        for x in [0u16, 4] {
            prog.extend(x.to_le_bytes());
        }
        for x in [0.0f32, 0.0, 0.0, 1.0] {
            prog.extend(x.to_le_bytes());
        }
        // block 1: 0x86 with 0 t, 0 s, 2 q:
        //   entry 0: src=0, wr=5 (weight 1.0), dst=6, delta = 90 deg around Z
        //   entry 1: src=0, wr=4 (weight 0.0), dst=10, delta = 90 deg around X
        let b1 = prog.len();
        for x in [0u16, 0, 2, 0, 0, 5, 6, 0, 4, 10] {
            prog.extend(x.to_le_bytes());
        }
        let s = std::f32::consts::FRAC_1_SQRT_2;
        for x in [0.0f32, 0.0, s, s, s, 0.0, 0.0, s] {
            prog.extend(x.to_le_bytes());
        }
        let h_a = joaat("GM_A");
        let h_b = joaat("GM_B");
        let rig = Rig {
            registers: 14,
            inputs: HashMap::from([(1, 4), (2, 5)]),
            bone_in: vec![],
            bone_out: vec![Channel { t: 1, reg: 6, hash: h_a }, Channel { t: 1, reg: 10, hash: h_b }],
            blocks: vec![(0x85, b0, b1), (0x86, b1, prog.len())],
            prog,
        };
        let out = rig.run(&HashMap::new(), &HashMap::from([(1, 0.0), (2, 1.0)]));
        // dst=6 received 90 deg around Z
        assert!((out[0].1[2] - s).abs() < 1e-5 && (out[0].1[3] - s).abs() < 1e-5, "{:?}", out[0].1);
        // dst=10 received clean identity [0, 0, 0, 1] (src=0 was NOT clobbered by entry 0 and weight 0 still copied src -> dst!)
        assert!((out[1].1[0]).abs() < 1e-5 && (out[1].1[1]).abs() < 1e-5 && (out[1].1[2]).abs() < 1e-5 && (out[1].1[3] - 1.0).abs() < 1e-5, "{:?}", out[1].1);
    }

    #[test]
    fn retry_once_does_not_cache_errors() {
        static CACHE: RetryOnce<u32> = RetryOnce::new();
        let mut calls = 0u32;
        assert!(CACHE.get_or_try_init(|| { calls += 1; Err("not indexed yet".into()) }).is_err());
        assert_eq!(calls, 1);
        assert_eq!(CACHE.get_or_try_init(|| { calls += 1; Ok(42) }).unwrap(), &42);
        assert_eq!(calls, 2);
        assert_eq!(CACHE.get_or_try_init(|| { calls += 1; Ok(99) }).unwrap(), &42);
        assert_eq!(calls, 2);
    }

    #[test]
    fn item_list_sets_body_shape_filters_non_body_presets() {
        let j = crate::meta7a::joaat;
        assert!(item_list_sets_body_shape(&[(j("gcheadscale"), 0.25)]));
        assert!(item_list_sets_body_shape(&[(0x1234_5678, 1.0), (j("gcweightbelly"), 0.7)]));
        assert!(!item_list_sets_body_shape(&[(0x0637_2b92, 0.0), (0x9ffe_dedc, 1.0)]));
        assert!(!item_list_sets_body_shape(&[]));
    }

    #[test]
    fn resolve_outfit_preset_propagates_missing_anim_instead_of_average_fallback() {
        static EMPTY: OnceLock<HashMap<u32, Vec<(u32, f32)>>> = OnceLock::new();
        static RAUL: OnceLock<HashMap<u32, Vec<(u32, f32)>>> = OnceLock::new();
        let empty = EMPTY.get_or_init(HashMap::new);
        let raul = RAUL.get_or_init(|| {
            HashMap::from([(0x1d61_da02, vec![(crate::meta7a::joaat("gcmusclechest"), 0.2)])])
        });
        let items = vec!["1d61da02".to_string()];
        // When anim.rpf is not indexed yet, do NOT silently fall back to "Average" (0/0).
        let r = resolve_outfit_preset(
            Some("Average"),
            &items,
            || Err("anim.rpf index missing".into()),
            |_| Ok(vec![("gcweightback".into(), 0.0)]),
        );
        assert!(matches!(r, Some(Err(ref e)) if e.contains("anim.rpf")));
        // When anim.rpf IS indexed and has the item, return its real values.
        let r = resolve_outfit_preset(
            Some("Average"),
            &items,
            || Ok(raul),
            |_| Ok(vec![("gcweightback".into(), 0.0)]),
        );
        assert_eq!(r.unwrap().unwrap(), vec![("gcmusclechest".to_string(), 0.2)]);
        // When anim.rpf IS indexed but the item hash is absent, fall back to the XML profile word.
        let r = resolve_outfit_preset(
            Some("Average"),
            &items,
            || Ok(empty),
            |_| Ok(vec![("gcweightback".into(), 0.0)]),
        );
        assert_eq!(r.unwrap().unwrap(), vec![("gcweightback".to_string(), 0.0)]);
        // When the outfit has no preset items, use the XML profile word directly.
        let r = resolve_outfit_preset(
            Some("Average"),
            &[],
            || Err("should not be called".into()),
            |_| Ok(vec![("gcweightback".into(), 0.0)]),
        );
        assert_eq!(r.unwrap().unwrap(), vec![("gcweightback".to_string(), 0.0)]);
    }

    #[test]
    fn preset_items_of_reads_both_named_and_hex_hash_pso_keys() {
        let kh = |s: &str| format!("{:08x}", crate::names::joaat_exact(s));
        let named = serde_json::json!([{
            "_struct": "00000100",
            "Key": 0x1111_2222u32,
            "Item": {
                "_struct": "890b5009",
                "Values": [{"Name": 0xaaaa_0001u32, "Value": 0.25}]
            }
        }]);
        let hashed = serde_json::json!([{
            "_struct": "00000100",
            kh("Key"): 0x3333_4444u32,
            kh("Item"): {
                "_struct": "890b5009",
                kh("Values"): [{kh("Name"): 0xbbbb_0002u32, kh("Value"): -0.5}]
            }
        }]);
        let mut out = HashMap::new();
        preset_items_of(&named, &mut out);
        preset_items_of(&hashed, &mut out);
        assert_eq!(out.get(&0x1111_2222), Some(&vec![(0xaaaa_0001, 0.25)]));
        assert_eq!(out.get(&0x3333_4444), Some(&vec![(0xbbbb_0002, -0.5)]));
    }

    #[test]
    fn preset_items_into_extracts_direct_float_rig_inputs_only() {
        let j = serde_json::json!([{
            "_struct": "00000100",
            "Key": 0xa618_3eadu32,
            "Item": {
                "_struct": "890b5009",
                "Values": [],
                "f8586c9e": [
                    {"Name": 0x6f57_7982u32, "ef3665c9": RIG_INPUT_TYPE_FLOAT, "Value": [-0.1741, 0.0, 0.0, 0.0]},
                    {"Name": 0x2ea1_7d83u32, "ef3665c9": 0x0116_6164u32, "Value": [0.001, -0.002, 0.0, 0.0]},
                    {"Name": 0xc19e_4cd1u32, "ef3665c9": RIG_INPUT_TYPE_FLOAT, "Value": [0.05, 0.0, 0.0, 0.0]}
                ]
            }
        }]);
        let (mut ctrls, mut rfs) = (HashMap::new(), HashMap::new());
        preset_items_into(&j, &mut ctrls, &mut rfs);
        assert_eq!(rfs.get(&0xa618_3ead), Some(&vec![(0x6f57_7982, -0.1741), (0xc19e_4cd1, 0.05)]));
    }

    #[test]
    fn rig_hex_inputs_round_trip_unclamped() {
        let c = parse_spec("gcweightbelly=0.5,rig:6f577982=-0.1741,rig:c19e4cd1=1.5").unwrap();
        let m = input_values(&c);
        assert_eq!(m.get(&0xefc858c0), Some(&0.5));
        assert!((m[&0x6f577982] + 0.1741).abs() < 1e-6);
        assert!((m[&0xc19e4cd1] - 1.5).abs() < 1e-6);
        assert!(parse_spec("rig:nothex=1").is_err());
    }

    #[test]
    fn head_mouth_teeth_controls_eyes_override_head_and_synthesize_twin() {
        let head = "head_fr1_test_000_m_full";
        let eyes = "head_fr1_test_000_m_eyes_full";
        let head_only = "head_fr1_solo_000_y_full";
        let mut asset_presets = HashMap::new();
        asset_presets.insert(asset_id(head), vec![0x1111_0001]);
        asset_presets.insert(asset_id(eyes), vec![0x2222_0002]);
        asset_presets.insert(asset_id(head_only), vec![0x3333_0003]);
        let mut rig_floats = HashMap::new();
        // Coarse default on head (-0.5) overridden by sculpted eyes (+0.075), plus an unrelated non-mouth input (0xdeadbeef) filtered out.
        rig_floats.insert(0x1111_0001, vec![(0x6f57_7982, -0.5), (0xdead_beef, 1.0)]);
        rig_floats.insert(0x2222_0002, vec![(0x6f57_7982, 0.075), (0xc19e_4cd1, 0.05)]);
        rig_floats.insert(0x3333_0003, vec![(0x6f57_7982, -0.02)]);
        let allowed = HashSet::from([0x6f57_7982, 0xc19e_4cd1]);

        // Passing only head synthesizes the paired `_eyes_full` lookup and applies eyes over head.
        let got = head_mouth_teeth_controls_from(&[head], &asset_presets, &rig_floats, &allowed);
        assert_eq!(got, vec![("rig:6f577982".to_string(), 0.075), ("rig:c19e4cd1".to_string(), 0.05)]);

        // Head-only character without an eyes preset retains its head preset.
        let solo = head_mouth_teeth_controls_from(&[head_only], &asset_presets, &rig_floats, &allowed);
        assert_eq!(solo, vec![("rig:6f577982".to_string(), -0.02)]);
    }

    #[test]
    fn pose_chain_runs_rigs_in_order() {
        let bone = |i: u16, name: &str, parent: Option<u16>, z: f32| {
            let mut b: Bone = serde_json::from_value(serde_json::json!({"index": i, "name": name, "parent": parent, "next_sibling": null, "flags": 0, "hash16": 0, "rotation": [0.0, 0.0, 0.0, 1.0], "translation": [0.0, 0.0, z], "scale": [1.0, 1.0, 1.0]})).unwrap();
            b.bind_matrix = Some(from_trs([0.0, 0.0, z], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            b
        };
        let bones = vec![bone(0, "root", None, 0.0), bone(1, "FB_Teeth_Main_Top", Some(0), 1.0)];
        let make_shift = |in_hash: u32, dy: f32| {
            let mut prog = Vec::new();
            for x in [1u16, 0, 0, 0, 1, 0, 1] {
                prog.extend(x.to_le_bytes());
            }
            for x in [0.0f32, dy, 0.0] {
                prog.extend(x.to_le_bytes());
            }
            let ch = Channel { t: 0, reg: 1, hash: joaat("FB_Teeth_Main_Top") };
            Rig { registers: 4, inputs: HashMap::from([(in_hash, 0)]), bone_in: vec![ch], bone_out: vec![ch], blocks: vec![(0x86, 0, prog.len())], prog }
        };
        let r1 = make_shift(1, 0.01);
        let r2 = make_shift(2, 0.02);
        let posed = pose_chain(&bones, &[&r1, &r2], &HashMap::from([(1, 1.0), (2, 1.0)])).unwrap();
        assert!((posed.matrices[1][13] - 0.03).abs() < 1e-5);
    }

    #[test]
    fn list_presets_and_direct_lookup_and_merge() {
        let xml = r#"<BodyShapePresets>
    <Item key="PED_BODYSHAPE_ALPHA_ONE"><Expressions><Item><Id>gcweightback</Id><Values content="float_array">-1.0</Values></Item></Expressions></Item>
    <Item key="PED_BODYSHAPE_BETA_MAX"><Expressions><Item><Id>gcmusclechest</Id><Values content="float_array">1.0</Values></Item><Item><Id>gcweightbelly</Id><Values content="float_array">0.5</Values></Item></Expressions></Item>
  </BodyShapePresets>
  <BodyShapeVariationProfiles>
    <Item key="BODYSHAPE_SAMPLE"><BodyShapeVariations><Item><BodyShapePreset>PED_BODYSHAPE_ALPHA_ONE</BodyShapePreset></Item></BodyShapeVariations></Item>
  </BodyShapeVariationProfiles>"#;
        let listed = list_presets_from_xml(xml);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].0, "ALPHA_ONE");
        assert_eq!(listed[1].0, "BETA_MAX");
        assert_eq!(preset_display_name("PED_BODYSHAPE_ALPHA_ONE"), "Alpha One");
        assert_eq!(preset_display_name("BETA_MAX"), "Beta Max");
        // Direct lookup accepts stripped name, spaces, hyphens, or compact form.
        let expected = vec![("gcmusclechest".to_string(), 1.0), ("gcweightbelly".to_string(), 0.5)];
        assert_eq!(preset_from_xml(xml, "beta_max").unwrap(), expected);
        assert_eq!(preset_from_xml(xml, "Beta Max").unwrap(), expected);
        assert_eq!(preset_from_xml(xml, "beta-max").unwrap(), expected);
        assert_eq!(preset_from_xml(xml, "betamax").unwrap(), expected);
        assert_eq!(preset_from_xml(xml, "PED_BODYSHAPE_BETA_MAX").unwrap(), expected);
        // Merge overlays explicit overrides on top of a preset.
        let merged = merge_controls(expected, &[("gcweightbelly".into(), -0.25), ("gcheadscale".into(), 0.1)]);
        assert_eq!(merged, vec![("gcmusclechest".into(), 1.0), ("gcweightbelly".into(), -0.25), ("gcheadscale".into(), 0.1)]);
    }

    #[test]
    fn select_garment_rig_paths_keeps_layer2_upper02_base_deformation_only() {
        let xml = r#"<rage__crRigSetManager>
  <RigSet>
    <Item key="anim/rigset/test/layer2_belt">
      <Entries>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/garment/surface/AbdomenFront_Upper_GarmentSurface_Female</Rig><Group>deformation[2]</Group><Priority value="2003"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/garment/cullVolumes/RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_Female</Rig><Group>deformation[2]</Group><Priority value="2200"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/accessory/holsters/Test_Holsters_Accessory_Shapes_Female</Rig><Group>deformation[2]</Group><Priority value="2600"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/accessory/holsters/GunAttach_Holsters_Accessory_BaseDeformation_Female</Rig><Group>deformation[2]</Group><Priority value="2601"/></Item>
        <Item><Dictionary>generated@source</Dictionary><Rig>anim/rig/generated/source/ped/human/female/accessory/holsters/Test_Holsters_Accessory_PoseDeformation_Female</Rig><Group>deformation[2]</Group><Priority value="2602"/></Item>
      </Entries>
    </Item>
  </RigSet>
</rage__crRigSetManager>"#;
        let table = parse_rig_sets_xml(xml);
        let paths = select_garment_rig_paths(&table, &[joaat("anim/rigset/test/layer2_belt")]);
        assert_eq!(
            paths,
            vec![
                "anim/rig/generated/source/ped/human/female/garment/surface/AbdomenFront_Upper_GarmentSurface_Female",
                "anim/rig/generated/source/ped/human/female/garment/cullVolumes/RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_Female",
                "anim/rig/generated/source/ped/human/female/accessory/holsters/Test_Holsters_Accessory_Shapes_Female",
            ]
        );
    }

    #[test]
    fn outfit_layer_rig_sources_picks_layer1_top_and_bottom() {
        let (u, l) = outfit_layer_rig_sources(&[
            ("head", "head_test_000_full"),
            ("body upper", "hand_test_000_nude_cull"),
            ("badge", "badge_test_000_full"),
            ("top", "shirt_test_000_full"),
            ("bottom", "pants_test_000_full"),
        ]);
        assert_eq!(u.as_deref(), Some("shirt_test_000_full"));
        assert_eq!(l.as_deref(), Some("pants_test_000_full"));
        // Full-body outfit falls back cleanly when top/bottom are absent.
        let (u2, l2) = outfit_layer_rig_sources(&[("full", "dress_test_000_full"), ("neck", "tie_test_000_full")]);
        assert_eq!(u2.as_deref(), Some("dress_test_000_full"));
        assert_eq!(l2.as_deref(), Some("dress_test_000_full"));
    }

    #[test]
    fn rig_uses_inputs_detects_type3_scalar_bone_in_channel() {
        let rig = Rig {
            registers: 4,
            inputs: HashMap::from([(0x1111_0001, 0)]),
            bone_in: vec![
                Channel { t: 0, reg: 1, hash: 0x2222_0002 },
                Channel { t: 3, reg: 4, hash: 0x3333_0003 },
            ],
            bone_out: vec![],
            prog: vec![],
            blocks: vec![],
        };
        assert!(rig_uses_inputs(&rig, &HashMap::from([(0x1111_0001, 1.0)])));
        assert!(rig_uses_inputs(&rig, &HashMap::from([(0x3333_0003, 1.0)])));
        assert!(!rig_uses_inputs(&rig, &HashMap::from([(0x2222_0002, 1.0)])));
    }
}
