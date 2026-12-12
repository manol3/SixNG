//! Characters as one rigged model: the parts of an outfit (head, hair, top,
//! bottom, shoes …) on one shared skeleton, in one GLB, optionally with an
//! animation clip.
//!
//! Part selection (moved from the GUI's `assemble`): named characters
//! (`cs_ali`, `u_m_m_farm_monster_man`, `player_story000_01`) are sets of
//! clothing and body drawables `<prefix>_<item>_<fit>_…` with fit tags like
//! `mr1` / `fr1`; the default look is one part per outfit slot.
//!
//! Assembly: every part is skinned to the shared ped skeleton followed by its
//! own helper bones (`export::build_drawable`). The parts' joint lists are
//! merged by name into one skeleton (a helper bone that two parts define
//! differently is kept twice, the second renamed `<name>.<part>`), and each
//! part's vertex joints are remapped to it. Clip tracks drive the joint whose
//! joaat(lowercase name) is the track's bone id.
use crate::export::{ExportOptions, ExportedItem};
use crate::game::ArchiveInfo;
use crate::gltf::{AnimChannel, AnimPath, Joint, NodeGroup, TriPrim};
use crate::scan::{ArchiveIndex, Entry};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Animal roots: `cr` + class letter (m mammal, b bird, f fish, r reptile,
/// a amphibian, c crustacean, i insect).
pub fn is_animal(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 4 && name.starts_with("cr") && b[2].is_ascii_lowercase() && b[3] == b'_'
}

/// Fit tag (`mr1`, `fr1`, `mk1`, `fb1` …): sex + body type + number.
pub fn is_fit(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 3 && (b[0] == b'm' || b[0] == b'f') && b[1].is_ascii_lowercase() && b[2].is_ascii_digit()
}

/// Character prefix of a ped part: the tokens before `<item>_<fit>`, when
/// there are at least two (`cs_ali_head_fr1_…` → `cs_ali`). Generic items
/// (`tshirtcrewneck_mr1_…`) and the watch set `s01_` have none.
pub fn outfit_prefix(name: &str) -> Option<String> {
    let t: Vec<&str> = name.split('_').collect();
    if t[0] == "char" || t[0] == "fchar" || t[0] == "s01" || is_animal(name) {
        return None;
    }
    let i = t.iter().position(|x| is_fit(x))?;
    if i < 3 {
        return None;
    }
    Some(t[..i - 1].join("_"))
}

/// Ped item that is a whole body on its own (`legacypedworld_mr1_023_fullbody…`).
pub fn is_whole_ped(name: &str) -> bool {
    name.starts_with("legacypedworld_") && name.contains("_fullbody")
}

/// Ped part (has a fit tag), shown under People.
pub fn is_ped_part(name: &str) -> bool {
    name.split('_').any(is_fit) || name.starts_with("char_") || name.starts_with("fchar_")
}

/// One choosable part of an animal or a character, for the viewer's Parts
/// panel. Parts in the same `group` replace each other (one per group, or none).
#[derive(Clone, Debug)]
pub struct PartOpt {
    pub off: u64,
    pub id: String,
    pub name: String,
    pub group: String,
    pub label: String,
    pub default: bool,
}

/// One entry per name: the largest copy (a part is stored once per LOD
/// under the same name, and not always LOD0 first: `sc_boss_demon`'s lower
/// body has LOD1 first, without a skeleton), the first in the archive on a tie.
pub fn dedupe<'a>(it: impl Iterator<Item = (String, &'a Entry)>) -> BTreeMap<String, &'a Entry> {
    let mut by_name: BTreeMap<String, &Entry> = BTreeMap::new();
    for (n, e) in it {
        by_name.entry(n).and_modify(|x| if (e.usize, std::cmp::Reverse(e.off)) > (x.usize, std::cmp::Reverse(x.off)) { *x = e }).or_insert(e);
    }
    by_name
}

/// Like [`dedupe`], but whenever a drawable name has multiple archive copies
/// (split-LOD clothing/accessories where packed LOD1+LOD2 can exceed LOD0's
/// `usize`), ranks their actual per-LOD geometry via [`rank_entries_lods`] and
/// picks the true LOD 0 entry. Single-copy names incur zero archive I/O.
pub fn dedupe_lod0<'a>(a: &ArchiveInfo, it: impl Iterator<Item = (String, &'a Entry)>) -> BTreeMap<String, &'a Entry> {
    let mut groups: BTreeMap<String, Vec<&'a Entry>> = BTreeMap::new();
    for (n, e) in it {
        groups.entry(n).or_default().push(e);
    }
    let mut by_name: BTreeMap<String, &'a Entry> = BTreeMap::new();
    for (n, copies) in groups {
        let best = if copies.len() == 1 {
            copies[0]
        } else {
            rank_entries_lods(a, &copies)
                .first()
                .map(|&(e, _)| e)
                .unwrap_or_else(|| {
                    copies
                        .into_iter()
                        .max_by_key(|e| (e.usize, std::cmp::Reverse(e.off)))
                        .unwrap()
                })
        };
        by_name.insert(n, best);
    }
    by_name
}

/// Outfit slot of a ped item word (`tshirtcrewneck` → top); None = left out
/// (hats, bags, watches, jewellery other than piercings, masks …).
fn slot(item: &str) -> Option<&'static str> {
    const SLOTS: &[(&str, &str)] = &[
        ("hair", "hair"),
        ("beard", "beard"),
        ("brows", "brows"),
        ("lashes", "lashes"),
        ("eyes", "eyes"),
        ("teeth", "teeth"),
        ("bodyupper", "body_upper"),
        ("bodylower", "body_lower"),
        ("fullbody", "full"),
        ("dress", "full"),
        ("jumpsuit", "full"),
        ("overalls", "full"),
        ("jacket", "outer"),
        ("coat", "outer"),
        ("blazer", "outer"),
        ("cardigan", "outer"),
        ("tshirt", "top"),
        ("shirt", "top"),
        ("sweatshirt", "top"),
        ("hoodie", "top"),
        ("tanktop", "top"),
        ("blouse", "top"),
        ("bra", "top"),
        ("pants", "bottom"),
        ("shorts", "bottom"),
        ("skirt", "bottom"),
        ("undies", "bottom"),
        ("leggings", "bottom"),
        ("boots", "feet"),
        ("shoes", "feet"),
        ("sneakers", "feet"),
        ("sandals", "feet"),
        ("heels", "feet"),
        ("piercing", "piercing"),
    ];
    if item == "head" {
        return Some("head");
    }
    // longest matching word first (sweatshirt before shirt)
    SLOTS.iter().filter(|(w, _)| item.starts_with(w)).max_by_key(|(w, _)| w.len()).map(|(_, s)| *s)
}

/// Slot or accessory group of an item word, else the word itself.
pub fn slot_word(item: &str) -> String {
    slot(item).map(|s| s.replace('_', " ")).or_else(|| accessory_group(item).map(str::to_string)).unwrap_or_else(|| item.to_string())
}

/// Group of an accessory item word (`hatflatcap` → hat); None = its own word.
fn accessory_group(item: &str) -> Option<&'static str> {
    const G: &[(&str, &str)] = &[
        ("hat", "hat"),
        ("cap", "hat"),
        ("helmet", "hat"),
        ("beanie", "hat"),
        ("sunglasses", "glasses"),
        ("glasses", "glasses"),
        ("backpack", "bag"),
        ("bag", "bag"),
        ("watch", "watch"),
        ("necklace", "neck"),
        ("chain", "neck"),
        ("earring", "ears"),
        ("glove", "gloves"),
        ("mask", "mask"),
    ];
    G.iter().filter(|(w, _)| item.starts_with(w)).max_by_key(|(w, _)| w.len()).map(|(_, g)| *g)
}

/// Every part of a character prefix, grouped by outfit slot (or by item word
/// for hats, bags, watches …). The default look is one part per slot (the
/// first in name order) plus the eyes that go with the head; a one-piece
/// outfit replaces top and bottom (a character with no slot parts shows the
/// first part of each group). Accessories, `_alt_` pieces, holsters and lash
/// cards are offered but off by default; clipping-cut (`_cull`) and
/// first-person copies are left out.
pub fn outfit_options(ix: &ArchiveIndex, prefix: &str) -> Vec<PartOpt> {
    let p = format!("{}_", prefix.to_ascii_lowercase());
    let by_name = dedupe(ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| {
        let n = e.name.as_ref()?.to_ascii_lowercase();
        (n.starts_with(&p) && outfit_prefix(&n).as_deref() == Some(prefix)).then_some((n, e))
    }));
    options_from(&p, by_name.iter().map(|(n, e)| (n.as_str(), e.off, e.id.as_str())))
}

/// `outfit_options` over (lower-case name, offset, id) in name order;
/// `p` is the prefix with its trailing underscore.
fn options_from<'a>(p: &str, parts: impl Iterator<Item = (&'a str, u64, &'a str)>) -> Vec<PartOpt> {
    let mut opts = Vec::new();
    let mut chosen: BTreeMap<String, u64> = BTreeMap::new();
    for (n, off, id) in parts {
        if ["_cull", "_fp", "eyecap", "tattooprojection"].iter().any(|x| n.contains(x)) {
            continue;
        }
        let rest = &n[p.len()..];
        let item = rest.split('_').next().unwrap_or("");
        let optional = n.contains("_alt_") || n.contains("holster") || n.contains("_eyelashes");
        let group = match slot(item) {
            Some("head") if n.contains("_eyes") => "head eyes".to_string(),
            // lashes stored as a head part (`…_head_…_eyelashes_full`): their
            // own group, or they would stand in for the head itself; off by
            // default (alpha cards, drawn as solid white slabs here)
            Some("head") if n.contains("_eyelashes") => "head lashes".to_string(),
            // heads with an accessory baked in (`cs_raul_head_…_earring_full`)
            // are their own group, so the plain head stays the default head
            Some("head") if n.contains("_earring") => "head earring".to_string(),
            Some(s) => s.replace('_', " "),
            None => accessory_group(item).unwrap_or(item).to_string(),
        };
        if !optional && slot(item).is_some() {
            chosen.entry(group.clone()).or_insert(off);
        }
        opts.push(PartOpt { off, id: id.to_string(), name: n.to_string(), group, label: rest.to_string(), default: false });
    }
    if chosen.contains_key("full") {
        chosen.remove("top");
        chosen.remove("bottom");
    }
    // A suit jacket goes with dress trousers and a dress shirt (as in the
    // outfit list's suit looks): with one as the default outer, the default
    // bottom is the character's dress trousers when it has some, and a top
    // that is not a dress shirt (a polo showing through a closed suit) is off.
    let name_of = |off: u64| opts.iter().find(|o| o.off == off).map_or("", |o| o.name.as_str());
    if chosen.get("outer").is_some_and(|&o| name_of(o)[p.len()..].starts_with("jacketsuit")) {
        let dress = |o: &&PartOpt| o.group == "bottom" && o.name[p.len()..].starts_with("pantsdress") && !o.name.contains("_alt_");
        if let Some(d) = opts.iter().find(dress) {
            chosen.insert("bottom".into(), d.off);
        }
        if chosen.get("top").is_some_and(|&t| !name_of(t)[p.len()..].starts_with("shirtdress")) {
            chosen.remove("top");
        }
    }
    // A character whose parts are all outside the outfit slots (one
    // `legacypedcs_…_fullbody` model) would show nothing: the first part of
    // each of its groups stands in.
    if chosen.is_empty() {
        for o in opts.iter().filter(|o| !["_alt_", "holster", "_eyelashes"].iter().any(|x| o.name.contains(x))) {
            chosen.entry(o.group.clone()).or_insert(o.off);
        }
    }
    for o in &mut opts {
        o.default = chosen.get(&o.group) == Some(&o.off);
    }
    opts
}

/// Default parts of a character prefix (see `outfit_options`).
pub fn outfit_parts<'a>(ix: &'a ArchiveIndex, prefix: &str) -> Vec<&'a Entry> {
    let offs: Vec<u64> = outfit_options(ix, prefix).into_iter().filter(|o| o.default).map(|o| o.off).collect();
    ix.entries.iter().filter(|e| offs.contains(&e.off)).collect()
}


/// Group words of animal parts left out of the default look: accessories,
/// corpse and roadkill copies, and `fur` (3-vertex placeholders with their
/// own skeleton copy; the fur itself is strand grooms, see `sixng grooms`).
const ANIMAL_SKIP: &[&str] = &[
    "fur",
    "generic", "costume", "collar", "harness", "hat", "badge", "ribbon", "bandana", "cape", "lace", "flower", "knife", "vest", "rope", "tranquilizer", "loop", "shadesaviators", "accessories", "human", "stick", "corpse", "roadkill", "gut", "gonad", "bone",
];

/// Every part of an animal root: `<root>_<words>_<NN>[_<set>]` (`body_00`,
/// `body_08_collarharness`, `harness_08_collarharness`). The default look is
/// the `_00` parts without accessories. Roots without parts of their own fall
/// back to `<root minus _NN>_…`.
pub fn animal_options(ix: &ArchiveIndex, root: &str) -> Vec<PartOpt> {
    let root = root.to_ascii_lowercase();
    let mut prefixes = vec![format!("{root}_")];
    if let Some((stem, n)) = root.rsplit_once('_') {
        if n.chars().all(|c| c.is_ascii_digit()) {
            // A variant root without parts of its own (`…_m_01`: a skeleton
            // only) takes the parts of the lowest-numbered sibling that has
            // them (`…_m_00_body_00`).
            let own = prefixes[0].clone();
            prefixes.extend((0..10).map(|k| format!("{stem}_{k:02}_")).filter(|p| *p != own));
            prefixes.push(format!("{stem}_"));
        }
    }
    let mut first_any: Vec<PartOpt> = Vec::new();
    for p in prefixes {
        let by_name = dedupe(ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| {
            let n = e.name.as_ref()?.to_ascii_lowercase();
            n.starts_with(&p).then_some((n, e))
        }));
        let mut opts = Vec::new();
        for (n, e) in by_name {
            let toks: Vec<&str> = n[p.len()..].split('_').collect();
            let Some(j) = toks.iter().position(|t| t.len() == 2 && t.chars().all(|c| c.is_ascii_digit())) else { continue };
            let group = &toks[..j];
            if group.is_empty() || group.iter().any(|t| t.is_empty() || !t.chars().all(|c| c.is_ascii_lowercase())) {
                continue;
            }
            let set = toks[j + 1..].join(" ");
            let default = toks[j] == "00" && set.is_empty() && !group.iter().any(|t| ANIMAL_SKIP.contains(t));
            let label = if toks[j] == "00" && set.is_empty() { "default".to_string() } else { format!("{} {}", toks[j], set).trim().to_string() };
            opts.push(PartOpt { off: e.off, id: e.id.clone(), name: n.clone(), group: group.join(" "), label, default });
        }
        if opts.iter().any(|o| o.default) {
            return opts;
        }
        if first_any.is_empty() {
            first_any = opts;
        }
    }
    first_any
}

/// Default parts of an animal root: `<root>_<words>_00` without accessories.
pub fn animal_parts<'a>(ix: &'a ArchiveIndex, root: &str) -> Vec<&'a Entry> {
    let offs: Vec<u64> = animal_options(ix, root).into_iter().filter(|o| o.default).map(|o| o.off).collect();
    ix.entries.iter().filter(|e| offs.contains(&e.off)).collect()
}

/// One assemblable character or animal (see `characters`).
#[derive(Clone, Debug, serde::Serialize)]
pub struct CharacterInfo {
    pub name: String,
    /// "character" (outfit prefix) or "animal" (fragment root).
    pub kind: &'static str,
    /// Distinct part names (each stored once per LOD).
    pub parts: usize,
    /// Parts in the default look.
    pub default_parts: usize,
}

