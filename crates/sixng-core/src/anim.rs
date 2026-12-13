//! Animation clips from `anim.rpf` (`crClipDictionary` resources).
//!
//! Contains ported MIT-licensed code: see THIRD_PARTY_NOTICES.md.
//!
//! Layout (system page pointers, `0x5xxxxxxx`):
//! - Clip dictionary: +0x38 name, +0x48 / +0x50 `atMap` of clips (buckets of
//!   24-byte nodes `{u32 hash, u32, ptr value, ptr next}`), +0x70 / +0x78
//!   animation dictionaries (each +0x38 name, +0x48 / +0x50 `atMap` of
//!   animations).
//! - Clip (0x88 bytes): +0x28 name (`pack:/<name>.clip`), +0x68 pointer to
//!   `{ptr bindings, u16 count}`, +0x78 duration. A binding (0x38 bytes)
//!   points at an animation and plays its window [start (+0x28), end
//!   (+0x2C)] at `rate` (+0x30): clip time = (animation time − start) / rate.
//!   A clip usually binds three animations sampled at 30, 15 and 10 Hz.
//! - Animation: +0x24 frame count, +0x28 duration, +0x50 / +0x58 blocks,
//!   +0x60 / +0x68 tracks of 12 bytes `{u32 bone id, u32 track type, u32
//!   value type}`. The bone id is joaat(lowercase bone name), 0 = mover;
//!   the track type is joaat of its name (`bonerotation`, `bonetranslation`
//!   …); value type 0 = quaternion, 2 = vector3, 3 = vector2 (2-D facial
//!   controls: x = channel 4, y = channel 5), 4 = float. Track k owns float
//!   slots 4k..4k+3.
//! - Block (`crAnimSequence`): 0x20 header, channel descriptors per class,
//!   a per-frame bit stream, then 11 u16 class counts and the slot index
//!   list of each class. Classes: 0 static quaternion (xyz, w rebuilt), 1
//!   static vector3, 2 static float, 4 quantised per frame, 5 quantised
//!   through a lookup table, 7 rebuild a dropped quaternion component, 8
//!   normalise a quaternion, 10 a 64-frame second-order delta curve.
//!   Consecutive blocks share one boundary frame.
use anyhow::{anyhow, bail, Result};

fn u16_at(b: &[u8], o: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(b.get(o..o + 2).ok_or_else(|| anyhow!("read past end at 0x{o:x}"))?.try_into().unwrap()))
}
fn u32_at(b: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(b.get(o..o + 4).ok_or_else(|| anyhow!("read past end at 0x{o:x}"))?.try_into().unwrap()))
}
fn f32_at(b: &[u8], o: usize) -> Result<f32> {
    u32_at(b, o).map(f32::from_bits)
}
/// System page pointer at `o` -> offset into `b`.
fn ptr(b: &[u8], o: usize) -> Option<usize> {
    let v = u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?);
    let off = (v & 0x0fff_ffff) as usize;
    (v >> 28 == 5 && off < b.len()).then_some(off)
}
/// A 16-byte string field: a pointer to the text (u64, then u16 length and
/// capacity), or, for names up to 15 bytes, the text itself with byte 15 =
/// 0x80 | length (map clip dictionaries: `td_clip`, 0x87).
fn str_field(b: &[u8], o: usize) -> Option<String> {
    let tag = *b.get(o + 15)?;
    if tag & 0x80 != 0 {
        let n = (tag & 0x7f) as usize;
        let t = b.get(o..o + n.min(15))?;
        return (n <= 15 && t.iter().all(|c| c.is_ascii_graphic() || *c == b' ')).then(|| String::from_utf8_lossy(t).into_owned());
    }
    ptr(b, o).and_then(|p| cstr(b, p))
}

fn cstr(b: &[u8], o: usize) -> Option<String> {
    let s = b.get(o..)?;
    let end = s.iter().position(|&c| c == 0)?;
    Some(String::from_utf8_lossy(&s[..end]).into_owned())
}
/// `n` (0..=32) bits LSB-first at bit offset `bit`.
fn bits(b: &[u8], bit: usize, n: usize) -> u32 {
    if n == 0 {
        return 0;
    }
    let (byte, shift) = (bit >> 3, bit & 7);
    let mut acc = 0u64;
    for i in 0..8 {
        if let Some(&x) = b.get(byte + i) {
            acc |= (x as u64) << (8 * i);
        }
    }
    ((acc >> shift) & if n >= 32 { u32::MAX as u64 } else { (1u64 << n) - 1 }) as u32
}

/// Value type of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    Quaternion,
    Vector3,
    /// Two-axis float track (raw type 3): used by 2-D facial controls such as
    /// `face_jaw`, `face_mouth`, `face_l_eye`/`face_r_eye`, and the tongue
    /// controls (`frames[f][0]` = channel 4, `frames[f][1]` = channel 5).
    Vector2,
    Float,
}

#[derive(Clone, Debug)]
pub struct Track {
    /// joaat(lowercase bone name); 0 = the mover (root motion).
    pub bone: u32,
    /// joaat of the track type name (`track::ROTATION` …).
    pub kind: u32,
    pub value: ValueType,
    /// Per-frame values: xyzw (quaternion), xyz_ (vector3), xy__ (vector2) or
    /// x___ (float).
    pub frames: Vec<[f32; 4]>,
}

/// Track type hashes (joaat of the lowercase name).
pub mod track {
    /// `bonerotation`
    pub const ROTATION: u32 = 0x98e1750c;
    /// `bonetranslation`
    pub const TRANSLATION: u32 = 0xf791a95f;
    /// `bonescale`
    pub const SCALE: u32 = 0x7aaa9f60;
    /// `moverabsolutetranslation`: the mover's position over the clip's
    /// animation (metres, RAGE space; a walk runs along +Y).
    pub const MOVER_TRANSLATION: u32 = 0x7e58c0a0;
    /// `moverabsoluterotation`: the mover's rotation (a turn about Z).
    pub const MOVER_ROTATION: u32 = 0x103ca38a;
    /// `moverabsolutescale`: the mover's absolute scale.
    pub const MOVER_SCALE: u32 = 0x39d10d6a;
    /// `moverdeltatranslation`: per-frame mover translation delta.
    pub const MOVER_DELTA_TRANSLATION: u32 = 0x70977dd5;
    /// `moverdeltarotation`: per-frame mover rotation delta.
    pub const MOVER_DELTA_ROTATION: u32 = 0x70d27729;
    /// `moverrotationfrominitialorientation`: mover rotation relative to frame 0
    /// (`inv(q0) * q(t)`), quaternion on bone 0.
    pub const MOVER_ROTATION_FROM_INITIAL: u32 = 0xbd8d191d;
    /// `movertranslationtofinalposition`: remaining mover translation vector from
    /// the current frame to the clip's final position, Vector3 on bone 0.
    pub const MOVER_TRANSLATION_TO_FINAL: u32 = 0x765c7d5f;
    /// `moverrotationtofinalorientation`: remaining mover rotation quaternion from
    /// the current frame to the clip's final orientation, Quaternion on bone 0.
    pub const MOVER_ROTATION_TO_FINAL: u32 = 0xa8219307;
    /// `movertranslationtogoalposition`: optional goal-position override for
    /// `MOVER_TRANSLATION_TO_FINAL`, Vector3 on bone 0.
    pub const MOVER_TRANSLATION_TO_GOAL: u32 = 0xabe4a2d7;
    /// `moverrotationtogoalorientation`: optional goal-orientation override for
    /// `MOVER_ROTATION_TO_FINAL`, Quaternion on bone 0.
    pub const MOVER_ROTATION_TO_GOAL: u32 = 0x4b331413;
    /// `footcyclephase`: cyclic locomotion gait phase `[0, 1)` encoded as a
    /// Z-axis unit quaternion `(0, 0, sin(pi * p), cos(pi * p))` on bone 0 so
    /// SLERP wraps across `0 / 1` without a seam.
    pub const FOOT_CYCLE_PHASE: u32 = 0xaf65ca97;
    /// `firstpersoncameraweight`: scalar first-person camera blend weight on bone 0.
    pub const FIRST_PERSON_CAMERA_WEIGHT: u32 = 0x60d0644c;
    /// `anchordistance`: remaining foot anchor displacement (Vector3 on `SKEL_L_FOOT` / `SKEL_R_FOOT`).
    pub const ANCHOR_DISTANCE: u32 = 0xa03d21a2;
    /// `facialcontrol`: 1-D scalar facial control.
    pub const FACIAL_CONTROL: u32 = 0x578d15d8;
    /// `facialtranslation`: 2-D (`Vector2`) facial control (`[axis0, axis1]`).
    pub const FACIAL_TRANSLATION: u32 = 0x364d3bdb;
    /// `facialrotation`: facial rotation control.
    pub const FACIAL_ROTATION: u32 = 0xac5b95d8;
    /// `facialscale`: facial scale control.
    pub const FACIAL_SCALE: u32 = 0xd813b616;
    /// `cameratranslation`: animated camera translation.
    pub const CAMERA_TRANSLATION: u32 = 0x6ddef121;
    /// `camerarotation`: animated camera rotation.
    pub const CAMERA_ROTATION: u32 = 0xd9ad1a74;
    /// `generictranslation`: generic Vector3 auxiliary track.
    pub const GENERIC_TRANSLATION: u32 = 0xf5c3a5b6;
    /// `genericrotation`: generic Quaternion auxiliary track.
    pub const GENERIC_ROTATION: u32 = 0xd1e00769;
    /// `genericcontrol`: generic Float auxiliary track.
    pub const GENERIC_CONTROL: u32 = 0x2deefadd;

    /// Known track type names (`(hash, name)`).
    pub const KNOWN: &[(u32, &str)] = &[
        (ROTATION, "bonerotation"),
        (TRANSLATION, "bonetranslation"),
        (SCALE, "bonescale"),
        (MOVER_TRANSLATION, "moverabsolutetranslation"),
        (MOVER_ROTATION, "moverabsoluterotation"),
        (MOVER_SCALE, "moverabsolutescale"),
        (MOVER_DELTA_TRANSLATION, "moverdeltatranslation"),
        (MOVER_DELTA_ROTATION, "moverdeltarotation"),
        (MOVER_ROTATION_FROM_INITIAL, "moverrotationfrominitialorientation"),
        (MOVER_TRANSLATION_TO_FINAL, "movertranslationtofinalposition"),
        (MOVER_ROTATION_TO_FINAL, "moverrotationtofinalorientation"),
        (MOVER_TRANSLATION_TO_GOAL, "movertranslationtogoalposition"),
        (MOVER_ROTATION_TO_GOAL, "moverrotationtogoalorientation"),
        (FOOT_CYCLE_PHASE, "footcyclephase"),
        (FIRST_PERSON_CAMERA_WEIGHT, "firstpersoncameraweight"),
        (ANCHOR_DISTANCE, "anchordistance"),
        (FACIAL_CONTROL, "facialcontrol"),
        (FACIAL_TRANSLATION, "facialtranslation"),
        (FACIAL_ROTATION, "facialrotation"),
        (FACIAL_SCALE, "facialscale"),
        (CAMERA_TRANSLATION, "cameratranslation"),
        (CAMERA_ROTATION, "camerarotation"),
        (GENERIC_TRANSLATION, "generictranslation"),
        (GENERIC_ROTATION, "genericrotation"),
        (GENERIC_CONTROL, "genericcontrol"),
    ];

    /// Resolve a known track type hash to its lowercase RAGE track name.
    pub fn name(kind: u32) -> Option<&'static str> {
        KNOWN.iter().find(|&&(h, _)| h == kind).map(|&(_, n)| n)
    }

    /// joaat("bonescale").
    pub fn scale() -> u32 {
        SCALE
    }
}

#[derive(Clone, Debug)]
pub struct Animation {
    pub hash: u32,
    pub name: String,
    pub frames: usize,
    pub duration: f32,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug)]
pub struct Binding {
    /// Index into `ClipDictionary::animations`.
    pub animation: usize,
    pub start: f32,
    pub end: f32,
    pub rate: f32,
    /// Clip time at which this binding starts: 0, except in the later
    /// sections of a sectioned (cutscene) clip.
    pub offset: f32,
}

/// One animation window of a clip section whose animation is not in this
/// dictionary (streamed in a cutscene section dictionary); see
/// [`ClipDictionary::join`].
#[derive(Clone, Debug)]
pub struct Pending {
    /// Map key of the animation (in some section dictionary).
    pub animation: u32,
    pub start: f32,
    pub end: f32,
    pub rate: f32,
    pub offset: f32,
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub hash: u32,
    /// Clip type (+0x10): 1 = animations (`crClipAnimations`), the only one
    /// decoded; other types have no name or bindings here.
    pub kind: u32,
    /// As stored (`pack:/<name>.clip`).
    pub name: String,
    pub duration: f32,
    pub bindings: Vec<Binding>,
    /// Windows whose animation is elsewhere (cutscene sections not joined
    /// yet).
    pub pending: Vec<Pending>,
    /// Number of sections (1 for ordinary clips).
    pub sections: usize,
}

impl Clip {
    /// Name without the `pack:/` prefix and `.clip` suffix.
    pub fn short_name(&self) -> &str {
        let n = self.name.rsplit(['/', ':']).next().unwrap_or(&self.name);
        n.strip_suffix(".clip").unwrap_or(n)
    }
}

#[derive(Clone, Debug)]
pub struct ClipDictionary {
    pub name: String,
    pub clips: Vec<Clip>,
    pub animations: Vec<Animation>,
}

/// Common header check shared by `crClipDictionary`, `crMotionDictionary`,
/// and `crMotionMatcherDictionary` resources in `anim.rpf`: pointers at +0x08,
/// +0x38, +0x48, zeros at +0x10..+0x38, and a non-empty name at +0x38.
fn has_dict_header(b: &[u8]) -> bool {
    b.len() > 0x88 && b[0x10..0x38].iter().all(|&x| x == 0) && ptr(b, 0x08).is_some() && ptr(b, 0x48).is_some() && str_field(b, 0x38).is_some_and(|s| !s.is_empty() && s.len() < 256)
}

/// First value offset stored in the dictionary's `+0x48` `atMap`, if any.
fn first_map_value(b: &[u8]) -> Option<usize> {
    let buckets = ptr(b, 0x48)?;
    let n = u16_at(b, 0x50).ok()? as usize;
    for i in 0..n {
        let mut node = ptr(b, buckets + 8 * i);
        let mut guard = 0;
        while let Some(no) = node {
            if no + 24 > b.len() || guard > 4096 {
                break;
            }
            if let Some(v) = ptr(b, no + 8) {
                return Some(v);
            }
            node = ptr(b, no + 16);
            guard += 1;
        }
    }
    None
}

/// Is this system page a `crMotionDictionary` (`.motion` entries at `+0x30`
/// referencing external clip dictionaries via `{u64 0, u32 dict_hash, u32 0}`
/// records at `+0x70/+0x78`)?
pub fn is_motion_dictionary(b: &[u8]) -> bool {
    has_dict_header(b) && first_map_value(b).and_then(|v| str_field(b, v + 0x30)).is_some_and(|s| s.ends_with(".motion"))
}

/// Is this system page a `crMotionMatcherDictionary` (`.motionmatcher`
/// motion-matching config at `+0x38`, no inline clips or animations)?
pub fn is_motion_matcher_dictionary(b: &[u8]) -> bool {
    has_dict_header(b) && first_map_value(b).and_then(|v| str_field(b, v + 0x38)).is_some_and(|s| s.ends_with(".motionmatcher"))
}

/// External clip dictionary hashes referenced by a `crMotionDictionary`
/// (`+0x70/+0x78`, 16-byte entries `{u64 0, u32 dict_hash, u32 0}`), in order,
/// deduplicated.
pub fn motion_dictionary_refs(b: &[u8]) -> Vec<u32> {
    if !is_motion_dictionary(b) {
        return Vec::new();
    }
    let Some(arr) = ptr(b, 0x70) else { return Vec::new() };
    let Ok(n) = u16_at(b, 0x78) else { return Vec::new() };
    let mut out = Vec::new();
    for i in 0..n as usize {
        let p = arr + 16 * i;
        let Some(entry) = b.get(p..p + 12) else { break };
        if u64::from_le_bytes(entry[0..8].try_into().unwrap()) == 0 {
            let h = u32::from_le_bytes(entry[8..12].try_into().unwrap());
            if h != 0 && !out.contains(&h) {
                out.push(h);
            }
        }
    }
    out
}

/// Does this system page look like a `crClipDictionary` (excluding
/// `crMotionDictionary` `.motion` and `crMotionMatcherDictionary`
/// `.motionmatcher` resources, which share the same base header)?
pub fn is_clip_dictionary(b: &[u8]) -> bool {
    has_dict_header(b) && !is_motion_dictionary(b) && !is_motion_matcher_dictionary(b)
}

/// Name of a clip dictionary (+0x38), without decoding it.
pub fn dictionary_name(b: &[u8]) -> Option<String> {
    is_clip_dictionary(b).then(|| str_field(b, 0x38)).flatten()
}

/// The keys of a clip dictionary's clip map, read from its system page
/// without decoding anything (in a cutscene section dictionary: the keys of
/// its animations).
pub fn map_keys(b: &[u8]) -> Vec<u32> {
    match (is_clip_dictionary(b), ptr(b, 0x48), u16_at(b, 0x50)) {
        (true, Some(buckets), Ok(n)) => walk_map(b, buckets, n as usize).into_iter().map(|x| x.0).collect(),
        _ => Vec::new(),
    }
}

/// (key hash, value offset) of every node of an `atMap`.
fn walk_map(b: &[u8], buckets: usize, count: usize) -> Vec<(u32, usize)> {
    let mut out = Vec::new();
    for i in 0..count {
        let mut node = ptr(b, buckets + 8 * i);
        let mut guard = 0;
        while let Some(n) = node {
            if n + 24 > b.len() || guard > 4096 {
                break;
            }
            if let (Ok(h), Some(v)) = (u32_at(b, n), ptr(b, n + 8)) {
                out.push((h, v));
            }
            node = ptr(b, n + 16);
            guard += 1;
        }
    }
    out
}

/// Class 10 channel: per 64-frame superblock an anchor value, then
/// zigzag second differences stored in 8 interleaved lanes with unary
/// group bit widths. Checks that each superblock lands on the next anchor.
fn class10(frames: usize, raw: &[u8]) -> Result<Vec<f32>> {
    let dw = u32_at(raw, 0)? as usize;
    let (b4, b5, b6) = (raw[4] as usize, raw[5] as usize, raw[6] as usize);
    let (q, off) = (f32_at(raw, 8)?, f32_at(raw, 12)?);
    if dw < 4 || dw * 4 > raw.len() || 4 + 8 * b6 > dw {
        bail!("class 10 sizes out of range");
    }
    let npref = dw - 4 - 8 * b6;
    let pref = &raw[16..16 + 4 * npref];
    let lane_base = 16 + 4 * npref;
    let lanes: Vec<Vec<u8>> = (0..8).map(|l| (0..b6).flat_map(|s| raw[lane_base + 4 * (8 * s + l)..][..4].to_vec()).collect()).collect();
    let nsuper = frames.div_ceil(64);
    let offsets: Vec<usize> = (0..nsuper).map(|i| bits(pref, i * b4, b4) as usize).collect();
    let anchors: Vec<i32> = (0..nsuper).map(|i| bits(pref, nsuper * b4 + i * b5, b5) as i32).collect();
    // unary group widths up to the top set bit of the prefix
    let top = pref.iter().rposition(|&x| x != 0).map_or(0, |i| 8 * i + 8 - pref[i].leading_zeros() as usize);
    let ngroups = frames.saturating_sub(1).div_ceil(8);
    let mut runs = Vec::with_capacity(ngroups);
    let mut p = nsuper * (b4 + b5);
    while p < top {
        let mut z = 0;
        while p < top && bits(pref, p, 1) == 0 {
            z += 1;
            p += 1;
        }
        if p < top {
            p += 1;
            runs.push(z);
        }
    }
    if runs.len() != ngroups || (0..nsuper).any(|sb| runs[..(8 * sb).min(runs.len())].iter().sum::<usize>() != offsets[sb]) {
        bail!("class 10 group widths do not match the superblock offsets");
    }
    let mut d = Vec::with_capacity(8 * runs.len());
    let mut bp = 0;
    for &w in &runs {
        for lane in &lanes {
            let u = bits(lane, bp, w);
            d.push(((u >> 1) as i32) ^ -((u & 1) as i32));
        }
        bp += w;
    }
    let mut v = vec![0i32; frames];
    for sb in 0..nsuper {
        let t0 = 64 * sb;
        let (mut pos, mut vel) = (anchors[sb], 0i32);
        v[t0] = pos;
        for t in t0 + 1..frames.min(t0 + 64) {
            vel = vel.wrapping_add(d.get(t - 1).copied().unwrap_or(0));
            pos = pos.wrapping_add(vel);
            v[t] = pos;
        }
        if sb + 1 < nsuper {
            vel = vel.wrapping_add(d.get(t0 + 63).copied().unwrap_or(0));
            if pos.wrapping_add(vel) != anchors[sb + 1] {
                bail!("class 10 superblock {sb} misses the next anchor");
            }
        }
    }
    Ok(v.into_iter().map(|x| off + x as f32 * q).collect())
}