/// Every named character (outfit prefix with parts) and every animal root
/// (an `ft` fragment `cr?_…` with parts of its own) in an archive index,
/// sorted by name.
pub fn characters(ix: &ArchiveIndex) -> Vec<CharacterInfo> {
    let mut prefixes: BTreeMap<String, ()> = BTreeMap::new();
    let mut roots: BTreeMap<String, ()> = BTreeMap::new();
    for e in &ix.entries {
        let Some(n) = e.name.as_ref().map(|n| n.to_ascii_lowercase()) else { continue };
        match e.rtype.as_deref() {
            Some("dr") => {
                if let Some(p) = outfit_prefix(&n) {
                    prefixes.insert(p, ());
                }
            }
            Some("ft") if is_animal(&n) => {
                roots.insert(n, ());
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    // A prefix without a head whose parts belong to a longer-named character
    // (`cs_andres_beardgoatee_…` beside `cs_andres_deleon_head_…`) is not a
    // character of its own.
    let headed: Vec<&String> = prefixes.keys().filter(|p| outfit_options(ix, p).iter().any(|o| o.group == "head")).collect();
    for p in prefixes.keys() {
        let o = outfit_options(ix, p);
        if !o.iter().any(|x| x.group == "head") && headed.iter().any(|h| h.starts_with(&format!("{p}_"))) {
            continue;
        }
        if !o.is_empty() {
            out.push(CharacterInfo { name: p.clone(), kind: "character", parts: o.len(), default_parts: o.iter().filter(|x| x.default).count() });
        }
    }
    for r in roots.keys() {
        // only roots with parts named after themselves (not the shared `_NN`-less fallback)
        let o: Vec<PartOpt> = animal_options(ix, r).into_iter().filter(|x| x.name.starts_with(&format!("{r}_"))).collect();
        if !o.is_empty() {
            out.push(CharacterInfo { name: r.clone(), kind: "animal", parts: o.len(), default_parts: o.iter().filter(|x| x.default).count() });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Merge the joint lists of several parts into one skeleton. Joints with the
/// same name, the same parent name and the same bind (within 0.1 mm / 1e-4)
/// are one joint; a name that comes back with another bind or parent is
/// added again as `<name>.<part index>`. Returns the merged joints and, per
/// part, its joint index -> merged joint index.
pub fn merge_skeletons(parts: &[Vec<Joint>]) -> (Vec<Joint>, Vec<Vec<u16>>) {
    let mut out: Vec<Joint> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut maps = Vec::with_capacity(parts.len());
    let close = |a: &[f32; 16], b: &[f32; 16]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
    for (pi, joints) in parts.iter().enumerate() {
        let mut map = vec![u16::MAX; joints.len()];
        // parents first: joints are not always ordered parent-before-child
        let mut order: Vec<usize> = Vec::with_capacity(joints.len());
        let mut placed = vec![false; joints.len()];
        while order.len() < joints.len() {
            let before = order.len();
            for (k, j) in joints.iter().enumerate() {
                if !placed[k] && j.parent.filter(|&p| p < joints.len() && p != k).map_or(true, |p| placed[p]) {
                    placed[k] = true;
                    order.push(k);
                }
            }
            if order.len() == before {
                // a parent cycle: take the rest as they are
                order.extend((0..joints.len()).filter(|&k| !placed[k]));
                break;
            }
        }
        for k in order {
            let j = &joints[k];
            let parent = j.parent.filter(|&p| p < joints.len()).map(|p| map[p] as usize).filter(|&p| p < out.len());
            let parent_name = |p: Option<usize>| p.map(|p| out[p].name.as_str());
            let same = by_name.get(&j.name).copied().filter(|&m| {
                let o = &out[m];
                close(&o.bind, &j.bind) && o.pose.zip(j.pose).map_or(o.pose.is_none() == j.pose.is_none(), |(a, b)| close(&a, &b)) && parent_name(o.parent) == parent_name(parent)
            });
            map[k] = match same {
                Some(m) => m as u16,
                None => {
                    let name = if by_name.contains_key(&j.name) { format!("{}.{pi}", j.name) } else { j.name.clone() };
                    by_name.entry(j.name.clone()).or_insert(out.len());
                    out.push(Joint { name, parent, bind: j.bind, pose: j.pose });
                    (out.len() - 1) as u16
                }
            };
        }
        maps.push(map);
    }
    (out, maps)
}

/// Point a primitive's vertex joints at the merged skeleton; indices with no
/// joint become u16::MAX (dropped by the GLB writer, weight moved).
pub fn remap_joints(p: &mut TriPrim, map: &[u16]) {
    let f = |js: &mut Vec<[u16; 4]>| js.iter_mut().flatten().for_each(|j| *j = map.get(*j as usize).copied().unwrap_or(u16::MAX));
    p.joints.as_mut().map(f);
    p.joints1.as_mut().map(f);
}

/// The animation channels of a clip on a skeleton, plus coverage counts.
pub fn clip_channels(d: &crate::anim::ClipDictionary, c: &crate::anim::Clip, joints: &[Joint]) -> (Vec<AnimChannel>, serde_json::Value) {
    use crate::anim::track;
    let mut by_hash: HashMap<u32, usize> = HashMap::new();
    for (i, j) in joints.iter().enumerate() {
        by_hash.entry(crate::meta7a::joaat(&j.name)).or_insert(i);
    }
    let scale = track::scale();
    let all = crate::anim::all_tracks(d, c);
    let bone_tracks: Vec<_> = all.iter().filter(|t| t.0 != 0 && matches!(t.2, crate::anim::ValueType::Quaternion | crate::anim::ValueType::Vector3)).collect();
    let mapped = bone_tracks.iter().filter(|t| by_hash.contains_key(&t.0)).count();
    let mut unmapped: Vec<String> = bone_tracks.iter().filter(|t| !by_hash.contains_key(&t.0)).map(|t| format!("{:08x}", t.0)).collect();
    unmapped.sort();
    unmapped.dedup();
    let mut channels = Vec::new();
    let mut skipped_kinds: BTreeMap<String, usize> = BTreeMap::new();
    for t in crate::anim::clip_tracks(d, c) {
        let Some(&joint) = by_hash.get(&t.bone) else { continue };
        let path = match t.kind {
            track::ROTATION => AnimPath::Rotation,
            track::TRANSLATION => AnimPath::Translation,
            k if k == scale => AnimPath::Scale,
            k => {
                *skipped_kinds.entry(format!("{k:08x}")).or_default() += 1;
                continue;
            }
        };
        channels.push(AnimChannel { joint, path, times: t.times, values: t.values });
    }
    let facial_tracks = all.iter().filter(|t| t.1 == crate::facecontrols::FACIAL_TRANSLATION).count();
    let stats = serde_json::json!({
        "tracks": all.len(),
        "mover_tracks": all.iter().filter(|t| t.0 == 0).count(),
        "float_tracks": all.iter().filter(|t| t.0 != 0 && matches!(t.2, crate::anim::ValueType::Float | crate::anim::ValueType::Vector2)).count(),
        "facial_control_tracks": facial_tracks,
        "bone_tracks": bone_tracks.len(),
        "bone_tracks_on_joints": mapped,
        "bone_tracks_on_joints_pct": if bone_tracks.is_empty() { 0.0 } else { 100.0 * mapped as f64 / bone_tracks.len() as f64 },
        "unmapped_bones": unmapped,
        "channels": channels.len(),
        "other_track_types_skipped": skipped_kinds,
    });
    (channels, stats)
}

/// Load the canonical human mouth and LOD0 face-shapes rigs from
/// `anim.facerigdict` (`Mouth_Shapes_Male` + `LOD0_Face_Shapes_{Female|Male}`).
/// Missing rigs are skipped so exports degrade gracefully when `anim.rpf` is
/// not indexed.
pub fn load_human_facial_rigs(game_root: &Path, female: bool) -> Vec<&'static crate::bodyshape::Rig> {
    let mut rigs = Vec::new();
    if let Ok(r) = crate::bodyshape::get_mouth(game_root) {
        rigs.push(r);
    }
    if let Ok(r) = crate::bodyshape::get_face_shapes(game_root, female) {
        rigs.push(r);
    }
    rigs
}

/// Evaluate facial rigs (`Mouth_Shapes_*`, `LOD0_Face_Shapes_*`) over a clip's
/// `FACIAL_TRANSLATION` tracks (1-D floats and 2-D `Vector2` controls, channels
/// 4 and 5) and append bone channels for every driven tongue, ear-canal, and
/// facial retargeting bone that is present on `joints` and not already animated
/// directly by the clip. Returns a JSON summary when the clip carries facial
/// controls read by at least one rig, or `None` otherwise.
pub fn add_facial_rigs(
    channels: &mut Vec<AnimChannel>,
    d: &crate::anim::ClipDictionary,
    c: &crate::anim::Clip,
    joints: &[Joint],
    rigs: &[&crate::bodyshape::Rig],
) -> Option<serde_json::Value> {
    if rigs.is_empty() || joints.is_empty() {
        return None;
    }
    add_facial_rigs_from(channels, &crate::anim::clip_facial_controls(d, c), joints, rigs)
}

/// [`add_facial_rigs`] over control tracks already sampled (OBSCURA patch F
/// passes the merged controls of several face clips).
pub fn add_facial_rigs_from(
    channels: &mut Vec<AnimChannel>,
    controls: &[crate::anim::ClipTrack],
    joints: &[Joint],
    rigs: &[&crate::bodyshape::Rig],
) -> Option<serde_json::Value> {
    if rigs.is_empty() || joints.is_empty() {
        return None;
    }
    if controls.is_empty() {
        return None;
    }
    let needed: HashSet<u32> = rigs.iter().flat_map(|r| r.facial_control_hashes()).collect();
    let active: Vec<&crate::anim::ClipTrack> = controls.iter().filter(|t| needed.contains(&t.bone)).collect();
    if active.is_empty() {
        return None;
    }
    let mut by_hash: HashMap<u32, usize> = HashMap::new();
    for (i, j) in joints.iter().enumerate() {
        by_hash.entry(crate::meta7a::joaat(&j.name)).or_insert(i);
    }
    // Rest local TRS for every bone referenced by the rigs.
    let mut rig_bones: HashSet<u32> = HashSet::new();
    for r in rigs {
        for ch in r.bone_in.iter().chain(&r.bone_out) {
            if ch.t <= 2 {
                rig_bones.insert(ch.hash);
            }
        }
    }
    let mut rest_locals: HashMap<u32, crate::bodyshape::Trs> = HashMap::new();
    for &bh in &rig_bones {
        let Some(&ji) = by_hash.get(&bh) else { continue };
        let m = joints[ji].pose.unwrap_or(joints[ji].bind);
        if m == [0.0; 16] {
            rest_locals.insert(bh, ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            continue;
        }
        let local = match joints[ji].parent {
            Some(p) if p < joints.len() => {
                let pm = joints[p].pose.unwrap_or(joints[p].bind);
                if pm == [0.0; 16] { m } else { crate::bodyshape::mul(&crate::drawable::affine_inverse(&pm), &m) }
            }
            _ => m,
        };
        rest_locals.insert(bh, crate::bodyshape::to_trs(&local));
    }
    if rest_locals.is_empty() {
        return None;
    }
    // Union of keyframe times across active control tracks.
    let mut times: Vec<f32> = active.iter().flat_map(|t| t.times.iter().copied()).collect();
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    if times.is_empty() {
        return None;
    }
    let sample_ctrl = |tr: &crate::anim::ClipTrack, t: f32| -> [f32; 2] {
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
    };
    let existing: HashSet<(usize, u8)> = channels
        .iter()
        .map(|ch| {
            let p = match ch.path {
                AnimPath::Translation => 0,
                AnimPath::Rotation => 1,
                AnimPath::Scale => 2,
            };
            (ch.joint, p)
        })
        .collect();
    // (joint_index, channel_type 0|1|2) -> per-frame output values
    let mut out_vals: BTreeMap<(usize, u8), Vec<[f32; 4]>> = BTreeMap::new();
    let empty_floats: HashMap<u32, f32> = HashMap::new();
    let mut ctrl_at_t: HashMap<u32, [f32; 2]> = HashMap::with_capacity(active.len());
    for (fi, &t) in times.iter().enumerate() {
        ctrl_at_t.clear();
        for tr in &active {
            ctrl_at_t.insert(tr.bone, sample_ctrl(tr, t));
        }
        let mut locals = rest_locals.clone();
        for r in rigs {
            for (ch, v) in r.run_with_controls(&locals, &empty_floats, &ctrl_at_t) {
                if ch.t > 2 {
                    continue;
                }
                let Some(&ji) = by_hash.get(&ch.hash) else { continue };
                if existing.contains(&(ji, ch.t)) {
                    continue;
                }
                if let Some(trs) = locals.get_mut(&ch.hash) {
                    match ch.t {
                        0 => trs.0.copy_from_slice(&v[..3]),
                        1 => trs.1 = v,
                        2 => trs.2.copy_from_slice(&v[..3]),
                        _ => {}
                    }
                }
                let slot = out_vals.entry((ji, ch.t)).or_insert_with(|| Vec::with_capacity(times.len()));
                if slot.len() == fi {
                    slot.push(v);
                } else if let Some(last) = slot.last_mut() {
                    *last = v;
                }
            }
        }
    }
    let mut added = 0usize;
    let mut driven_joints: HashSet<usize> = HashSet::new();
    for ((ji, ct), mut values) in out_vals {
        if values.len() != times.len() {
            continue;
        }
        let bh = crate::meta7a::joaat(&joints[ji].name);
        let rest = rest_locals.get(&bh).copied().unwrap_or(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
        let moved = match ct {
            0 => values.iter().any(|v| (0..3).any(|k| (v[k] - rest.0[k]).abs() > 1e-5)),
            1 => values.iter().any(|v| {
                let d = (0..4).map(|k| v[k] * rest.1[k]).sum::<f32>().abs();
                1.0 - d > 1e-6
            }),
            2 => values.iter().any(|v| (0..3).any(|k| (v[k] - rest.2[k]).abs() > 1e-5)),
            _ => false,
        };
        if !moved {
            continue;
        }
        if ct == 1 {
            // Keep quaternion keyframes in the same hemisphere for clean slerp.
            for k in 1..values.len() {
                let dot: f32 = (0..4).map(|c| values[k - 1][c] * values[k][c]).sum();
                if dot < 0.0 {
                    values[k] = values[k].map(|x| -x);
                }
            }
        }
        let path = match ct {
            0 => AnimPath::Translation,
            1 => AnimPath::Rotation,
            _ => AnimPath::Scale,
        };
        channels.push(AnimChannel { joint: ji, path, times: times.clone(), values });
        driven_joints.insert(ji);
        added += 1;
    }
    Some(serde_json::json!({
        "applied": added > 0,
        "controls_read": active.len(),
        "bones_driven": driven_joints.len(),
        "channels_added": added,
        "frames": times.len(),
    }))
}

/// Evaluate a head's [`crate::facegraph::FaceSolver`] over a clip's
/// `FACIAL_TRANSLATION` tracks (1-D floats and 2-D `Vector2` controls),
/// returning `(times, per_frame_weights, controls_read)` or `None` when the
/// clip carries no controls read by the solver.
pub fn eval_facial_clip(
    d: &crate::anim::ClipDictionary,
    c: &crate::anim::Clip,
    solver: &crate::facegraph::FaceSolver,
) -> Option<(Vec<f32>, Vec<Vec<f32>>, usize)> {
    eval_facial_controls(&crate::anim::clip_facial_controls(d, c), solver)
}

/// [`eval_facial_clip`] over control tracks already sampled (OBSCURA patch F).
pub fn eval_facial_controls(
    controls: &[crate::anim::ClipTrack],
    solver: &crate::facegraph::FaceSolver,
) -> Option<(Vec<f32>, Vec<Vec<f32>>, usize)> {
    if controls.is_empty() {
        return None;
    }
    let needed: HashSet<u32> = solver.facial_control_hashes().into_iter().collect();
    let active: Vec<&crate::anim::ClipTrack> = controls.iter().filter(|t| needed.contains(&t.bone)).collect();
    if active.is_empty() {
        return None;
    }
    let mut times: Vec<f32> = active.iter().flat_map(|t| t.times.iter().copied()).collect();
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    if times.is_empty() {
        return None;
    }
    let sample_ctrl = |tr: &crate::anim::ClipTrack, t: f32| -> [f32; 2] {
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
    };
    let mut frame_weights = Vec::with_capacity(times.len());
    let mut ctrl_map: HashMap<u32, [f32; 2]> = HashMap::with_capacity(active.len());
    for &t in &times {
        ctrl_map.clear();
        for tr in &active {
            ctrl_map.insert(tr.bone, sample_ctrl(tr, t));
        }
        frame_weights.push(solver.eval_controls(&ctrl_map));
    }
    Some((times, frame_weights, active.len()))
}

/// Evaluate a head's expression formula solver over a clip's facial controls
/// and append glTF `"weights"` [`crate::gltf::MorphChannel`]s for every
/// primitive that carries matching `face_NNN` morph targets.
///
/// When `jaw_bone_animated` is true (the clip directly animates `FB_Jaw`),
/// auxiliary jaw-only morph copies on non-head meshes (teeth/tongue) are
/// skipped so they are not double-transformed.
pub fn add_facial_expressions(
    morph_channels: &mut Vec<crate::gltf::MorphChannel>,
    groups: &[NodeGroup],
    d: &crate::anim::ClipDictionary,
    c: &crate::anim::Clip,
    solver: &crate::facegraph::FaceSolver,
    jaw_bone_animated: bool,
) -> Option<serde_json::Value> {
    add_facial_expressions_from(morph_channels, groups, &crate::anim::clip_facial_controls(d, c), solver, jaw_bone_animated)
}

/// [`add_facial_expressions`] over control tracks already sampled (OBSCURA patch F).
pub fn add_facial_expressions_from(
    morph_channels: &mut Vec<crate::gltf::MorphChannel>,
    groups: &[NodeGroup],
    controls: &[crate::anim::ClipTrack],
    solver: &crate::facegraph::FaceSolver,
    jaw_bone_animated: bool,
) -> Option<serde_json::Value> {
    let (times, frames, controls_read) = eval_facial_controls(controls, solver)?;
    let n_frames = times.len();
    let mut meshes_driven = 0usize;
    let mut keys_driven: HashSet<usize> = HashSet::new();

    for (gi, g) in groups.iter().enumerate() {
        for (pi, p) in g.prims.iter().enumerate() {
            if p.positions.is_empty() || p.indices.is_empty() {
                continue;
            }
            let valid_morphs: Vec<&(String, Vec<[f32; 3]>)> = p.morphs.iter().filter(|m| m.1.len() == p.positions.len()).collect();
            let face_count = valid_morphs.iter().filter(|m| crate::facegraph::morph_index(&m.0).is_some()).count();
            if face_count == 0 {
                continue;
            }
            // Teeth/tongue only carry a handful of fitted jaw keys; skip them
            // when the clip already drives FB_Jaw directly via bone tracks.
            if jaw_bone_animated && face_count * 4 < solver.formula.outputs {
                continue;
            }
            let mut weights = vec![0.0f32; n_frames * valid_morphs.len()];
            let mut any_active = false;
            for (mi, m) in valid_morphs.iter().enumerate() {
                let Some(idx) = crate::facegraph::morph_index(&m.0) else { continue };
                let mut key_active = false;
                for f in 0..n_frames {
                    let w = frames[f].get(idx).copied().unwrap_or(0.0);
                    if w.abs() > 1e-4 {
                        key_active = true;
                        any_active = true;
                    }
                    weights[f * valid_morphs.len() + mi] = w;
                }
                if key_active {
                    keys_driven.insert(idx);
                }
            }
            if any_active {
                morph_channels.push(crate::gltf::MorphChannel {
                    group: gi,
                    prim: pi,
                    times: times.clone(),
                    weights,
                });
                meshes_driven += 1;
            }
        }
    }

    Some(serde_json::json!({
        "applied": meshes_driven > 0,
        "controls_read": controls_read,
        "keys_driven": keys_driven.len(),
        "meshes_driven": meshes_driven,
        "frames": n_frames,
        "solver_inputs": solver.formula.inputs,
        "solver_outputs": solver.formula.outputs,
    }))
}

fn qmul4(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn qnorm4(q: [f32; 4]) -> [f32; 4] {
    let l = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if l > 1e-8 { q.map(|x| x / l) } else { [0.0, 0.0, 0.0, 1.0] }
}

/// Intrinsic XYZ Euler angles in degrees (`R = Rz * Ry * Rx`) -> unit quaternion.
fn euler_xyz_deg_to_quat(deg: [f32; 3]) -> [f32; 4] {
    let (hx, hy, hz) = (
        deg[0].to_radians() * 0.5,
        deg[1].to_radians() * 0.5,
        deg[2].to_radians() * 0.5,
    );
    let qx = [hx.sin(), 0.0, 0.0, hx.cos()];
    let qy = [0.0, hy.sin(), 0.0, hy.cos()];
    let qz = [0.0, 0.0, hz.sin(), hz.cos()];
    qnorm4(qmul4(qz, qmul4(qy, qx)))
}

/// Unit quaternion -> intrinsic XYZ Euler angles in degrees (`R = Rz * Ry * Rx`).
fn quat_to_euler_xyz_deg(q: [f32; 4]) -> [f32; 3] {
    let [x, y, z, w] = qnorm4(q);
    let r20 = 2.0 * (x * z - w * y);
    let ry = (-r20).clamp(-1.0, 1.0).asin();
    let rx = (2.0 * (y * z + w * x)).atan2(1.0 - 2.0 * (x * x + y * y));
    let rz = (2.0 * (x * y + w * z)).atan2(1.0 - 2.0 * (y * y + z * z));
    [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]
}

/// Evaluate an animal's [`crate::facegraph::AnimalFaceSolver`] (`Op 0x5c` ->
/// `0x5b` -> `0x5f` -> `0x5d` -> `0x5a`) over a clip's `FACIAL_TRANSLATION`
/// controls and any animated `CTRL_analog_*` input bone channels, appending
/// bone animation channels for every driven `FACIAL_*` bone present on `joints`
/// and not already animated directly by the clip.
pub fn add_animal_facial_expressions(
    channels: &mut Vec<AnimChannel>,
    d: &crate::anim::ClipDictionary,
    c: &crate::anim::Clip,
    joints: &[Joint],
    solver: &crate::facegraph::AnimalFaceSolver,
) -> Option<serde_json::Value> {
    if joints.is_empty() || solver.scheme.bone_outputs.is_empty() {
        return None;
    }
    let controls = crate::anim::clip_facial_controls(d, c);
    let needed_ctrl: HashSet<u32> = solver.facial_control_hashes().into_iter().collect();
    let active_ctrl: Vec<&crate::anim::ClipTrack> = controls.iter().filter(|t| needed_ctrl.contains(&t.bone)).collect();

    let mut by_hash: HashMap<u32, usize> = HashMap::new();
    for (i, j) in joints.iter().enumerate() {
        by_hash.entry(crate::meta7a::joaat(&j.name)).or_insert(i);
    }
    let needed_in_bones: HashSet<u32> = solver.input_bone_hashes().into_iter().collect();
    let existing_in_ch: Vec<(u32, AnimPath, usize)> = channels
        .iter()
        .enumerate()
        .filter_map(|(ci, ch)| {
            let bh = crate::meta7a::joaat(&joints.get(ch.joint)?.name);
            needed_in_bones.contains(&bh).then_some((bh, ch.path, ci))
        })
        .collect();
    if active_ctrl.is_empty() && existing_in_ch.is_empty() {
        return None;
    }

    // Rest local TRS for every input and output bone referenced by the solver.
    let mut rig_bones: HashSet<u32> = needed_in_bones;
    for b in &solver.scheme.bone_outputs {
        rig_bones.insert(b.hash);
    }
    let mut rest_locals: HashMap<u32, crate::bodyshape::Trs> = HashMap::new();
    for &bh in &rig_bones {
        let Some(&ji) = by_hash.get(&bh) else { continue };
        let m = joints[ji].pose.unwrap_or(joints[ji].bind);
        if m == [0.0; 16] {
            rest_locals.insert(bh, ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            continue;
        }
        let local = match joints[ji].parent {
            Some(p) if p < joints.len() => {
                let pm = joints[p].pose.unwrap_or(joints[p].bind);
                if pm == [0.0; 16] { m } else { crate::bodyshape::mul(&crate::drawable::affine_inverse(&pm), &m) }
            }
            _ => m,
        };
        rest_locals.insert(bh, crate::bodyshape::to_trs(&local));
    }
    if rest_locals.is_empty() {
        return None;
    }

    let mut times: Vec<f32> = active_ctrl.iter().flat_map(|t| t.times.iter().copied()).collect();
    for &(_, _, ci) in &existing_in_ch {
        times.extend(channels[ci].times.iter().copied());
    }
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    if times.is_empty() {
        return None;
    }

    let sample_vec = |ts: &[f32], vs: &[[f32; 4]], t: f32, is_quat: bool| -> [f32; 4] {
        let n = ts.len().min(vs.len());
        if n == 0 {
            return if is_quat { [0.0, 0.0, 0.0, 1.0] } else { [0.0; 4] };
        }
        let i = ts[..n].partition_point(|&x| x <= t);
        if i == 0 {
            return vs[0];
        }
        if i >= n {
            return vs[n - 1];
        }
        let k = ((t - ts[i - 1]) / (ts[i] - ts[i - 1]).max(1e-9)).clamp(0.0, 1.0);
        let (a, mut b) = (vs[i - 1], vs[i]);
        if is_quat {
            let dot: f32 = (0..4).map(|c| a[c] * b[c]).sum();
            if dot < 0.0 {
                b = b.map(|x| -x);
            }
            qnorm4(std::array::from_fn(|c| a[c] + (b[c] - a[c]) * k))
        } else {
            std::array::from_fn(|c| a[c] + (b[c] - a[c]) * k)
        }
    };

    let existing: HashSet<(usize, u8)> = channels
        .iter()
        .map(|ch| {
            let p = match ch.path {
                AnimPath::Translation => 0,
                AnimPath::Rotation => 1,
                AnimPath::Scale => 2,
            };
            (ch.joint, p)
        })
        .collect();

    let mut out_vals: BTreeMap<(usize, u8), Vec<[f32; 4]>> = BTreeMap::new();
    let mut ctrl_at_t: HashMap<u32, [f32; 2]> = HashMap::with_capacity(active_ctrl.len());
    let mut bone_in_at_t: HashMap<u32, ([f32; 3], [f32; 3])> = HashMap::new();

    for (fi, &t) in times.iter().enumerate() {
        ctrl_at_t.clear();
        for tr in &active_ctrl {
            let v = sample_vec(&tr.times, &tr.values, t, false);
            ctrl_at_t.insert(tr.bone, [v[0], v[1]]);
        }
        bone_in_at_t.clear();
        for &(bh, path, ci) in &existing_in_ch {
            let rest = rest_locals.get(&bh).copied().unwrap_or(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            let entry = bone_in_at_t.entry(bh).or_insert(([0.0; 3], [0.0; 3]));
            match path {
                AnimPath::Translation => {
                    let v = sample_vec(&channels[ci].times, &channels[ci].values, t, false);
                    entry.0 = [v[0] - rest.0[0], v[1] - rest.0[1], v[2] - rest.0[2]];
                }
                AnimPath::Rotation => {
                    let q = sample_vec(&channels[ci].times, &channels[ci].values, t, true);
                    let rconj = [-rest.1[0], -rest.1[1], -rest.1[2], rest.1[3]];
                    entry.1 = quat_to_euler_xyz_deg(qmul4(rconj, q));
                }
                AnimPath::Scale => {}
            }
        }
        for (bh, tr, mask, v) in solver.eval_bones(&ctrl_at_t, &bone_in_at_t) {
            let ct = match tr {
                crate::facecontrols::BONE_TRANSLATION => 0u8,
                crate::facecontrols::BONE_ROTATION => 1u8,
                crate::facecontrols::BONE_SCALE => 2u8,
                _ => continue,
            };
            let Some(&ji) = by_hash.get(&bh) else { continue };
            if existing.contains(&(ji, ct)) {
                continue;
            }
            let rest = rest_locals.get(&bh).copied().unwrap_or(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
            let additive = (mask & 0x80) != 0;
            let val: [f32; 4] = match ct {
                0 => {
                    let t_out = if additive {
                        [rest.0[0] + v[0], rest.0[1] + v[1], rest.0[2] + v[2]]
                    } else {
                        std::array::from_fn(|ax| if (mask & (1 << ax)) != 0 { v[ax] } else { rest.0[ax] })
                    };
                    [t_out[0], t_out[1], t_out[2], 0.0]
                }
                1 => {
                    if additive {
                        qnorm4(qmul4(rest.1, euler_xyz_deg_to_quat(v)))
                    } else {
                        let base = quat_to_euler_xyz_deg(rest.1);
                        let deg: [f32; 3] = std::array::from_fn(|ax| if (mask & (1 << ax)) != 0 { v[ax] } else { base[ax] });
                        euler_xyz_deg_to_quat(deg)
                    }
                }
                _ => {
                    let s_out = if additive {
                        [rest.2[0] + v[0], rest.2[1] + v[1], rest.2[2] + v[2]]
                    } else {
                        std::array::from_fn(|ax| if (mask & (1 << ax)) != 0 { v[ax] } else { rest.2[ax] })
                    };
                    [s_out[0], s_out[1], s_out[2], 0.0]
                }
            };
            let slot = out_vals.entry((ji, ct)).or_insert_with(|| Vec::with_capacity(times.len()));
            if slot.len() == fi {
                slot.push(val);
            } else if let Some(last) = slot.last_mut() {
                *last = val;
            }
        }
    }

    let mut added = 0usize;
    let mut driven_joints: HashSet<usize> = HashSet::new();
    for ((ji, ct), mut values) in out_vals {
        if values.len() != times.len() {
            continue;
        }
        let bh = crate::meta7a::joaat(&joints[ji].name);
        let rest = rest_locals.get(&bh).copied().unwrap_or(([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]));
        let moved = match ct {
            0 => values.iter().any(|v| (0..3).any(|k| (v[k] - rest.0[k]).abs() > 1e-5)),
            1 => values.iter().any(|v| {
                let dot = (0..4).map(|k| v[k] * rest.1[k]).sum::<f32>().abs();
                1.0 - dot > 1e-6
            }),
            2 => values.iter().any(|v| (0..3).any(|k| (v[k] - rest.2[k]).abs() > 1e-5)),
            _ => false,
        };
        if !moved {
            continue;
        }
        if ct == 1 {
            for k in 1..values.len() {
                let dot: f32 = (0..4).map(|c| values[k - 1][c] * values[k][c]).sum();
                if dot < 0.0 {
                    values[k] = values[k].map(|x| -x);
                }
            }
        }
        let path = match ct {
            0 => AnimPath::Translation,
            1 => AnimPath::Rotation,
            _ => AnimPath::Scale,
        };
        channels.push(AnimChannel { joint: ji, path, times: times.clone(), values });
        driven_joints.insert(ji);
        added += 1;
    }

    Some(serde_json::json!({
        "applied": added > 0,
        "scheme_id": format!("{:08x}", solver.scheme.id),
        "controls_read": active_ctrl.len(),
        "input_bones_read": existing_in_ch.len(),
        "bones_driven": driven_joints.len(),
        "channels_added": added,
        "frames": times.len(),
    }))
}

/// Put a clip's movement over the ground (`anim::clip_mover`) on the root
/// joint: at every key time the root's own translation and rotation (its
/// channels, else its rest pose) are moved and turned by the mover since
/// the clip's start. Returns what the clip moves and turns over its
/// length (metres, degrees about the vertical), or None when the clip has
/// no mover tracks or the skeleton no root.
pub fn add_mover(channels: &mut Vec<AnimChannel>, d: &crate::anim::ClipDictionary, c: &crate::anim::Clip, joints: &[Joint]) -> Option<(f32, f32)> {
    let mover = crate::anim::clip_mover(d, c);
    let root = joints.iter().position(|j| j.parent.is_none())?;
    if mover.is_empty() {
        return None;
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
    fn sample(ch: &AnimChannel, t: f32) -> [f32; 4] {
        let n = ch.times.len().min(ch.values.len());
        let i = ch.times[..n].partition_point(|&x| x <= t);
        if i == 0 {
            return ch.values[0];
        }
        if i >= n {
            return ch.values[n - 1];
        }
        let (a, mut b) = (ch.values[i - 1], ch.values[i]);
        let k = ((t - ch.times[i - 1]) / (ch.times[i] - ch.times[i - 1]).max(1e-9)).clamp(0.0, 1.0);
        if ch.path == AnimPath::Rotation && a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3] < 0.0 {
            b = b.map(|x| -x);
        }
        std::array::from_fn(|c| a[c] + (b[c] - a[c]) * k)
    }
    // the root's rest pose: translation and rotation of its matrix (column-major, no shear)
    let m = joints[root].pose.unwrap_or(joints[root].bind);
    let rest_t = [m[12], m[13], m[14], 0.0];
    let len = |c: usize| (m[c * 4] * m[c * 4] + m[c * 4 + 1] * m[c * 4 + 1] + m[c * 4 + 2] * m[c * 4 + 2]).sqrt().max(1e-9);
    let r = |row: usize, col: usize| m[col * 4 + row] / len(col);
    let w = (1.0 + r(0, 0) + r(1, 1) + r(2, 2)).max(0.0).sqrt() / 2.0;
    let rest_q = if w > 1e-4 {
        [(r(2, 1) - r(1, 2)) / (4.0 * w), (r(0, 2) - r(2, 0)) / (4.0 * w), (r(1, 0) - r(0, 1)) / (4.0 * w), w]
    } else {
        // a half turn: the axis is the column of largest diagonal
        let x = ((1.0 + r(0, 0)) / 2.0).max(0.0).sqrt();
        let y = ((1.0 + r(1, 1)) / 2.0).max(0.0).sqrt();
        let z = ((1.0 + r(2, 2)) / 2.0).max(0.0).sqrt();
        if x >= y && x >= z {
            [x, r(1, 0) / (2.0 * x), r(2, 0) / (2.0 * x), 0.0]
        } else if y >= z {
            [r(1, 0) / (2.0 * y), y, r(2, 1) / (2.0 * y), 0.0]
        } else {
            [r(2, 0) / (2.0 * z), r(2, 1) / (2.0 * z), z, 0.0]
        }
    };
    let take = |channels: &mut Vec<AnimChannel>, path: AnimPath| channels.iter().position(|ch| ch.joint == root && ch.path == path && !ch.times.is_empty()).map(|i| channels.remove(i));
    let (own_t, own_r) = (take(channels, AnimPath::Translation), take(channels, AnimPath::Rotation));
    let mut times: Vec<f32> = mover.iter().flat_map(|m| m.times.iter().copied()).chain(own_t.iter().chain(own_r.iter()).flat_map(|ch| ch.times.iter().copied())).collect();
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-5);
    let (mut tv, mut rv) = (Vec::with_capacity(times.len()), Vec::with_capacity(times.len()));
    for &t in &times {
        let (p, q) = crate::anim::mover_at(&mover, t);
        let t0 = own_t.as_ref().map_or(rest_t, |ch| sample(ch, t));
        let r0 = own_r.as_ref().map_or(rest_q, |ch| sample(ch, t));
        let l = r0.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
        let moved = rotate(q, [t0[0], t0[1], t0[2]]);
        tv.push([p[0] + moved[0], p[1] + moved[1], p[2] + moved[2], 0.0]);
        rv.push(mul(q, r0.map(|x| x / l)));
    }
    channels.push(AnimChannel { joint: root, path: AnimPath::Translation, times: times.clone(), values: tv });
    channels.push(AnimChannel { joint: root, path: AnimPath::Rotation, times, values: rv });
    let (p, q) = crate::anim::mover_at(&mover, c.duration);
    Some(((p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt(), 2.0 * q[2].atan2(q[3]).to_degrees()))
}

/// Attached accessories (a watch, a ring) are modelled at their own root
/// bone (`Watch_Root`, at the authoring origin under the feet) and carry
/// attach bones under the body's bones (`Watch_L_Wrist` under the wrist)
/// that no vertex uses. The game moves the root onto an attach bone.
/// Given a part's joints (names, parents, bind positions in model space),
/// which of them its vertices use, and the centre of its vertices, returns
/// (root, attach bone) when the part is such an accessory: every used bone
/// has one name prefix that is not the body's, the root is the topmost
/// ancestor with that prefix, the vertices lie at the root (within 25 cm)
/// and the attach bone (unused, same prefix, not under the root) at least
/// 30 cm from it. The left attach bone is taken when there are two.
pub fn accessory_attach(names: &[&str], parents: &[Option<usize>], pos: &[[f32; 3]], used: &[bool], centre: [f32; 3]) -> Option<(usize, usize)> {
    let n = names.len().min(parents.len()).min(pos.len()).min(used.len());
    let prefix = |i: usize| names[i].split('_').next().unwrap_or("");
    let first = (0..n).find(|&i| used[i])?;
    let pre = prefix(first);
    if pre.is_empty() || ["SKEL", "BM", "MH", "RB", "PH", "GM", "SEC", "FACIAL"].contains(&pre) || (0..n).any(|i| used[i] && prefix(i) != pre) {
        return None;
    }
    let mut root = first;
    while let Some(p) = parents[root].filter(|&p| p < n && prefix(p) == pre) {
        root = p;
    }
    let under_root = |mut i: usize| {
        for _ in 0..=n {
            if i == root {
                return true;
            }
            match parents[i].filter(|&p| p < n) {
                Some(p) => i = p,
                None => return false,
            }
        }
        false
    };
    let mut attach: Vec<usize> = (0..n).filter(|&i| !used[i] && prefix(i) == pre && !under_root(i)).collect();
    attach.sort_by_key(|&i| (!names[i].contains("_L_"), i));
    let &at = attach.first()?;
    let d = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
    if d(centre, pos[root]) > 0.25 || d(pos[at], pos[root]) < 0.3 {
        return None;
    }
    Some((root, at))
}

/// Put each attached accessory among `groups` (`accessory_attach`) on its
/// attach bone: its root bone becomes a child of the attach bone, and the
/// root and the bones under it are moved by bind(attach) * bind(root)^-1 in
/// the rest pose, so the accessory sits on the body and follows that bone
/// in animations. The inverse bind matrices are unchanged. Returns
/// (part, root bone, attach bone) per accessory placed.
fn attach_accessories(joints: &mut [Joint], groups: &[NodeGroup]) -> Vec<(String, String, String)> {
    let names: Vec<String> = joints.iter().map(|j| j.name.clone()).collect();
    let mut placed = Vec::new();
    for g in groups {
        let mut used = vec![false; joints.len()];
        let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
        for p in &g.prims {
            for (j, w) in [(&p.joints, &p.weights), (&p.joints1, &p.weights1)].into_iter().filter_map(|(j, w)| j.as_ref().zip(w.as_ref())) {
                for (j, w) in j.iter().zip(w).flat_map(|(a, b)| a.iter().zip(b)) {
                    if *w > 0 {
                        if let Some(u) = used.get_mut(*j as usize) {
                            *u = true;
                        }
                    }
                }
            }
            for q in &p.positions {
                for c in 0..3 {
                    lo[c] = lo[c].min(q[c]);
                    hi[c] = hi[c].max(q[c]);
                }
            }
        }
        if lo[0] > hi[0] {
            continue;
        }
        let centre = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5, (lo[2] + hi[2]) * 0.5];
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let parents: Vec<Option<usize>> = joints.iter().map(|j| j.parent).collect();
        let pos: Vec<[f32; 3]> = joints.iter().map(|j| [j.bind[12], j.bind[13], j.bind[14]]).collect();
        let Some((root, at)) = accessory_attach(&refs, &parents, &pos, &used, centre) else { continue };
        if joints[root].parent == Some(at) {
            continue;
        }
        let t = crate::gltf::mat_mul(&joints[at].pose.unwrap_or(joints[at].bind), &crate::drawable::affine_inverse(&joints[root].bind));
        if t.iter().any(|x| !x.is_finite()) {
            continue;
        }
        let under = |mut i: usize| {
            for _ in 0..=parents.len() {
                if i == root {
                    return true;
                }
                match parents[i] {
                    Some(p) => i = p,
                    None => return false,
                }
            }
            false
        };
        for i in (0..joints.len()).filter(|&i| under(i)) {
            let m = joints[i].pose.unwrap_or(joints[i].bind);
            joints[i].pose = Some(crate::gltf::mat_mul(&t, &m));
        }
        joints[root].parent = Some(at);
        placed.push((g.name.clone(), names[root].clone(), names[at].clone()));
    }
    placed
}

/// What `hide_inserts` did to one anatomical insert.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertHiding {
    pub part: String,
    /// Vertices without a region that took the nearest body skin vertex's.
    pub inherited: usize,
    /// Triangles hidden by the hide masks of its layer.
    pub masked: usize,
    /// Triangles hidden because a garment lies over most of it.
    pub covered: usize,
}

/// Gate footwear-sourced cross-layer hide masks (`PartLayer::feet_masks`) on
/// non-skin garments by the maximum Z height (RAGE Z-up) of worn footwear
/// meshes (`pedlook::slot_of(name) == "feet"`).
///
/// Regular tucked-in trousers whose culled regions sit inside the boot shaft
/// remain 100% culled, while alternate-cut trousers (`*_alt_*`) whose boot-cull
/// region extends above the boot rim keep vertices above the footwear top so
/// no floating knee-to-boot gap appears.
pub fn cull_footwear_masks(groups: &mut [NodeGroup], layers: &HashMap<String, crate::export::PartLayer>) -> Vec<(String, usize)> {
    let footwear_top_z: Option<f32> = groups
        .iter()
        .filter(|g| crate::pedlook::slot_of(&g.name) == "feet")
        .flat_map(|g| &g.prims)
        .flat_map(|p| &p.positions)
        .map(|pos| pos[2])
        .filter(|z| z.is_finite())
        .reduce(f32::max);
    let mut out = Vec::new();
    for g in groups.iter_mut() {
        let Some(pl) = layers.get(&g.name.to_ascii_lowercase()) else { continue };
        if !pl.garment || pl.feet_masks.is_empty() {
            continue;
        }
        let hide: Vec<bool> = (0..256u32).map(|n| n != 0 && pl.feet_masks.iter().any(|k| crate::wardrobe::mask_has(k, n))).collect();
        let mut hidden = 0usize;
        for p in &mut g.prims {
            let Some(r) = p.regions.as_ref() else { continue };
            let pos = &p.positions;
            let gone = |i: u32| {
                let idx = i as usize;
                r.get(idx).is_some_and(|rv| hide[rv[0] as usize])
                    && footwear_top_z.is_none_or(|top| pos.get(idx).is_some_and(|v| v[2] <= top))
            };
            let before = p.indices.len();
            p.indices = p.indices.chunks_exact(3).filter(|t| !t.iter().all(|&i| gone(i))).flatten().copied().collect();
            hidden += (before - p.indices.len()) / 3;
        }
        if hidden > 0 {
            out.push((g.name.clone(), hidden));
        }
    }
    out
}

/// Keep the anatomical inserts (the genitals, the nipples: skin meshes drawn
/// over the body skin) under clothes, as the viewer does:
/// - An insert vertex without a region takes the region of the nearest
///   vertex of a body skin part of the same layer, so the worn items' hide
///   masks for that layer (`hidden`, by lower-case part name) hide it with
///   the skin around it. The male genitals carry no regions at all.
/// - An insert stands out of the body, so a loose garment (a towel) whose
///   masks leave the skin under it can still let it through: the insert
///   goes whole when, for half or more of its vertices, a surface point of
///   a garment that hides its layer lies within 9 mm of the line along the
///   vertex normal, from 30 mm inside to 50 mm outside.
///
/// `layers` holds the parts' layer facts by lower-case name. By nearness,
/// not the game's own data.
pub fn hide_inserts(groups: &mut [NodeGroup], layers: &HashMap<String, crate::export::PartLayer>, hidden: &HashMap<String, (Vec<String>, Vec<String>)>) -> Vec<InsertHiding> {
    let info = |g: &NodeGroup| layers.get(&g.name.to_ascii_lowercase()).cloned();
    let inserts: Vec<usize> = (0..groups.len()).filter(|&i| info(&groups[i]).is_some_and(|l| l.insert)).collect();
    let mut out = Vec::new();
    for gi in inserts {
        let Some(me) = info(&groups[gi]) else { continue };
        let mut res = InsertHiding { part: groups[gi].name.clone(), inherited: 0, masked: 0, covered: 0 };
        // donors: body skin vertices of the insert's layer that carry a region
        let donors: Vec<([f32; 3], u8)> = groups
            .iter()
            .enumerate()
            .filter(|(i, g)| *i != gi && info(g).is_some_and(|l| !l.insert && !l.garment && l.layer == me.layer))
            .flat_map(|(_, g)| &g.prims)
            .flat_map(|p| p.positions.iter().zip(p.regions.iter().flatten()).filter(|(_, r)| r[0] != 0).map(|(q, r)| (*q, r[0])))
            .collect();
        if !donors.is_empty() {
            for p in &mut groups[gi].prims {
                let n = p.positions.len();
                let regions = p.regions.get_or_insert_with(|| vec![[0; 4]; n]);
                regions.resize(n, [0; 4]);
                for (q, r) in p.positions.iter().zip(regions.iter_mut()).filter(|(_, r)| r[0] == 0) {
                    let d = |a: &[f32; 3]| (a[0] - q[0]).powi(2) + (a[1] - q[1]).powi(2) + (a[2] - q[2]).powi(2);
                    if let Some(z) = donors.iter().min_by(|a, b| d(&a.0).total_cmp(&d(&b.0))).map(|x| x.1) {
                        r[0] = z;
                        res.inherited += 1;
                    }
                }
            }
        }
        // the hide masks of its layer
        if let Some((own, _)) = hidden.get(&groups[gi].name.to_ascii_lowercase()) {
            let hide: Vec<bool> = (0..256u32).map(|n| n != 0 && own.iter().any(|k| crate::wardrobe::mask_has(k, n))).collect();
            for p in &mut groups[gi].prims {
                let Some(r) = p.regions.as_ref() else { continue };
                let gone = |i: u32| r.get(i as usize).is_some_and(|r| hide[r[0] as usize]);
                let before = p.indices.len();
                p.indices = p.indices.chunks_exact(3).filter(|t| !t.iter().all(|&i| gone(i))).flatten().copied().collect();
                res.masked += (before - p.indices.len()) / 3;
            }
        }
        // a garment over most of it
        let grid = {
            let cover: Vec<&TriPrim> = groups.iter().enumerate().filter(|(i, g)| *i != gi && info(g).is_some_and(|l| l.garment && l.hides.contains(&me.layer))).flat_map(|(_, g)| &g.prims).collect();
            CoverGrid::new(&cover)
        };
        if let Some(grid) = grid {
            let (mut n, mut hit) = (0usize, 0usize);
            for p in &groups[gi].prims {
                let Some(nrm) = p.normals.as_ref() else { continue };
                for (q, v) in p.positions.iter().zip(nrm) {
                    n += 1;
                    hit += grid.covered(*q, *v, 0.03) as usize;
                }
            }
            if n > 0 && hit * 2 >= n {
                for p in &mut groups[gi].prims {
                    res.covered += p.indices.len() / 3;
                    p.indices.clear();
                }
            }
        }
        out.push(res);
    }
    out
}

/// Points on garment surfaces, about 8 mm apart, in 2 cm cells.
struct CoverGrid {
    grid: HashMap<(i32, i32, i32), Vec<[f32; 3]>>,
}

impl CoverGrid {
    const CELL: f32 = 0.02;
    const STEP: f32 = 0.008;

    fn key(p: [f32; 3]) -> (i32, i32, i32) {
        ((p[0] / Self::CELL).floor() as i32, (p[1] / Self::CELL).floor() as i32, (p[2] / Self::CELL).floor() as i32)
    }

    /// None when the primitives have no triangles.
    fn new(prims: &[&TriPrim]) -> Option<CoverGrid> {
        let mut grid: HashMap<(i32, i32, i32), Vec<[f32; 3]>> = HashMap::new();
        let len = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
        for p in prims {
            for t in p.indices.chunks_exact(3) {
                let (Some(&a), Some(&b), Some(&c)) = (p.positions.get(t[0] as usize), p.positions.get(t[1] as usize), p.positions.get(t[2] as usize)) else { continue };
                let n = ((len(a, b).max(len(a, c)).max(len(b, c)) / Self::STEP).ceil() as usize).clamp(1, 40);
                for i in 0..=n {
                    for j in 0..=(n - i) {
                        let (u, v) = (i as f32 / n as f32, j as f32 / n as f32);
                        let q: [f32; 3] = std::array::from_fn(|k| a[k] + (b[k] - a[k]) * u + (c[k] - a[k]) * v);
                        grid.entry(Self::key(q)).or_default().push(q);
                    }
                }
            }
        }
        (!grid.is_empty()).then_some(CoverGrid { grid })
    }

    /// A garment surface point within 9 mm of the line through `p` along
    /// `n`, between `inside` inside and 50 mm outside.
    fn covered(&self, p: [f32; 3], n: [f32; 3], inside: f32) -> bool {
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if l < 1e-6 {
            return false;
        }
        let n = n.map(|x| x / l);
        let k = Self::key(p);
        for x in -3..=3 {
            for y in -3..=3 {
                for z in -3..=3 {
                    let Some(v) = self.grid.get(&(k.0 + x, k.1 + y, k.2 + z)) else { continue };
                    for g in v {
                        let d = [g[0] - p[0], g[1] - p[1], g[2] - p[2]];
                        let along = d[0] * n[0] + d[1] * n[1] + d[2] * n[2];
                        let side = [d[0] - n[0] * along, d[1] - n[1] * along, d[2] - n[2] * along];
                        if (-inside..=0.05).contains(&along) && side[0] * side[0] + side[1] * side[1] + side[2] * side[2] < 0.009 * 0.009 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// Per-LOD geometry complexity metrics of a drawable's non-part models:
/// `(internal_lod, vertex_count_sum, index_buffer_bytes, vertex_buffer_bytes)`.
pub(crate) fn drawable_lod_metrics(info: &crate::drawable::DrawableInfo) -> Vec<(usize, u64, u64, u64)> {
    let mut by_lod: BTreeMap<usize, (u64, u64, u64)> = BTreeMap::new();
    for m in info.models.iter().filter(|m| !m.part && !m.geometries.is_empty()) {
        let acc = by_lod.entry(m.lod).or_default();
        for &gi in &m.geometries {
            let Some(g) = info.geometries.get(gi) else { continue };
            if let Some(vb) = info.buffers.get(g.vertex_buffer) {
                acc.0 += vb.mesh_blob.as_ref().and_then(|h| h.vertex_count_guess).unwrap_or(0) as u64;
                acc.2 += vb.bytes;
            }
            if let Some(ib) = info.buffers.get(g.index_buffer) {
                acc.1 += ib.bytes;
            }
        }
    }
    by_lod.into_iter().map(|(lod, (v, ib, vb))| (lod, v, ib, vb)).collect()
}

/// Rank `(item, internal_lod, verts, ib_bytes, vb_bytes, entry_usize, entry_off)`
/// candidates from highest detail (LOD 0) to lowest detail.
///
/// Sorting by per-LOD vertex and buffer size rather than total entry `usize`
/// handles `packs.rpf` parts where the 2-LOD mid copy is slightly larger on
/// disk than the 1-LOD high copy (`bootsankle` and similar).
pub fn rank_lod_variants<T: Copy>(variants: &[(T, usize, u64, u64, u64, u64, u64)]) -> Vec<(T, usize)> {
    let mut ranked = variants.to_vec();
    ranked.sort_by(|a, b| {
        (b.2, b.3, b.4, b.5, std::cmp::Reverse(b.6))
            .cmp(&(a.2, a.3, a.4, a.5, std::cmp::Reverse(a.6)))
    });
    ranked.into_iter().map(|(item, lod, ..)| (item, lod)).collect()
}

/// Inspect all `copies` of a drawable and return `(entry, internal_lod)` ranked
/// from highest detail (LOD 0) to lowest detail.
pub(crate) fn rank_entries_lods<'a>(a: &ArchiveInfo, copies: &[&'a Entry]) -> Vec<(&'a Entry, usize)> {
    let mut variants = Vec::new();
    for &c in copies {
        if let Ok(r) = crate::resource::Resource::load(&a.path, c) {
            let info = crate::drawable::describe(&r);
            let metrics = drawable_lod_metrics(&info);
            if metrics.is_empty() {
                variants.push((c, 0, 0, 0, 0, c.usize, c.off));
            } else {
                for (ilod, verts, ib, vb) in metrics {
                    variants.push((c, ilod, verts, ib, vb, c.usize, c.off));
                }
            }
        }
    }
    if variants.is_empty() {
        return copies.first().map(|&c| vec![(c, 0)]).unwrap_or_default();
    }
    rank_lod_variants(&variants)
}

/// All `(entry, internal_lod)` levels of a character or animal part `e` in
/// `ix`, ordered from highest detail (LOD 0) to lowest detail. Ped and animal
/// parts in `packs.rpf` typically store 3 entries under the same name: high
/// (LOD 0), mid (LOD 1 + LOD 2), and low (LOD 3).
pub fn part_lod_chain<'a>(a: &ArchiveInfo, ix: &'a ArchiveIndex, e: &'a Entry) -> Vec<(&'a Entry, usize)> {
    if crate::packparts::is_pack_key(e.off) {
        if let Some(copies) = crate::packparts::loaded().and_then(|t| t.copies_of(e)) {
            let refs: Vec<&Entry> = copies.iter().collect();
            return rank_entries_lods(a, &refs);
        }
        return rank_entries_lods(a, &[e]);
    }
    let Some(name) = e.name.as_deref() else {
        return rank_entries_lods(a, &[e]);
    };
    let lname = name.to_ascii_lowercase();
    let copies: Vec<&Entry> = ix
        .entries
        .iter()
        .filter(|c| c.rtype.as_deref() == Some("dr") && c.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&lname)))
        .collect();
    if copies.is_empty() {
        rank_entries_lods(a, &[e])
    } else {
        rank_entries_lods(a, &copies)
    }
}

/// Maximum number of available LOD levels across `parts` (at least 1).
pub fn outfit_available_lods(a: &ArchiveInfo, ix: &ArchiveIndex, parts: &[&Entry]) -> usize {
    parts
        .iter()
        .map(|e| {
            let ap = crate::packparts::archive_of(a, e);
            part_lod_chain(&ap, ix, e).len()
        })
        .max()
        .unwrap_or(1)
        .max(1)
}

/// Write one rigged GLB of `parts` at the LOD selected by `o.lod` (default LOD 0)
/// at `out`. Textures go to `<out folder>/textures/`. Each clip becomes one
/// glTF animation, named `<dictionary>/<clip>`. With `anim_only` the GLB holds
/// the skeleton and the animations without meshes or textures. Returns the JSON
/// report.
pub fn export_outfit(a: &ArchiveInfo, parts: &[&Entry], name: &str, out: &Path, o: &ExportOptions, clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)], anim_only: bool, in_place: bool) -> Result<serde_json::Value> {
    let lod = o.lod.resolve_levels(1)[0];
    export_outfit_lod(a, None, parts, lod, name, out, o, clips, anim_only, in_place)
}

/// Like [`export_outfit`], exporting a specific logical `lod` level (0 = highest
/// detail). When `ix` is `Some`, each part resolves its full multi-entry LOD
/// chain across same-name copies in `packs.rpf` (LOD 0 = high, LOD 1-2 = mid,
/// LOD 3 = low); parts with fewer LODs fall back to their lowest available LOD.
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod(a: &ArchiveInfo, ix: Option<&ArchiveIndex>, parts: &[&Entry], lod: usize, name: &str, out: &Path, o: &ExportOptions, clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)], anim_only: bool, in_place: bool) -> Result<serde_json::Value> {
    export_outfit_lod_posed(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, None, &[])
}

/// Like [`export_outfit_lod`], optionally applying a manual [`crate::pedpose::PedPose`]
/// to the skeleton (and on top of clip rotation channels) and setting default
/// glTF morph-target weights (`expr`, also baked into `--obj` exports).
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_posed(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
) -> Result<serde_json::Value> {
    export_outfit_lod_with_under(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, pose, expr, &[])
}

/// Target skeleton mode for character outfit exports (`sixng outfit --rig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RigMode {
    /// Full native RAGE skeleton (`SKEL_*`, `BM_*`, `GM_*`, `MH_*`, `RB_*`, `FACIAL_*`, etc.).
    #[default]
    Native,
    /// Native deform/morph skeleton with zero-weight gameplay, camera, holster,
    /// and IK clutter (`PH_*`, `OH_*`, `HH_*`, `XH_*`, `EO_*`, `IK_*`, etc.)
    /// pruned without baking body-shape offsets or collapsing `BM_*`/`GM_*`.
    Clean,
    /// Clean humanoid skeleton (~68 core `SKEL_*` bones) for Blender Rigify,
    /// Mixamo, Unity Humanoid, and Unreal: bakes active body-shape / `BM_*` /
    /// `GM_*` deformation into rest-pose geometry & morph targets, normalizes
    /// kept `SKEL_*` bind matrices to unit scale, and merges all helper bone
    /// weights onto their nearest kept `SKEL_*` ancestor (top-4 `JOINTS_0`).
    Simple,
    /// Baked body-shape skeleton keeping deformation helper/corrective bones
    /// (`SKEL_*`, `MH_*`, `RB_*`, `FB_*`, plus actively skinned bend-joint
    /// `GM_*` volume helpers): bakes active `BM_*` / `GM_*` body-shape &
    /// garment-morph deformation into rest-pose geometry & morph targets,
    /// normalizes kept bind matrices to unit scale, drops zero-weight gameplay
    /// clutter (`PH_*`, `OH_*`, `HH_*`, `XH_*`, `EO_*`, `IK_*`, etc.), and
    /// preserves up to 8 skin influences per vertex.
    BakedHelpers,
}

impl RigMode {
    pub fn parse(s: &str) -> Result<RigMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "native" | "full" => Ok(RigMode::Native),
            "clean" | "raw-clean" | "raw_clean" | "native-clean" | "native_clean" => Ok(RigMode::Clean),
            "simple" | "skel" | "humanoid" => Ok(RigMode::Simple),
            "helpers" | "baked-helpers" | "baked_helpers" | "simple-helpers" | "simple_helpers" => Ok(RigMode::BakedHelpers),
            other => bail!("unknown --rig mode {other:?} (expected `native`, `clean`, `helpers`, or `simple`)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RigMode::Native => "native",
            RigMode::Clean => "clean",
            RigMode::Simple => "simple",
            RigMode::BakedHelpers => "helpers",
        }
    }
}

/// Summary returned by [`simplify_rig`].
#[derive(Debug, Clone)]
pub struct SimpleRigReport {
    pub original_joints: usize,
    pub kept_joints: usize,
    pub baked_body_shape: bool,
    pub baked_head_skin_rage: Option<[f32; 16]>,
    pub baked_head_skin_gltf: Option<[f32; 16]>,
    /// All non-identity bind-to-pose skinning matrices (`P_i * B_i^-1`, RAGE
    /// Z-up) baked out by [`simplify_rig_with`], keyed by `meta7a::joaat(name)`
    /// (with duplicate `.N` suffixes also registered under their base name).
    /// Used by `--hair` to deform multi-bone garment fur into the baked shape.
    pub baked_skin_by_hash_rage: std::collections::HashMap<u32, [f32; 16]>,
    pub remapped_primitives: usize,
}

/// True for the core humanoid `SKEL_*` bones kept by [`RigMode::Simple`]
/// (~68 bones on retail GTA VI human skeletons: root, pelvis, spine, neck,
/// head, clavicles, arms, hands, 5 fingers, legs, feet, and main toes —
/// excluding `BM_`/`MH_`-parented shoulder correctives and secondary little toes).
pub fn is_simple_skel_bone(name: &str) -> bool {
    if !name.starts_with("SKEL_") {
        return false;
    }
    !matches!(
        name,
        "SKEL_L_Acromion"
            | "SKEL_R_Acromion"
            | "SKEL_L_Scapula"
            | "SKEL_R_Scapula"
            | "SKEL_L_Collarbone"
            | "SKEL_R_Collarbone"
            | "SKEL_L_Toe10"
            | "SKEL_L_Toe20"
            | "SKEL_R_Toe10"
            | "SKEL_R_Toe20"
    )
}

/// True for deformation skeleton and corrective/helper bones unconditionally
/// kept by [`RigMode::BakedHelpers`]: `SKEL_*`, `MH_*` (muscle/corrective
/// helpers), `RB_*` (roll bones), and `FB_*` (facial/eye/teeth/jaw bones).
///
/// Drops gameplay/camera/holster/IK non-deformation clutter (`PH_*`, `OH_*`,
/// `HH_*`, `XH_*`, `EO_*`, `IK_*`, `LOC_*`, `GRP_*`, `Camera_*`, `Capsule_*`,
/// etc.) as well as static `BM_*` body-morph and general `GM_*` garment-morph
/// layers (actively skinned elbow/knee [`is_gm_joint_volume_bone`] helpers are
/// retained selectively by [`simplify_rig_with`]).
pub fn is_baked_helper_bone(name: &str) -> bool {
    name.starts_with("SKEL_")
        || name.starts_with("MH_")
        || name.starts_with("RB_")
        || name.starts_with("FB_")
}

/// True for garment-morph bend-joint volume-helper bones (`GM_*`, excluding
/// `GM_CULL_*`, across elbows, wrists/forearms, knees, calves/ankles, upper
/// thighs, pelvis, and shoulders, including `.N` merged duplicates). Retained
/// by [`RigMode::BakedHelpers`] only when actively skinned to at least one mesh
/// vertex so sleeves, pant cuffs, and major joints deform smoothly without
/// adding unused clutter.
pub fn is_gm_joint_volume_bone(name: &str) -> bool {
    if !name.starts_with("GM_") || name.starts_with("GM_CULL_") {
        return false;
    }
    [
        "_Elbow",
        "_Knee",
        "_Thigh01",
        "_ThighButt",
        "_Pelvis",
        "_Delt",
        "_Armpit",
        "_Trap",
        "_UpperArm01",
        "_Forearm01",
        "_Forearm02",
        "_Wrist",
        "_Calf01",
        "_Calf02",
        "_Ankle",
    ]
    .iter()
    .any(|tok| name.contains(tok))
}

/// Non-deformation cosmetic/accessory/genital `MH_*` tokens excluded from
/// pruned `GM_*` proximity collapse targets (must stay 1:1 with
/// `scripts/blender_simplify_armature.py::COSMETIC_MH_EXCLUDED_TOKENS`).
const COSMETIC_MH_EXCLUDED_TOKENS: &[&str] = &[
    "bracelet",
    "necklace",
    "beltloop",
    "watch",
    "ring",
    "earring",
    "pierc",
    "glass",
    "holster",
    "penis",
    "testicle",
    "vagina",
    "genital",
    "hair",
    "ponytail",
    "cloth",
    "bag",
    "strap",
    "pocket",
    "weapon",
    "prop",
    "attach",
    "camera",
    "capsule",
    "cull",
    "nipple",
    "breast",
];

/// Max 3D bind-pose distance (metres) for collapsing a pruned `GM_*` bone onto
/// a nearby same-side anatomical deformation helper (`RB_*` / anatomical `MH_*`).
const GM_PROXIMITY_HELPER_MAX_DIST: f32 = 0.14;

/// Tight 3D bind-pose distance (metres) within which a strictly closer kept
/// `SKEL_*` bone overrides an anatomical helper target for a pruned `GM_*` bone.
const GM_PROXIMITY_SKEL_OVERRIDE_DIST: f32 = 0.04;

/// True for anatomical deformation helper bones (`RB_*` roll bones and
/// anatomical muscle/joint `MH_*` helpers, excluding cosmetic/accessory/genital
/// `MH_*` anchors like bracelets, necklaces, belt loops, and holsters).
pub fn is_anatomical_deform_helper(name: &str) -> bool {
    if name.starts_with("RB_") {
        return true;
    }
    if !name.starts_with("MH_") {
        return false;
    }
    let low = name.to_ascii_lowercase();
    !COSMETIC_MH_EXCLUDED_TOKENS.iter().any(|tok| low.contains(tok))
}

/// Strip merged-part `.N` numeric suffix (e.g. `GM_U01_L_Elbow_CB.3` -> `GM_U01_L_Elbow_CB`).
fn strip_numeric_dup_suffix(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => name,
    }
}

/// Infer anatomical side (`Some('L')`, `Some('R')`, or `None` for center) from a
/// `GM_*` / `RB_*` / `MH_*` / `SKEL_*` bone name, including lateral suffixes
/// (`_L`, `_LB`, `_LF`, `_R`, `_RB`, `_RF`) on center-prefixed `GM_*_C_*` bones.
fn bone_anatomical_side(name: &str) -> Option<char> {
    let base = strip_numeric_dup_suffix(name);
    if base.contains("_L_") {
        return Some('L');
    }
    if base.contains("_R_") {
        return Some('R');
    }
    if base.starts_with("GM_") {
        if base.ends_with("_L") || base.ends_with("_LB") || base.ends_with("_LF") {
            return Some('L');
        }
        if base.ends_with("_R") || base.ends_with("_RB") || base.ends_with("_RF") {
            return Some('R');
        }
    }
    None
}

/// True when `helper_side` is a valid L/R-symmetric match for `gm_side`:
/// - Center `GM_*` (`None`) matches ONLY center helpers (`None`) so spine/chest
///   bones never snap asymmetrically to a left or right helper.
/// - Lateral `GM_*` (`Some('L')` / `Some('R')`) matches same-side helpers or
///   center helpers, never the opposite side.
fn helper_side_compatible(gm_side: Option<char>, helper_side: Option<char>) -> bool {
    match gm_side {
        None => helper_side.is_none(),
        Some(s) => helper_side.is_none() || helper_side == Some(s),
    }
}

/// Pick the best kept target index (in `new_joints`) for a pruned `GM_*` bone in
/// [`RigMode::BakedHelpers`]:
/// 1. If the nearest kept hierarchical ancestor is already an anatomical helper
///    (`RB_*` / anatomical `MH_*`), preserve it (`_Thigh02` -> `RB_*_Thigh03`).
/// 2. Otherwise search kept same-side anatomical helpers within
///    [`GM_PROXIMITY_HELPER_MAX_DIST`]; collapse to the closest helper unless a
///    kept `SKEL_*` bone is strictly closer AND within
///    [`GM_PROXIMITY_SKEL_OVERRIDE_DIST`].
/// 3. If no compatible helper is within range, fall back to `ancestor_new`.
fn pick_pruned_gm_target(
    gm_idx: usize,
    ancestor_old: Option<usize>,
    ancestor_new: usize,
    joints: &[Joint],
    kept_old: &[usize],
) -> usize {
    if let Some(a_old) = ancestor_old {
        if is_anatomical_deform_helper(&joints[a_old].name) {
            return ancestor_new;
        }
    }
    let gm_pos = glam::Mat4::from_cols_array(&joints[gm_idx].bind).w_axis.truncate();
    if !gm_pos.is_finite() {
        return ancestor_new;
    }
    let gm_side = bone_anatomical_side(&joints[gm_idx].name);

    // Best compatible anatomical deformation helper (preferring exact side match on ties)
    let mut best_helper: Option<(usize, f32, bool)> = None;
    let mut best_skel: Option<(usize, f32)> = None;
    for (ni, &old_j) in kept_old.iter().enumerate() {
        let j = &joints[old_j];
        let pos = glam::Mat4::from_cols_array(&j.bind).w_axis.truncate();
        if !pos.is_finite() {
            continue;
        }
        let d = gm_pos.distance(pos);
        if is_anatomical_deform_helper(&j.name) {
            let h_side = bone_anatomical_side(&j.name);
            if !helper_side_compatible(gm_side, h_side) {
                continue;
            }
            let exact_side = gm_side.is_some() && h_side == gm_side;
            let better = match best_helper {
                None => true,
                Some((_, bd, bexact)) => {
                    d + 1e-4 < bd || ((d - bd).abs() <= 1e-4 && exact_side && !bexact)
                }
            };
            if better {
                best_helper = Some((ni, d, exact_side));
            }
        } else if j.name.starts_with("SKEL_") && j.name != "SKEL_ROOT" {
            let s_side = bone_anatomical_side(&j.name);
            if !helper_side_compatible(gm_side, s_side) {
                continue;
            }
            if best_skel.is_none_or(|(_, bd)| d < bd) {
                best_skel = Some((ni, d));
            }
        }
    }

    let anc_dist = ancestor_old
        .map(|a| glam::Mat4::from_cols_array(&joints[a].bind).w_axis.truncate())
        .filter(|p| p.is_finite())
        .map(|p| gm_pos.distance(p))
        .unwrap_or(f32::INFINITY);

    if let Some((s_new, s_dist)) = best_skel {
        if s_dist <= GM_PROXIMITY_SKEL_OVERRIDE_DIST
            && s_dist + 1e-4 < anc_dist
            && best_helper.is_none_or(|(_, h_dist, _)| s_dist < h_dist)
        {
            return s_new;
        }
    }
    if let Some((h_new, h_dist, _)) = best_helper {
        if h_dist <= GM_PROXIMITY_HELPER_MAX_DIST {
            return h_new;
        }
    }
    ancestor_new
}

/// True for body-morph neck/shoulder trapezius bridge bones (`BM_*` containing
/// `_Trapezius`, i.e. `BM_L_Trapezius` and `BM_R_Trapezius`). Retained by
/// [`RigMode::BakedHelpers`] only when actively skinned to at least one mesh
/// vertex, reparenting cleanly onto `SKEL_{L,R}_Clavicle` with body-shape pose
/// baked and bind transforms orthonormalized.
pub fn is_bm_joint_volume_bone(name: &str) -> bool {
    name.starts_with("BM_") && name.contains("_Trapezius")
}

/// True for native deformation, morph, and facial bones kept unconditionally
/// by [`RigMode::Clean`] (before also keeping any actively skinned accessory
/// bones and required ancestor joints).
pub fn is_clean_native_bone(name: &str) -> bool {
    name.starts_with("SKEL_")
        || name.starts_with("BM_")
        || name.starts_with("GM_")
        || name.starts_with("MH_")
        || name.starts_with("RB_")
        || name.starts_with("FB_")
        || name.starts_with("SEC_")
        || name.starts_with("EarRig_")
        || name.starts_with("EarJaw_")
        || name.starts_with("FACIAL_")
}

/// Orthonormalize a column-major 4x4 matrix to unit scale (`[1, 1, 1]`, right-handed
/// rotation) while preserving its exact translation column.
fn orthonormalize_bind(m: glam::Mat4) -> glam::Mat4 {
    use glam::{Mat4, Vec3};
    let x = m.x_axis.truncate();
    let y = m.y_axis.truncate();
    let t = m.w_axis.truncate();
    let ex = if x.length_squared() > 1e-12 { x.normalize() } else { Vec3::X };
    let y_orth = y - ex * y.dot(ex);
    let ey = if y_orth.length_squared() > 1e-12 {
        y_orth.normalize()
    } else {
        let alt = if ex.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
        (alt - ex * alt.dot(ex)).normalize()
    };
    let ez = ex.cross(ey).normalize();
    Mat4::from_cols(ex.extend(0.0), ey.extend(0.0), ez.extend(0.0), t.extend(1.0))
}

/// Quantize up to 4 non-negative weights into `u8` values summing to exactly 255
/// (largest-remainder rounding).
fn quantize_weights_255(raw: &[(u16, f32)]) -> ([u16; 4], [u8; 4]) {
    let mut js = [0u16; 4];
    let mut ws = [0u8; 4];
    let total: f32 = raw.iter().take(4).map(|x| x.1.max(0.0)).sum();
    if total <= 0.0 {
        ws[0] = 255;
        return (js, ws);
    }
    let k = raw.len().min(4);
    let mut floors = [0u32; 4];
    let mut frac = [0.0f32; 4];
    let mut sum = 0u32;
    for i in 0..k {
        js[i] = raw[i].0;
        let scaled = (raw[i].1.max(0.0) / total) * 255.0;
        let f = scaled.floor() as u32;
        floors[i] = f;
        frac[i] = scaled - f as f32;
        sum += f;
    }
    let mut order = [0usize, 1, 2, 3];
    order[..k].sort_by(|&a, &b| frac[b].total_cmp(&frac[a]));
    let mut rem = 255u32.saturating_sub(sum);
    let mut idx = 0;
    while rem > 0 && k > 0 {
        let slot = order[idx % k];
        if floors[slot] < 255 {
            floors[slot] += 1;
            rem -= 1;
        }
        idx += 1;
    }
    for i in 0..k {
        ws[i] = floors[i] as u8;
    }
    (js, ws)
}

/// Quantize up to 8 sorted `(joint, weight)` influences to integer bytes summing
/// to 255 across `(JOINTS_0, WEIGHTS_0, JOINTS_1, WEIGHTS_1)` via largest-remainder
/// rounding.
fn quantize_weights_8(raw: &[(u16, f32)]) -> ([u16; 4], [u8; 4], [u16; 4], [u8; 4]) {
    let mut js0 = [0u16; 4];
    let mut ws0 = [0u8; 4];
    let mut js1 = [0u16; 4];
    let mut ws1 = [0u8; 4];
    let total: f32 = raw.iter().take(8).map(|x| x.1.max(0.0)).sum();
    if total <= 0.0 {
        ws0[0] = 255;
        return (js0, ws0, js1, ws1);
    }
    let k = raw.len().min(8);
    let mut js = [0u16; 8];
    let mut floors = [0u32; 8];
    let mut fracs = [(0usize, 0.0f32); 8];
    let mut sum = 0u32;
    for i in 0..k {
        js[i] = raw[i].0;
        let scaled = (raw[i].1.max(0.0) / total) * 255.0;
        let fl = (scaled.floor() as u32).min(255);
        floors[i] = fl;
        fracs[i] = (i, scaled - fl as f32);
        sum += fl;
    }
    let rem = 255u32.saturating_sub(sum) as usize;
    fracs[..k].sort_by(|a, b| b.1.total_cmp(&a.1));
    for &(idx, _) in fracs[..k].iter().take(rem) {
        floors[idx] += 1;
    }
    for i in 0..4.min(k) {
        js0[i] = js[i];
        ws0[i] = floors[i] as u8;
    }
    for i in 4..k {
        js1[i - 4] = js[i];
        ws1[i - 4] = floors[i] as u8;
    }
    (js0, ws0, js1, ws1)
}

/// Convert a full RAGE character skeleton into a clean ~68-bone `SKEL_*`
/// humanoid rig (`RigMode::Simple`). See [`simplify_rig_with`].
pub fn simplify_rig(groups: &mut [NodeGroup], joints: &mut Vec<Joint>) -> Option<SimpleRigReport> {
    simplify_rig_with(groups, joints, RigMode::Simple)
}

/// Bake active `BM_*` / `GM_*` body-shape deformation into rest-pose geometry
/// and orthonormalize kept bind transforms while preserving deformation helper
/// bones (`SKEL_*`, `MH_*`, `RB_*`, `FB_*`, plus actively skinned elbow/knee
/// `GM_*` volume helpers) (`RigMode::BakedHelpers`).
pub fn bake_rig_with_helpers(groups: &mut [NodeGroup], joints: &mut Vec<Joint>) -> Option<SimpleRigReport> {
    simplify_rig_with(groups, joints, RigMode::BakedHelpers)
}

/// Prune unskinned gameplay, camera, holster, and IK clutter joints from a
/// native RAGE skeleton (`RigMode::Clean`) without baking body-shape offsets or
/// modifying vertex geometry, weights, or kept joint `bind`/`pose` transforms.
///
/// Keeps all native deformation/morph bones ([`is_clean_native_bone`]), any
/// actively skinned joint (`w > 0` in `JOINTS_0`/`JOINTS_1`), and every
/// ancestor joint required to preserve kept bone parent chains.
pub fn clean_rig(groups: &mut [NodeGroup], joints: &mut Vec<Joint>) -> Option<SimpleRigReport> {
    let old_n = joints.len();
    if old_n == 0 || !joints.iter().any(|j| is_simple_skel_bone(&j.name)) {
        return None;
    }
    let mut skinned = vec![false; old_n];
    for g in groups.iter() {
        for p in &g.prims {
            if let Some(js) = &p.joints {
                for (vi, j4) in js.iter().enumerate() {
                    let w4 = p.weights.as_ref().and_then(|w| w.get(vi)).copied().unwrap_or([255, 0, 0, 0]);
                    for k in 0..4 {
                        if w4[k] > 0 && (j4[k] as usize) < old_n {
                            skinned[j4[k] as usize] = true;
                        }
                    }
                }
            }
            if let (Some(js1), Some(ws1)) = (&p.joints1, &p.weights1) {
                for (j4, w4) in js1.iter().zip(ws1.iter()) {
                    for k in 0..4 {
                        if w4[k] > 0 && (j4[k] as usize) < old_n {
                            skinned[j4[k] as usize] = true;
                        }
                    }
                }
            }
        }
    }
    let mut keep = vec![false; old_n];
    for (i, j) in joints.iter().enumerate() {
        if is_clean_native_bone(&j.name) || skinned[i] {
            keep[i] = true;
        }
    }
    // Ancestor closure: preserve every parent chain of kept bones so world
    // transforms (`parent * local`) remain bit-exact without baking.
    for i in 0..old_n {
        if !keep[i] {
            continue;
        }
        let mut cur = joints[i].parent;
        let mut steps = 0usize;
        while let Some(p) = cur {
            if steps > old_n || p >= old_n {
                break;
            }
            if keep[p] {
                break;
            }
            keep[p] = true;
            cur = joints[p].parent;
            steps += 1;
        }
    }
    let mut old_to_new: Vec<Option<usize>> = vec![None; old_n];
    let mut new_joints: Vec<Joint> = Vec::with_capacity(old_n);
    for (i, j) in joints.iter().enumerate() {
        if keep[i] {
            old_to_new[i] = Some(new_joints.len());
            new_joints.push(Joint { name: j.name.clone(), parent: j.parent, bind: j.bind, pose: j.pose });
        }
    }
    if new_joints.is_empty() {
        return None;
    }
    for j in &mut new_joints {
        j.parent = j.parent.and_then(|p| old_to_new.get(p).copied().flatten());
    }
    let mut remapped_primitives = 0usize;
    for g in groups.iter_mut() {
        for p in &mut g.prims {
            let mut touched = false;
            if let Some(js) = &mut p.joints {
                touched = true;
                for j4 in js.iter_mut() {
                    for ji in j4.iter_mut() {
                        if (*ji as usize) < old_n {
                            *ji = old_to_new[*ji as usize].unwrap_or(0) as u16;
                        }
                    }
                }
            }
            if let Some(js1) = &mut p.joints1 {
                touched = true;
                for j4 in js1.iter_mut() {
                    for ji in j4.iter_mut() {
                        if (*ji as usize) < old_n {
                            *ji = old_to_new[*ji as usize].unwrap_or(0) as u16;
                        }
                    }
                }
            }
            if touched {
                remapped_primitives += 1;
            }
        }
    }
    let kept_joints = new_joints.len();
    *joints = new_joints;
    Some(SimpleRigReport {
        original_joints: old_n,
        kept_joints,
        baked_body_shape: false,
        baked_head_skin_rage: None,
        baked_head_skin_gltf: None,
        baked_skin_by_hash_rage: std::collections::HashMap::new(),
        remapped_primitives,
    })
}

/// Shared body-shape bake & skeleton simplification pass for [`RigMode::Simple`],
/// [`RigMode::BakedHelpers`], and non-baking [`RigMode::Clean`]:
/// - [`RigMode::Clean`]: delegates to [`clean_rig`] (prunes unskinned gameplay
///   clutter only, without baking geometry or modifying `bind`/`pose`).
/// - [`RigMode::Simple`] / [`RigMode::BakedHelpers`]:
///   1. Bakes each old joint's bind-to-pose delta `P_i * B_i^-1` (active
///      body-shape, `BM_*`, `GM_*`) into skinned vertex positions, normals
///      (inverse-transpose), tangents, and facial/jaw morph-target deltas.
///   2. Orthonormalizes kept bind matrices at their shaped joint pivots
///      (`pose = None`, unit scale `[1, 1, 1]`).
///   3. Merges collapsed joint weights onto their nearest kept ancestor (top-4
///      `JOINTS_0` in `Simple`; up to top-8 `JOINTS_0`+`JOINTS_1` in `BakedHelpers`).
///
/// Returns `None` (leaving `groups` and `joints` unchanged) if `mode` is
/// [`RigMode::Native`] or if the skeleton has no core `SKEL_*` humanoid bones.
pub fn simplify_rig_with(groups: &mut [NodeGroup], joints: &mut Vec<Joint>, mode: RigMode) -> Option<SimpleRigReport> {
    simplify_rig_impl(groups, joints, mode, None, &mut None)
}

/// OBSCURA patch A: [`simplify_rig_with`] that, in [`RigMode::BakedHelpers`]
/// with `sec_roles = Some(role per group)`, also keeps the four breast `SEC_*`
/// joints and runs [`crate::obscura::transfer_bust_weights`]. With `None` it
/// is exactly [`simplify_rig_with`].
pub fn simplify_rig_with_secondary(
    groups: &mut [NodeGroup],
    joints: &mut Vec<Joint>,
    mode: RigMode,
    sec_roles: Option<&[crate::obscura::PartRole]>,
) -> (Option<SimpleRigReport>, Option<crate::obscura::SecondaryReport>) {
    let mut sec = None;
    let rep = simplify_rig_impl(groups, joints, mode, sec_roles, &mut sec);
    (rep, sec)
}

fn simplify_rig_impl(
    groups: &mut [NodeGroup],
    joints: &mut Vec<Joint>,
    mode: RigMode,
    sec_roles: Option<&[crate::obscura::PartRole]>,
    sec_out: &mut Option<crate::obscura::SecondaryReport>,
) -> Option<SimpleRigReport> {
    use glam::{Mat3, Mat4, Vec3};
    if mode == RigMode::Native {
        return None;
    }
    if mode == RigMode::Clean {
        return clean_rig(groups, joints);
    }
    let old_n = joints.len();
    if old_n == 0 || !joints.iter().any(|j| is_simple_skel_bone(&j.name)) {
        return None;
    }
    let mut skinned_joints: Vec<bool> = Vec::new();
    if mode == RigMode::BakedHelpers {
        skinned_joints.resize(old_n, false);
        for g in groups.iter() {
            for p in &g.prims {
                if let Some(js) = &p.joints {
                    for (vi, j4) in js.iter().enumerate() {
                        let w4 = p.weights.as_ref().and_then(|w| w.get(vi)).copied().unwrap_or([255, 0, 0, 0]);
                        for k in 0..4 {
                            if w4[k] > 0 && (j4[k] as usize) < old_n {
                                skinned_joints[j4[k] as usize] = true;
                            }
                        }
                    }
                }
                if let (Some(js1), Some(ws1)) = (&p.joints1, &p.weights1) {
                    for (j4, w4) in js1.iter().zip(ws1.iter()) {
                        for k in 0..4 {
                            if w4[k] > 0 && (j4[k] as usize) < old_n {
                                skinned_joints[j4[k] as usize] = true;
                            }
                        }
                    }
                }
            }
        }
    }
    // OBSCURA patch A (`--keep-secondary`): also keep the four breast `SEC_*` joints in helpers mode.
    let keep_sec = mode == RigMode::BakedHelpers && sec_roles.is_some();
    let mut keep_new: Vec<Option<usize>> = vec![None; old_n];
    let mut kept_old: Vec<usize> = Vec::new();
    for (i, j) in joints.iter().enumerate() {
        let keep = match mode {
            RigMode::Simple => is_simple_skel_bone(&j.name),
            RigMode::BakedHelpers => {
                is_baked_helper_bone(&j.name)
                    || (keep_sec && crate::obscura::is_breast_secondary(&j.name))
                    || ((is_gm_joint_volume_bone(&j.name) || is_bm_joint_volume_bone(&j.name))
                        && skinned_joints[i])
            }
            RigMode::Native | RigMode::Clean => unreachable!(),
        };
        if keep {
            keep_new[i] = Some(kept_old.len());
            kept_old.push(i);
        }
    }
    if kept_old.is_empty() {
        return None;
    }
    let root_new = joints
        .iter()
        .enumerate()
        .find_map(|(i, j)| (j.name == "SKEL_ROOT").then(|| keep_new[i]).flatten())
        .unwrap_or(0);
    let toe_l_new = joints
        .iter()
        .enumerate()
        .find_map(|(i, j)| (j.name == "SKEL_L_Toe0").then(|| keep_new[i]).flatten());
    let toe_r_new = joints
        .iter()
        .enumerate()
        .find_map(|(i, j)| (j.name == "SKEL_R_Toe0").then(|| keep_new[i]).flatten());

    // Map every old joint to its target kept SKEL_* joint.
    let mut old_to_new: Vec<usize> = vec![root_new; old_n];
    for i in 0..old_n {
        if let Some(ni) = keep_new[i] {
            old_to_new[i] = ni;
            continue;
        }
        if matches!(joints[i].name.as_str(), "SKEL_L_Toe10" | "SKEL_L_Toe20") {
            if let Some(t) = toe_l_new {
                old_to_new[i] = t;
                continue;
            }
        }
        if matches!(joints[i].name.as_str(), "SKEL_R_Toe10" | "SKEL_R_Toe20") {
            if let Some(t) = toe_r_new {
                old_to_new[i] = t;
                continue;
            }
        }
        let mut cur = joints[i].parent;
        let mut steps = 0usize;
        let mut ancestor_old: Option<usize> = None;
        let mut ancestor_new = root_new;
        while let Some(p) = cur {
            if steps > old_n {
                break;
            }
            if let Some(ni) = keep_new[p] {
                ancestor_old = Some(p);
                ancestor_new = ni;
                break;
            }
            cur = joints[p].parent;
            steps += 1;
        }
        old_to_new[i] = if mode == RigMode::BakedHelpers
            && joints[i].name.starts_with("GM_")
            && !joints[i].name.starts_with("GM_CULL_")
        {
            pick_pruned_gm_target(i, ancestor_old, ancestor_new, joints, &kept_old)
        } else {
            ancestor_new
        };
    }

    // Bind-to-pose skinning delta S_i = P_i * B_i^-1 for every old joint (RAGE Z-up).
    let mut skin_mats: Vec<Mat4> = Vec::with_capacity(old_n);
    let mut any_delta = false;
    for j in joints.iter() {
        let b = Mat4::from_cols_array(&j.bind);
        let p = j.pose.map(|m| Mat4::from_cols_array(&m)).unwrap_or(b);
        let s = if j.pose.is_some() && b.determinant().abs() > 1e-12 {
            let m = p * b.inverse();
            if m.is_finite() { m } else { Mat4::IDENTITY }
        } else {
            Mat4::IDENTITY
        };
        if !s.abs_diff_eq(Mat4::IDENTITY, 1e-5) {
            any_delta = true;
        }
        skin_mats.push(s);
    }

    // Capture BM_Head (or SKEL_Head) baked head skin transform for `--hair` alignment.
    let head_old = joints
        .iter()
        .position(|j| j.name == "BM_Head")
        .or_else(|| joints.iter().position(|j| j.name == "SKEL_Head"));
    let baked_head_skin_rage = head_old
        .map(|i| skin_mats[i])
        .filter(|m| !m.abs_diff_eq(Mat4::IDENTITY, 1e-4))
        .map(|m| m.to_cols_array());
    let baked_head_skin_gltf = baked_head_skin_rage.map(|m| crate::gltf::yup_mat(&m));
    let mut baked_skin_by_hash_rage: std::collections::HashMap<u32, [f32; 16]> = Default::default();
    if any_delta {
        for (j, s) in joints.iter().zip(skin_mats.iter()) {
            if s.is_finite() && !s.abs_diff_eq(Mat4::IDENTITY, 1e-5) {
                let arr = s.to_cols_array();
                baked_skin_by_hash_rage.insert(crate::meta7a::joaat(&j.name), arr);
                if let Some((base, _)) = j.name.split_once('.') {
                    baked_skin_by_hash_rage.entry(crate::meta7a::joaat(base)).or_insert(arr);
                }
            }
        }
    }

    // Bake skin_mats into geometry + morph deltas and merge weights onto kept SKEL_* joints.
    let mut remapped_primitives = 0usize;
    for g in groups.iter_mut() {
        for p in &mut g.prims {
            let (Some(js0), Some(ws0)) = (p.joints.as_mut(), p.weights.as_mut()) else {
                continue;
            };
            let nverts = p.positions.len();
            if js0.len() != nverts || ws0.len() != nverts {
                continue;
            }
            let js1 = p.joints1.as_ref().filter(|v| v.len() == nverts);
            let ws1 = p.weights1.as_ref().filter(|v| v.len() == nverts);
            let mut lin3: Vec<Mat3> = if any_delta && (!p.morphs.is_empty() || p.normals.is_some() || p.tangents.is_some()) {
                Vec::with_capacity(nverts)
            } else {
                Vec::new()
            };
            let mut acc: Vec<(u16, f32)> = Vec::with_capacity(8);
            let keep_8 = mode == RigMode::BakedHelpers;
            let mut out_j1: Vec<[u16; 4]> = if keep_8 { vec![[0u16; 4]; nverts] } else { Vec::new() };
            let mut out_w1: Vec<[u8; 4]> = if keep_8 { vec![[0u8; 4]; nverts] } else { Vec::new() };
            let mut any_j1 = false;
            for v in 0..nverts {
                let mut m_cols = [glam::Vec4::ZERO; 4];
                let mut w_sum = 0.0f32;
                acc.clear();
                let mut add_inf = |j: u16, w: u8| {
                    if w == 0 || (j as usize) >= old_n {
                        return;
                    }
                    let wf = w as f32;
                    w_sum += wf;
                    if any_delta {
                        let sm = skin_mats[j as usize];
                        m_cols[0] += sm.x_axis * wf;
                        m_cols[1] += sm.y_axis * wf;
                        m_cols[2] += sm.z_axis * wf;
                        m_cols[3] += sm.w_axis * wf;
                    }
                    let target = old_to_new[j as usize] as u16;
                    if let Some(slot) = acc.iter_mut().find(|x| x.0 == target) {
                        slot.1 += wf;
                    } else {
                        acc.push((target, wf));
                    }
                };
                for k in 0..4 {
                    add_inf(js0[v][k], ws0[v][k]);
                }
                if let (Some(j1), Some(w1)) = (js1, ws1) {
                    for k in 0..4 {
                        add_inf(j1[v][k], w1[v][k]);
                    }
                }
                if any_delta {
                    let mv = if w_sum > 0.0 {
                        let inv = 1.0 / w_sum;
                        Mat4::from_cols(m_cols[0] * inv, m_cols[1] * inv, m_cols[2] * inv, m_cols[3] * inv)
                    } else {
                        Mat4::IDENTITY
                    };
                    let pos = Vec3::from_array(p.positions[v]);
                    p.positions[v] = mv.transform_point3(pos).to_array();
                    if !lin3.is_empty() || !p.morphs.is_empty() || p.normals.is_some() || p.tangents.is_some() {
                        lin3.push(Mat3::from_mat4(mv));
                    }
                }
                acc.sort_by(|a, b| b.1.total_cmp(&a.1));
                if acc.is_empty() {
                    js0[v] = [root_new as u16, 0, 0, 0];
                    ws0[v] = [255, 0, 0, 0];
                } else if keep_8 && acc.len() > 4 {
                    let (nj0, nw0, nj1, nw1) = quantize_weights_8(&acc);
                    js0[v] = nj0;
                    ws0[v] = nw0;
                    if nw1.iter().any(|&w| w > 0) {
                        out_j1[v] = nj1;
                        out_w1[v] = nw1;
                        any_j1 = true;
                    }
                } else {
                    let (nj, nw) = quantize_weights_255(&acc);
                    js0[v] = nj;
                    ws0[v] = nw;
                }
            }
            if any_j1 {
                p.joints1 = Some(out_j1);
                p.weights1 = Some(out_w1);
            } else {
                p.joints1 = None;
                p.weights1 = None;
            }
            if any_delta && lin3.len() == nverts {
                if let Some(norms) = p.normals.as_mut().filter(|n| n.len() == nverts) {
                    for (n, m3) in norms.iter_mut().zip(&lin3) {
                        let nv = Vec3::from_array(*n);
                        let nmat = if m3.determinant().abs() > 1e-10 { m3.inverse().transpose() } else { *m3 };
                        let out = nmat * nv;
                        if out.length_squared() > 1e-12 {
                            *n = out.normalize().to_array();
                        }
                    }
                }
                if let Some(tans) = p.tangents.as_mut().filter(|t| t.len() == nverts) {
                    for (t, m3) in tans.iter_mut().zip(&lin3) {
                        let tv = Vec3::new(t[0], t[1], t[2]);
                        let out = *m3 * tv;
                        if out.length_squared() > 1e-12 {
                            let u = out.normalize();
                            let w = if m3.determinant() < 0.0 { -t[3] } else { t[3] };
                            *t = [u.x, u.y, u.z, w];
                        }
                    }
                }
                for (_, deltas) in &mut p.morphs {
                    if deltas.len() == nverts {
                        for (d, m3) in deltas.iter_mut().zip(&lin3) {
                            if *d != [0.0, 0.0, 0.0] {
                                *d = (*m3 * Vec3::from_array(*d)).to_array();
                            }
                        }
                    }
                }
            }
            remapped_primitives += 1;
        }
    }

    // Build clean kept SKEL_* skeleton with unit-scale orthonormal bind transforms and no pose offset.
    let mut new_joints: Vec<Joint> = Vec::with_capacity(kept_old.len());
    for &oi in &kept_old {
        let j = &joints[oi];
        let mut parent_new = None;
        let mut cur = j.parent;
        let mut steps = 0usize;
        while let Some(p) = cur {
            if steps > old_n {
                break;
            }
            if let Some(ni) = keep_new[p] {
                parent_new = Some(ni);
                break;
            }
            cur = joints[p].parent;
            steps += 1;
        }
        let posed = Mat4::from_cols_array(&j.pose.unwrap_or(j.bind));
        let clean_bind = orthonormalize_bind(posed).to_cols_array();
        new_joints.push(Joint { name: j.name.clone(), parent: parent_new, bind: clean_bind, pose: None });
    }
    // OBSCURA patch A: clip-channel plan from the real frame changes, then the bust weight transfer.
    let sec_plan = keep_sec.then(|| crate::obscura::secondary_channel_plan(joints, &new_joints, &kept_old));
    *joints = new_joints;
    if let (Some(roles), Some(channel_plan)) = (sec_roles.filter(|_| keep_sec), sec_plan) {
        let transfer = crate::obscura::transfer_bust_weights(groups, joints, roles);
        let role_names = |r: crate::obscura::PartRole| groups.iter().zip(roles).filter(|(_, x)| **x == r).map(|(g, _)| g.name.clone()).collect::<Vec<_>>();
        let (body_parts, garment_parts) = (role_names(crate::obscura::PartRole::BodySkin), role_names(crate::obscura::PartRole::BustGarment));
        *sec_out = Some(crate::obscura::SecondaryReport {
            kept_joints: joints.iter().filter(|j| crate::obscura::is_breast_secondary(&j.name)).map(|j| j.name.clone()).collect(),
            eligible_pair: !body_parts.is_empty() && !garment_parts.is_empty(),
            body_parts,
            garment_parts,
            transfer,
            channel_plan,
        });
    }

    Some(SimpleRigReport {
        original_joints: old_n,
        kept_joints: joints.len(),
        baked_body_shape: any_delta,
        baked_head_skin_rage,
        baked_head_skin_gltf,
        baked_skin_by_hash_rage,
        remapped_primitives,
    })
}

/// Unshape `head.pos` (glTF Y-up) by the inverse of `baked_head_skin_gltf`
/// so `hairexport::tag_uv_set` matches neutral groom roots against a head mesh
/// whose body-shape `BM_Head` transform was baked by [`RigMode::Simple`].
pub fn unshape_head_uvs_for_hair(head: &mut crate::hairexport::HeadUvs, baked_head_skin_gltf: &[f32; 16]) {
    let m = glam::Mat4::from_cols_array(baked_head_skin_gltf);
    if m.determinant().abs() <= 1e-12 {
        return;
    }
    let inv = m.inverse();
    for p in &mut head.pos {
        *p = inv.transform_point3(glam::Vec3::from_array(*p)).to_array();
    }
}

/// Bake `baked_head_skin_rage` (RAGE Z-up) directly into a head/facial
/// [`crate::gltf::StrandPrim`]'s rest-pose positions (and scale `_WIDTH` by
/// the cube root of its volume determinant) so `.hair.glb` aligns 1:1 with a
/// `--rig simple` model whose `BM_Head` scale/offset was baked into rest geometry.
pub fn bake_head_skin_into_strands(prims: &mut [crate::gltf::StrandPrim], baked_head_skin_rage: &[f32; 16]) {
    let m = glam::Mat4::from_cols_array(baked_head_skin_rage);
    let det = glam::Mat3::from_mat4(m).determinant().abs();
    let w_scale = if det > 1e-9 { det.cbrt() } else { 1.0 };
    for sp in prims {
        for p in &mut sp.positions {
            *p = m.transform_point3(glam::Vec3::from_array(*p)).to_array();
        }
        if (w_scale - 1.0).abs() > 1e-4 {
            for (name, vals) in &mut sp.attrs {
                if name == "_WIDTH" {
                    for v in vals {
                        *v *= w_scale;
                    }
                }
            }
        }
    }
}

/// Like [`export_outfit_lod_posed`], also baking painted hair/brow under-layers
/// (`under`) onto exported head diffuse textures and writing standalone UV0
/// scalp/brow overlay PNGs plus raw `mask`/`direction`/`detail` maps into
/// `<out>/textures/ttpf/`.
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_with_under(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
    under: &[crate::hairtone::UnderPaint],
) -> Result<serde_json::Value> {
    export_outfit_lod_with_rig(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, pose, expr, under, RigMode::Native)
}

/// Like [`export_outfit_lod_with_under`], selecting the target skeleton mode
/// (`rig`: [`RigMode::Native`] or [`RigMode::Simple`]).
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_with_rig(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
    under: &[crate::hairtone::UnderPaint],
    rig: RigMode,
) -> Result<serde_json::Value> {
    export_outfit_lod_full(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, pose, expr, under, rig, None)
}

/// Full outfit exporter: like [`export_outfit_lod_with_rig`], optionally also
/// exporting worn garments' `phVerletCloth` soft-body meshes (pin weights,
/// stretch/shear/bend Verlet constraints, aligned to active `GM_*`/`BM_*` body
/// shape and `--pose`) plus bone-attached `char_bipedbounds_*` & body collision
/// capsules when `cloth_out = Some((work_dir, cloth_glb_path))`.
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_full(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
    under: &[crate::hairtone::UnderPaint],
    rig: RigMode,
    cloth_out: Option<(&Path, &Path)>,
) -> Result<serde_json::Value> {
    export_outfit_lod_complete(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, pose, expr, under, rig, cloth_out, &[])
}

/// Complete outfit exporter: like [`export_outfit_lod_full`], also baking
/// retail ped skin overlays (`skin_overlays`: `(zone, OverlayLayer)` pairs
/// from `skinoverlay`) onto matching skin parts (`0` = head, `1` = upper body
/// + nipples, `2` = lower body + genitals) and multi-zone hair under-layers
/// (`under`: head scalp/brows + upper/lower body hair).
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_complete(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
    under: &[crate::hairtone::UnderPaint],
    rig: RigMode,
    cloth_out: Option<(&Path, &Path)>,
    skin_overlays: &[(u8, crate::skinoverlay::OverlayLayer)],
) -> Result<serde_json::Value> {
    export_outfit_lod_complete_with_baked_skins(a, ix, parts, lod, name, out, o, clips, anim_only, in_place, pose, expr, under, rig, cloth_out, skin_overlays, None)
}

/// Like [`export_outfit_lod_complete`], optionally writing all non-identity
/// RAGE-space body-shape skinning matrices baked out by `Simple` / `BakedHelpers`
/// into `baked_skins_out` (for `--hair` multi-bone garment fur deformation).
#[allow(clippy::too_many_arguments)]
pub fn export_outfit_lod_complete_with_baked_skins(
    a: &ArchiveInfo,
    ix: Option<&ArchiveIndex>,
    parts: &[&Entry],
    lod: usize,
    name: &str,
    out: &Path,
    o: &ExportOptions,
    clips: &[(&crate::anim::ClipDictionary, &crate::anim::Clip)],
    anim_only: bool,
    in_place: bool,
    pose: Option<&crate::pedpose::PedPose>,
    expr: &[(String, f32)],
    under: &[crate::hairtone::UnderPaint],
    rig: RigMode,
    cloth_out: Option<(&Path, &Path)>,
    skin_overlays: &[(u8, crate::skinoverlay::OverlayLayer)],
    baked_skins_out: Option<&mut std::collections::HashMap<u32, glam::Mat4>>,
) -> Result<serde_json::Value> {
    if parts.is_empty() {
        bail!("no parts selected");
    }
    // OBSCURA switches (patches A and B), read once for this export.
    let sw = crate::obscura::current();
    let anim_morphs = anim_only && sw.anim_morphs;
    if anim_morphs && out.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("obj")) {
        bail!("--anim-morphs writes a GLB; OBJ output cannot hold animation");
    }
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let mut o = o.clone();
    o.out = dir.clone();
    // Apply per-character mouth/teeth shape presets (`Mouth_Shapes_*` + `Teeth_Shapes_Male`)
    // from the outfit's head / eyes `20e0f6ed` asset-registry `179c8d5c` tags so shared
    // `teethmodular_*` meshes fit inside sculpted heads even on neutral bodies or custom `--body-shape`.
    let part_names: Vec<&str> = parts.iter().filter_map(|e| e.name.as_deref()).collect();
    for (k, v) in crate::bodyshape::head_mouth_teeth_controls(&crate::export::game_root(a), &part_names) {
        if !o.body_shape.iter().any(|(ek, _)| ek == &k) {
            o.body_shape.push((k, v));
        }
    }
    if anim_only {
        o.png = false;
        o.dds = false;
        o.skip_embedded_textures = true;
    }
    let mut groups: Vec<NodeGroup> = Vec::new();
    let mut materials = Vec::new();
    let mut part_joints: Vec<Vec<Joint>> = Vec::new();
    let mut reports = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut max_available_lods = 1usize;
    let mut under_report: Option<serde_json::Value> = None;
    let mut part_roles: Vec<crate::obscura::PartRole> = Vec::new(); // OBSCURA patch A, one per group
    let main = a;
    for e in parts {
        // a content-pack part (the anatomical inserts, `packparts`) is read from its own archive
        let a = &*crate::packparts::archive_of(main, e);
        let chain: Vec<(&Entry, usize)> = match ix {
            Some(ix) => part_lod_chain(a, ix, e),
            None if crate::packparts::is_pack_key(e.off) => {
                if let Some(copies) = crate::packparts::loaded().and_then(|t| t.copies_of(e)) {
                    let refs: Vec<&Entry> = copies.iter().collect();
                    rank_entries_lods(a, &refs)
                } else {
                    rank_entries_lods(a, &[e])
                }
            }
            None => rank_entries_lods(a, &[e]),
        };
        let avail = chain.len().max(1);
        max_available_lods = max_available_lods.max(avail);
        let actual_lod = lod.min(avail - 1);
        let (chosen, want_ilod) = chain.get(actual_lod).copied().unwrap_or((*e, 0));
        let mut item = ExportedItem { id: chosen.id.clone(), archive: a.id.clone(), kind: chosen.kind.name(), rtype: chosen.rtype.clone(), name: chosen.name.clone(), status: "ok".into(), files: vec![], error: None, warnings: vec![] };
        if actual_lod != lod {
            item.warnings.push(format!("requested LOD {lod}; part has {avail} LOD(s), exported LOD {actual_lod}"));
        }
        let r = crate::resource::Resource::load(&a.path, chosen)?;
        let info = crate::drawable::describe(&r);
        let mut b = crate::export::build_drawable(a, chosen, &r, &info, &dir, false, &o, &mut item);
        let pname = chosen.name.clone().unwrap_or_else(|| chosen.id.clone());
        let (source_lod, mut prims) = crate::export::pick_lod_prims(&mut b.lod_groups, want_ilod);
        // worn under something: the triangles whose vertices all lie in
        // regions the other parts hide (skin, and clothes drawn as their
        // `_cull_00` twin)
        let mut hidden_tris = 0;
        // Keep pre-cull indices for texture-space skin-overlay baking so hidden
        // regions (e.g. feet inside boots) do not leave a sharp UV cutoff in
        // exported `*_skinov_*.png` maps.
        let unculled_indices: Vec<Vec<u32>> = if !skin_overlays.is_empty() && o.png && !anim_only {
            prims.iter().map(|p| p.indices.clone()).collect()
        } else {
            Vec::new()
        };
        if let Some((own, waist)) = o.part_hidden.get(&pname.to_ascii_lowercase()) {
            let hide: Vec<bool> = (0..256u32).map(|n| n != 0 && own.iter().any(|k| crate::wardrobe::mask_has(k, n))).collect();
            let hide2: Vec<bool> = (0..256u32).map(|n| n != 0 && waist.iter().any(|k| crate::wardrobe::mask_has(k, n))).collect();
            for p in &mut prims {
                let Some(r) = p.regions.as_ref() else { continue };
                let gone = |i: u32| r.get(i as usize).is_some_and(|r| hide[r[0] as usize] || hide2[r[1] as usize]);
                let before = p.indices.len();
                p.indices = p.indices.chunks_exact(3).filter(|t| !t.iter().all(|&i| gone(i))).flatten().copied().collect();
                hidden_tris += (before - p.indices.len()) / 3;
            }
        }
        let off = materials.len();
        let part_zone = crate::hairtone::part_skin_zone(&pname, "");
        // Short per-part tag so two parts sharing a base diffuse/normal PNG
        // (e.g. `feet_*_nude_cull` + `bodygenitalsgen_*`, or `hand_*_nude_cull`
        // + `bodynipplesgen_*`) never overwrite each other's baked textures.
        let part_tag = (crate::meta7a::joaat(&pname.to_ascii_lowercase()) & 0xffff) as u16;
        // Bake retail ped skin overlays (areolae/nipples, genital pigmentation,
        // freckles, moles, scars) onto matching skin parts in TEXCOORD_2 space.
        if !skin_overlays.is_empty() && o.png && !anim_only {
            if let Some(pz) = part_zone {
                let zone_ovs: Vec<crate::skinoverlay::OverlayLayer> = skin_overlays.iter().filter(|(z, _)| *z == pz).map(|(_, l)| l.clone()).collect();
                if !zone_ovs.is_empty() {
                    let game = crate::export::game_root(main);
                    if let Some(sink) = crate::rawtex::current() {
                        crate::skinoverlay::export_overlay_raw_textures(&sink, &pname, pz, &zone_ovs, &game);
                    }
                    let base_chromo = crate::skinoverlay::get(&game)
                        .map(|t| t.chromophore((o.skin_tone != 0).then_some(o.skin_tone)))
                        .unwrap_or(crate::skinoverlay::DEFAULT_CHROMOPHORE);
                    let fp = crate::skinoverlay::fingerprint(&zone_ovs, base_chromo) as u32;
                    let want_normal = zone_ovs.iter().any(|l| matches!(l.mode, 1 | 2 | 5 | 6 | 8) && l.normal != 0 && l.normal_strength.abs() > 1e-4);
                    let bake_res = crate::export::bake_res();
                    let res_tag = crate::export::bake_res_suffix(bake_res);
                    for (mi, m) in b.materials.iter_mut().enumerate() {
                        let Some(uri) = m.base_color_uri.clone() else { continue };
                        let Some(stem) = uri.strip_suffix(".png") else { continue };
                        let matching: Vec<(usize, &TriPrim)> = prims.iter().enumerate().filter(|(_, p)| p.material == Some(mi) && !p.uvs.is_empty()).collect();
                        if matching.is_empty() {
                            continue;
                        }
                        let base_uv_idx = m.extras["base_uv"].as_u64().unwrap_or(0) as usize;
                        let Ok(img) = image::open(dir.join(&uri)) else { continue };
                        let rgba = img.to_rgba8();
                        let (src_w, src_h) = rgba.dimensions();
                        let (tw, th) = crate::export::bake_target_dims(src_w, src_h, bake_res);
                        let _high_res_guard = crate::export::high_res_bake_guard(tw, th);
                        let (w, h) = (tw as usize, th as usize);
                        let mut px = if (tw, th) != (src_w, src_h) {
                            crate::export::resize_rgba_bilinear(rgba.as_raw(), src_w, src_h, tw, th)
                        } else {
                            rgba.into_raw()
                        };
                        let mut norm_buf = if want_normal {
                            m.normal_uri.as_deref().and_then(|nu| {
                                let nimg = image::open(dir.join(nu)).ok()?.to_rgba8();
                                let (snw, snh) = nimg.dimensions();
                                let (tnw, tnh) = crate::export::bake_target_dims(snw, snh, bake_res);
                                let raw = if (tnw, tnh) != (snw, snh) {
                                    crate::export::resize_normal_rgba(nimg.as_raw(), snw, snh, tnw, tnh)
                                } else {
                                    nimg.into_raw()
                                };
                                Some((nu.to_string(), tnw as usize, tnh as usize, raw.clone(), raw))
                            })
                        } else {
                            None
                        };
                        let mut painted = 0usize;
                        for (pi, p) in matching {
                            let Some(uv_base) = p.uvs.get(base_uv_idx).or_else(|| p.uvs.first()) else { continue };
                            let Some(uv2) = p.uvs.get(2) else { continue };
                            let uv_norm = (base_uv_idx != 0).then(|| p.uvs.first().map(Vec::as_slice)).flatten();
                            let bake_idx = unculled_indices.get(pi).map(Vec::as_slice).unwrap_or(&p.indices);
                            let ntarget = norm_buf.as_mut().map(|(_, nw, nh, _, cur)| crate::skinoverlay::NormalTarget { px: cur, w: *nw, h: *nh });
                            painted += crate::skinoverlay::bake_rgba_ex(&mut px, ntarget, w, h, true, uv_base, uv_norm, uv2, bake_idx, &zone_ovs, base_chromo, &game);
                        }
                        if painted > 0 {
                            let baked_uri = format!("{stem}_skinov_{fp:08x}_{part_tag:04x}{res_tag}.png");
                            if crate::texture::save_png(&dir.join(&baked_uri), &px, w as u32, h as u32).is_ok() {
                                m.base_color_uri = Some(baked_uri.clone());
                                let mut baked_norm: Option<String> = None;
                                if let Some((nu, nw, nh, orig_n, cur_n)) = norm_buf {
                                    if cur_n != orig_n {
                                        if let Some(nstem) = nu.strip_suffix(".png") {
                                            let n_uri = format!("{nstem}_skinov_{fp:08x}_{part_tag:04x}{res_tag}.png");
                                            if crate::texture::save_png(&dir.join(&n_uri), &cur_n, nw as u32, nh as u32).is_ok() {
                                                m.normal_uri = Some(n_uri.clone());
                                                baked_norm = Some(n_uri);
                                            }
                                        }
                                    }
                                }
                                m.extras["skin_overlays"] = serde_json::json!({
                                    "zone": pz,
                                    "baked_diffuse": baked_uri,
                                    "original_diffuse": uri,
                                    "baked_normal": baked_norm,
                                    "layers_baked": painted,
                                });
                            }
                        }
                    }
                }
            }
        }
        // Bake painted hair under-layers onto matching skin diffuse PNGs (zone 0
        // scalp/brows/beard on head, zone 1 chest/armpit hair on upper body,
        // zone 2 leg/genital hair on lower body + genitals). For the head, also
        // export a standalone UV0 RGBA overlay PNG and raw mask/direction/detail PNGs.
        if !under.is_empty() && o.png && !anim_only {
            if let Some(pz) = part_zone {
                let zone_under: Vec<crate::hairtone::UnderPaint> = under.iter().filter(|u| u.layer.zone == pz).cloned().collect();
                if !zone_under.is_empty() {
                    let game = crate::export::game_root(main);
                    if let Some(sink) = crate::rawtex::current() {
                        crate::hairtone::export_under_raw_textures(&sink, &pname, &zone_under, &game);
                    }
                    let fp = crate::hairtone::under_paint_fingerprint(&zone_under) as u32;
                    let raw_meta = if pz == 0 { crate::hairtone::export_under_layer_textures(&dir, &zone_under, &game) } else { Vec::new() };
                    let bake_res = crate::export::bake_res();
                    let res_tag = crate::export::bake_res_suffix(bake_res);
                    for (mi, m) in b.materials.iter_mut().enumerate() {
                        let Some(uri) = m.base_color_uri.clone() else { continue };
                        let Some(stem) = uri.strip_suffix(".png") else { continue };
                        let matching: Vec<&TriPrim> = prims.iter().filter(|p| p.material == Some(mi) && !p.uvs.is_empty()).collect();
                        if matching.is_empty() {
                            continue;
                        }
                        let base_uv_idx = m.extras["base_uv"].as_u64().unwrap_or(0) as usize;
                        let Ok(img) = image::open(dir.join(&uri)) else { continue };
                        let rgba = img.to_rgba8();
                        let (src_w, src_h) = rgba.dimensions();
                        let (tw, th) = crate::export::bake_target_dims(src_w, src_h, bake_res);
                        let _high_res_guard = crate::export::high_res_bake_guard(tw, th);
                        let (w, h) = (tw as usize, th as usize);
                        let mut px = if (tw, th) != (src_w, src_h) {
                            crate::export::resize_rgba_bilinear(rgba.as_raw(), src_w, src_h, tw, th)
                        } else {
                            rgba.into_raw()
                        };
                        let mut overlay = (pz == 0).then(|| vec![0u8; w * h * 4]);
                        let mut painted = 0usize;
                        for p in matching {
                            let Some(uv_base) = p.uvs.get(base_uv_idx).or_else(|| p.uvs.first()) else { continue };
                            let uv_face = p.uvs.get(2).map(Vec::as_slice).unwrap_or(&[]);
                            let uv_scalp = p.uvs.get(3).map(Vec::as_slice).unwrap_or(&[]);
                            painted += crate::hairtone::bake_under_rgba(&mut px, overlay.as_deref_mut(), w, h, true, uv_base, uv_face, uv_scalp, &p.indices, &zone_under, &game);
                        }
                        if painted > 0 {
                            let baked_uri = if pz == 0 {
                                format!("{stem}_hairunder_{fp:08x}{res_tag}.png")
                            } else {
                                format!("{stem}_hairunder_{fp:08x}_{part_tag:04x}{res_tag}.png")
                            };
                            if crate::texture::save_png(&dir.join(&baked_uri), &px, w as u32, h as u32).is_ok() {
                                let overlay_uri = overlay.as_ref().and_then(|ov| {
                                    let u = format!("{stem}_scalp_overlay_{fp:08x}{res_tag}.png");
                                    crate::texture::save_png(&dir.join(&u), ov, w as u32, h as u32).ok().map(|()| u)
                                });
                                m.base_color_uri = Some(baked_uri.clone());
                                let meta = serde_json::json!({
                                    "zone": pz,
                                    "baked_diffuse": baked_uri,
                                    "original_diffuse": uri,
                                    "overlay_png": overlay_uri,
                                    "layers_baked": painted,
                                    "layers": raw_meta,
                                });
                                m.extras["hair_under_layers"] = meta.clone();
                                if pz == 0 && under_report.is_none() {
                                    under_report = Some(meta);
                                }
                            }
                        }
                    }
                }
            }
        }
        for p in &mut prims {
            p.material = p.material.map(|m| m + off);
            p.name = format!("{pname}/{}", p.name);
        }
        let verts: usize = prims.iter().map(|p| p.positions.len()).sum();
        let skinned = prims.iter().any(|p| p.joints.is_some()) && !b.joints.is_empty();
        let mut rep = serde_json::json!({"name": pname, "id": chosen.id, "lod": actual_lod, "available_lods": avail, "source_lod": source_lod, "vertices": verts, "triangles": prims.iter().map(|p| p.indices.len() / 3).sum::<usize>(), "joints": b.joints.len(), "skinned": skinned, "hidden_triangles": hidden_tris, "warnings": item.warnings});
        if !b.garment_rigs.is_empty() {
            rep["garment_rigs"] = serde_json::json!(b.garment_rigs);
        }
        reports.push(rep);
        warnings.extend(item.warnings.iter().map(|w| format!("{pname}: {w}")));
        materials.extend(b.materials.drain(..).map(|mut m| {
            m.name = format!("{pname}/{}", m.name);
            m
        }));
        part_joints.push(if skinned { b.joints } else { Vec::new() });
        part_roles.push(crate::obscura::part_role(&pname, &b.garment_rigs, o.part_layers.get(&pname.to_ascii_lowercase()).map(|pl| pl.garment)));
        groups.push(NodeGroup { name: pname, prims });
    }
    let feet_culled = cull_footwear_masks(&mut groups, &o.part_layers);
    for (r, g) in reports.iter_mut().zip(&groups) {
        if let Some((_, hidden)) = feet_culled.iter().find(|(name, _)| name == &g.name) {
            r["hidden_triangles"] = (r["hidden_triangles"].as_u64().unwrap_or(0) + *hidden as u64).into();
            r["triangles"] = g.prims.iter().map(|p| p.indices.len() / 3).sum::<usize>().into();
        }
    }
    let inserts = hide_inserts(&mut groups, &o.part_layers, &o.part_hidden);
    for (r, g) in reports.iter_mut().zip(&groups) {
        if let Some(x) = inserts.iter().find(|x| x.part == g.name) {
            r["hidden_triangles"] = (r["hidden_triangles"].as_u64().unwrap_or(0) + (x.masked + x.covered) as u64).into();
            r["insert"] = serde_json::json!({"regions_inherited": x.inherited, "masked_triangles": x.masked, "covered_triangles": x.covered});
            r["triangles"] = g.prims.iter().map(|p| p.indices.len() / 3).sum::<usize>().into();
        }
    }
    let (mut joints, maps) = merge_skeletons(&part_joints);
    for (g, map) in groups.iter_mut().zip(&maps) {
        for p in &mut g.prims {
            if map.is_empty() {
                p.joints = None;
                p.joints1 = None;
            } else {
                remap_joints(p, map);
            }
        }
    }
    let attached = attach_accessories(&mut joints, &groups);
    // the head's jaw shape keys on the teeth, tongue and inner mouth
    let jaw_keys = crate::jawkeys::follow_jaw(&mut groups, &joints);
    // Snapshot full GM_*/BM_* skeleton before optional `--rig simple` so companion
    // `--cloth` export preserves exact garment-morph and body-shape alignment.
    let cloth_joints_snap = if cloth_out.is_some() && !anim_only {
        let mut cj: Vec<Joint> = joints.iter().map(|j| Joint { name: j.name.clone(), parent: j.parent, bind: j.bind, pose: j.pose }).collect();
        if let Some(p) = pose.filter(|p| !p.is_zero()) {
            p.apply_to_joints(&mut cj);
        }
        Some(cj)
    } else {
        None
    };
    // Optional `--rig clean` / `--rig helpers` / `--rig simple`.
    let mut sec_report: Option<crate::obscura::SecondaryReport> = None;
    let simple_rig = match rig {
        RigMode::Native => None,
        RigMode::Clean | RigMode::Simple | RigMode::BakedHelpers => {
            let keep_sec = rig == RigMode::BakedHelpers && sw.keep_secondary;
            let (rep, sec) = simplify_rig_with_secondary(&mut groups, &mut joints, rig, keep_sec.then_some(part_roles.as_slice()));
            sec_report = sec;
            if rep.is_none() {
                warnings.push(format!("rig={}: no core SKEL_* humanoid bones found; native skeleton kept", rig.as_str()));
            }
            if let (Some(sr), Some(dst)) = (rep.as_ref(), baked_skins_out) {
                for (&h, arr) in &sr.baked_skin_by_hash_rage {
                    dst.insert(h, glam::Mat4::from_cols_array(arr));
                }
            }
            rep
        }
    };
    let pose_joints_turned = pose.filter(|p| !p.is_zero()).map_or(0, |p| p.apply_to_joints(&mut joints));
    let mut anims = Vec::new();
    let mut clip_reports = Vec::new();
    let female = parts.iter().filter_map(|e| e.name.as_deref()).any(crate::pedskel::is_female_name);
    let mut facial_rigs: Option<Vec<&'static crate::bodyshape::Rig>> = None;
    let mut face_solver: Option<Option<std::sync::Arc<crate::facegraph::FaceSolver>>> = None;
    let mut animal_face_solver: Option<Option<std::sync::Arc<crate::facegraph::AnimalFaceSolver>>> = None;
    let is_animal = parts.iter().filter_map(|e| e.name.as_deref()).any(|n| crate::partskin::animal_root(n).is_some()) || crate::partskin::animal_root(name).is_some();
    let jaw_joint = joints.iter().position(|j| j.name.eq_ignore_ascii_case("FB_Jaw"));
    for &(d, c) in clips {
        if c.kind != 1 {
            bail!("clip {} has type {} (only animation clips, type 1, are decoded)", c.short_name(), c.kind);
        }
        if c.bindings.is_empty() && !c.pending.is_empty() {
            bail!("clip {} of {}: all {} of its animation windows are streamed in dictionaries that are not loaded (a cutscene's `-N` sections: pick it as cin@<scene>/<clip>)", c.short_name(), d.name, c.pending.len());
        }
        if c.bindings.is_empty() {
            bail!("clip {} of {} binds no animation in this dictionary (not decoded yet); pick another clip", c.short_name(), d.name);
        }
        let (mut channels, mut stats) = clip_channels(d, c, &joints);
        // OBSCURA patch A: keep, rebase or drop native keys on kept breast joints.
        if let Some(sr) = &sec_report {
            let (kept, rebased, dropped) = crate::obscura::apply_channel_plan(&mut channels, &sr.channel_plan);
            if kept + rebased + dropped > 0 {
                stats["secondary_channels"] = serde_json::json!({"kept": kept, "rebased": rebased, "dropped": dropped});
                stats["channels"] = channels.len().into();
            }
        }
        let mut morph_channels = Vec::new();
        let has_facial = stats["facial_control_tracks"].as_u64().unwrap_or(0) > 0;
        if has_facial && !is_animal {
            let rigs = facial_rigs.get_or_insert_with(|| load_human_facial_rigs(&crate::export::game_root(a), female));
            if let Some(fr) = add_facial_rigs(&mut channels, d, c, &joints, rigs) {
                stats["facial_rig"] = fr;
                stats["channels"] = channels.len().into();
            }
            let solver = face_solver.get_or_insert_with(|| {
                parts
                    .iter()
                    .filter_map(|e| e.name.as_deref())
                    .find_map(|nm| crate::facegraph::solver_for_head(a, nm, lod > 0))
                    .or_else(|| {
                        parts
                            .iter()
                            .filter_map(|e| e.name.as_deref())
                            .find_map(|nm| crate::facegraph::base_solver_for_head(a, nm, lod > 0))
                    })
            });
            if let Some(solver) = solver.as_deref() {
                let jaw_animated = jaw_joint.is_some_and(|ji| channels.iter().any(|ch| ch.joint == ji));
                if let Some(fe) = add_facial_expressions(&mut morph_channels, &groups, d, c, solver, jaw_animated) {
                    stats["facial_expressions"] = fe;
                }
            }
        } else if is_animal {
            let asolver = animal_face_solver.get_or_insert_with(|| {
                parts
                    .iter()
                    .filter_map(|e| e.name.as_deref())
                    .chain(std::iter::once(name))
                    .find_map(|nm| crate::facegraph::animal_solver_for(a, nm))
            });
            if let Some(asolver) = asolver.as_deref() {
                if let Some(afe) = add_animal_facial_expressions(&mut channels, d, c, &joints, asolver) {
                    stats["animal_facial_expressions"] = afe;
                    stats["channels"] = channels.len().into();
                }
            }
        }
        // the clip's own movement over the ground, on the root joint
        stats["ground_movement"] = match (in_place, if in_place { None } else { add_mover(&mut channels, d, c, &joints) }) {
            (true, _) => serde_json::json!({"applied": false, "note": "left out (--in-place)"}),
            (_, Some((metres, degrees))) => serde_json::json!({"applied": true, "metres": metres, "turn_degrees": degrees, "note": "the mover's absolute translation and rotation since the clip's start, on the root joint's translation and rotation; --in-place leaves it out"}),
            (_, None) => serde_json::json!({"applied": false, "note": "the clip has no mover tracks"}),
        };
        if let Some(p) = pose.filter(|p| !p.is_zero()) {
            p.apply_to_channels(&joints, &mut channels);
        }
        stats["dictionary"] = d.name.clone().into();
        stats["clip"] = c.short_name().into();
        stats["duration"] = c.duration.into();
        if c.sections > 1 || !c.pending.is_empty() {
            stats["sections"] = c.sections.into();
            stats["missing_windows"] = c.pending.len().into();
        }
        stats["frames"] = channels
            .iter()
            .map(|ch| ch.times.len())
            .chain(morph_channels.iter().map(|mc| mc.times.len()))
            .max()
            .unwrap_or(0)
            .into();
        clip_reports.push(stats);
        anims.push(crate::gltf::Animation { name: format!("{}/{}", d.name, c.short_name()), channels, morph_channels });
    }
    // OBSCURA patch F (`--face-layers`): the layer clips' controls merged and solved once, as one animation.
    let face_sw = crate::obscura_face::current();
    let mut face_layer_report: Option<serde_json::Value> = None;
    if let Some(spec) = face_sw.layers.as_deref() {
        let solver = face_solver.clone().flatten();
        let (anim, frep) = crate::obscura_face::layered_animation(spec, clips, &joints, &groups, facial_rigs.as_deref(), solver.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
        anims = vec![anim];
        face_layer_report = Some(frep);
    }
    // one clip: the report as before (an object); several: a list
    let clip_report = match clip_reports.len() {
        0 => serde_json::Value::Null,
        1 => clip_reports.pop().unwrap(),
        _ => serde_json::Value::Array(clip_reports),
    };
    // OBSCURA patch B (`--anim-morphs`): keep the morph-animated meshes so the
    // writer does not drop the facial morph-weight channels with them.
    let mut anim_morph_report: Option<serde_json::Value> = None;
    if anim_only {
        if anim_morphs {
            let kept = crate::obscura::retain_morph_driven(&mut groups, &anims);
            let renamed = crate::obscura::unique_aux_morph_names(&mut groups);
            let normals_repaired = crate::obscura::repair_normals(&mut groups);
            let channels: usize = anims.iter().map(|an| an.morph_channels.len()).sum();
            let renamed_prims: std::collections::BTreeSet<String> = renamed.iter().map(|(gi, pi, _, _)| groups[*gi].prims[*pi].name.clone()).collect();
            anim_morph_report = Some(serde_json::json!({
                "meshes_kept": kept, "morph_channels": channels, "normals_repaired": normals_repaired,
                "renamed_targets": renamed.len(), "renamed_meshes": renamed_prims,
                "rename_rule": "the mesh with the most targets keeps its names; other meshes' targets get the prefix <part name up to the first _>_",
            }));
        } else {
            groups.clear();
        }
        materials.clear();
    }
    let out_is_obj = out.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("obj"));
    let write_obj = out_is_obj || o.obj;
    let glb_len = if !out_is_obj {
        let mut extras = serde_json::json!({"outfit": name, "lod": lod, "rig": rig.as_str(), "parts": parts.iter().map(|e| e.name.clone()).collect::<Vec<_>>(), "coordinate_system": crate::export::COORDS, "anim_only": anim_only});
        if let Some(sr) = &simple_rig {
            if let Some(hs) = sr.baked_head_skin_gltf {
                extras["baked_head_skin"] = serde_json::json!(hs);
            }
        }
        let opt = crate::gltf::GlbOptions { animations: &anims, trs_joints: true, skinned_meshes_at_root: true, morph_weights: expr };
        let glb = crate::gltf::mesh_glb_with(name, &groups, &materials, &joints, extras, &opt);
        // OBSCURA patch B: glTF forbids the empty `materials` array the shared writer leaves.
        let glb = if anim_morphs { crate::obscura::drop_empty_top_level_arrays(glb) } else { glb };
        // OBSCURA patch F (`--anim-sibling-meshes`): skinned meshes beside the root joint, so Unreal's glTF reader keeps their morph-weight channels.
        let glb = if face_sw.sibling_meshes { crate::obscura_face::siblings_of_root_joint(glb) } else { glb };
        crate::atomic::write(out, &glb)?;
        Some(glb.len())
    } else {
        None
    };
    let (obj_written, mtl_written) = if write_obj {
        if anim_only {
            warnings.push("OBJ export skipped: --anim-only writes skeleton/animation only (OBJ has no skeleton)".into());
            (None, None)
        } else {
            let obj_path = if out_is_obj { out.to_path_buf() } else { out.with_extension("obj") };
            let (op, mp) = if expr.is_empty() {
                crate::obj::write_obj_mtl(&obj_path, name, &groups, &materials)?
            } else {
                let mut obj_groups = groups.clone();
                crate::pedpose::bake_expr_into_groups(&mut obj_groups, expr);
                crate::obj::write_obj_mtl(&obj_path, name, &obj_groups, &materials)?
            };
            (Some(op), Some(mp))
        }
    } else {
        (None, None)
    };
    // weighted influences whose bone is in no skeleton (weight moved by the writer)
    let unresolved_of = |p: &TriPrim| -> usize {
        let sets = [(&p.joints, &p.weights), (&p.joints1, &p.weights1)];
        sets.iter().filter_map(|(j, w)| j.as_ref().zip(w.as_ref())).map(|(j, w)| j.iter().zip(w).flat_map(|(a, b)| a.iter().zip(b)).filter(|(&j, &w)| j == u16::MAX && w > 0).count()).sum()
    };
    for (g, r) in groups.iter().zip(reports.iter_mut()) {
        r["unresolved_influences"] = g.prims.iter().map(unresolved_of).sum::<usize>().into();
    }
    let unresolved: usize = groups.iter().flat_map(|g| &g.prims).map(unresolved_of).sum();
    let mut rep = serde_json::json!({
        "glb": (!out_is_obj).then_some(out), "bytes": glb_len.unwrap_or(0), "outfit": name, "lod": lod, "available_lods": max_available_lods, "parts": reports, "joints": joints.len(),
        "renamed_joints": joints.iter().filter(|j| j.name.contains('.')).map(|j| j.name.clone()).collect::<Vec<_>>(),
        "joint_roots": joints.iter().filter(|j| j.parent.is_none()).map(|j| j.name.clone()).collect::<Vec<_>>(),
        "unresolved_influences": unresolved,
        "attached": attached.iter().map(|(part, root, at)| serde_json::json!({"part": part, "root": root, "on": at})).collect::<Vec<_>>(),
        "jaw_keys": jaw_keys,
        "clip": clip_report, "warnings": warnings,
    });
    if let Some(v) = anim_morph_report {
        rep["anim_morphs"] = v;
    }
    if let Some(v) = face_layer_report {
        rep["face_layers"] = v;
    }
    let sec_json = sec_report.as_ref().map(crate::obscura::SecondaryReport::to_json);
    if let Some(sr) = &simple_rig {
        rep["rig"] = serde_json::json!({
            "mode": rig.as_str(),
            "original_joints": sr.original_joints,
            "kept_joints": sr.kept_joints,
            "baked_body_shape": sr.baked_body_shape,
            "baked_head_skin_rage": sr.baked_head_skin_rage,
            "baked_head_skin_gltf": sr.baked_head_skin_gltf,
            "remapped_primitives": sr.remapped_primitives,
        });
        if let Some(s) = sec_json {
            rep["rig"]["keep_secondary"] = s;
        }
    }
    if let Some(p) = pose.filter(|p| !p.is_zero()) {
        rep["pose"] = serde_json::json!({"spec": p.spec(), "joints_turned": pose_joints_turned});
    }
    if !expr.is_empty() {
        rep["expressions"] = serde_json::json!(expr.iter().map(|(k, v)| serde_json::json!({"name": k, "weight": v})).collect::<Vec<_>>());
    }
    if let Some(u) = under_report {
        rep["hair_under_layers"] = u;
    }
    if let (Some(op), Some(mp)) = (obj_written, mtl_written) {
        rep["obj"] = serde_json::json!(op);
        rep["mtl"] = serde_json::json!(mp);
    }
    if let (Some((work_dir, cloth_path)), Some(ix), Some(cj)) = (cloth_out, ix, cloth_joints_snap.as_ref()) {
        let part_names: Vec<String> = parts.iter().filter_map(|e| e.name.clone()).collect();
        match crate::cloth::export_outfit_cloth(main, &ix.entries, work_dir, name, &part_names, cj, cloth_path) {
            Ok(cr) => rep["cloth"] = cr,
            Err(e) => warnings.push(format!("--cloth export failed: {e}")),
        }
        rep["warnings"] = serde_json::json!(warnings);
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(name: &str, parent: Option<usize>, x: f32) -> Joint {
        let mut bind = [0f32; 16];
        bind[0] = 1.0;
        bind[5] = 1.0;
        bind[10] = 1.0;
        bind[15] = 1.0;
        bind[12] = x;
        Joint { name: name.into(), parent, bind, pose: None }
    }

    /// Two parts on a shared root + spine, each with its own helper; the
    /// second redefines the first's helper with another bind.
    #[test]
    fn merge_and_remap() {
        let a = vec![j("root", None, 0.0), j("spine", Some(0), 1.0), j("GM_a", Some(1), 1.5)];
        // listed child-first to check the parent ordering
        let b = vec![j("GM_b", Some(2), 2.5), j("root", None, 0.0), j("spine", Some(1), 1.0), j("GM_a", Some(2), 9.0)];
        let (m, maps) = merge_skeletons(&[a, b]);
        let names: Vec<&str> = m.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["root", "spine", "GM_a", "GM_a.1", "GM_b"]);
        assert_eq!(maps[0], [0, 1, 2]);
        assert_eq!(maps[1], [4, 0, 1, 3]);
        assert_eq!(m[3].parent, Some(1));
        assert_eq!(m[4].parent, Some(1));
        assert_eq!(m[3].bind[12], 9.0);
        assert_eq!(m[0].parent, None);
        let mut p = TriPrim {
            name: "p".into(), positions: vec![[0.0; 3]; 2], normals: None, tangents: None, uvs: vec![], colors: None, colors1: None, regions: None, tint: None, indices: vec![], material: None,
            joints: Some(vec![[0, 3, 2, 7], [1, 1, 1, 1]]), weights: Some(vec![[100, 100, 55, 0], [255, 0, 0, 0]]), joints1: None, weights1: None, morphs: Vec::new(),
        };
        remap_joints(&mut p, &maps[1]);
        assert_eq!(p.joints.unwrap(), [[4, 3, 1, u16::MAX], [0, 0, 0, 0]]);
    }

    /// A watch modelled at its own root at the origin, with an unused
    /// attach bone under the wrist, goes onto the wrist; a part on the
    /// body's own bones stays.
    #[test]
    fn watch_goes_on_the_wrist() {
        let mut joints = vec![j("SKEL_ROOT", None, 0.0), j("SKEL_L_Hand", Some(0), 0.6), j("Watch_Root", Some(0), 0.0), j("Watch_Case", Some(2), 0.01), j("Watch_L_Wrist", Some(1), 0.55), j("Watch_R_Wrist", Some(0), -0.55)];
        let prim = |joint: u16, x: f32| TriPrim {
            name: "p".into(), positions: vec![[x, 0.0, 0.0], [x + 0.02, 0.0, 0.0]], normals: None, tangents: None, uvs: vec![], colors: None, colors1: None, regions: None, tint: None, indices: vec![], material: None,
            joints: Some(vec![[joint, 0, 0, 0]; 2]), weights: Some(vec![[255, 0, 0, 0]; 2]), joints1: None, weights1: None, morphs: Vec::new(),
        };
        let groups = vec![NodeGroup { name: "glove".into(), prims: vec![prim(1, 0.6)] }, NodeGroup { name: "watch".into(), prims: vec![prim(3, 0.0)] }];
        let placed = attach_accessories(&mut joints, &groups);
        assert_eq!(placed, [("watch".to_string(), "Watch_Root".to_string(), "Watch_L_Wrist".to_string())]);
        assert_eq!(joints[2].parent, Some(4));
        assert!((joints[2].pose.unwrap()[12] - 0.55).abs() < 1e-6);
        assert!((joints[3].pose.unwrap()[12] - 0.56).abs() < 1e-6);
        assert!(joints[1].pose.is_none() && joints[4].pose.is_none());
    }

    /// An insert without regions takes the nearest body skin region of its
    /// layer and goes with it; a loose garment over another insert hides
    /// that one whole.
    #[test]
    fn inserts_stay_under_clothes() {
        use crate::export::PartLayer;
        let tri = |name: &str, z: f32, region: Option<u8>| NodeGroup {
            name: name.into(),
            prims: vec![TriPrim {
                name: "p".into(), positions: vec![[0.0, 0.0, z], [0.01, 0.0, z], [0.0, 0.01, z]], normals: Some(vec![[0.0, 0.0, 1.0]; 3]), tangents: None, uvs: vec![], colors: None, colors1: None,
                regions: region.map(|r| vec![[r, 0, 0, 0]; 3]), tint: None, indices: vec![0, 1, 2], material: None, joints: None, weights: None, joints1: None, weights1: None, morphs: Vec::new(),
            }],
        };
        let layer = |l: &str, insert: bool, garment: bool, hides: &[&str]| PartLayer { layer: l.into(), insert, garment, hides: hides.iter().map(|h| h.to_string()).collect(), feet_masks: Vec::new(), ..Default::default() };
        // masked: region 5 of layer "low" is hidden for the insert
        let mut groups = vec![tri("skin", 0.0, Some(5)), tri("genitals", 0.005, None)];
        let layers = HashMap::from([("skin".to_string(), layer("low", false, false, &[])), ("genitals".to_string(), layer("low", true, false, &[]))]);
        let hidden = HashMap::from([("genitals".to_string(), (vec!["10".to_string()], vec![]))]);
        let r = hide_inserts(&mut groups, &layers, &hidden);
        assert_eq!(r, [InsertHiding { part: "genitals".into(), inherited: 3, masked: 1, covered: 0 }]);
        assert!(groups[1].prims[0].indices.is_empty() && !groups[0].prims[0].indices.is_empty());
        // covered: a towel 2 cm out that hides layer "low", masks leave the skin
        let mut groups = vec![tri("skin", 0.0, Some(5)), tri("genitals", 0.005, None), tri("towel", 0.025, None)];
        let mut layers = layers;
        layers.insert("towel".into(), layer("top", false, true, &["low"]));
        let r = hide_inserts(&mut groups, &layers, &HashMap::new());
        assert_eq!(r[0].covered, 1);
        assert!(groups[1].prims[0].indices.is_empty() && !groups[2].prims[0].indices.is_empty());
    }

    #[test]
    fn default_parts() {
        let opts = |names: &[&str]| {
            let v: Vec<(String, u64)> = names.iter().enumerate().map(|(i, n)| (n.to_string(), i as u64)).collect();
            options_from("x_", v.iter().map(|(n, o)| (n.as_str(), *o, ""))).into_iter().filter(|o| o.default).map(|o| o.name).collect::<Vec<_>>()
        };
        // lashes stored as a head part do not replace the head (and start off)
        assert_eq!(opts(&["x_head_mr1_000_eyelashes_full", "x_head_mr1_000_eyes_full", "x_head_mr1_000_full"]), ["x_head_mr1_000_eyes_full", "x_head_mr1_000_full"]);
        // only parts outside the slots: the first of each group still shows
        assert_eq!(opts(&["x_legacypedcs_mr1_000_fullbody_full"]), ["x_legacypedcs_mr1_000_fullbody_full"]);
        // with a slot part, accessories stay off
        assert_eq!(opts(&["x_hatflatcap_mr1_000_full", "x_head_mr1_000_full"]), ["x_head_mr1_000_full"]);
        // a suit jacket takes the dress trousers and no polo under it
        let suit = ["x_head_mr1_000_full", "x_jacketsuit_mr1_000_o_hl_long_full", "x_pantschinos_mr1_000_mw_long_full", "x_pantsdress_mr1_000_mw_long_full", "x_tshirtpolo_mr1_000_oc_tu_short_full"];
        assert_eq!(opts(&suit), ["x_head_mr1_000_full", "x_jacketsuit_mr1_000_o_hl_long_full", "x_pantsdress_mr1_000_mw_long_full"]);
        // with a dress shirt, the shirt stays
        assert_eq!(opts(&["x_jacketsuit_mr1_000_o_hl_long_full", "x_shirtdress_mr1_000_oc_tu_long_full"]), ["x_jacketsuit_mr1_000_o_hl_long_full", "x_shirtdress_mr1_000_oc_tu_long_full"]);
    }

    /// Real data: a whole outfit with a walk clip, from a local install.
    /// `SIXNG_GAME=<install> SIXNG_WORK=<work with packs and anim indexed>
    /// cargo test -p sixng-core outfit_real -- --ignored --nocapture`
    /// Checks: one joint list with every weighted influence bound, the clip's
    /// bone tracks mostly on joints, and rest-pose skinning = stored vertices.
    #[test]
    #[ignore]
    fn outfit_real() {
        let (Some(game), Some(work)) = (std::env::var_os("SIXNG_GAME"), std::env::var_os("SIXNG_WORK")) else { return };
        let ws = crate::export::Workspace::new(&game, &work);
        let a = ws.resolve("packs").unwrap();
        let ix = ws.load_index(&a).unwrap();
        let (_, d) = crate::anim::load_dictionary(Path::new(&game), Path::new(&work), "gameplay@locomotion@female_character@kat@normal@standing@walk@stance_neutral").unwrap();
        let clip = d.clip("move").unwrap();
        let parts = outfit_parts(&ix, "player_story000_00");
        assert!(parts.len() >= 5, "{} parts", parts.len());
        let out = std::env::temp_dir().join("sixng_outfit_real").join("outfit.glb");
        let o = ExportOptions { out: out.parent().unwrap().into(), png: false, dds: false, raw: false, force: true, skip_embedded_textures: true, lod: crate::export::LodSelection::Default, obj: false, body_shape: vec![], head_skin: 0, animal_coat: 0, paint: None, tex_remap: Default::default(), ped_tints: Default::default(), part_skins: Default::default(), part_decorations: Default::default(), skin_tone: 0, part_colours: Default::default(), part_presets: Default::default(), part_flat_colours: Default::default(), part_hidden: Default::default(), part_layers: Default::default() };
        let r = export_outfit(&a, &parts, "player_story000_00", &out, &o, &[(&d, clip)], false, false).unwrap();
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
        assert_eq!(r["unresolved_influences"], 0);
        assert!(r["clip"]["bone_tracks_on_joints_pct"].as_f64().unwrap() >= 90.0);
        assert!(r["parts"].as_array().unwrap().iter().filter(|p| p["vertices"].as_u64().unwrap() > 100).all(|p| p["skinned"] == true));
        // rest pose: the joint nodes compose to the bind matrices
        let glb = std::fs::read(&out).unwrap();
        let jl = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jl]).unwrap();
        assert_eq!(doc["skins"].as_array().unwrap().len(), 1);
        assert_eq!(doc["animations"][0]["channels"].as_array().unwrap().len(), r["clip"]["channels"].as_u64().unwrap() as usize);
    }

    /// The mover goes on the root joint: its own keys are moved and turned.
    #[test]
    fn mover_moves_and_turns_the_root() {
        use crate::anim::{track, Animation, Binding, Clip, ClipDictionary, Track, ValueType};
        let h = std::f32::consts::FRAC_1_SQRT_2;
        // two frames, one second: 2 m forward (+Y) and a quarter turn left
        let tracks = vec![
            Track { bone: 0, kind: track::MOVER_TRANSLATION, value: ValueType::Vector3, frames: vec![[0.0, 0.0, 0.0, 0.0], [0.0, 2.0, 0.0, 0.0]] },
            Track { bone: 0, kind: track::MOVER_ROTATION, value: ValueType::Quaternion, frames: vec![[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, h, h]] },
        ];
        let d = ClipDictionary { name: "d".into(), clips: vec![], animations: vec![Animation { hash: 0, name: "a".into(), frames: 2, duration: 1.0, tracks }] };
        let c = Clip { hash: 0, kind: 1, name: "c".into(), duration: 1.0, bindings: vec![Binding { animation: 0, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }], pending: Vec::new(), sections: 1 };
        // the root sits 1 m to the side (+X) at rest, and has no keys of its own
        let joints = vec![j("root", None, 1.0), j("spine", Some(0), 1.0)];
        let mut ch = Vec::new();
        let (metres, degrees) = add_mover(&mut ch, &d, &c, &joints).unwrap();
        assert!((metres - 2.0).abs() < 1e-5 && (degrees - 90.0).abs() < 1e-3, "{metres} {degrees}");
        let t = ch.iter().find(|x| x.joint == 0 && x.path == AnimPath::Translation).unwrap();
        let r = ch.iter().find(|x| x.joint == 0 && x.path == AnimPath::Rotation).unwrap();
        assert_eq!(t.values[0], [1.0, 0.0, 0.0, 0.0]);
        // turned a quarter left, the 1 m to the side points forward: (0, 2 + 1, 0)
        let e = t.values.last().unwrap();
        assert!(e[0].abs() < 1e-5 && (e[1] - 3.0).abs() < 1e-5, "{e:?}");
        let q = r.values.last().unwrap();
        assert!((q[2] - h).abs() < 1e-5 && (q[3] - h).abs() < 1e-5, "{q:?}");
        assert!(ch.iter().all(|x| x.joint == 0));
    }

    /// The merged GLB is valid glTF structure: one joint root, every vertex
    /// joint below the joint count.
    #[test]
    fn merged_glb_has_one_root() {
        let a = vec![j("root", None, 0.0), j("spine", Some(0), 1.0)];
        let b = vec![j("root", None, 0.0), j("spine", Some(0), 1.0), j("GM_x", Some(1), 1.2)];
        let (m, _) = merge_skeletons(&[a, b]);
        assert_eq!(m.iter().filter(|j| j.parent.is_none()).count(), 1);
        let glb = crate::gltf::mesh_glb_with("t", &[], &[], &m, serde_json::json!({}), &crate::gltf::GlbOptions { trs_joints: true, ..Default::default() });
        let jl = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let doc: serde_json::Value = serde_json::from_slice(&glb[20..20 + jl]).unwrap();
        assert_eq!(doc["skins"][0]["skeleton"], 0);
        assert!(doc["nodes"][2]["translation"].is_array());
    }

    /// A part whose 2-LOD mid entry is larger on disk than its 1-LOD hi entry
    /// still ranks LOD 0 (hi) > LOD 1 (mid slot 0) > LOD 2 (mid slot 1) > LOD 3 (low).
    #[test]
    fn lod_variants_rank_by_mesh_detail_not_entry_size() {
        let ranked = rank_lod_variants(&[
            ("mid", 0, 1861, 10_920, 140_000, 276_256, 0x100),
            ("mid", 1, 1112, 5_460, 80_000, 276_256, 0x100),
            ("hi", 0, 2480, 16_488, 220_000, 269_280, 0x200),
            ("low", 0, 683, 2_532, 40_000, 56_816, 0x300),
        ]);
        assert_eq!(ranked, [("hi", 0), ("mid", 0), ("mid", 1), ("low", 0)]);
    }

    #[test]
    fn facial_rigs_drive_mouth_bones_from_2d_controls() {
        use crate::anim::{Animation, Binding, Clip, ClipDictionary, Track, ValueType};
        use crate::bodyshape::Rig;
        let ctrl = crate::meta7a::joaat("face_tongue00");
        let bone = crate::meta7a::joaat("FB_Tongue00");
        // Build a minimal RIG0 program: ch4 shifts X by +0.1, ch5 shifts Z by +0.2.
        let mut prog = Vec::new();
        for x in [2u16, 0, 0, 0, 2, 0, 2, 2, 1, 2] {
            prog.extend(x.to_le_bytes());
        }
        for x in [0.1f32, 0.0, 0.0, 0.0, 0.0, 0.2] {
            prog.extend(x.to_le_bytes());
        }
        let sec_inputs_body = {
            let mut v = Vec::new();
            v.extend(3u32.to_le_bytes());
            for (t, kind, reg, h) in [(4u8, 3u8, 0u16, ctrl), (5, 3, 1, ctrl), (0, 3, 2, bone)] {
                v.push(t);
                v.push(kind);
                v.extend(reg.to_le_bytes());
                v.extend(h.to_le_bytes());
            }
            v
        };
        let sec_outputs_body = {
            let mut v = Vec::new();
            v.extend(1u32.to_le_bytes());
            v.push(0);
            v.push(3);
            v.extend(2u16.to_le_bytes());
            v.extend(bone.to_le_bytes());
            v
        };
        let sec_blocks_body = {
            let mut v = Vec::new();
            v.extend(1u32.to_le_bytes());
            v.extend(6u32.to_le_bytes());
            v.extend((0x86u32 << 24).to_le_bytes());
            v
        };
        let mut blob = Vec::new();
        blob.extend(b"RIG0");
        blob.extend([0u8; 12]);
        blob.extend(4u32.to_le_bytes());
        let sec_defs: [(u32, &[u8]); 4] = [
            (0x2316833f, &sec_inputs_body),
            (0x7224f987, &sec_outputs_body),
            (0xe636c3e9, &sec_blocks_body),
            (0xb00f0959, &prog),
        ];
        let mut off = 0x14 + 4 * sec_defs.len();
        for (_, body) in &sec_defs {
            blob.extend((off as u32).to_le_bytes());
            off += 8 + body.len();
        }
        for (tag, body) in &sec_defs {
            blob.extend(tag.to_le_bytes());
            blob.extend(((8 + body.len()) as u32).to_le_bytes());
            blob.extend(*body);
        }
        let rig: Rig = crate::bodyshape::parse_rig(&blob).unwrap();
        let a = Animation {
            hash: 1,
            name: "face".into(),
            frames: 2,
            duration: 1.0,
            tracks: vec![Track {
                bone: ctrl,
                kind: crate::facecontrols::FACIAL_TRANSLATION,
                value: ValueType::Vector2,
                frames: vec![[0.0, 0.0, 0.0, 0.0], [1.0, -0.5, 0.0, 0.0]],
            }],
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
        let d = ClipDictionary { name: "t".into(), clips: vec![c], animations: vec![a] };
        let id = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let joints = vec![Joint { name: "FB_Tongue00".into(), parent: None, bind: id, pose: None }];
        let (mut ch, stats) = clip_channels(&d, &d.clips[0], &joints);
        assert!(ch.is_empty());
        assert_eq!(stats["bone_tracks"], 0);
        assert_eq!(stats["facial_control_tracks"], 1);
        let rep = add_facial_rigs(&mut ch, &d, &d.clips[0], &joints, &[&rig]).unwrap();
        assert_eq!(rep["applied"], true);
        assert_eq!(rep["bones_driven"], 1);
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0].path, AnimPath::Translation);
        assert!((ch[0].values[1][0] - 0.1).abs() < 1e-5 && (ch[0].values[1][2] + 0.1).abs() < 1e-5, "{:?}", ch[0].values[1]);
        // Re-running does not duplicate already-present bone channels.
        let rep2 = add_facial_rigs(&mut ch, &d, &d.clips[0], &joints, &[&rig]).unwrap();
        assert_eq!(rep2["channels_added"], 0);
        assert_eq!(ch.len(), 1);
    }

    #[test]
    fn add_facial_expressions_emits_morph_channels_from_formula_solver() {
        use crate::anim::{Animation, Binding, Clip, ClipDictionary, Track, ValueType};
        let ctrl = crate::meta7a::joaat("face_jaw");
        // Build a minimal ComputeScheme with face_jaw (2-D -> slots 0, 1) and
        // a Formula with out[0] = -in[1] (clamped 0..1), out[1] = in[0].
        let mut sc_sys = vec![0u8; 0x240];
        let w32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        w64(&mut sc_sys, 0x08, 0x5000_0220);
        w32(&mut sc_sys, 0x10, 0x42);
        w32(&mut sc_sys, 0x14, 0x42);
        w32(&mut sc_sys, 0x18, 1);
        w32(&mut sc_sys, 0x1c, 1);
        w64(&mut sc_sys, 0x20, 0x5000_01c0);
        w32(&mut sc_sys, 0x28, 2);
        w32(&mut sc_sys, 0x2c, 2);
        w64(&mut sc_sys, 0x30, 0x5000_01e0);
        w32(&mut sc_sys, 0x38, 1);
        w32(&mut sc_sys, 0x3c, 1);
        w64(&mut sc_sys, 0x40, 0x5000_0200);
        w32(&mut sc_sys, 0x1c0, ctrl);
        w32(&mut sc_sys, 0x1c4, crate::facecontrols::FACIAL_TRANSLATION);
        sc_sys[0x1e0..0x1e4].copy_from_slice(&[0, 0, 1, 0]);
        sc_sys[0x200] = 2;
        let scheme = crate::facegraph::parse_scheme(&sc_sys).unwrap();

        let mut cgfx = vec![0u8; 16]; // 16 bytes for f16 consts (0.0)
        let mut u16s: Vec<u16> = vec![2, 1, 1, 2, 0, 0, 0, 0, 9, 2];
        // Pass 0: 1 inst -> NEG dst=8 cnt=1 src=1
        u16s.push(1);
        while u16s.len() % 8 != 0 { u16s.push(0); }
        let p0 = [8u8, 8, 0, 1, 0, 1, 0, 0];
        for c in p0.chunks_exact(2) { u16s.push(u16::from_le_bytes([c[0], c[1]])); }
        // Pass 1: 1 inst -> STORE_OUT cnt=2 (out0=8, out1=0)
        u16s.push(1);
        while u16s.len() % 8 != 0 { u16s.push(0); }
        let p1 = [2u8, 0xff, 0xff, 2, 0, 0, 0, 8, 0, 1, 0, 0, 0, 0];
        for c in p1.chunks_exact(2) { u16s.push(u16::from_le_bytes([c[0], c[1]])); }
        for w in u16s { cgfx.extend_from_slice(&w.to_le_bytes()); }

        let words: Vec<u32> = vec![0x4e, 3, 0, 2, (1 << 7) | 2, 0x103, 0x10c, 3, 3, 2, 0.0f32.to_bits(), 1.0f32.to_bits(), 0xff00];
        let mut f_sys = vec![0u8; 0x60];
        f_sys[0x10..0x14].copy_from_slice(&((words.len() * 4) as u32).to_le_bytes());
        f_sys[0x18..0x20].copy_from_slice(&0x5000_0060u64.to_le_bytes());
        f_sys[0x48..0x50].copy_from_slice(&1u64.to_le_bytes());
        f_sys.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        let formula = crate::facegraph::parse_formula(&f_sys, &cgfx).unwrap();
        let solver = crate::facegraph::FaceSolver { scheme, formula };

        let a = Animation {
            hash: 1,
            name: "face".into(),
            frames: 2,
            duration: 1.0,
            tracks: vec![Track {
                bone: ctrl,
                kind: crate::facecontrols::FACIAL_TRANSLATION,
                value: ValueType::Vector2,
                frames: vec![[0.0, 0.0, 0.0, 0.0], [0.25, -0.75, 0.0, 0.0]],
            }],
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
        let d = ClipDictionary { name: "t".into(), clips: vec![c], animations: vec![a] };
        let head = TriPrim {
            name: "head".into(),
            positions: vec![[0.0; 3]; 3],
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            regions: None,
            tint: None,
            indices: vec![0, 1, 2],
            material: None,
            joints: None,
            weights: None,
            joints1: None,
            weights1: None,
            morphs: vec![
                ("face_000".into(), vec![[0.0, 0.0, 0.1]; 3]),
                ("face_001".into(), vec![[0.1, 0.0, 0.0]; 3]),
            ],
        };
        let groups = vec![NodeGroup { name: "head".into(), prims: vec![head] }];
        let mut mcs = Vec::new();
        let rep = add_facial_expressions(&mut mcs, &groups, &d, &d.clips[0], &solver, false).unwrap();
        assert_eq!(rep["applied"], true);
        assert_eq!(rep["keys_driven"], 2);
        assert_eq!(mcs.len(), 1);
        assert_eq!(mcs[0].weights.len(), 4);
        assert!((mcs[0].weights[2] - 0.75).abs() < 1e-5);
        assert!((mcs[0].weights[3] - 0.25).abs() < 1e-5);
    }

    #[test]
    fn animal_facial_expressions_drive_bones_from_controls() {
        use crate::anim::{Animation, Binding, Clip, ClipDictionary, Track, ValueType};
        // Euler XYZ round-trip check
        let deg = [20.0f32, -35.0, 45.0];
        let rt = quat_to_euler_xyz_deg(euler_xyz_deg_to_quat(deg));
        for k in 0..3 {
            assert!((rt[k] - deg[k]).abs() < 1e-3, "euler round-trip: {deg:?} vs {rt:?}");
        }

        // Minimal animal scheme: 1 facial control CTRL_C_jaw (slot 0) -> 1 bone FACIAL_C_Jaw
        // rotation Z additive (mask 0x84, slot 0) + translation Z additive (mask 0x84, slot 1).
        let h_jaw_ctrl = crate::meta7a::joaat("CTRL_C_jaw");
        let h_jaw_bone = crate::meta7a::joaat("FACIAL_C_Jaw");
        let scheme = crate::facegraph::ComputeScheme {
            id: 0xdead_beef,
            facial_inputs: vec![crate::facegraph::SchemeInput {
                hash: h_jaw_ctrl,
                track: crate::facecontrols::FACIAL_TRANSLATION,
                slots: vec![0],
            }],
            bone_inputs: Vec::new(),
            aux_inputs: Vec::new(),
            bone_outputs: vec![
                crate::facegraph::SchemeBoneChannel {
                    hash: h_jaw_bone,
                    track: crate::facecontrols::BONE_ROTATION,
                    mask: 0x84,
                    slots: [None, None, Some(0)],
                },
                crate::facegraph::SchemeBoneChannel {
                    hash: h_jaw_bone,
                    track: crate::facecontrols::BONE_TRANSLATION,
                    mask: 0x84,
                    slots: [None, None, Some(1)],
                },
            ],
            total_inputs: 1,
        };
        // Graph: out[0] = 30.0 * in[0] (in [0, 30] deg), out[1] = -0.05 * in[0] (in [-0.05, 0] m)
        let f16b = |v: f32| -> u16 {
            let bits = v.to_bits();
            let sign = ((bits >> 16) & 0x8000) as u16;
            let exp = ((bits >> 23) & 0xff) as i32 - 127;
            let mant = bits & 0x7f_ffff;
            if v == 0.0 { return sign; }
            sign | (((exp + 15) as u16) << 10) | ((mant >> 13) as u16)
        };
        let mut cdata = Vec::new();
        let align16 = |buf: &mut Vec<u8>| {
            while buf.len() % 16 != 0 { buf.push(0); }
            ((buf.len() / 16) as u32) << 7 | 2
        };
        let pu = |buf: &mut Vec<u8>, xs: &[u32]| {
            let h = align16(buf);
            for &x in xs { buf.extend_from_slice(&x.to_le_bytes()); }
            h
        };
        let pf = |buf: &mut Vec<u8>, xs: &[f32]| {
            let h = align16(buf);
            for &x in xs { buf.extend_from_slice(&f16b(x).to_le_bytes()); }
            h
        };
        let h_5c_off = pu(&mut cdata, &[0]);
        let h_5c_in = pu(&mut cdata, &[0]);
        let h_5c_out = pu(&mut cdata, &[0]);
        let h_5c_cnt = pu(&mut cdata, &[1]);
        let h_5b_idx = pu(&mut cdata, &[0, 0]);
        let h_5b_off = pu(&mut cdata, &[0, 1]);
        let h_5b_cnt = pu(&mut cdata, &[1, 1]);
        let h_5f_slp = pf(&mut cdata, &[30.0, -0.0625]);
        let h_5d_bia = pf(&mut cdata, &[0.0, 0.0]);
        let h_5a_out = pu(&mut cdata, &[0, 1]);
        let h_5a_lo = pf(&mut cdata, &[0.0, -0.0625]);
        let h_5a_hi = pf(&mut cdata, &[30.0, 0.0]);
        let mut sys = vec![0u8; 0x100];
        sys[0x10..0x14].copy_from_slice(&160u32.to_le_bytes());
        sys[0x18..0x20].copy_from_slice(&0x5000_0060u64.to_le_bytes());
        sys[0x48..0x50].copy_from_slice(&1u64.to_le_bytes());
        let ops: [u32; 40] = [
            0x5c, 0x3, h_5c_out, 0, 0x2, h_5c_in, h_5c_off, h_5c_cnt, 1,
            0x15b, 0xb03, h_5b_off, 0x3, h_5c_out, h_5b_idx, h_5b_off, h_5b_cnt, 2,
            0x25f, 0xb03, 0xb03, h_5f_slp, 2,
            0x35d, 0xb03, 0xb03, h_5d_bia, 2,
            0x45a, 0x5, h_5a_out, 0xb03, h_5b_off, h_5a_lo, h_5b_off, h_5a_hi, h_5b_off, h_5b_cnt, 2,
            0xff00,
        ];
        for (i, &w) in ops.iter().enumerate() {
            sys[0x60 + 4 * i..0x64 + 4 * i].copy_from_slice(&w.to_le_bytes());
        }
        let graph = crate::facegraph::parse_animal_graph(&sys, &cdata).unwrap();
        let solver = crate::facegraph::AnimalFaceSolver { scheme, graph };

        let joints = vec![j("SKEL_Head", None, 0.0), j("FACIAL_C_Jaw", Some(0), 1.0)];
        let a = Animation {
            hash: 1,
            name: "roar".into(),
            frames: 2,
            duration: 1.0,
            tracks: vec![Track {
                bone: h_jaw_ctrl,
                kind: crate::facecontrols::FACIAL_TRANSLATION,
                value: ValueType::Float,
                frames: vec![[0.0, 0.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0]],
            }],
        };
        let c = Clip {
            hash: 1,
            kind: 1,
            name: "pack:/roar.clip".into(),
            duration: 1.0,
            bindings: vec![Binding { animation: 0, start: 0.0, end: 1.0, rate: 1.0, offset: 0.0 }],
            pending: Vec::new(),
            sections: 1,
        };
        let d = ClipDictionary { name: "t".into(), clips: vec![c], animations: vec![a] };
        let mut ch = Vec::new();
        let rep = add_animal_facial_expressions(&mut ch, &d, &d.clips[0], &joints, &solver).unwrap();
        assert_eq!(rep["applied"], true);
        assert_eq!(rep["bones_driven"], 1);
        assert_eq!(rep["channels_added"], 2);
        let t_ch = ch.iter().find(|x| x.joint == 1 && x.path == AnimPath::Translation).unwrap();
        assert!((t_ch.values[1][0] - 1.0).abs() < 1e-4 && (t_ch.values[1][2] + 0.0625).abs() < 1e-4, "{:?}", t_ch.values);
        let r_ch = ch.iter().find(|x| x.joint == 1 && x.path == AnimPath::Rotation).unwrap();
        let ang = quat_to_euler_xyz_deg(r_ch.values[1]);
        assert!((ang[2] - 30.0).abs() < 1e-2, "{ang:?}");
    }

    #[test]
    fn simplify_rig_bakes_body_shape_morphs_and_merges_helper_weights() {
        use glam::{Mat4, Vec3};
        let tmat = |v: Vec3| Mat4::from_translation(v).to_cols_array();
        // Hierarchy:
        // 0 SKEL_ROOT
        // 1 SKEL_Pelvis (parent 0)
        // 2 SKEL_Head (parent 1, z=1.60)
        // 3 BM_Head (parent 2, bind z=1.60, posed: scale 1.08 around pivot (0,0,1.60) + shift +0.02 z)
        // 4 GM_Chest (parent 1, bind z=1.20, posed: shift +0.05 y)
        // 5 SKEL_L_Foot (parent 1, z=0.10)
        // 6 SKEL_L_Toe0 (parent 5, y=-0.10, z=0.02)
        // 7 SKEL_L_Toe10 (parent 5, y=-0.10, z=0.02) -> merges into SKEL_L_Toe0
        // 8 SKEL_L_Acromion (parent 4) -> merges into SKEL_Pelvis
        let bm_head_bind = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.60));
        let bm_head_pose = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.62)) * Mat4::from_scale(Vec3::splat(1.08));
        let gm_chest_bind = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.20));
        let gm_chest_pose = Mat4::from_translation(Vec3::new(0.0, 0.05, 1.20));
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: tmat(Vec3::ZERO), pose: None },
            Joint { name: "SKEL_Pelvis".into(), parent: Some(0), bind: tmat(Vec3::new(0.0, 0.0, 0.95)), pose: Some((Mat4::from_translation(Vec3::new(0.0, 0.0, 0.97)) * Mat4::from_scale(Vec3::splat(1.05))).to_cols_array()) },
            Joint { name: "SKEL_Head".into(), parent: Some(1), bind: bm_head_bind.to_cols_array(), pose: None },
            Joint { name: "BM_Head".into(), parent: Some(2), bind: bm_head_bind.to_cols_array(), pose: Some(bm_head_pose.to_cols_array()) },
            Joint { name: "GM_Chest".into(), parent: Some(1), bind: gm_chest_bind.to_cols_array(), pose: Some(gm_chest_pose.to_cols_array()) },
            Joint { name: "SKEL_L_Foot".into(), parent: Some(1), bind: tmat(Vec3::new(0.1, 0.0, 0.10)), pose: None },
            Joint { name: "SKEL_L_Toe0".into(), parent: Some(5), bind: tmat(Vec3::new(0.1, -0.1, 0.02)), pose: None },
            Joint { name: "SKEL_L_Toe10".into(), parent: Some(5), bind: tmat(Vec3::new(0.12, -0.1, 0.02)), pose: None },
            Joint { name: "SKEL_L_Acromion".into(), parent: Some(4), bind: tmat(Vec3::new(0.15, 0.0, 1.40)), pose: None },
        ];
        // v0: 100% BM_Head at (0.1, 0.0, 1.70), morph delta (0.01, 0, 0)
        // v1: 50% GM_Chest + 30% SKEL_L_Acromion (both -> SKEL_Pelvis) + 20% SKEL_L_Toe10 (in joints1 -> SKEL_L_Toe0)
        let prim = TriPrim {
            name: "head".into(),
            positions: vec![[0.1, 0.0, 1.70], [0.0, 0.0, 1.20]],
            normals: Some(vec![[0.0, 1.0, 0.0], [0.0, 1.0, 0.0]]),
            tangents: Some(vec![[1.0, 0.0, 0.0, -1.0], [1.0, 0.0, 0.0, 1.0]]),
            uvs: vec![],
            colors: None,
            colors1: None,
            regions: None,
            tint: None,
            indices: vec![0, 1, 0],
            material: None,
            joints: Some(vec![[3, 0, 0, 0], [4, 8, 0, 0]]),
            weights: Some(vec![[255, 0, 0, 0], [128, 77, 0, 0]]),
            joints1: Some(vec![[0, 0, 0, 0], [7, 0, 0, 0]]),
            weights1: Some(vec![[0, 0, 0, 0], [50, 0, 0, 0]]),
            morphs: vec![("face_000".into(), vec![[0.01, 0.0, 0.0], [0.0, 0.0, 0.0]])],
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = simplify_rig(&mut groups, &mut joints).expect("humanoid skeleton should simplify");
        assert_eq!(rep.original_joints, 9);
        assert_eq!(rep.kept_joints, 5); // ROOT, Pelvis, Head, L_Foot, L_Toe0
        assert!(rep.baked_body_shape);
        assert!(rep.baked_head_skin_rage.is_some());
        assert!(rep.baked_head_skin_gltf.is_some());

        // Kept joints have unit scale and pose == None
        let pelvis = joints.iter().find(|j| j.name == "SKEL_Pelvis").unwrap();
        assert!(pelvis.pose.is_none());
        let pm = Mat4::from_cols_array(&pelvis.bind);
        assert!((pm.x_axis.truncate().length() - 1.0).abs() < 1e-5);
        assert!((pm.w_axis.z - 0.97).abs() < 1e-5);

        let p = &groups[0].prims[0];
        // v0 position baked by BM_Head: 1.62 + (1.70 - 1.60) * 1.08 = 1.728, x = 0.1 * 1.08 = 0.108
        assert!((p.positions[0][0] - 0.108).abs() < 1e-4, "{:?}", p.positions[0]);
        assert!((p.positions[0][2] - 1.728).abs() < 1e-4, "{:?}", p.positions[0]);
        // v0 morph delta scaled by 1.08 -> 0.0108
        assert!((p.morphs[0].1[0][0] - 0.0108).abs() < 1e-5, "{:?}", p.morphs[0].1[0]);
        // v0 tangent handedness preserved
        assert_eq!(p.tangents.as_ref().unwrap()[0][3], -1.0);
        // joints1/weights1 dropped, weights merged & sum to 255
        assert!(p.joints1.is_none() && p.weights1.is_none());
        let head_idx = joints.iter().position(|j| j.name == "SKEL_Head").unwrap() as u16;
        let pelvis_idx = joints.iter().position(|j| j.name == "SKEL_Pelvis").unwrap() as u16;
        let toe0_idx = joints.iter().position(|j| j.name == "SKEL_L_Toe0").unwrap() as u16;
        assert_eq!(p.joints.as_ref().unwrap()[0][0], head_idx);
        assert_eq!(p.weights.as_ref().unwrap()[0][0], 255);
        assert_eq!(p.joints.as_ref().unwrap()[1][0], pelvis_idx);
        assert_eq!(p.joints.as_ref().unwrap()[1][1], toe0_idx);
        assert_eq!(p.weights.as_ref().unwrap()[1], [205, 50, 0, 0]);
        assert_eq!(p.weights.as_ref().unwrap()[1].iter().map(|&w| w as u32).sum::<u32>(), 255);
    }

    #[test]
    fn baked_helpers_rig_bakes_bm_gm_while_keeping_helpers_and_8_weights() {
        use glam::{Mat4, Vec3};
        assert_eq!(RigMode::parse("helpers").unwrap(), RigMode::BakedHelpers);
        assert_eq!(RigMode::parse("baked-helpers").unwrap(), RigMode::BakedHelpers);
        assert_eq!(RigMode::BakedHelpers.as_str(), "helpers");

        let id = Mat4::IDENTITY.to_cols_array();
        let bm_head_bind = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.60));
        let bm_head_pose = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.62)) * Mat4::from_scale(Vec3::splat(1.08));
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },
            Joint { name: "SKEL_Head".into(), parent: Some(0), bind: bm_head_bind.to_cols_array(), pose: None },
            Joint { name: "BM_Head".into(), parent: Some(1), bind: bm_head_bind.to_cols_array(), pose: Some(bm_head_pose.to_cols_array()) },
            Joint { name: "GM_Collar".into(), parent: Some(1), bind: bm_head_bind.to_cols_array(), pose: None },
            Joint { name: "MH_L_Elbow".into(), parent: Some(0), bind: id, pose: None },
            Joint { name: "RB_L_ArmRoll".into(), parent: Some(0), bind: id, pose: None },
            Joint { name: "FB_L_Eyeball".into(), parent: Some(2), bind: bm_head_bind.to_cols_array(), pose: Some(bm_head_pose.to_cols_array()) },
            Joint { name: "FB_Jaw".into(), parent: Some(2), bind: bm_head_bind.to_cols_array(), pose: None },
            Joint { name: "PH_L_Hand".into(), parent: Some(0), bind: id, pose: None },
        ];
        // Vertex 0 weighted to BM_Head (collapses to SKEL_Head); Vertex 1 weighted to 5 kept helpers (preserves JOINTS_1!)
        let prim = TriPrim {
            name: "mesh".into(),
            material: None,
            positions: vec![[0.1, 0.0, 1.70], [0.0, 0.0, 1.0]],
            normals: Some(vec![[0.0, 0.0, 1.0], [0.0, 0.0, 1.0]]),
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[2, 0, 0, 0], [0, 4, 5, 6]]),
            weights: Some(vec![[255, 0, 0, 0], [60, 55, 50, 45]]),
            joints1: Some(vec![[0, 0, 0, 0], [7, 0, 0, 0]]),
            weights1: Some(vec![[0, 0, 0, 0], [45, 0, 0, 0]]),
            indices: vec![0, 1, 0],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should keep helpers");
        assert_eq!(rep.original_joints, 9);
        assert_eq!(rep.kept_joints, 6); // keeps SKEL_ROOT, SKEL_Head, MH_L_Elbow, RB_L_ArmRoll, FB_L_Eyeball, FB_Jaw; drops BM_Head, GM_Collar, PH_L_Hand
        assert!(rep.baked_body_shape);
        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        assert!(!names.contains(&"BM_Head") && !names.contains(&"GM_Collar") && !names.contains(&"PH_L_Hand"));
        for keep in ["SKEL_ROOT", "SKEL_Head", "MH_L_Elbow", "RB_L_ArmRoll", "FB_L_Eyeball", "FB_Jaw"] {
            assert!(names.contains(&keep), "missing kept helper {keep}");
        }
        // FB_L_Eyeball re-parented from collapsed BM_Head onto SKEL_Head with unit scale and pose=None
        let head_i = joints.iter().position(|j| j.name == "SKEL_Head").unwrap();
        let eye = joints.iter().find(|j| j.name == "FB_L_Eyeball").unwrap();
        assert_eq!(eye.parent, Some(head_i));
        assert!(eye.pose.is_none());
        assert!((Mat4::from_cols_array(&eye.bind).x_axis.truncate().length() - 1.0).abs() < 1e-5);
        // v0 baked by BM_Head 1.08 scale + 0.02 z shift
        let p = &groups[0].prims[0];
        assert!((p.positions[0][2] - 1.728).abs() < 1e-4);
        assert_eq!(p.joints.as_ref().unwrap()[0][0], head_i as u16);
        // v1 preserves all 5 influences across JOINTS_0 + JOINTS_1 summing to 255
        let wsum: u32 = p.weights.as_ref().unwrap()[1].iter().chain(p.weights1.as_ref().unwrap()[1].iter()).map(|&w| w as u32).sum();
        assert_eq!(wsum, 255);
        assert!(p.weights1.as_ref().unwrap()[1][0] > 0);
    }

    #[test]
    fn baked_helpers_drops_gameplay_clutter_and_keeps_active_gm_elbow_knee_only() {
        use glam::Mat4;
        let id = Mat4::IDENTITY.to_cols_array();
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },             // 0: keep
            Joint { name: "SKEL_Head".into(), parent: Some(0), bind: id, pose: None },          // 1: keep
            Joint { name: "SKEL_L_Forearm".into(), parent: Some(0), bind: id, pose: None },     // 2: keep
            Joint { name: "RB_R_Thigh03".into(), parent: Some(0), bind: id, pose: None },       // 3: keep
            Joint { name: "FACIAL_C_FacialRoot".into(), parent: Some(1), bind: id, pose: None },// 4: drop (clutter)
            Joint { name: "FB_L_Eyeball_Roll".into(), parent: Some(4), bind: id, pose: None },  // 5: keep -> reparent to SKEL_Head
            Joint { name: "PH_RifleSupport".into(), parent: Some(0), bind: id, pose: None },    // 6: drop
            Joint { name: "OH_LookTarget".into(), parent: Some(0), bind: id, pose: None },      // 7: drop
            Joint { name: "HH_R_BackUpper".into(), parent: Some(0), bind: id, pose: None },     // 8: drop
            Joint { name: "XH_SecondarySurface".into(), parent: None, bind: id, pose: None },   // 9: drop
            Joint { name: "EO_L_Foot".into(), parent: Some(0), bind: id, pose: None },          // 10: drop
            Joint { name: "IK_L_Foot".into(), parent: Some(0), bind: id, pose: None },          // 11: drop
            Joint { name: "GM_U01_L_Elbow_O".into(), parent: Some(2), bind: id, pose: None },   // 12: keep (skinned!)
            Joint { name: "GM_U01_R_Elbow_O".into(), parent: Some(2), bind: id, pose: None },   // 13: drop (unskinned!)
            Joint { name: "GM_L01_R_Knee_CF.7".into(), parent: Some(3), bind: id, pose: None }, // 14: keep (skinned in joints1!)
            Joint { name: "GM_L01_R_Knee_CB.5".into(), parent: Some(3), bind: id, pose: None }, // 15: drop (unskinned duplicate!)
            Joint { name: "GM_U01_C_Spine0_CF".into(), parent: Some(0), bind: id, pose: None }, // 16: drop (skinned but non-elbow/knee!)
        ];
        // v0 weighted to GM_U01_L_Elbow_O (12) + GM_U01_C_Spine0_CF (16) + GM_L01_R_Knee_CF.7 (14 in joints1)
        let prim = TriPrim {
            name: "garment".into(),
            material: None,
            positions: vec![[0.0, 0.0, 1.0], [0.1, 0.0, 1.0], [0.0, 0.1, 1.0]],
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[12, 16, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            weights: Some(vec![[100, 100, 0, 0], [255, 0, 0, 0], [255, 0, 0, 0]]),
            joints1: Some(vec![[14, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            weights1: Some(vec![[55, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            indices: vec![0, 1, 2],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should simplify");
        assert_eq!(rep.original_joints, 17);
        assert_eq!(rep.kept_joints, 7);
        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        for keep in [
            "SKEL_ROOT",
            "SKEL_Head",
            "SKEL_L_Forearm",
            "RB_R_Thigh03",
            "FB_L_Eyeball_Roll",
            "GM_U01_L_Elbow_O",
            "GM_L01_R_Knee_CF.7",
        ] {
            assert!(names.contains(&keep), "missing kept bone {keep} in {names:?}");
        }
        for drop in [
            "FACIAL_C_FacialRoot",
            "PH_RifleSupport",
            "OH_LookTarget",
            "HH_R_BackUpper",
            "XH_SecondarySurface",
            "EO_L_Foot",
            "IK_L_Foot",
            "GM_U01_R_Elbow_O",
            "GM_L01_R_Knee_CB.5",
            "GM_U01_C_Spine0_CF",
        ] {
            assert!(!names.contains(&drop), "clutter bone {drop} should have been dropped");
        }
        // FB_L_Eyeball_Roll reparented cleanly onto SKEL_Head after FACIAL_C_FacialRoot dropped
        let head_i = joints.iter().position(|j| j.name == "SKEL_Head").unwrap();
        let eye = joints.iter().find(|j| j.name == "FB_L_Eyeball_Roll").unwrap();
        assert_eq!(eye.parent, Some(head_i));
        // GM_U01_L_Elbow_O and GM_L01_R_Knee_CF.7 preserved on v0 while GM_U01_C_Spine0_CF folded onto SKEL_ROOT
        let elbow_i = joints.iter().position(|j| j.name == "GM_U01_L_Elbow_O").unwrap() as u16;
        let knee_i = joints.iter().position(|j| j.name == "GM_L01_R_Knee_CF.7").unwrap() as u16;
        let root_i = joints.iter().position(|j| j.name == "SKEL_ROOT").unwrap() as u16;
        let p = &groups[0].prims[0];
        let v0_js = p.joints.as_ref().unwrap()[0];
        let v0_ws = p.weights.as_ref().unwrap()[0];
        let active: Vec<(u16, u8)> = v0_js.into_iter().zip(v0_ws).filter(|&(_, w)| w > 0).collect();
        assert!(active.contains(&(elbow_i, 100)), "missing elbow weight: {active:?}");
        assert!(active.contains(&(root_i, 100)), "missing folded spine weight: {active:?}");
        assert!(active.contains(&(knee_i, 55)), "missing knee weight: {active:?}");
    }

    #[test]
    fn baked_helpers_keeps_active_thigh_pelvis_shoulder_gm_and_excludes_gm_cull() {
        use glam::Mat4;
        let id = Mat4::IDENTITY.to_cols_array();
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },                // 0
            Joint { name: "SKEL_Pelvis".into(), parent: Some(0), bind: id, pose: None },           // 1
            Joint { name: "RB_L_Thigh01".into(), parent: Some(1), bind: id, pose: None },          // 2
            Joint { name: "SKEL_L_Clavicle".into(), parent: Some(0), bind: id, pose: None },       // 3
            Joint { name: "GM_L01_L_Thigh01_CB".into(), parent: Some(2), bind: id, pose: None },   // 4: keep (skinned)
            Joint { name: "GM_L01_L_ThighButt_CB".into(), parent: Some(2), bind: id, pose: None }, // 5: keep (skinned)
            Joint { name: "GM_L01_C_Pelvis_CF".into(), parent: Some(1), bind: id, pose: None },    // 6: keep (skinned)
            Joint { name: "GM_U01_L_Delt_O".into(), parent: Some(3), bind: id, pose: None },       // 7: keep (skinned)
            Joint { name: "GM_U01_L_Armpit".into(), parent: Some(0), bind: id, pose: None },       // 8: keep (skinned)
            Joint { name: "GM_U01_L_Trap".into(), parent: Some(0), bind: id, pose: None },         // 9: keep (skinned)
            Joint { name: "GM_U01_L_UpperArm01_O".into(), parent: Some(3), bind: id, pose: None }, // 10: keep (skinned)
            Joint { name: "GM_CULL_C_Pelvis_CF".into(), parent: Some(1), bind: id, pose: None },   // 11: drop (GM_CULL_* excluded even when skinned!)
            Joint { name: "GM_L01_R_Thigh01_CB.5".into(), parent: Some(2), bind: id, pose: None }, // 12: drop (unskinned duplicate)
        ];
        let prim = TriPrim {
            name: "garment".into(),
            material: None,
            positions: vec![[0.0, 0.0, 1.0]; 3],
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[4, 5, 6, 7], [8, 9, 10, 11], [0, 0, 0, 0]]),
            weights: Some(vec![[64, 64, 64, 63], [64, 64, 64, 63], [255, 0, 0, 0]]),
            joints1: None,
            weights1: None,
            indices: vec![0, 1, 2],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should simplify");
        assert_eq!(rep.kept_joints, 11);
        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        for keep in [
            "GM_L01_L_Thigh01_CB",
            "GM_L01_L_ThighButt_CB",
            "GM_L01_C_Pelvis_CF",
            "GM_U01_L_Delt_O",
            "GM_U01_L_Armpit",
            "GM_U01_L_Trap",
            "GM_U01_L_UpperArm01_O",
        ] {
            assert!(names.contains(&keep), "missing kept GM volume helper {keep}");
        }
        assert!(!names.contains(&"GM_CULL_C_Pelvis_CF"), "GM_CULL_* must stay excluded");
        assert!(!names.contains(&"GM_L01_R_Thigh01_CB.5"), "unskinned GM duplicate must stay excluded");
    }

    #[test]
    fn baked_helpers_keeps_active_wrist_forearm_and_calf_ankle_gm_helpers() {
        use glam::Mat4;
        let id = Mat4::IDENTITY.to_cols_array();
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },               // 0
            Joint { name: "SKEL_L_Forearm".into(), parent: Some(0), bind: id, pose: None },       // 1
            Joint { name: "SKEL_L_Calf".into(), parent: Some(0), bind: id, pose: None },          // 2
            Joint { name: "GM_U01_L_Forearm01_O".into(), parent: Some(1), bind: id, pose: None }, // 3: keep (skinned)
            Joint { name: "GM_U01_L_Forearm02_CB".into(), parent: Some(1), bind: id, pose: None },// 4: keep (skinned)
            Joint { name: "GM_U01_L_Wrist_I".into(), parent: Some(1), bind: id, pose: None },     // 5: keep (skinned)
            Joint { name: "GM_L01_L_Calf01_CB".into(), parent: Some(2), bind: id, pose: None },   // 6: keep (skinned)
            Joint { name: "GM_L01_L_Calf02_CF".into(), parent: Some(2), bind: id, pose: None },   // 7: keep (skinned)
            Joint { name: "GM_L01_L_Ankle_O".into(), parent: Some(2), bind: id, pose: None },     // 8: keep (skinned)
            Joint { name: "GM_U01_R_Forearm02_CB".into(), parent: Some(1), bind: id, pose: None },// 9: drop (unskinned)
            Joint { name: "GM_L01_R_Calf02_CF".into(), parent: Some(2), bind: id, pose: None },   // 10: drop (unskinned)
            Joint { name: "GM_CULL_L_Forearm02_CB".into(), parent: Some(1), bind: id, pose: None },// 11: drop (GM_CULL_*)
        ];
        let prim = TriPrim {
            name: "garment".into(),
            material: None,
            positions: vec![[0.0, 0.0, 1.0]; 3],
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[3, 4, 5, 6], [7, 8, 11, 0], [0, 0, 0, 0]]),
            weights: Some(vec![[64, 64, 64, 63], [85, 85, 85, 0], [255, 0, 0, 0]]),
            joints1: None,
            weights1: None,
            indices: vec![0, 1, 2],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should simplify");
        assert_eq!(rep.kept_joints, 9);
        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        for keep in [
            "GM_U01_L_Forearm01_O",
            "GM_U01_L_Forearm02_CB",
            "GM_U01_L_Wrist_I",
            "GM_L01_L_Calf01_CB",
            "GM_L01_L_Calf02_CF",
            "GM_L01_L_Ankle_O",
        ] {
            assert!(names.contains(&keep), "missing kept wrist/calf GM helper {keep}");
        }
        assert!(!names.contains(&"GM_U01_R_Forearm02_CB"));
        assert!(!names.contains(&"GM_L01_R_Calf02_CF"));
        assert!(!names.contains(&"GM_CULL_L_Forearm02_CB"));
    }

    #[test]
    fn baked_helpers_collapses_pruned_gm_to_closest_anatomical_helper_excluding_cosmetics() {
        use glam::{Mat4, Vec3};
        let at = |x: f32, y: f32, z: f32| Mat4::from_translation(Vec3::new(x, y, z)).to_cols_array();
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: at(0.0, 0.0, 0.0), pose: None },             // 0
            Joint { name: "SKEL_Spine0".into(), parent: Some(0), bind: at(0.0, 0.0, 1.00), pose: None },       // 1
            Joint { name: "SKEL_Spine3".into(), parent: Some(1), bind: at(0.0, 0.0, 1.30), pose: None },       // 2
            Joint { name: "RB_L_Thigh03".into(), parent: Some(0), bind: at(0.10, 0.0, 0.60), pose: None },     // 3
            Joint { name: "MH_L_HipSide".into(), parent: Some(1), bind: at(0.16, 0.0, 0.98), pose: None },     // 4: anatomical L helper
            Joint { name: "MH_L_BeltLoop".into(), parent: Some(1), bind: at(0.15, 0.0, 1.01), pose: None },    // 5: cosmetic (excluded!)
            Joint { name: "MH_L_Teres".into(), parent: Some(2), bind: at(0.05, 0.08, 1.32), pose: None },      // 6: L helper (must NOT grab center GM!)
            Joint { name: "MH_RibMid".into(), parent: Some(2), bind: at(0.0, 0.02, 1.32), pose: None },        // 7: center anatomical helper
            // Pruned GM bones:
            // 8: already parented to RB_L_Thigh03 -> must stay on RB_L_Thigh03
            Joint { name: "GM_L01_L_Thigh02_O".into(), parent: Some(3), bind: at(0.14, 0.0, 0.64), pose: None },
            // 9: lateral L spine GM -> must collapse to MH_L_HipSide (5 cm), skipping closer MH_L_BeltLoop (1 cm)
            Joint { name: "GM_L01_C_Spine0_L".into(), parent: Some(1), bind: at(0.15, 0.0, 1.02), pose: None },
            // 10: center spine GM -> must collapse to center MH_RibMid (6 cm), NOT closer lateral MH_L_Teres (5 cm) or SKEL_Spine3 (8.2 cm)
            Joint { name: "GM_U01_C_Spine3_CB".into(), parent: Some(2), bind: at(0.0, 0.08, 1.32), pose: None },
            // 11: pruned GM sitting very close (2 cm) to SKEL_Spine0 (< 4 cm & closer than any helper) -> SKEL_Spine0
            Joint { name: "GM_U01_C_Spine0_CF".into(), parent: Some(2), bind: at(0.0, 0.02, 1.00), pose: None },
        ];
        // One vertex per pruned GM bone so we can read exact collapsed joint index directly.
        let prim = TriPrim {
            name: "garment".into(),
            material: None,
            positions: vec![[0.0, 0.0, 1.0]; 4],
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[8, 0, 0, 0], [9, 0, 0, 0], [10, 0, 0, 0], [11, 0, 0, 0]]),
            weights: Some(vec![[255, 0, 0, 0]; 4]),
            joints1: None,
            weights1: None,
            indices: vec![0, 1, 2, 1, 2, 3],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let _rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should simplify");
        let idx_of = |n: &str| joints.iter().position(|j| j.name == n).unwrap() as u16;
        let js = groups[0].prims[0].joints.as_ref().unwrap();
        assert_eq!(js[0][0], idx_of("RB_L_Thigh03"), "helper-parented Thigh02 must stay on RB_L_Thigh03");
        assert_eq!(js[1][0], idx_of("MH_L_HipSide"), "lateral Spine0_L must merge to MH_L_HipSide, ignoring MH_L_BeltLoop");
        assert_eq!(js[2][0], idx_of("MH_RibMid"), "center Spine3_CB must merge to center MH_RibMid, not lateral MH_L_Teres");
        assert_eq!(js[3][0], idx_of("SKEL_Spine0"), "GM within 4cm of SKEL_Spine0 (< helper dist) must merge to SKEL_Spine0");
    }

    #[test]
    fn baked_helpers_keeps_active_bm_trapezius_and_drops_unskinned() {
        use glam::{Mat4, Vec3};
        let id = Mat4::IDENTITY.to_cols_array();
        let trap_bind = Mat4::from_translation(Vec3::new(0.1, 0.0, 1.50));
        let trap_pose = Mat4::from_translation(Vec3::new(0.1, 0.0, 1.52)) * Mat4::from_scale(Vec3::splat(1.05));
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },               // 0: keep
            Joint { name: "SKEL_L_Clavicle".into(), parent: Some(0), bind: id, pose: None },      // 1: keep
            Joint { name: "BM_L_Clavicle".into(), parent: Some(1), bind: id, pose: None },        // 2: drop (collapses -> SKEL_L_Clavicle)
            Joint { name: "BM_L_Trapezius".into(), parent: Some(2), bind: trap_bind.to_cols_array(), pose: Some(trap_pose.to_cols_array()) }, // 3: keep (skinned!)
            Joint { name: "BM_R_Trapezius".into(), parent: Some(1), bind: id, pose: None },       // 4: drop (unskinned!)
            Joint { name: "BM_L_Trap".into(), parent: Some(1), bind: id, pose: None },            // 5: drop (not _Trapezius)
        ];
        // v0 weighted 100% to BM_L_Trapezius (3); v1 weighted to BM_L_Clavicle (2) + BM_L_Trap (5)
        let prim = TriPrim {
            name: "torso".into(),
            material: None,
            positions: vec![[0.1, 0.0, 1.60], [0.0, 0.0, 1.45]],
            normals: Some(vec![[0.0, 0.0, 1.0]; 2]),
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            joints: Some(vec![[3, 0, 0, 0], [2, 5, 0, 0]]),
            weights: Some(vec![[255, 0, 0, 0], [128, 127, 0, 0]]),
            joints1: None,
            weights1: None,
            indices: vec![0, 1, 0],
            morphs: vec![],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = bake_rig_with_helpers(&mut groups, &mut joints).expect("should simplify");
        assert_eq!(rep.kept_joints, 3); // SKEL_ROOT, SKEL_L_Clavicle, BM_L_Trapezius
        assert!(rep.baked_body_shape);
        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        assert!(names.contains(&"BM_L_Trapezius"));
        assert!(!names.contains(&"BM_R_Trapezius"));
        assert!(!names.contains(&"BM_L_Clavicle"));
        assert!(!names.contains(&"BM_L_Trap"));
        // BM_L_Trapezius reparented from collapsed BM_L_Clavicle onto SKEL_L_Clavicle, orthonormalized, pose=None
        let clav_i = joints.iter().position(|j| j.name == "SKEL_L_Clavicle").unwrap();
        let trap_i = joints.iter().position(|j| j.name == "BM_L_Trapezius").unwrap();
        let trap = &joints[trap_i];
        assert_eq!(trap.parent, Some(clav_i));
        assert!(trap.pose.is_none());
        let tb = Mat4::from_cols_array(&trap.bind);
        assert!((tb.x_axis.truncate().length() - 1.0).abs() < 1e-5);
        assert!((tb.w_axis.z - 1.52).abs() < 1e-5);
        // v0 position baked by BM_L_Trapezius: 1.52 + (1.60 - 1.50) * 1.05 = 1.625, stays skinned to BM_L_Trapezius
        let p = &groups[0].prims[0];
        assert!((p.positions[0][2] - 1.625).abs() < 1e-4, "{:?}", p.positions[0]);
        assert_eq!(p.joints.as_ref().unwrap()[0][0], trap_i as u16);
        assert_eq!(p.joints.as_ref().unwrap()[1][0], clav_i as u16);
    }

    #[test]
    fn clean_rig_prunes_unskinned_gameplay_clutter_without_baking_geometry_or_morph_bones() {
        use glam::{Mat4, Vec3};
        assert_eq!(RigMode::parse("clean").unwrap(), RigMode::Clean);
        assert_eq!(RigMode::parse("raw-clean").unwrap(), RigMode::Clean);
        assert_eq!(RigMode::parse("native-clean").unwrap(), RigMode::Clean);
        assert_eq!(RigMode::Clean.as_str(), "clean");

        let id = Mat4::IDENTITY.to_cols_array();
        let bm_bind = Mat4::from_translation(Vec3::new(0.0, 0.0, 1.60)).to_cols_array();
        let bm_pose = (Mat4::from_translation(Vec3::new(0.0, 0.0, 1.65)) * Mat4::from_scale(Vec3::splat(1.10))).to_cols_array();
        let mut joints = vec![
            Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },             // 0: keep
            Joint { name: "SKEL_Head".into(), parent: Some(0), bind: bm_bind, pose: None },     // 1: keep
            Joint { name: "BM_Head".into(), parent: Some(1), bind: bm_bind, pose: Some(bm_pose) }, // 2: keep (unbaked!)
            Joint { name: "GM_U01_C_Spine0_CF".into(), parent: Some(0), bind: id, pose: None }, // 3: keep
            Joint { name: "PH_RifleSupport".into(), parent: Some(0), bind: id, pose: None },    // 4: drop (clutter)
            Joint { name: "OH_LookTarget".into(), parent: None, bind: id, pose: None },         // 5: drop (clutter)
            Joint { name: "HH_R_BackUpper".into(), parent: Some(0), bind: id, pose: None },     // 6: drop (clutter)
            Joint { name: "Watch_Root".into(), parent: Some(0), bind: id, pose: None },         // 7: keep (ancestor of skinned Watch_Case!)
            Joint { name: "Watch_Case".into(), parent: Some(7), bind: id, pose: None },         // 8: keep (skinned!)
            Joint { name: "FACIAL_C_FacialRoot".into(), parent: Some(1), bind: id, pose: None },// 9: keep
            Joint { name: "SEC_L_Full_Breast".into(), parent: Some(0), bind: id, pose: None },  // 10: keep
            Joint { name: "EarRig_L_Canal".into(), parent: Some(2), bind: id, pose: None },     // 11: keep
        ];
        let orig_pos = vec![[0.1, 0.0, 1.70], [0.2, 0.0, 1.0]];
        let orig_morph = vec![[0.01, 0.0, 0.0], [0.0, 0.0, 0.0]];
        let prim = TriPrim {
            name: "mesh".into(),
            material: None,
            positions: orig_pos.clone(),
            normals: Some(vec![[0.0, 0.0, 1.0]; 2]),
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            // v0 weighted to BM_Head (2), v1 weighted to Watch_Case (8) + GM_U01_C_Spine0_CF (3) in joints1,
            // with zero-weight slot referencing dropped OH_LookTarget (5) to test safe zero-slot remapping!
            joints: Some(vec![[2, 5, 0, 0], [8, 0, 0, 0]]),
            weights: Some(vec![[255, 0, 0, 0], [200, 0, 0, 0]]),
            joints1: Some(vec![[0, 0, 0, 0], [3, 0, 0, 0]]),
            weights1: Some(vec![[0, 0, 0, 0], [55, 0, 0, 0]]),
            indices: vec![0, 1, 0],
            morphs: vec![("face_000".into(), orig_morph.clone())],
            regions: None,
            tint: None,
        };
        let mut groups = vec![NodeGroup { name: "part".into(), prims: vec![prim] }];
        let rep = simplify_rig_with(&mut groups, &mut joints, RigMode::Clean).expect("should clean rig");
        assert_eq!(rep.original_joints, 12);
        assert_eq!(rep.kept_joints, 9);
        assert!(!rep.baked_body_shape);
        assert!(rep.baked_head_skin_rage.is_none());
        assert!(rep.baked_skin_by_hash_rage.is_empty());

        let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
        for drop in ["PH_RifleSupport", "OH_LookTarget", "HH_R_BackUpper"] {
            assert!(!names.contains(&drop), "clutter {drop} should be dropped");
        }
        for keep in [
            "SKEL_ROOT",
            "SKEL_Head",
            "BM_Head",
            "GM_U01_C_Spine0_CF",
            "Watch_Root",
            "Watch_Case",
            "FACIAL_C_FacialRoot",
            "SEC_L_Full_Breast",
            "EarRig_L_Canal",
        ] {
            assert!(names.contains(&keep), "missing kept bone {keep}");
        }
        // Zero geometry/morph baking and preserved BM_Head pose!
        let p = &groups[0].prims[0];
        assert_eq!(p.positions, orig_pos);
        assert_eq!(p.morphs[0].1, orig_morph);
        assert_eq!(p.weights.as_ref().unwrap(), &vec![[255, 0, 0, 0], [200, 0, 0, 0]]);
        assert_eq!(p.weights1.as_ref().unwrap(), &vec![[0, 0, 0, 0], [55, 0, 0, 0]]);
        let bm = joints.iter().find(|j| j.name == "BM_Head").unwrap();
        assert_eq!(bm.bind, bm_bind);
        assert_eq!(bm.pose, Some(bm_pose));
        // Watch_Case parent points to remapped Watch_Root; all joint indices in bounds!
        let watch_root_i = joints.iter().position(|j| j.name == "Watch_Root").unwrap();
        let watch_case = joints.iter().find(|j| j.name == "Watch_Case").unwrap();
        assert_eq!(watch_case.parent, Some(watch_root_i));
        for j4 in p.joints.as_ref().unwrap().iter().chain(p.joints1.as_ref().unwrap().iter()) {
            for &ji in j4 {
                assert!((ji as usize) < joints.len(), "out-of-range remapped joint index {ji}");
            }
        }
    }

    #[test]
    fn cull_footwear_masks_clamps_above_boot_rim() {
        use crate::export::PartLayer;
        let mk_prim = |positions: Vec<[f32; 3]>, regions: Option<Vec<[u8; 4]>>, indices: Vec<u32>| TriPrim {
            name: "m".into(),
            positions,
            normals: None,
            tangents: None,
            uvs: vec![],
            colors: None,
            colors1: None,
            regions,
            tint: None,
            indices,
            material: None,
            joints: None,
            weights: None,
            joints1: None,
            weights1: None,
            morphs: vec![],
        };
        // Boot spans Z = [-0.90, -0.62] in RAGE Z-up
        let boot = NodeGroup {
            name: "boots_fr1_000_high_full".into(),
            prims: vec![mk_prim(vec![[0.0, 0.0, -0.90], [0.1, 0.0, -0.62], [-0.1, 0.0, -0.62]], None, vec![0, 1, 2])],
        };
        // Pants have 2 triangles both tagged with region 1:
        // tri 0 is below -0.62 (inside boot -> culled), tri 1 extends above -0.62 (above boot rim -> kept).
        let pants = NodeGroup {
            name: "pants_fr1_000_long_alt_00".into(),
            prims: vec![mk_prim(
                vec![
                    [0.0, 0.0, -0.67], [0.1, 0.0, -0.65], [-0.1, 0.0, -0.63], // inside boot
                    [0.0, 0.0, -0.63], [0.1, 0.0, -0.55], [-0.1, 0.0, -0.50], // straddling/above boot rim
                ],
                Some(vec![[1, 0, 0, 0]; 6]),
                vec![0, 1, 2, 3, 4, 5],
            )],
        };
        let mask_r1 = format!("{}{:016x}", "0".repeat(48), 1u64);
        let mut layers = HashMap::new();
        layers.insert(
            pants.name.clone(),
            PartLayer { layer: "1".into(), insert: false, garment: true, hides: vec![], feet_masks: vec![mask_r1], ..Default::default() },
        );
        let mut groups = vec![boot, pants];
        let culled = cull_footwear_masks(&mut groups, &layers);
        assert_eq!(culled, vec![("pants_fr1_000_long_alt_00".to_string(), 1)]);
        // Only the below-rim triangle was removed; the above-rim triangle remains intact
        assert_eq!(groups[1].prims[0].indices, vec![3, 4, 5]);
    }
}