/// Decode one block: float slots × frames.
fn block(b: &[u8], o: usize, ntracks: usize) -> Result<(usize, Vec<Vec<f32>>)> {
    let size = u32_at(b, o + 4)? as usize;
    let data_off = u32_at(b, o + 0x0c)? as usize;
    let index_end = u32_at(b, o + 0x10)? as usize;
    let nf = u16_at(b, o + 0x16)? as usize;
    let stride = u16_at(b, o + 0x18)? as usize;
    let bpf = u16_at(b, o + 0x1c)? as usize;
    if *b.get(o + 0x1e).unwrap_or(&0) != 11 || o + 0x20 + size > b.len() {
        bail!("block at 0x{o:x}: not an 11-class sequence");
    }
    let blk = &b[o..o + 0x20 + size];
    let counts_at = 0x20 + data_off + nf * stride;
    let counts: Vec<usize> = (0..11).map(|i| u16_at(blk, counts_at + 2 * i).map(|x| x as usize)).collect::<Result<_>>()?;
    let mut ip = counts_at + 22;
    let mut idx: Vec<Vec<usize>> = vec![Vec::new(); 11];
    for c in 0..11 {
        if counts[c] > 0 {
            idx[c] = (0..counts[c]).map(|k| u16_at(blk, ip + 2 * k).map(|x| x as usize)).collect::<Result<_>>()?;
            ip += 2 * ((counts[c] + 3) & !3);
        }
    }
    if ip != index_end {
        bail!("block at 0x{o:x}: index table ends at 0x{ip:x}, header says 0x{index_end:x}");
    }
    let nslots = (4 * ntracks).max(idx.iter().flatten().max().map_or(0, |m| (m + 4) & !3));
    let mut sl = vec![vec![0f32; nf]; nslots];
    let mut pos = 0x20;
    for &s in &idx[0] {
        let (x, y, z) = (f32_at(blk, pos)?, f32_at(blk, pos + 4)?, f32_at(blk, pos + 8)?);
        pos += 12;
        let w = (1.0 - (x * x + y * y + z * z)).max(0.0).sqrt();
        for (k, v) in [x, y, z, w].into_iter().enumerate() {
            if let Some(c) = sl.get_mut(s + k) {
                c.fill(v);
            }
        }
    }
    for &s in &idx[1] {
        for k in 0..3 {
            let v = f32_at(blk, pos + 4 * k)?;
            if let Some(c) = sl.get_mut(s + k) {
                c.fill(v);
            }
        }
        pos += 12;
    }
    for &s in &idx[2] {
        let v = f32_at(blk, pos)?;
        pos += 4;
        if let Some(c) = sl.get_mut(s) {
            c.fill(v);
        }
    }
    let mut q4 = Vec::new();
    for _ in &idx[4] {
        q4.push((u32_at(blk, pos)? as usize, f32_at(blk, pos + 4)?, f32_at(blk, pos + 8)?));
        pos += 12;
    }
    if q4.iter().map(|x| x.0).sum::<usize>() != bpf {
        bail!("block at 0x{o:x}: class 4 bits do not add up to the header's bits per frame");
    }
    let mut c5 = Vec::new();
    for _ in &idx[5] {
        let (ib, vb, dw) = (u32_at(blk, pos)? as usize, u32_at(blk, pos + 4)? as usize, u32_at(blk, pos + 8)? as usize);
        let (q, off) = (f32_at(blk, pos + 12)?, f32_at(blk, pos + 16)?);
        let lut_raw = blk.get(pos + 20..pos + 20 + 4 * dw).ok_or_else(|| anyhow!("class 5 table past the block"))?;
        let lut: Vec<f32> = if vb == 0 { Vec::new() } else { (0..32 * dw / vb).map(|i| off + bits(lut_raw, i * vb, vb) as f32 * q).collect() };
        c5.push((ib, lut));
        pos += 20 + 4 * dw;
    }
    for &s in &idx[10] {
        let dw = u32_at(blk, pos)? as usize;
        let raw = blk.get(pos..pos + 4 * dw).ok_or_else(|| anyhow!("class 10 channel past the block"))?;
        let v = class10(nf, raw)?;
        if let Some(c) = sl.get_mut(s) {
            *c = v;
        }
        pos += 4 * dw;
    }
    if pos != 0x20 + data_off {
        bail!("block at 0x{o:x}: channel descriptors end at 0x{pos:x}, expected 0x{:x}", 0x20 + data_off);
    }
    if !q4.is_empty() || !c5.is_empty() {
        let base = 0x20 + data_off;
        for f in 0..nf {
            let fr = &blk[base + f * stride..base + (f + 1) * stride];
            let mut bp = 0;
            for (k, &(n, q, off)) in q4.iter().enumerate() {
                let u = bits(fr, bp, n);
                bp += n;
                if let Some(c) = sl.get_mut(idx[4][k]) {
                    c[f] = off + u as f32 * q;
                }
            }
            for (k, (n, lut)) in c5.iter().enumerate() {
                let u = bits(fr, bp, *n) as usize;
                bp += n;
                if let (Some(c), Some(&v)) = (sl.get_mut(idx[5][k]), lut.get(u)) {
                    c[f] = v;
                }
            }
        }
    }
    // class 7: the component at slot & 3 was dropped; rebuild and normalise
    for &s in &idx[7] {
        let (base, k) = (s & !3, s & 3);
        if base + 3 >= nslots {
            continue;
        }
        for f in 0..nf {
            let (a, b2, c) = (sl[base][f], sl[base + 1][f], sl[base + 2][f]);
            let r = (1.0 - (a * a + b2 * b2 + c * c)).max(0.0).sqrt();
            let q = match k {
                0 => [r, a, b2, c],
                1 => [a, r, b2, c],
                2 => [a, b2, r, c],
                _ => [a, b2, c, r],
            };
            let n = (q.iter().map(|x| x * x).sum::<f32>()).sqrt();
            for i in 0..4 {
                sl[base + i][f] = if n > 1e-8 { q[i] / n } else { q[i] };
            }
        }
    }
    for &s in &idx[8] {
        let base = s & !3;
        if base + 3 >= nslots {
            continue;
        }
        for f in 0..nf {
            let n = (0..4).map(|i| sl[base + i][f] * sl[base + i][f]).sum::<f32>().sqrt();
            if n > 1e-8 {
                for i in 0..4 {
                    sl[base + i][f] /= n;
                }
            }
        }
    }
    Ok((nf, sl))
}

fn animation(b: &[u8], o: usize, hash: u32) -> Result<Animation> {
    let frames = u16_at(b, o + 0x24)? as usize;
    let duration = f32_at(b, o + 0x28)?;
    let name = str_field(b, o + 0x30).unwrap_or_else(|| format!("anim_{hash:08x}"));
    // Some animations have no blocks or tracks here (empty, or stored
    // elsewhere): they decode to no frames.
    let (Some(blocks), Some(tracks_at)) = (ptr(b, o + 0x50), ptr(b, o + 0x60)) else {
        return Ok(Animation { hash, name, frames: 0, duration, tracks: Vec::new() });
    };
    let nblocks = u16_at(b, o + 0x58)? as usize;
    let ntracks = u16_at(b, o + 0x68)? as usize;
    let mut tracks = Vec::with_capacity(ntracks);
    for t in 0..ntracks {
        let p = tracks_at + 12 * t;
        let value = match u32_at(b, p + 8)? {
            0 => ValueType::Quaternion,
            2 => ValueType::Vector3,
            3 => ValueType::Vector2,
            _ => ValueType::Float,
        };
        tracks.push(Track { bone: u32_at(b, p)?, kind: u32_at(b, p + 4)?, value, frames: Vec::with_capacity(frames) });
    }
    for k in 0..nblocks {
        let bo = ptr(b, blocks + 8 * k).ok_or_else(|| anyhow!("bad block pointer {:#x}", u64::from_le_bytes(b.get(blocks + 8 * k..blocks + 8 * k + 8).and_then(|x| x.try_into().ok()).unwrap_or([0; 8]))))?;
        let (nf, sl) = block(b, bo, ntracks)?;
        // blocks overlap by one boundary frame
        for f in (if k == 0 { 0 } else { 1 })..nf {
            for (t, tr) in tracks.iter_mut().enumerate() {
                let g = |i: usize, d: f32| sl.get(4 * t + i).map_or(d, |c| c[f]);
                tr.frames.push([g(0, 0.0), g(1, 0.0), g(2, 0.0), g(3, if tr.value == ValueType::Quaternion { 1.0 } else { 0.0 })]);
            }
        }
    }
    Ok(Animation { hash, name, frames, duration, tracks })
}

impl ClipDictionary {
    /// Decode a clip dictionary from its system page.
    pub fn parse(b: &[u8]) -> Result<Self> {
        if !is_clip_dictionary(b) {
            bail!("not a clip dictionary");
        }
        let name = str_field(b, 0x38).unwrap_or_default();
        let mut animations = Vec::new();
        let mut anim_at: std::collections::HashMap<usize, usize> = Default::default();
        if let Some(arr) = ptr(b, 0x70) {
            for i in 0..u16_at(b, 0x78)? as usize {
                let Some(ad) = ptr(b, arr + 16 * i) else { continue };
                let Some(buckets) = ptr(b, ad + 0x48) else { continue };
                for (h, ao) in walk_map(b, buckets, u16_at(b, ad + 0x50)? as usize) {
                    anim_at.insert(ao, animations.len());
                    animations.push(animation(b, ao, h)?);
                }
            }
        }
        let buckets = ptr(b, 0x48).ok_or_else(|| anyhow!("clip map missing"))?;
        let mut clips = Vec::new();
        let mut raw_clips = Vec::new();
        for (h, co) in walk_map(b, buckets, u16_at(b, 0x50)? as usize) {
            // Cutscene section dictionaries (`cin@<scene>-<N>`) keep their
            // animations in the clip map itself (name at +0x30, `.anim`).
            if str_field(b, co + 0x30).is_some_and(|n| n.ends_with(".anim")) {
                if !anim_at.contains_key(&co) {
                    anim_at.insert(co, animations.len());
                    animations.push(animation(b, co, h)?);
                }
                continue;
            }
            let kind = u32_at(b, co + 0x10)?;
            if kind == 1 {
                raw_clips.push((h, co));
                continue;
            }
            clips.push(Clip { hash: h, kind, name: format!("clip_{h:08x}"), duration: 0.0, bindings: Vec::new(), pending: Vec::new(), sections: 0 });
        }
        let by_hash: std::collections::HashMap<u32, usize> = animations.iter().enumerate().map(|(i, a)| (a.hash, i)).collect();
        for (h, co) in raw_clips {
            let name = str_field(b, co + 0x28).unwrap_or_else(|| format!("clip_{h:08x}"));
            let mut duration = f32_at(b, co + 0x78)?;
            let mut bindings = Vec::new();
            let mut pending = Vec::new();
            let mut sections = 1;
            // Single-animation clips (map object clips such as swaying
            // cables): +0x68 points at the animation itself, with start,
            // end and rate at +0x90 and the duration field left 0.
            if let Some(&animation) = ptr(b, co + 0x68).and_then(|ao| anim_at.get(&ao)) {
                let (start, end, rate) = (f32_at(b, co + 0x90)?, f32_at(b, co + 0x94)?, f32_at(b, co + 0x98)?);
                if duration <= 0.0 {
                    duration = (end - start) / if rate.abs() > 1e-6 { rate } else { 1.0 };
                }
                bindings.push(Binding { animation, start, end, rate, offset: 0.0 });
            } else if let Some(holder) = ptr(b, co + 0x68) {
                // +0x68 / +0x70: the clip's sections, 0x18 bytes each
                // `{ptr windows, u16 count, u16, f32 duration}`, played one
                // after another (cutscene clips have one per streamed
                // section; other clips one). A window (0x38 bytes) is `{ptr
                // animation, u32 animation key, …, +0x28 start, +0x2C end,
                // +0x30 rate}`; the pointer is 0 when the animation is in a
                // section dictionary.
                let mut offset = 0.0f32;
                let mut read = 0;
                for s in 0..u16_at(b, co + 0x70)? as usize {
                    let sec = holder + 0x18 * s;
                    let Some(arr) = ptr(b, sec) else { break };
                    read += 1;
                    for i in 0..u16_at(b, sec + 8)? as usize {
                        let e = arr + 0x38 * i;
                        let (start, end, rate) = (f32_at(b, e + 0x28)?, f32_at(b, e + 0x2c)?, f32_at(b, e + 0x30)?);
                        let key = u32_at(b, e + 8)?;
                        match ptr(b, e).and_then(|ao| anim_at.get(&ao)).or_else(|| by_hash.get(&key)) {
                            Some(&animation) => bindings.push(Binding { animation, start, end, rate, offset }),
                            None if key != 0 => pending.push(Pending { animation: key, start, end, rate, offset }),
                            None => {}
                        }
                    }
                    offset += f32_at(b, sec + 0x10)?;
                }
                sections = read.max(1);
            }
            clips.push(Clip { hash: h, kind: 1, name, duration, bindings, pending, sections });
        }
        clips.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ClipDictionary { name, clips, animations })
    }

    /// Join cutscene section dictionaries (`cin@<scene>-<N>`, parsed) into
    /// this base dictionary: their animations are appended and every pending
    /// window whose animation they hold becomes a binding. Returns the number
    /// of windows joined.
    pub fn join(&mut self, sections: Vec<ClipDictionary>) -> usize {
        let base = self.animations.len();
        for s in sections {
            self.animations.extend(s.animations);
        }
        // the first section dictionary that holds a key wins
        let mut by_hash: std::collections::HashMap<u32, usize> = Default::default();
        for (i, a) in self.animations.iter().enumerate().skip(base) {
            by_hash.entry(a.hash).or_insert(i);
        }
        let mut joined = 0;
        for c in &mut self.clips {
            let mut keep = Vec::new();
            for p in std::mem::take(&mut c.pending) {
                match by_hash.get(&p.animation) {
                    Some(&animation) => {
                        c.bindings.push(Binding { animation, start: p.start, end: p.end, rate: p.rate, offset: p.offset });
                        joined += 1;
                    }
                    None => keep.push(p),
                }
            }
            c.pending = keep;
            c.bindings.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        }
        joined
    }

    /// A clip by short name (case-insensitive), full name or hex hash.
    pub fn clip(&self, q: &str) -> Option<&Clip> {
        let ql = q.to_ascii_lowercase();
        let h = u32::from_str_radix(q.trim_start_matches("0x"), 16).ok();
        self.clips.iter().find(|c| c.short_name().eq_ignore_ascii_case(&ql) || c.name.eq_ignore_ascii_case(&ql) || Some(c.hash) == h || c.hash == crate::meta7a::joaat(&ql))
    }
}

/// Keyframes of one bone track over a clip's time line.
pub struct ClipTrack {
    pub bone: u32,
    pub kind: u32,
    pub times: Vec<f32>,
    pub values: Vec<[f32; 4]>,
}

/// The bone tracks of a clip on the clip's time line (seconds from 0 to
/// the clip duration). Each binding contributes its animation's frames
/// inside [start, end]; when two bindings carry the same (bone, kind), the
/// first wins. Mover tracks (bone 0) and float tracks are left out.
pub fn clip_tracks(d: &ClipDictionary, c: &Clip) -> Vec<ClipTrack> {
    let mut out: Vec<ClipTrack> = Vec::new();
    // (bone, kind) -> (track index, offset of the section that filled it last)
    let mut seen: std::collections::HashMap<(u32, u32), (usize, f32)> = Default::default();
    for bd in &c.bindings {
        let a = &d.animations[bd.animation];
        let keys = window_keys(a, bd, c.duration);
        if keys.is_empty() {
            continue;
        }
        for tr in &a.tracks {
            if tr.bone == 0 || matches!(tr.value, ValueType::Float | ValueType::Vector2) || tr.frames.len() < a.frames {
                continue;
            }
            let value = |f: usize| tr.frames.get(f).copied().unwrap_or([0.0, 0.0, 0.0, 1.0]);
            match seen.get_mut(&(tr.bone, tr.kind)) {
                // within one section the first binding wins
                Some((_, off)) if *off == bd.offset => {}
                // a later section continues the track
                Some((i, off)) => {
                    *off = bd.offset;
                    let t = &mut out[*i];
                    for &(f, ct) in &keys {
                        if t.times.last().is_none_or(|&l| ct > l) {
                            t.times.push(ct);
                            t.values.push(value(f));
                        }
                    }
                }
                None => {
                    seen.insert((tr.bone, tr.kind), (out.len(), bd.offset));
                    out.push(ClipTrack { bone: tr.bone, kind: tr.kind, times: keys.iter().map(|k| k.1).collect(), values: keys.iter().map(|k| value(k.0)).collect() });
                }
            }
        }
    }
    out
}

/// OBSCURA patch C: every float and two-axis control track of a clip (body
/// controls, facial controls and others) on the clip's time line, read as
/// `clip_facial_controls` reads the facial ones; `values[k][0..2]` hold the
/// axes.
pub fn clip_float_tracks(d: &ClipDictionary, c: &Clip) -> Vec<ClipTrack> {
    let mut out: Vec<ClipTrack> = Vec::new();
    let mut seen: std::collections::HashMap<(u32, u32), (usize, f32)> = Default::default();
    for bd in &c.bindings {
        let a = &d.animations[bd.animation];
        let keys = window_keys(a, bd, c.duration);
        if keys.is_empty() {
            continue;
        }
        for tr in &a.tracks {
            if tr.bone == 0 || !matches!(tr.value, ValueType::Float | ValueType::Vector2) || tr.frames.len() < a.frames {
                continue;
            }
            let value = |f: usize| tr.frames.get(f).copied().unwrap_or([0.0; 4]);
            match seen.get_mut(&(tr.bone, tr.kind)) {
                Some((_, off)) if *off == bd.offset => {}
                Some((i, off)) => {
                    *off = bd.offset;
                    let t = &mut out[*i];
                    for &(f, ct) in &keys {
                        if t.times.last().is_none_or(|&l| ct > l) {
                            t.times.push(ct);
                            t.values.push(value(f));
                        }
                    }
                }
                None => {
                    seen.insert((tr.bone, tr.kind), (out.len(), bd.offset));
                    out.push(ClipTrack { bone: tr.bone, kind: tr.kind, times: keys.iter().map(|k| k.1).collect(), values: keys.iter().map(|k| value(k.0)).collect() });
                }
            }
        }
    }
    out
}

/// The facial control tracks (`facecontrols::FACIAL_TRANSLATION`) of a clip on
/// the clip's time line. `values[k][0]` is the control's first axis (RIG0
/// channel 4) and `values[k][1]` is its second axis (RIG0 channel 5) for 2-D
/// `ValueType::Vector2` controls (0 for 1-D `ValueType::Float` controls).
pub fn clip_facial_controls(d: &ClipDictionary, c: &Clip) -> Vec<ClipTrack> {
    let mut out: Vec<ClipTrack> = Vec::new();
    let mut seen: std::collections::HashMap<u32, (usize, f32)> = Default::default();
    for bd in &c.bindings {
        let a = &d.animations[bd.animation];
        let keys = window_keys(a, bd, c.duration);
        if keys.is_empty() {
            continue;
        }
        for tr in &a.tracks {
            if tr.kind != crate::facecontrols::FACIAL_TRANSLATION
                || !matches!(tr.value, ValueType::Float | ValueType::Vector2)
                || tr.frames.len() < a.frames
            {
                continue;
            }
            let is_2d = tr.value == ValueType::Vector2;
            let value = |f: usize| {
                let fr = tr.frames.get(f).copied().unwrap_or([0.0; 4]);
                [fr[0], if is_2d { fr[1] } else { 0.0 }, 0.0, 0.0]
            };
            match seen.get_mut(&tr.bone) {
                Some((_, off)) if *off == bd.offset => {}
                Some((i, off)) => {
                    *off = bd.offset;
                    let t = &mut out[*i];
                    for &(f, ct) in &keys {
                        if t.times.last().is_none_or(|&l| ct > l) {
                            t.times.push(ct);
                            t.values.push(value(f));
                        }
                    }
                }
                None => {
                    seen.insert(tr.bone, (out.len(), bd.offset));
                    out.push(ClipTrack {
                        bone: tr.bone,
                        kind: tr.kind,
                        times: keys.iter().map(|k| k.1).collect(),
                        values: keys.iter().map(|k| value(k.0)).collect(),
                    });
                }
            }
        }
    }
    out
}

/// (frame, clip time) of the animation frames inside a binding's window.
fn window_keys(a: &Animation, bd: &Binding, clip_duration: f32) -> Vec<(usize, f32)> {
    if a.frames < 1 {
        return Vec::new();
    }
    let dt = if a.frames > 1 { a.duration / (a.frames - 1) as f32 } else { 0.0 };
    let rate = if bd.rate.abs() > 1e-6 { bd.rate } else { 1.0 };
    let eps = 1e-3 * dt.max(1e-3);
    let mut keys: Vec<(usize, f32)> = Vec::new();
    for f in 0..a.frames {
        let t = f as f32 * dt;
        if t + eps < bd.start || t - eps > bd.end {
            continue;
        }
        let ct = (bd.offset + (t - bd.start) / rate).clamp(0.0, clip_duration.max(0.0));
        if keys.last().is_none_or(|k| ct > k.1) {
            keys.push((f, ct));
        }
    }
    keys
}

/// The clip's own movement over the ground: the mover's absolute
/// translation and rotation tracks (`track::MOVER_TRANSLATION`,
/// `track::MOVER_ROTATION`) on the clip's time line, from the first binding
/// that carries them. Values are as stored, so a clip cut from the middle
/// of an animation does not start at the origin; `mover_at` gives the
/// movement since the clip's start.
pub fn clip_mover(d: &ClipDictionary, c: &Clip) -> Vec<ClipTrack> {
    // per section, the first binding that carries mover tracks; sections
    // continue the tracks of the ones before
    let mut out: Vec<ClipTrack> = Vec::new();
    let mut filled: Option<f32> = None;
    for bd in &c.bindings {
        if filled == Some(bd.offset) {
            continue;
        }
        let a = &d.animations[bd.animation];
        let keys = window_keys(a, bd, c.duration);
        let has_abs_rot = a.tracks.iter().any(|t| t.bone == 0 && t.kind == track::MOVER_ROTATION && t.frames.len() >= a.frames);
        let movers: Vec<&Track> = a
            .tracks
            .iter()
            .filter(|t| {
                t.bone == 0
                    && (t.kind == track::MOVER_TRANSLATION
                        || t.kind == track::MOVER_ROTATION
                        || (!has_abs_rot && t.kind == track::MOVER_ROTATION_FROM_INITIAL))
                    && t.frames.len() >= a.frames
            })
            .collect();
        if keys.is_empty() || movers.is_empty() {
            continue;
        }
        filled = Some(bd.offset);
        for tr in movers {
            let i = match out.iter().position(|t| t.kind == tr.kind) {
                Some(i) => i,
                None => {
                    out.push(ClipTrack { bone: 0, kind: tr.kind, times: Vec::new(), values: Vec::new() });
                    out.len() - 1
                }
            };
            let t = &mut out[i];
            for &(f, ct) in &keys {
                if t.times.last().is_none_or(|&l| ct > l) {
                    t.times.push(ct);
                    t.values.push(tr.frames[f]);
                }
            }
        }
    }
    out
}

/// The mover at clip time `t` relative to the clip's start: translation
/// (in the start's own frame) and rotation (x, y, z, w), linear between
/// keys. Identity when the clip has no mover tracks.
pub fn mover_at(mover: &[ClipTrack], t: f32) -> ([f32; 3], [f32; 4]) {
    fn sample(tr: &ClipTrack, t: f32, quat: bool) -> [f32; 4] {
        let n = tr.times.len().min(tr.values.len());
        if n == 0 {
            return [0.0, 0.0, 0.0, 1.0];
        }
        let i = tr.times[..n].partition_point(|&x| x <= t);
        if i == 0 {
            return tr.values[0];
        }
        if i >= n {
            return tr.values[n - 1];
        }
        let (a, mut b) = (tr.values[i - 1], tr.values[i]);
        let k = ((t - tr.times[i - 1]) / (tr.times[i] - tr.times[i - 1]).max(1e-9)).clamp(0.0, 1.0);
        if quat && a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3] < 0.0 {
            b = b.map(|x| -x);
        }
        std::array::from_fn(|c| a[c] + (b[c] - a[c]) * k)
    }
    fn norm(q: [f32; 4]) -> [f32; 4] {
        let l = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        if l > 1e-9 { q.map(|x| x / l) } else { [0.0, 0.0, 0.0, 1.0] }
    }
    fn mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
        [
            a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
            a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
            a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
            a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
        ]
    }
    fn rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
        let r = mul(mul(q, [v[0], v[1], v[2], 0.0]), [-q[0], -q[1], -q[2], q[3]]);
        [r[0], r[1], r[2]]
    }
    let tr = mover.iter().find(|m| m.kind == track::MOVER_TRANSLATION);
    let ro = mover.iter().find(|m| m.kind == track::MOVER_ROTATION).or_else(|| mover.iter().find(|m| m.kind == track::MOVER_ROTATION_FROM_INITIAL));
    let (p0, p1) = tr.map_or(([0.0; 4], [0.0; 4]), |m| (sample(m, 0.0, false), sample(m, t, false)));
    let (q0, q1) = ro.map_or(([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]), |m| (norm(sample(m, 0.0, true)), norm(sample(m, t, true))));
    let inv0 = [-q0[0], -q0[1], -q0[2], q0[3]];
    (rotate(inv0, [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]]), norm(mul(inv0, q1)))
}

/// Every bone track of a clip, mover and float tracks included, for
/// coverage counts: (bone, kind).
pub fn all_tracks(d: &ClipDictionary, c: &Clip) -> Vec<(u32, u32, ValueType)> {
    let mut v: Vec<(u32, u32, ValueType)> = c.bindings.iter().flat_map(|bd| d.animations[bd.animation].tracks.iter().map(|t| (t.bone, t.kind, t.value))).collect();
    v.sort_by_key(|x| (x.0, x.1));
    v.dedup_by_key(|x| (x.0, x.1));
    v
}

/// A clip dictionary in `anim.rpf`: its name and index entry id.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DictEntry {
    pub name: String,
    pub id: String,
}

/// File (in the index folder) caching the clip dictionary names.
pub const DICT_CACHE: &str = "anim.clipdicts.json";

/// Every clip dictionary of `anim.rpf` by name. The first call reads the
/// system page of each resource in the anim.rpf index (about a minute) and
/// caches the list as `<work>/index/anim.clipdicts.json`.
pub fn dictionaries(game_root: &std::path::Path, work: &std::path::Path) -> Result<Vec<DictEntry>> {
    use rayon::prelude::*;
    let cache = work.join("index").join(DICT_CACHE);
    if let Ok(b) = std::fs::read(&cache) {
        if let Ok(v) = serde_json::from_slice::<Vec<DictEntry>>(&b) {
            return Ok(v);
        }
    }
    let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
    let ix = crate::scan::load_index(&ixp).map_err(|e| anyhow!("anim.rpf index ({}): {e}; run `sixng index anim` first", ixp.display()))?;
    let arch = game_root.join("anim.rpf");
    let mut v: Vec<DictEntry> = ix
        .entries
        .par_iter()
        .filter(|e| e.kind == crate::classify::Kind::RageObj && !e.streams.is_empty())
        .filter_map(|e| {
            let r = crate::resource::Resource::load_sys(&arch, e).ok()?;
            Some(DictEntry { name: dictionary_name(&r.sys)?, id: e.id.clone() })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    let _ = crate::atomic::write(&cache, serde_json::to_vec(&v)?);
    Ok(v)
}

/// Load a clip dictionary by entry id (`anim.rpf@1a2b3c`) or by name
/// (exact, case-insensitive; see `dictionaries`). An entry id of another
/// archive also works: map archives keep unnamed clip dictionaries for
/// animated map objects (cables, canopies, flags: 39 in the minigame pack,
/// `pack/shared_minigame000/shared_minigame000.rpf@273af010`).
/// Cache of the clip dictionaries in `levels.rpf`, in `<work>/index`.
pub const LEVEL_DICT_CACHE: &str = "levels.clipdicts.json";

/// The clip dictionaries of `levels.rpf` (170: map object clips and the
/// vehicle dictionaries `va_<model>`). They are entries without a recovered
/// name, so every unnamed object's system page is read once and the names
/// are cached in `<work>/index/levels.clipdicts.json`.
pub fn level_dictionaries(game_root: &std::path::Path, work: &std::path::Path) -> Result<Vec<DictEntry>> {
    use rayon::prelude::*;
    let cache = work.join("index").join(LEVEL_DICT_CACHE);
    if let Ok(b) = std::fs::read(&cache) {
        if let Ok(v) = serde_json::from_slice::<Vec<DictEntry>>(&b) {
            return Ok(v);
        }
    }
    let ixp = crate::scan::index_path(&work.join("index"), "levels.rpf");
    let ix = crate::scan::load_index(&ixp).map_err(|e| anyhow!("levels.rpf index ({}): {e}; run `sixng index levels` first", ixp.display()))?;
    let arch = game_root.join("levels.rpf");
    let mut v: Vec<DictEntry> = ix
        .entries
        .par_iter()
        .filter(|e| e.kind == crate::classify::Kind::RageObj && !e.streams.is_empty() && e.rtype.is_none() && e.name.is_none())
        .filter_map(|e| {
            let r = crate::resource::Resource::load_sys(&arch, e).ok()?;
            Some(DictEntry { name: dictionary_name(&r.sys)?, id: e.id.clone() })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    let _ = crate::atomic::write(&cache, serde_json::to_vec(&v)?);
    Ok(v)
}

/// A convertible's roof animation. The vehicle's model info names it as in
/// GTA V: `animConvRoofDictName` = joaat("va_<model>") and `animConvRoofName`
/// = joaat("roof"). The dictionary is in `levels.rpf`; its one clip moves the
/// bones under `convertible_roof` from roof up (time 0) to roof stowed.
/// `model` may carry a LOD suffix (`_hi`, `_mid`).
pub fn vehicle_roof(game_root: &std::path::Path, work: &std::path::Path, model: &str) -> Result<Option<(DictEntry, ClipDictionary)>> {
    let m = model.to_ascii_lowercase();
    let m = m.strip_suffix("_hi").or_else(|| m.strip_suffix("_mid")).unwrap_or(&m);
    let want = format!("va_{m}");
    let Some(de) = level_dictionaries(game_root, work)?.into_iter().find(|d| d.name.eq_ignore_ascii_case(&want)) else { return Ok(None) };
    let (de, d) = load_dictionary(game_root, work, &de.id)?;
    Ok(d.clip("roof").is_some().then_some((de, d)))
}

/// A vehicle's own clip dictionary `va_<model>` with whatever clips it holds
/// (`roof` on a convertible, `sunroof_r_anim` on one SUV).
pub fn vehicle_clips(game_root: &std::path::Path, work: &std::path::Path, model: &str) -> Result<Option<(DictEntry, ClipDictionary)>> {
    let m = model.to_ascii_lowercase();
    let m = m.strip_suffix("_hi").or_else(|| m.strip_suffix("_mid")).unwrap_or(&m);
    let want = format!("va_{m}");
    let Some(de) = level_dictionaries(game_root, work)?.into_iter().find(|d| d.name.eq_ignore_ascii_case(&want)) else { return Ok(None) };
    load_dictionary(game_root, work, &de.id).map(Some)
}

/// Combine the clips and animations of external `crClipDictionary` resources
/// referenced by a `crMotionDictionary` into one playable `ClipDictionary`.
/// Duplicate clip short names from later sub-dictionaries get the
/// sub-dictionary's distinguishing suffix appended (`<clip>@<suffix>`) so
/// every referenced clip stays selectable while the first keeps its plain name.
pub fn merge_motion_dictionaries(name: String, parts: Vec<ClipDictionary>) -> ClipDictionary {
    let mut animations = Vec::new();
    let mut clips = Vec::new();
    let mut seen_short: std::collections::HashSet<String> = Default::default();
    let prefix = format!("{}@", name.to_ascii_lowercase());
    for part in parts {
        let base = animations.len();
        let suffix = part
            .name
            .to_ascii_lowercase()
            .strip_prefix(&prefix)
            .map(str::to_string)
            .unwrap_or_else(|| part.name.rsplit('@').next().unwrap_or(&part.name).to_ascii_lowercase());
        animations.extend(part.animations);
        for mut c in part.clips {
            if c.bindings.is_empty() {
                continue;
            }
            for bd in &mut c.bindings {
                bd.animation += base;
            }
            let short = c.short_name().to_ascii_lowercase();
            if !seen_short.insert(short.clone()) && !suffix.is_empty() {
                c.name = format!("pack:/{short}@{suffix}.clip");
            }
            clips.push(c);
        }
    }
    clips.sort_by(|a, b| a.name.cmp(&b.name));
    ClipDictionary { name, clips, animations }
}

pub fn load_dictionary(game_root: &std::path::Path, work: &std::path::Path, q: &str) -> Result<(DictEntry, ClipDictionary)> {
    if let Some((arch, _)) = q.split_once(".rpf@").filter(|(a, _)| *a != "anim") {
        let arch = format!("{arch}.rpf");
        let ixp = crate::scan::index_path(&work.join("index"), &arch);
        let ix = crate::scan::load_index(&ixp).map_err(|e| anyhow!("{arch} index ({}): {e}; index it first", ixp.display()))?;
        let e = ix.entries.iter().find(|e| e.id == q).ok_or_else(|| anyhow!("{q} is not in the {arch} index"))?;
        let d = ClipDictionary::parse(&dictionary_bytes(&game_root.join(&arch), e)?)?;
        return Ok((DictEntry { name: d.name.clone(), id: q.to_string() }, d));
    }
    let ixp = crate::scan::index_path(&work.join("index"), "anim.rpf");
    let ix = crate::scan::load_index(&ixp).map_err(|e| anyhow!("anim.rpf index ({}): {e}; run `sixng index anim` first", ixp.display()))?;
    let anim_arc = game_root.join("anim.rpf");
    let candidates: Vec<String> = if q.starts_with("anim.rpf@") {
        vec![q.to_string()]
    } else {
        let all = dictionaries(game_root, work)?;
        let ids: Vec<String> = all.iter().filter(|d| d.name.eq_ignore_ascii_case(q)).map(|d| d.id.clone()).collect();
        if ids.is_empty() {
            bail!("no clip dictionary named {q:?} (`sixng clips --name <regex>` lists them)");
        }
        ids
    };
    let mut motion_fallback: Option<(String, Vec<u8>)> = None;
    let mut matcher_name: Option<String> = None;
    for id in &candidates {
        let Some(e) = ix.entries.iter().find(|e| e.id == *id) else { continue };
        let b = dictionary_bytes(&anim_arc, e)?;
        if is_clip_dictionary(&b) {
            let d = ClipDictionary::parse(&b)?;
            return Ok((DictEntry { name: d.name.clone(), id: id.clone() }, d));
        }
        if is_motion_dictionary(&b) && motion_fallback.is_none() {
            motion_fallback = Some((id.clone(), b));
        } else if is_motion_matcher_dictionary(&b) && matcher_name.is_none() {
            matcher_name = str_field(&b, 0x38);
        }
    }
    if let Some((id, b)) = motion_fallback {
        let name = str_field(&b, 0x38).unwrap_or_else(|| q.to_string());
        let refs = motion_dictionary_refs(&b);
        let all = dictionaries(game_root, work)?;
        let mut by_hash: std::collections::HashMap<u32, Vec<&DictEntry>> = Default::default();
        for de in &all {
            by_hash.entry(crate::meta7a::joaat(&de.name)).or_default().push(de);
        }
        let mut parts = Vec::new();
        for h in &refs {
            let Some(list) = by_hash.get(h) else { continue };
            for de in list {
                let Some(e) = ix.entries.iter().find(|e| e.id == de.id) else { continue };
                let Ok(rb) = dictionary_bytes(&anim_arc, e) else { continue };
                if is_clip_dictionary(&rb) {
                    if let Ok(d) = ClipDictionary::parse(&rb) {
                        if !d.animations.is_empty() {
                            parts.push(d);
                            break;
                        }
                    }
                }
            }
        }
        if !parts.is_empty() {
            let merged = merge_motion_dictionaries(name.clone(), parts);
            return Ok((DictEntry { name, id }, merged));
        }
        bail!("{name} is a motion dictionary (.motion) referencing {} clip dictionary/dictionaries, none of which decoded", refs.len());
    }
    if let Some(name) = matcher_name {
        bail!("{name} is a motion-matcher config (.motionmatcher), not a clip dictionary; pick a species clip dictionary instead");
    }
    bail!("{q} is not a clip dictionary in anim.rpf")
}

/// The bytes a clip dictionary's system pointers address. Large
/// dictionaries continue past the first system page in the next stream (the
/// index counts it as a graphics page; their blocks point there, at
/// 0x5000_0000 + the system page size), so all streams are joined.
pub fn dictionary_bytes(archive: &std::path::Path, e: &crate::scan::Entry) -> Result<Vec<u8>> {
    let r = crate::resource::Resource::load(archive, e)?;
    let mut b = r.sys;
    b.extend_from_slice(&r.gfx);
    Ok(b)
}

/// Is this clip dictionary for animals? Their names have a `creatures` part
/// (`gameplay@creatures@land@…`, `gameplay_creatures@air@…`,
/// `ambient@ai_react@breakouts@creatures@…`, `face@face_creatures@…`).
pub fn is_creature_dictionary(name: &str) -> bool {
    name.split(['@', '_']).any(|p| p.eq_ignore_ascii_case("creatures"))
}

/// The words an animal model's species may go by in clip dictionary names.
/// `crm_cat_feral_m_00` gives `feral_cat`, `cat_feral` and `cat`; some
/// dictionaries use two words (`bengal_tiger`). `model` may be a path, carry
/// `#` options, or be a viewer source line (`packs.rpf@45904010
/// crm_deer_whitetailed_m_00 (+6 parts)`): the first word whose last part is
/// a model name is used.
pub fn species_words(model: &str) -> Vec<String> {
    for word in model.split_whitespace() {
        let root = word.rsplit([':', '#', '/', '\\']).find(|s| !s.is_empty()).unwrap_or("").to_ascii_lowercase();
        let t: Vec<&str> = root.split('_').collect();
        match t.as_slice() {
            [_, a, b, ..] => return vec![format!("{b}_{a}"), format!("{a}_{b}"), a.to_string()],
            [_, a] => return vec![a.to_string()],
            _ => {}
        }
    }
    Vec::new()
}

/// Which clip dictionaries fit a model.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClipFit {
    /// Every dictionary.
    Any,
    /// A character: every dictionary that is not for animals.
    Person,
    /// An animal, by its model name: the animal dictionaries with its
    /// species word as a part of the name (the first of `species_words`
    /// that has any), else every animal dictionary.
    Animal(String),
}

/// The dictionaries of `all` that fit, in the order of `all`.
pub fn fitting_dictionaries<'a>(all: &'a [DictEntry], fit: &ClipFit) -> Vec<&'a DictEntry> {
    match fit {
        ClipFit::Any => all.iter().collect(),
        ClipFit::Person => all.iter().filter(|d| !is_creature_dictionary(&d.name)).collect(),
        ClipFit::Animal(model) => {
            let creatures: Vec<&DictEntry> = all.iter().filter(|d| is_creature_dictionary(&d.name)).collect();
            let species = species_words(model).iter().map(|w| creatures.iter().copied().filter(|d| d.name.split('@').any(|p| p.eq_ignore_ascii_case(w))).collect::<Vec<_>>()).find(|v| !v.is_empty());
            species.unwrap_or(creatures)
        }
    }
}

/// Does `name` match a filter typed by a person: every word of `query`
/// (split at white space) is in it, ignoring case. An empty query matches
/// everything.
pub fn name_matches(name: &str, query: &str) -> bool {
    let name = name.to_ascii_lowercase();
    query.split_whitespace().all(|w| name.contains(&w.to_ascii_lowercase()))
}

/// A clip of a dictionary as a picker lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipInfo {
    /// `short_name` (`move`, `idle_a`).
    pub name: String,
    pub duration: f32,
    /// It binds decoded animation data, so it can be played.
    pub playable: bool,
}

/// The named clips of a dictionary, sorted by name (clips of types other
/// than animations have no name and are left out).
pub fn clip_list(d: &ClipDictionary) -> Vec<ClipInfo> {
    let mut v: Vec<ClipInfo> = d.clips.iter().filter(|c| !c.short_name().is_empty()).map(|c| ClipInfo { name: c.short_name().to_string(), duration: c.duration, playable: c.kind == 1 && !c.bindings.is_empty() }).collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v.dedup_by(|a, b| a.name == b.name);
    v
}

/// The clip a dictionary alone plays: its `move` or `idle` clip, else the
/// first one with decoded animation data.
pub fn default_clip(d: &ClipDictionary) -> Option<&Clip> {
    let bound: Vec<&Clip> = d.clips.iter().filter(|c| c.kind == 1 && !c.bindings.is_empty()).collect();
    ["move", "idle"].iter().find_map(|n| bound.iter().find(|c| c.short_name() == *n).copied()).or(bound.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[&str]) -> Vec<DictEntry> {
        names.iter().enumerate().map(|(k, n)| DictEntry { name: n.to_string(), id: format!("anim.rpf@{k:x}") }).collect()
    }

    #[test]
    fn dictionaries_fit_people_and_animals() {
        let all = entries(&[
            "ambient@ai_react@breakouts@creatures@air@bird@bat@standard@quick",
            "face@face_creatures@cat",
            "gameplay@creatures@land@mammal@cat@normal@walk@slow",
            "gameplay@creatures@land@mammal@deer@normal@walk@slow",
            "gameplay@creatures@land@mammal@feral_cat@normal@idle",
            "gameplay@locomotion@female_character@kat@normal@standing@walk@stance_neutral",
            "gameplay_creatures@water@fish",
            "gameplay@vehicles@car@std@ds",
        ]);
        fn names(v: Vec<&DictEntry>) -> Vec<&str> {
            v.into_iter().map(|d| d.name.as_str()).collect()
        }
        assert_eq!(fitting_dictionaries(&all, &ClipFit::Any).len(), all.len());
        assert_eq!(names(fitting_dictionaries(&all, &ClipFit::Person)), vec!["gameplay@locomotion@female_character@kat@normal@standing@walk@stance_neutral", "gameplay@vehicles@car@std@ds"]);
        // the two-word species name wins over the one word
        assert_eq!(names(fitting_dictionaries(&all, &ClipFit::Animal("crm_cat_feral_m_00".into()))), vec!["gameplay@creatures@land@mammal@feral_cat@normal@idle"]);
        assert_eq!(names(fitting_dictionaries(&all, &ClipFit::Animal("levels.rpf@12#outfit:crb_deer_whitetailed_m_00".into()))), vec!["gameplay@creatures@land@mammal@deer@normal@walk@slow"]);
        assert_eq!(names(fitting_dictionaries(&all, &ClipFit::Animal("crb_bat_m_00".into()))), vec!["ambient@ai_react@breakouts@creatures@air@bird@bat@standard@quick"]);
        // an unknown species: every animal dictionary
        assert_eq!(fitting_dictionaries(&all, &ClipFit::Animal("crm_unicorn_m_00".into())).len(), 6);
        assert!(is_creature_dictionary("Gameplay_Creatures@land"));
        assert!(!is_creature_dictionary("gameplay@creaturesque"));
    }

    #[test]
    fn species_words_from_model_names() {
        assert_eq!(species_words("crm_cat_feral_m_00"), vec!["feral_cat", "cat_feral", "cat"]);
        assert_eq!(species_words("x/y:CRB_Dog"), vec!["dog"]);
        assert!(species_words("plain").is_empty());
        // the viewer's source line: the entry id first, then the model name
        assert_eq!(species_words("packs.rpf@45904010 crm_deer_whitetailed_m_00 (+6 parts)"), vec!["whitetailed_deer", "deer_whitetailed", "deer"]);
    }

    #[test]
    fn filter_words_all_match() {
        let n = "gameplay@locomotion@male_character@raul@normal@standing@walk@stance_neutral";
        assert!(name_matches(n, ""));
        assert!(name_matches(n, "  walk RAUL "));
        assert!(name_matches(n, "character@raul"));
        assert!(!name_matches(n, "walk run"));
    }

    #[test]
    fn clips_listed_and_default_picked() {
        let bd = || vec![Binding { animation: 0, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }];
        let clip = |name: &str, kind: u32, bindings: Vec<Binding>| Clip { hash: 0, kind, name: name.into(), duration: 1.5, bindings, pending: Vec::new(), sections: 1 };
        let mut d = ClipDictionary { name: "d".into(), clips: vec![clip("pack:/walk.clip", 1, bd()), clip("", 2, Vec::new()), clip("pack:/idle.clip", 1, bd()), clip("pack:/exit.clip", 1, Vec::new())], animations: Vec::new() };
        let l = clip_list(&d);
        assert_eq!(l.iter().map(|c| (c.name.as_str(), c.playable)).collect::<Vec<_>>(), vec![("exit", false), ("idle", true), ("walk", true)]);
        assert_eq!(l[0].duration, 1.5);
        assert_eq!(default_clip(&d).map(|c| c.short_name()), Some("idle"));
        d.clips[2].bindings.clear();
        assert_eq!(default_clip(&d).map(|c| c.short_name()), Some("walk"));
        d.clips[0].bindings.clear();
        assert!(default_clip(&d).is_none());
    }

    #[test]
    fn mover_is_measured_from_the_clip_start() {
        // a clip cut from the middle of an animation: it starts 2 m out, already turned a quarter left
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let m = vec![
            ClipTrack { bone: 0, kind: track::MOVER_TRANSLATION, times: vec![0.0, 1.0, 2.0], values: vec![[-2.0, 0.0, 0.0, 0.0], [-3.0, 0.0, 0.0, 0.0], [-4.0, 0.0, 0.0, 0.0]] },
            ClipTrack { bone: 0, kind: track::MOVER_ROTATION, times: vec![0.0, 2.0], values: vec![[0.0, 0.0, h, h], [0.0, 0.0, h, h]] },
        ];
        // moving along -X while facing -X is moving forward (+Y) in the start's own frame
        let (p, q) = mover_at(&m, 1.5);
        assert!((p[0]).abs() < 1e-5 && (p[1] - 1.5).abs() < 1e-5 && p[2].abs() < 1e-5, "{p:?}");
        assert!(q[2].abs() < 1e-5 && (q[3] - 1.0).abs() < 1e-5, "{q:?}");
        assert_eq!(mover_at(&[], 1.0), ([0.0; 3], [0.0, 0.0, 0.0, 1.0]));
        // fallback to moverrotationfrominitialorientation when moverabsoluterotation is absent
        let rel = vec![ClipTrack { bone: 0, kind: track::MOVER_ROTATION_FROM_INITIAL, times: vec![0.0, 1.0], values: vec![[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, h, h]] }];
        let (p2, q2) = mover_at(&rel, 1.0);
        assert_eq!(p2, [0.0; 3]);
        assert!((q2[2] - h).abs() < 1e-5 && (q2[3] - h).abs() < 1e-5, "{q2:?}");
    }

    /// An animation of `frames` frames over `duration` s with one rotation
    /// track on bone 7 (x = the frame's time + `base`) and a mover track.
    fn ramp(hash: u32, frames: usize, duration: f32, base: f32) -> Animation {
        let dt = duration / (frames - 1) as f32;
        let rot = Track { bone: 7, kind: track::ROTATION, value: ValueType::Quaternion, frames: (0..frames).map(|f| [base + f as f32 * dt, 0.0, 0.0, 1.0]).collect() };
        let mv = Track { bone: 0, kind: track::MOVER_TRANSLATION, value: ValueType::Vector3, frames: (0..frames).map(|f| [base + f as f32 * dt, 0.0, 0.0, 0.0]).collect() };
        Animation { hash, name: format!("a{hash}"), frames, duration, tracks: vec![rot, mv] }
    }

    #[test]
    fn sections_join_into_one_time_line() {
        // a two-section clip: 1 s of animation 10 (from 2 s in), then 1 s of
        // animation 11 (from its start); both streamed elsewhere
        let pending = vec![Pending { animation: 10, start: 2.0, end: 3.0, rate: 1.0, offset: 0.0 }, Pending { animation: 11, start: 0.0, end: 1.0, rate: 1.0, offset: 1.0 }];
        let c = Clip { hash: 1, kind: 1, name: "pack:/lucia.clip".into(), duration: 2.0, bindings: Vec::new(), pending, sections: 2 };
        let mut d = ClipDictionary { name: "cin@s".into(), clips: vec![c], animations: Vec::new() };
        assert!(clip_tracks(&d, &d.clips[0]).is_empty());
        let s1 = ClipDictionary { name: "cin@s-1".into(), clips: Vec::new(), animations: vec![ramp(10, 31, 3.0, 0.0)] };
        // animation 11 carries on where animation 10's window ended
        let s2 = ClipDictionary { name: "cin@s-2".into(), clips: Vec::new(), animations: vec![ramp(11, 11, 1.0, 3.0), ramp(12, 2, 1.0, 9.0)] };
        assert_eq!(d.join(vec![s1, s2]), 2);
        let c = &d.clips[0];
        assert!(c.pending.is_empty());
        assert_eq!(c.bindings.iter().map(|b| (b.offset, d.animations[b.animation].hash)).collect::<Vec<_>>(), vec![(0.0, 10), (1.0, 11)]);
        let tr = clip_tracks(&d, c);
        assert_eq!(tr.len(), 1);
        let t = &tr[0];
        // 11 keys of section 1 (2.0..3.0), then 10 more of section 2 (its first key is the shared boundary)
        assert_eq!(t.times.len(), 21);
        assert!((t.times[0]).abs() < 1e-5 && (t.times[20] - 2.0).abs() < 1e-5);
        assert!(t.times.windows(2).all(|w| w[1] > w[0]));
        // values run on without a jump: x = clip time + 2
        assert!(t.times.iter().zip(&t.values).all(|(ct, v)| (v[0] - (ct + 2.0)).abs() < 1e-4), "{:?}", t.values);
        let mv = clip_mover(&d, c);
        assert_eq!(mv.len(), 1);
        assert_eq!(mv[0].times.len(), 21);
        assert!((mv[0].values[20][0] - 4.0).abs() < 1e-4);
        // a window whose animation no section holds stays pending
        let mut d2 = ClipDictionary { name: "cin@t".into(), clips: vec![Clip { hash: 2, kind: 1, name: "x".into(), duration: 1.0, bindings: Vec::new(), pending: vec![Pending { animation: 99, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }], sections: 1 }], animations: Vec::new() };
        assert_eq!(d2.join(Vec::new()), 0);
        assert_eq!(d2.clips[0].pending.len(), 1);
        // two section dictionaries with the same key: the first one wins
        let first = ClipDictionary { name: "cin@t-1".into(), clips: Vec::new(), animations: vec![ramp(99, 11, 1.0, 0.0)] };
        let second = ClipDictionary { name: "cin@tfixme-1".into(), clips: Vec::new(), animations: vec![ramp(99, 11, 1.0, 5.0)] };
        assert_eq!(d2.join(vec![first, second]), 1);
        let b = &d2.clips[0].bindings[0];
        assert_eq!(d2.animations[b.animation].tracks[0].frames[0][0], 0.0);
    }

    #[test]
    fn facial_controls_preserve_second_channel() {
        let jaw = crate::meta7a::joaat("face_jaw");
        let lip = crate::meta7a::joaat("face_l_lowerlip_depressor");
        let a = Animation {
            hash: 1,
            name: "face".into(),
            frames: 3,
            duration: 1.0,
            tracks: vec![
                Track {
                    bone: jaw,
                    kind: crate::facecontrols::FACIAL_TRANSLATION,
                    value: ValueType::Vector2,
                    frames: vec![[0.0, 0.0, 0.0, 0.0], [0.2, -0.5, 0.0, 0.0], [-0.1, -0.8, 0.0, 0.0]],
                },
                Track {
                    bone: lip,
                    kind: crate::facecontrols::FACIAL_TRANSLATION,
                    value: ValueType::Float,
                    frames: vec![[0.0, 9.0, 0.0, 0.0], [0.4, 9.0, 0.0, 0.0], [0.8, 9.0, 0.0, 0.0]],
                },
            ],
        };
        let c = Clip {
            hash: 1,
            kind: 1,
            name: "pack:/face.clip".into(),
            duration: 1.0,
            bindings: vec![Binding { animation: 0, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }],
            pending: Vec::new(),
            sections: 1,
        };
        let d = ClipDictionary { name: "test".into(), clips: vec![c], animations: vec![a] };
        // facial controls do not leak into bone tracks
        assert!(clip_tracks(&d, &d.clips[0]).is_empty());
        let fc = clip_facial_controls(&d, &d.clips[0]);
        assert_eq!(fc.len(), 2);
        let jt = fc.iter().find(|t| t.bone == jaw).unwrap();
        assert_eq!(jt.values[1], [0.2, -0.5, 0.0, 0.0]);
        assert_eq!(jt.values[2], [-0.1, -0.8, 0.0, 0.0]);
        // 1-D float control zeros channel 1 even if slot 1 had stray data
        let lt = fc.iter().find(|t| t.bone == lip).unwrap();
        assert_eq!(lt.values[2], [0.8, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn track_hashes() {
        for &(hash, name) in track::KNOWN {
            assert_eq!(crate::meta7a::joaat(name), hash, "track hash mismatch for {name}");
            assert_eq!(track::name(hash), Some(name));
        }
        assert_eq!(track::scale(), track::SCALE);
        assert_eq!(track::name(0xdead_beef), None);
        assert_eq!(crate::meta7a::joaat("skel_root"), 0x6686685c);
    }

    #[test]
    fn bits_lsb_first() {
        let b = [0b1010_1100u8, 0b0000_0011];
        assert_eq!(bits(&b, 0, 4), 0b1100);
        assert_eq!(bits(&b, 4, 6), 0b11_1010);
        assert_eq!(bits(&b, 0, 0), 0);
    }

    /// A class 10 curve built by hand: anchors 10 then the integral of
    /// the second differences [1, 1, -1, …] over 9 frames.
    #[test]
    fn class10_curve() {
        // 9 frames, 1 superblock, 1 group of 8 deltas, width 2 bits.
        let frames = 9;
        let deltas = [1i32, 1, -1, 0, 0, 0, 0, 0];
        let zz = |d: i32| ((d << 1) ^ (d >> 31)) as u32;
        // prefix: offsets (b4 = 0), anchor (b5 = 5 bits: 10), unary width 2 = "001"
        let mut pref = 0u32;
        pref |= 10; // 5 bits
        pref |= 0b100 << 5; // two zeros then a one, LSB first
        // lanes: one dword per lane (b6 = 1), lane l holds delta l in 2 bits
        let mut raw = vec![0u8; 16];
        let dw = 4 + 1 + 8; // header + 1 prefix dword + 8 lane dwords
        raw[0..4].copy_from_slice(&(dw as u32).to_le_bytes());
        raw[4] = 0;
        raw[5] = 5;
        raw[6] = 1;
        raw[8..12].copy_from_slice(&0.5f32.to_le_bytes());
        raw[12..16].copy_from_slice(&1.0f32.to_le_bytes());
        raw.extend_from_slice(&pref.to_le_bytes());
        for d in deltas {
            raw.extend_from_slice(&zz(d).to_le_bytes());
        }
        let v = class10(frames, &raw).unwrap();
        // ints: 10, 11, 13, 14, 15, 16, 17, 18, 19
        let ints = [10, 11, 13, 14, 15, 16, 17, 18, 19];
        for (a, b) in v.iter().zip(ints) {
            assert!((a - (1.0 + 0.5 * b as f32)).abs() < 1e-6, "{v:?}");
        }
    }

    fn synth_dict(dict_name: &str, entry_str_off: usize, entry_str: &str, refs: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 0x300];
        let set_ptr = |b: &mut [u8], o: usize, target: usize| {
            let v = (5u64 << 28) | (target as u64);
            b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        };
        let put_str = |b: &mut [u8], o: usize, s: &str| {
            b[o..o + s.len()].copy_from_slice(s.as_bytes());
            b[o + s.len()] = 0;
        };
        set_ptr(&mut b, 0x08, 0x90);
        set_ptr(&mut b, 0x38, 0x100);
        put_str(&mut b, 0x100, dict_name);
        // 1-bucket atMap at 0x160 -> node at 0x170 -> value at 0x1a0
        set_ptr(&mut b, 0x48, 0x160);
        b[0x50..0x52].copy_from_slice(&1u16.to_le_bytes());
        set_ptr(&mut b, 0x160, 0x170);
        b[0x170..0x174].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        set_ptr(&mut b, 0x178, 0x1a0);
        set_ptr(&mut b, 0x1a0 + entry_str_off, 0x220);
        put_str(&mut b, 0x220, entry_str);
        if !refs.is_empty() {
            set_ptr(&mut b, 0x70, 0x260);
            b[0x78..0x7a].copy_from_slice(&(refs.len() as u16).to_le_bytes());
            for (i, &h) in refs.iter().enumerate() {
                let p = 0x260 + 16 * i;
                b[p + 8..p + 12].copy_from_slice(&h.to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn distinguishes_motion_and_motionmatcher_from_clip_dicts() {
        let clip_b = synth_dict("gameplay@cat@walk@slow", 0x28, "pack:/move.clip", &[]);
        assert!(is_clip_dictionary(&clip_b));
        assert!(!is_motion_dictionary(&clip_b));
        assert!(!is_motion_matcher_dictionary(&clip_b));

        let mot_b = synth_dict("gameplay@cat@walk", 0x30, "pack:/walk.motion", &[0xfd82_14a1, 0xac88_e1aa, 0xfd82_14a1]);
        assert!(!is_clip_dictionary(&mot_b));
        assert!(is_motion_dictionary(&mot_b));
        assert!(!is_motion_matcher_dictionary(&mot_b));
        assert_eq!(motion_dictionary_refs(&mot_b), vec![0xfd82_14a1, 0xac88_e1aa]);

        let mm_b = synth_dict("gameplay_creatures@air@bird@chicken", 0x38, "pack:/chicken.motionmatcher", &[]);
        assert!(!is_clip_dictionary(&mm_b));
        assert!(!is_motion_dictionary(&mm_b));
        assert!(is_motion_matcher_dictionary(&mm_b));
    }

    #[test]
    fn merge_motion_dictionaries_rebases_animations_and_disambiguates_clips() {
        let mk_anim = |h: u32| Animation { hash: h, name: format!("{h}.anim"), frames: 2, duration: 1.0, tracks: Vec::new() };
        let mk_clip = |n: &str, ai: usize| Clip {
            hash: 1,
            kind: 1,
            name: format!("pack:/{n}.clip"),
            duration: 1.0,
            bindings: vec![Binding { animation: ai, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }],
            pending: Vec::new(),
            sections: 1,
        };
        let slow = ClipDictionary { name: "gameplay@cat@walk@slow".into(), clips: vec![mk_clip("move", 0)], animations: vec![mk_anim(10)] };
        let fast = ClipDictionary { name: "gameplay@cat@walk@fast".into(), clips: vec![mk_clip("move", 0), mk_clip("sprint", 1)], animations: vec![mk_anim(20), mk_anim(21)] };
        let merged = merge_motion_dictionaries("gameplay@cat@walk".into(), vec![slow, fast]);
        assert_eq!(merged.animations.len(), 3);
        let names: Vec<&str> = merged.clips.iter().map(|c| c.short_name()).collect();
        assert_eq!(names, vec!["move", "move@fast", "sprint"]);
        assert_eq!(merged.clip("move").unwrap().bindings[0].animation, 0);
        assert_eq!(merged.clip("move@fast").unwrap().bindings[0].animation, 1);
        assert_eq!(merged.clip("sprint").unwrap().bindings[0].animation, 2);
    }
}
