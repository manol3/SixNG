//! Workspace, name recovery, filtering, categories and resumable extraction.
use crate::classify::{looks_like_txd, Kind};
use crate::game::{self, ArchiveInfo};
use crate::resource::{find_resource_name, Resource};
use crate::scan::{self, ArchiveIndex, Entry};
use crate::texture;
use anyhow::{anyhow, Context, Result};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub type Progress = Arc<dyn Fn(&str, u64, u64) + Send + Sync>;

pub fn no_progress() -> Progress {
    Arc::new(|_, _, _| {})
}

#[derive(Clone)]
pub struct Workspace {
    pub game: PathBuf,
    pub work: PathBuf,
}

impl Workspace {
    pub fn new(game: impl Into<PathBuf>, work: impl Into<PathBuf>) -> Self {
        let work = work.into();
        crate::names::set_work_dir(&work);
        Workspace { game: game.into(), work }
    }
    pub fn index_dir(&self) -> PathBuf {
        self.work.join("index")
    }
    pub fn archives(&self) -> Vec<ArchiveInfo> {
        game::discover(&self.game)
    }
    pub fn resolve(&self, q: &str) -> Result<ArchiveInfo> {
        let all = self.archives();
        game::resolve(&all, q).cloned().ok_or_else(|| anyhow!("archive not found or ambiguous: {q}"))
    }
    /// True when an index exists and was written by this tool version
    /// (older formats need re-indexing; checked from the first bytes only).
    pub fn is_indexed(&self, a: &ArchiveInfo) -> bool {
        use std::io::Read;
        let mut head = [0u8; 48];
        let Ok(mut f) = fs::File::open(scan::index_path(&self.index_dir(), &a.id)) else { return false };
        let n = f.read(&mut head).unwrap_or(0);
        let want = format!("\"tool_version\":\"{}\"", crate::INDEX_VERSION);
        String::from_utf8_lossy(&head[..n]).contains(&want)
    }
    pub fn load_index(&self, a: &ArchiveInfo) -> Result<ArchiveIndex> {
        scan::load_index(&scan::index_path(&self.index_dir(), &a.id))
            .and_then(|ix| { anyhow::ensure!(ix.tool_version == crate::INDEX_VERSION, "index version mismatch"); Ok(ix) })
            .with_context(|| format!("{} is not indexed yet, or the index is from an older version (run `sixng index {}`)", a.id, a.id))
    }
    /// Build (or load) the index and run the name pass.
    pub fn ensure_index(&self, a: &ArchiveInfo, force: bool, names: bool, progress: Progress) -> Result<ArchiveIndex> {
        Ok(self.ensure_index_report(a, force, names, progress)?.0)
    }
    /// [`Self::ensure_index`], also saying whether the index was reused,
    /// upgraded from an older version or scanned. After an upgrade only the
    /// entries whose names could not be kept get the name pass.
    pub fn ensure_index_report(&self, a: &ArchiveInfo, force: bool, names: bool, progress: Progress) -> Result<(ArchiveIndex, scan::IndexOutcome)> {
        let p2 = progress.clone();
        let pf: Arc<scan::StageProgressFn> = Arc::new(move |s, d, t| p2(s, d, t));
        let (mut ix, outcome) = scan::build_index_report(&a.path, &a.id, &self.index_dir(), force, Some(pf))?;
        if names && !ix.names_done {
            let only = (!outcome.names_todo.is_empty()).then_some(outcome.names_todo.as_slice());
            recover_names_of(&a.path, &mut ix, only, progress)?;
            scan::save_index(&self.index_dir(), &ix)?;
        }
        Ok((ix, outcome))
    }
}

/// Load each resource's system page and recover name / type.
pub fn recover_names(archive: &Path, ix: &mut ArchiveIndex, progress: Progress) -> Result<()> {
    recover_names_of(archive, ix, None, progress)
}

/// [`recover_names`] for the entries `only` (indices into `entries`; the
/// others keep their names), or every resource when `None`.
pub fn recover_names_of(archive: &Path, ix: &mut ArchiveIndex, only: Option<&[usize]>, progress: Progress) -> Result<()> {
    let idx: Vec<usize> = ix
        .entries
        .iter()
        .enumerate()
        .filter(|(i, e)| matches!(e.kind, Kind::RageObj | Kind::Resource) && only.map_or(true, |o| o.binary_search(i).is_ok()))
        .map(|(i, _)| i)
        .collect();
    let total = idx.len() as u64;
    let done = AtomicU64::new(0);
    let results: Vec<(usize, Option<String>, Option<String>, Vec<String>)> = idx
        .par_chunks(256)
        .flat_map_iter(|chunk| {
            let mut f = fs::File::open(archive).ok();
            let mut out = Vec::new();
            for &i in chunk {
                let e = &ix.entries[i];
                let sys = f.as_mut().and_then(|f| crate::resource::read_sys(f, e).ok().map(|x| x.0));
                let mut name = None;
                let mut rtype = None;
                let mut members = Vec::new();
                if let Some(sys) = sys {
                    if let Some((n, t)) = find_resource_name(&sys) {
                        name = Some(n);
                        rtype = Some(t);
                        let r = Resource { sys, gfx: vec![], gfx_base: 0 };
                        members = crate::drawable::dictionary_members(&r).into_iter().map(|m| m.name).collect();
                    } else if looks_like_txd(&sys) {
                        rtype = Some("txd".into());
                        let r = Resource { sys, gfx: vec![], gfx_base: 0 };
                        name = texture::dict_name(&r);
                    }
                }
                out.push((i, name, rtype, members));
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                if d % 2000 == 0 {
                    progress("names", d, total);
                }
            }
            out
        })
        .collect();
    for (i, n, t, members) in results {
        ix.entries[i].name = n;
        ix.entries[i].rtype = t;
        ix.entries[i].members = members;
    }
    progress("names", total, total);
    ix.names_done = true;
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Filter {
    pub kinds: Vec<Kind>,
    pub rtypes: Vec<String>,
    pub name: Option<String>,
    pub exclude_name: Option<String>,
    pub ids: Vec<String>,
    pub min_size: u64,
    pub limit: Option<usize>,
}

impl Filter {
    pub fn select<'a>(&self, ix: &'a ArchiveIndex) -> Result<Vec<&'a Entry>> {
        self.select_entries(ix.entries.iter())
    }

    /// Export selection also accepts explicit `<entry id>#<member name>` ids.
    pub fn select_exports(&self, ix: &ArchiveIndex) -> Result<Vec<Entry>> {
        let mut members = Vec::new();
        let mut filter = self.clone();
        let resolver = ModelResolver::new(&ix.entries);
        for id in &mut filter.ids {
            if let Some((_base, name)) = id.trim().split_once('#') {
                let (e, _) = resolver.resolve(&ix.entries, id.trim())?;
                let selected = member_entry(e, name)?;
                *id = selected.id.clone();
                if !members.iter().any(|e: &Entry| e.id == selected.id) {
                    members.push(selected);
                }
            }
        }
        Ok(filter.select_entries(ix.entries.iter().chain(members.iter()))?.into_iter().cloned().collect())
    }

    fn select_entries<'a>(&self, entries: impl Iterator<Item = &'a Entry>) -> Result<Vec<&'a Entry>> {
        let re = self.name.as_deref().map(Regex::new).transpose()?;
        let ex = self.exclude_name.as_deref().map(Regex::new).transpose()?;
        // ids as a set: lists can hold tens of thousands of entries
        let idset: std::collections::HashSet<String> = self.ids.iter().map(|i| i.trim().to_ascii_lowercase()).collect();
        let mut v: Vec<&Entry> = entries
            .filter(|e| self.kinds.is_empty() || self.kinds.contains(&e.kind))
            .filter(|e| self.rtypes.is_empty() || e.rtype.as_ref().is_some_and(|t| self.rtypes.contains(t)))
            .filter(|e| idset.is_empty() || idset.contains(&e.id.to_ascii_lowercase()) || idset.contains(&format!("{:x}{}", e.off, e.id.split_once('#').map_or(String::new(), |(_, m)| format!("#{m}")))))
            .filter(|e| e.usize >= self.min_size)
            .filter(|e| match &re {
                Some(r) => e.name.as_deref().is_some_and(|n| r.is_match(n)) || r.is_match(&e.id),
                None => true,
            })
            .filter(|e| match &ex {
                Some(r) => !e.name.as_deref().is_some_and(|n| r.is_match(n)),
                None => true,
            })
            .collect();
        if let Some(l) = self.limit {
            v.truncate(l);
        }
        Ok(v)
    }
}

/// Non-vehicle fragment name prefixes (props, vegetation, peds, glass...).
pub const NON_VEHICLE_FT: &str = r"^(prop_|veg_|glass_|char_|crb_|crm_|armor_|p_|des_|int_|v_|sm_|hei_|xm_|ba_|hc_|player_|wpn_|w_|sprayer_|lo_|vi_|nb|id\d|n\d)";

/// Optional world-space region (min x, min y, max x, max y; RAGE metres) set
/// by the CLI `--bbox`: collision, navmesh, placements and lights only write
/// what intersects it.
static REGION: std::sync::OnceLock<[f32; 4]> = std::sync::OnceLock::new();

pub fn set_region(r: [f32; 4]) {
    let _ = REGION.set(r);
}

/// True when no region is set or the XY box [min, max] intersects it.
pub fn in_region(min: [f32; 3], max: [f32; 3]) -> bool {
    match REGION.get() {
        None => true,
        Some(r) => max[0] >= r[0] && min[0] <= r[2] && max[1] >= r[1] && min[1] <= r[3],
    }
}

/// Maximum explicit bake resolution supported on any edge (`8K`).
pub const MAX_BAKE_RES: u32 = 8192;

/// Valid `--bake-res` presets in pixels (`0` = `Auto`).
pub const BAKE_RES_PRESETS: &[u32] = &[0, 1024, 2048, 4096, 8192];

/// Process-wide baked texture resolution override (`0` = `Auto`, or an explicit
/// target edge such as `1024` / `2048` / `4096` / `8192`). Stored process-wide
/// (like [`REGION`] and `rawtex`) so all procedural/composited bakers share the
/// setting without altering [`ExportOptions`]'s struct layout.
static BAKE_RES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RIG_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static HIGH_RES_BAKE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static BAKE_RES_OVERRIDE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static RIG_MODE_OVERRIDE: std::cell::Cell<Option<crate::outfit::RigMode>> = const { std::cell::Cell::new(None) };
    static IN_HIGH_RES_BAKE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VIEWER_PREVIEW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Normalize a requested bake resolution (`0` = `Auto`, otherwise clamped to
/// `1..=MAX_BAKE_RES`).
pub fn normalize_bake_res(res: u32) -> u32 {
    if res == 0 {
        0
    } else {
        res.min(MAX_BAKE_RES)
    }
}

/// Set the process-wide baked texture resolution override (`0` = `Auto`,
/// `1024` = `1K`, `2048` = `2K`, `4096` = `4K`, `8192` = `8K`).
pub fn set_bake_res(res: u32) {
    BAKE_RES.store(normalize_bake_res(res), Ordering::Relaxed);
}

/// Current baked texture resolution override (`0` = `Auto`), honoring any
/// thread-local [`enter_bake_res`] override first before the process-wide setting.
pub fn bake_res() -> u32 {
    BAKE_RES_OVERRIDE
        .with(|c| c.get())
        .unwrap_or_else(|| BAKE_RES.load(Ordering::Relaxed))
}

/// Parse a CLI `--bake-res` string (`auto`, `0`, `1k`, `1024`, `2k`, `2048`,
/// `4k`, `4096`, `8k`, `8192`, case-insensitive).
pub fn parse_bake_res(s: &str) -> Result<u32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "auto" | "0" => Ok(0),
        "1k" | "1024" => Ok(1024),
        "2k" | "2048" => Ok(2048),
        "4k" | "4096" => Ok(4096),
        "8k" | "8192" => Ok(8192),
        other => Err(anyhow!("unsupported --bake-res {other:?} (expected auto, 1k, 2k, 4k, or 8k)")),
    }
}

/// Human-readable label for a [`BAKE_RES_PRESETS`] value.
pub fn format_bake_res(res: u32) -> &'static str {
    match res {
        0 => "Auto",
        1024 => "1K",
        2048 => "2K",
        4096 => "4K",
        8192 => "8K",
        _ => "Custom",
    }
}

/// Scoped RAII guard for a thread-local [`bake_res`] override, restoring the
/// previous thread-local state on drop without mutating the process-wide atomic
/// (preventing cross-thread races during parallel unit tests).
pub struct BakeResGuard {
    prev: Option<u32>,
}

impl Drop for BakeResGuard {
    fn drop(&mut self) {
        BAKE_RES_OVERRIDE.with(|c| c.set(self.prev));
    }
}

/// Temporarily override [`bake_res`] on the current thread for the lifetime of
/// the returned guard (restoring the previous override on drop).
pub fn enter_bake_res(res: u32) -> BakeResGuard {
    let prev = BAKE_RES_OVERRIDE.with(|c| c.replace(Some(normalize_bake_res(res))));
    BakeResGuard { prev }
}

fn rig_mode_to_u8(mode: crate::outfit::RigMode) -> u8 {
    match mode {
        crate::outfit::RigMode::Native => 0,
        crate::outfit::RigMode::Clean => 1,
        crate::outfit::RigMode::BakedHelpers => 2,
        crate::outfit::RigMode::Simple => 3,
    }
}

fn rig_mode_from_u8(v: u8) -> crate::outfit::RigMode {
    match v {
        1 => crate::outfit::RigMode::Clean,
        2 => crate::outfit::RigMode::BakedHelpers,
        3 => crate::outfit::RigMode::Simple,
        _ => crate::outfit::RigMode::Native,
    }
}

/// Set the process-wide standalone rig export mode (`Native`, `Clean`,
/// `BakedHelpers`, or `Simple`), shared without altering [`ExportOptions`]'s
/// struct layout.
pub fn set_rig_mode(mode: crate::outfit::RigMode) {
    RIG_MODE.store(rig_mode_to_u8(mode), Ordering::Relaxed);
}

/// Current standalone rig export mode, honoring any thread-local
/// [`enter_rig_mode`] override first before the process-wide setting.
pub fn rig_mode() -> crate::outfit::RigMode {
    RIG_MODE_OVERRIDE
        .with(|c| c.get())
        .unwrap_or_else(|| rig_mode_from_u8(RIG_MODE.load(Ordering::Relaxed)))
}

/// Scoped RAII guard for a thread-local [`rig_mode`] override, restoring the
/// previous thread-local state on drop without mutating the process-wide atomic.
pub struct RigModeGuard {
    prev: Option<crate::outfit::RigMode>,
}

impl Drop for RigModeGuard {
    fn drop(&mut self) {
        RIG_MODE_OVERRIDE.with(|c| c.set(self.prev));
    }
}

/// Temporarily override [`rig_mode`] on the current thread for the lifetime of
/// the returned guard (restoring the previous override on drop).
pub fn enter_rig_mode(mode: crate::outfit::RigMode) -> RigModeGuard {
    let prev = RIG_MODE_OVERRIDE.with(|c| c.replace(Some(mode)));
    RigModeGuard { prev }
}

fn maybe_simplify_lod_rig(
    groups: &[crate::gltf::NodeGroup],
    joints: &[crate::gltf::Joint],
    mode: crate::outfit::RigMode,
) -> Option<(Vec<crate::gltf::NodeGroup>, Vec<crate::gltf::Joint>, crate::outfit::SimpleRigReport)> {
    if mode == crate::outfit::RigMode::Native || joints.is_empty() {
        return None;
    }
    let mut g = groups.to_vec();
    let mut j: Vec<crate::gltf::Joint> = joints
        .iter()
        .map(|jn| crate::gltf::Joint {
            name: jn.name.clone(),
            parent: jn.parent,
            bind: jn.bind,
            pose: jn.pose,
        })
        .collect();
    let rep = crate::outfit::simplify_rig_with(&mut g, &mut j, mode)?;
    Some((g, j, rep))
}

/// Scoped RAII guard marking the current thread as extracting a live 3D viewer
/// preview (so GPU shaders keep per-pixel `skin_detail` + live toggle instead
/// of CPU-baking skin/cloth detail maps into the preview textures).
pub struct ViewerPreviewGuard {
    prev: bool,
}

impl Drop for ViewerPreviewGuard {
    fn drop(&mut self) {
        VIEWER_PREVIEW.with(|c| c.set(self.prev));
    }
}

/// Mark the current thread as extracting a live viewer preview until the
/// returned guard drops (zero struct changes to [`ExportOptions`]).
pub fn enter_viewer_preview() -> ViewerPreviewGuard {
    let prev = VIEWER_PREVIEW.with(|c| c.replace(true));
    ViewerPreviewGuard { prev }
}

/// True when the current thread is inside [`enter_viewer_preview`].
pub fn is_viewer_preview() -> bool {
    VIEWER_PREVIEW.with(|c| c.get())
}

/// Re-entrant process-wide serialization guard for `>= 4K` procedural bakes.
/// Because each baker already parallelizes across rows via Rayon, serializing
/// `>= 4K` bakes across parts keeps peak RAM bounded without stalling throughput.
pub struct HighResBakeGuard {
    _lock: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for HighResBakeGuard {
    fn drop(&mut self) {
        if self._lock.is_some() {
            IN_HIGH_RES_BAKE.with(|c| c.set(false));
        }
    }
}

/// Acquire [`HighResBakeGuard`] when `max(w, h) >= 4096` (re-entrant safe on
/// the same thread; no-op for `<= 2K` bakes).
pub fn high_res_bake_guard(w: u32, h: u32) -> HighResBakeGuard {
    if w.max(h) < 4096 {
        return HighResBakeGuard { _lock: None };
    }
    let already = IN_HIGH_RES_BAKE.with(|c| c.get());
    if already {
        return HighResBakeGuard { _lock: None };
    }
    let lock = HIGH_RES_BAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    IN_HIGH_RES_BAKE.with(|c| c.set(true));
    HighResBakeGuard { _lock: Some(lock) }
}

/// Compute target dimensions `(out_w, out_h)` for a baked texture of native
/// size `(w, h)` under override `bake_res` (`0` = keep `(w, h)`). Preserves
/// aspect ratio, guarantees `max(out_w, out_h) >= bake_res.min(MAX_BAKE_RES)`,
/// and never downscales inputs already larger than `bake_res`.
pub fn bake_target_dims(w: u32, h: u32, bake_res: u32) -> (u32, u32) {
    if bake_res == 0 || w == 0 || h == 0 {
        return (w, h);
    }
    let target = bake_res.min(MAX_BAKE_RES);
    if w.max(h) >= target {
        return (w, h);
    }
    if w >= h {
        let out_h = ((h as u64 * target as u64 + (w as u64 / 2)) / w as u64).max(1) as u32;
        (target, out_h)
    } else {
        let out_w = ((w as u64 * target as u64 + (h as u64 / 2)) / h as u64).max(1) as u32;
        (out_w, target)
    }
}

/// Compute target dimensions `(out_w, out_h)` for a `wide_k * w` by `h` canvas
/// (such as `Space::BodyUpper` or `udim_unfold`, `wide_k = 2`) under override
/// `bake_res` (`0` = keep `(w * wide_k, h)`). Clamps the final longer edge so
/// `2W × H` canvases never exceed `MAX_BAKE_RES` (e.g. `8192 × 4096`, never
/// `16384 × 8192`) and keeps `out_w` an exact multiple of `wide_k`.
pub fn bake_wide_target_dims(w: u32, h: u32, wide_k: u32, bake_res: u32) -> (u32, u32) {
    let k = wide_k.max(1);
    let nat_w = w.saturating_mul(k);
    if bake_res == 0 || w == 0 || h == 0 {
        return (nat_w, h);
    }
    let cap = bake_res.min(MAX_BAKE_RES);
    let target = cap.max(w.max(h)).min(MAX_BAKE_RES);
    if nat_w.max(h) == target {
        return (nat_w, h);
    }
    if nat_w >= h {
        let out_w = ((target / k).max(1) * k).min(MAX_BAKE_RES);
        let out_h = ((h as u64 * out_w as u64 + (nat_w as u64 / 2)) / nat_w as u64).max(1) as u32;
        (out_w, out_h)
    } else {
        let out_h = target;
        let raw_w = ((nat_w as u64 * out_h as u64 + (h as u64 / 2)) / h as u64).max(1) as u32;
        let out_w = (((raw_w + k / 2) / k).max(1) * k).min(MAX_BAKE_RES);
        (out_w, out_h)
    }
}

/// Smooth cubic Hermite ramp `0.0 -> 1.0` over `[edge0, edge1]`.
#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Edge-preserving deblocking weight (`1.0` on gentle 4x4 BC block quantization
/// steps between locally smooth blocks, smoothly rolling off to `0.0` at real
/// edges or high-frequency interior detail).
#[inline]
fn deblock_weight(jump: f32, grad_max: f32) -> f32 {
    const EDGE_LO: f32 = 10.0;
    const EDGE_HI: f32 = 24.0;
    const FLAT_LO: f32 = 10.0;
    const FLAT_HI: f32 = 22.0;
    let w_edge = 1.0 - smoothstep_f32(EDGE_LO, EDGE_HI, jump);
    let w_flat = 1.0 - smoothstep_f32(FLAT_LO, FLAT_HI, grad_max);
    w_edge * w_flat
}

/// Ramp-preserving 4-tap boundary correction for `[p1, p0 | q0, q1]`.
/// Returns `delta` such that `p0' = p0 + delta` and `q0' = q0 - delta`.
/// Identically `0.0` on any true linear ramp, eliminates a constant-block
/// staircase into a linear ramp (`delta = d / 3`), and is clamped to `[0, d/2]`
/// (same sign as `d = q0 - p0`) so it can never overshoot or invert a seam.
#[inline]
fn deblock_tap_delta(p1: f32, p0: f32, q0: f32, q1: f32, weight: f32) -> f32 {
    if weight <= 0.0 {
        return 0.0;
    }
    let d = q0 - p0;
    let ideal = (3.0 * d - (q1 - p1)) * (1.0 / 6.0);
    let clamped = if d >= 0.0 {
        ideal.clamp(0.0, 0.5 * d)
    } else {
        ideal.clamp(0.5 * d, 0.0)
    };
    clamped * weight
}

/// Edge-preserving 4x4 BC-block-boundary deblocking for RGBA8 textures.
/// Operates exclusively on texel pairs straddling `4k-1 | 4k` block seams so
/// interior detail stays untouched, using a joint RGB edge gate (zero color
/// fringing) and an independent alpha gate (sharp cutout masks).
fn deblock_4x4_rgba(rgba: &[u8], w: usize, h: usize) -> Vec<f32> {
    let mut buf: Vec<f32> = rgba.iter().map(|&b| b as f32).collect();
    let row_len = w * 4;
    // Horizontal seams (`x = 4, 8, ...`): 4-texel windows `[x-2..x+2]` are disjoint.
    if w >= 8 {
        buf.par_chunks_exact_mut(row_len).for_each(|row| {
            let mut x = 4;
            while x + 1 < w {
                let ip1 = (x - 2) * 4;
                let ip0 = (x - 1) * 4;
                let iq0 = x * 4;
                let iq1 = (x + 1) * 4;
                let jump_rgb = (row[iq0] - row[ip0])
                    .abs()
                    .max((row[iq0 + 1] - row[ip0 + 1]).abs())
                    .max((row[iq0 + 2] - row[ip0 + 2]).abs());
                let grad_rgb = (row[ip0] - row[ip1])
                    .abs()
                    .max((row[ip0 + 1] - row[ip1 + 1]).abs())
                    .max((row[ip0 + 2] - row[ip1 + 2]).abs())
                    .max((row[iq1] - row[iq0]).abs())
                    .max((row[iq1 + 1] - row[iq0 + 1]).abs())
                    .max((row[iq1 + 2] - row[iq0 + 2]).abs());
                let w_rgb = deblock_weight(jump_rgb, grad_rgb);
                if w_rgb > 0.0 {
                    for ch in 0..3 {
                        let d = deblock_tap_delta(row[ip1 + ch], row[ip0 + ch], row[iq0 + ch], row[iq1 + ch], w_rgb);
                        row[ip0 + ch] += d;
                        row[iq0 + ch] -= d;
                    }
                }
                let jump_a = (row[iq0 + 3] - row[ip0 + 3]).abs();
                let grad_a = (row[ip0 + 3] - row[ip1 + 3]).abs().max((row[iq1 + 3] - row[iq0 + 3]).abs());
                let w_a = deblock_weight(jump_a, grad_a);
                if w_a > 0.0 {
                    let d = deblock_tap_delta(row[ip1 + 3], row[ip0 + 3], row[iq0 + 3], row[iq1 + 3], w_a);
                    row[ip0 + 3] += d;
                    row[iq0 + 3] -= d;
                }
                x += 4;
            }
        });
    }
    // Vertical seams (`y = 4, 8, ...`): 4-row bands `[4k+2..4k+6]` are disjoint.
    if h >= 8 {
        buf[2 * row_len..].par_chunks_exact_mut(4 * row_len).for_each(|band| {
            let (r_p1, rest) = band.split_at_mut(row_len);
            let (r_p0, rest) = rest.split_at_mut(row_len);
            let (r_q0, r_q1) = rest.split_at_mut(row_len);
            for x in 0..w {
                let o = x * 4;
                let jump_rgb = (r_q0[o] - r_p0[o])
                    .abs()
                    .max((r_q0[o + 1] - r_p0[o + 1]).abs())
                    .max((r_q0[o + 2] - r_p0[o + 2]).abs());
                let grad_rgb = (r_p0[o] - r_p1[o])
                    .abs()
                    .max((r_p0[o + 1] - r_p1[o + 1]).abs())
                    .max((r_p0[o + 2] - r_p1[o + 2]).abs())
                    .max((r_q1[o] - r_q0[o]).abs())
                    .max((r_q1[o + 1] - r_q0[o + 1]).abs())
                    .max((r_q1[o + 2] - r_q0[o + 2]).abs());
                let w_rgb = deblock_weight(jump_rgb, grad_rgb);
                if w_rgb > 0.0 {
                    for ch in 0..3 {
                        let d = deblock_tap_delta(r_p1[o + ch], r_p0[o + ch], r_q0[o + ch], r_q1[o + ch], w_rgb);
                        r_p0[o + ch] += d;
                        r_q0[o + ch] -= d;
                    }
                }
                let jump_a = (r_q0[o + 3] - r_p0[o + 3]).abs();
                let grad_a = (r_p0[o + 3] - r_p1[o + 3]).abs().max((r_q1[o + 3] - r_q0[o + 3]).abs());
                let w_a = deblock_weight(jump_a, grad_a);
                if w_a > 0.0 {
                    let d = deblock_tap_delta(r_p1[o + 3], r_p0[o + 3], r_q0[o + 3], r_q1[o + 3], w_a);
                    r_p0[o + 3] += d;
                    r_q0[o + 3] -= d;
                }
            }
        });
    }
    buf
}

/// Edge-preserving 4x4 BC-block-boundary deblocking for split R/G tangent-space
/// normal channels (matching BC5 independent X/Y block compression while using
/// combined tangent-angle crease detection so sharp normal creases stay crisp).
fn deblock_4x4_normal_rg(rgba: &[u8], w: usize, h: usize) -> Vec<f32> {
    let mut buf = vec![0.0f32; w * h * 2];
    for (dst, src) in buf.chunks_exact_mut(2).zip(rgba.chunks_exact(4)) {
        dst[0] = src[0] as f32;
        dst[1] = src[1] as f32;
    }
    let row_len = w * 2;
    if w >= 8 {
        buf.par_chunks_exact_mut(row_len).for_each(|row| {
            let mut x = 4;
            while x + 1 < w {
                let ip1 = (x - 2) * 2;
                let ip0 = (x - 1) * 2;
                let iq0 = x * 2;
                let iq1 = (x + 1) * 2;
                let dr = row[iq0] - row[ip0];
                let dg = row[iq0 + 1] - row[ip0 + 1];
                let jump_xy = (dr * dr + dg * dg).sqrt();
                let grad_r = (row[ip0] - row[ip1]).abs().max((row[iq1] - row[iq0]).abs());
                let grad_g = (row[ip0 + 1] - row[ip1 + 1]).abs().max((row[iq1 + 1] - row[iq0 + 1]).abs());
                // Joint angular crease gate prevents smoothing across a sharp crease in either axis,
                // while per-channel interior gradients respect BC5's independent R/G block encoding.
                let w_r = deblock_weight(jump_xy.max(dr.abs()), grad_r);
                if w_r > 0.0 {
                    let d = deblock_tap_delta(row[ip1], row[ip0], row[iq0], row[iq1], w_r);
                    row[ip0] += d;
                    row[iq0] -= d;
                }
                let w_g = deblock_weight(jump_xy.max(dg.abs()), grad_g);
                if w_g > 0.0 {
                    let d = deblock_tap_delta(row[ip1 + 1], row[ip0 + 1], row[iq0 + 1], row[iq1 + 1], w_g);
                    row[ip0 + 1] += d;
                    row[iq0 + 1] -= d;
                }
                x += 4;
            }
        });
    }
    if h >= 8 {
        buf[2 * row_len..].par_chunks_exact_mut(4 * row_len).for_each(|band| {
            let (r_p1, rest) = band.split_at_mut(row_len);
            let (r_p0, rest) = rest.split_at_mut(row_len);
            let (r_q0, r_q1) = rest.split_at_mut(row_len);
            for x in 0..w {
                let o = x * 2;
                let dr = r_q0[o] - r_p0[o];
                let dg = r_q0[o + 1] - r_p0[o + 1];
                let jump_xy = (dr * dr + dg * dg).sqrt();
                let grad_r = (r_p0[o] - r_p1[o]).abs().max((r_q1[o] - r_q0[o]).abs());
                let grad_g = (r_p0[o + 1] - r_p1[o + 1]).abs().max((r_q1[o + 1] - r_q0[o + 1]).abs());
                let w_r = deblock_weight(jump_xy.max(dr.abs()), grad_r);
                if w_r > 0.0 {
                    let d = deblock_tap_delta(r_p1[o], r_p0[o], r_q0[o], r_q1[o], w_r);
                    r_p0[o] += d;
                    r_q0[o] -= d;
                }
                let w_g = deblock_weight(jump_xy.max(dg.abs()), grad_g);
                if w_g > 0.0 {
                    let d = deblock_tap_delta(r_p1[o + 1], r_p0[o + 1], r_q0[o + 1], r_q1[o + 1], w_g);
                    r_p0[o + 1] += d;
                    r_q0[o + 1] -= d;
                }
            }
        });
    }
    buf
}

/// Mitchell-Netravali (`B = 1/3, C = 1/3`) cubic filter kernel: crisp
/// upsampling with minimal overshoot/ringing (`max negative lobe ~ -0.036`).
#[inline]
fn mitchell_netravali(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1.0 {
        ((7.0 / 6.0) * ax - 2.0) * ax * ax + (8.0 / 9.0)
    } else if ax < 2.0 {
        (((-7.0 / 18.0) * ax + 2.0) * ax - (10.0 / 3.0)) * ax + (16.0 / 9.0)
    } else {
        0.0
    }
}

#[derive(Clone, Copy)]
struct BicubicTap {
    idx: [usize; 4],
    w: [f32; 4],
}

fn build_mitchell_taps(src_len: usize, dst_len: usize) -> Vec<BicubicTap> {
    let max_i = (src_len - 1) as isize;
    let scale = src_len as f32 / dst_len as f32;
    (0..dst_len)
        .map(|i| {
            let pos = (i as f32 + 0.5) * scale - 0.5;
            let base = pos.floor() as isize;
            let mut idx = [0usize; 4];
            let mut w = [0.0f32; 4];
            let mut sum = 0.0f32;
            for k in 0..4 {
                let s = base + (k as isize - 1);
                idx[k] = s.clamp(0, max_i) as usize;
                let wk = mitchell_netravali(pos - s as f32);
                w[k] = wk;
                sum += wk;
            }
            if sum.abs() > 1e-6 {
                let inv = 1.0 / sum;
                for wk in &mut w {
                    *wk *= inv;
                }
            }
            BicubicTap { idx, w }
        })
        .collect()
}

/// Rayon-parallel resize for RGBA8 diffuse/MR/spec maps.
/// When upscaling (`nw > w || nh > h`), applies edge-preserving 4x4 BC-block
/// boundary deblocking followed by separable Mitchell-Netravali (`B=1/3, C=1/3`)
/// bicubic resampling; 1:1 native-res returns an untouched copy and pure
/// downscaling uses bilinear filtering.
pub fn resize_rgba_bilinear(rgba: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    if w == 0 || h == 0 || nw == 0 || nh == 0 {
        return Vec::new();
    }
    if w == nw && h == nh {
        return rgba.to_vec();
    }
    let (wi, hi) = (w as usize, h as usize);
    let (nwi, nhi) = (nw as usize, nh as usize);
    if nw > w || nh > h {
        let src = deblock_4x4_rgba(rgba, wi, hi);
        let x_taps = build_mitchell_taps(wi, nwi);
        let y_taps = build_mitchell_taps(hi, nhi);
        // Horizontal pass: `wi x hi` -> `nwi x hi`.
        let mut tmp = vec![0.0f32; nwi * hi * 4];
        tmp.par_chunks_exact_mut(nwi * 4).enumerate().for_each(|(y, dst_row)| {
            let src_row = &src[y * wi * 4..(y + 1) * wi * 4];
            for (x, tap) in x_taps.iter().enumerate() {
                let o0 = tap.idx[0] * 4;
                let o1 = tap.idx[1] * 4;
                let o2 = tap.idx[2] * 4;
                let o3 = tap.idx[3] * 4;
                let [w0, w1, w2, w3] = tap.w;
                let d = x * 4;
                for ch in 0..4 {
                    dst_row[d + ch] = src_row[o0 + ch] * w0
                        + src_row[o1 + ch] * w1
                        + src_row[o2 + ch] * w2
                        + src_row[o3 + ch] * w3;
                }
            }
        });
        // Vertical pass: `nwi x hi` -> `nwi x nhi`.
        let mut out = vec![0u8; nwi * nhi * 4];
        let tmp_stride = nwi * 4;
        out.par_chunks_exact_mut(tmp_stride).enumerate().for_each(|(y, out_row)| {
            let tap = &y_taps[y];
            let r0 = &tmp[tap.idx[0] * tmp_stride..(tap.idx[0] + 1) * tmp_stride];
            let r1 = &tmp[tap.idx[1] * tmp_stride..(tap.idx[1] + 1) * tmp_stride];
            let r2 = &tmp[tap.idx[2] * tmp_stride..(tap.idx[2] + 1) * tmp_stride];
            let r3 = &tmp[tap.idx[3] * tmp_stride..(tap.idx[3] + 1) * tmp_stride];
            let [w0, w1, w2, w3] = tap.w;
            for i in 0..tmp_stride {
                let v = r0[i] * w0 + r1[i] * w1 + r2[i] * w2 + r3[i] * w3;
                out_row[i] = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
        });
        return out;
    }
    let mut out = vec![0u8; nwi * nhi * 4];
    out.par_chunks_exact_mut(nwi * 4).enumerate().for_each(|(y, row)| {
        let v = ((y as f32 + 0.5) / nh as f32) * h as f32 - 0.5;
        let y0 = v.floor().clamp(0.0, (hi - 1) as f32) as usize;
        let y1 = (y0 + 1).min(hi - 1);
        let fy = (v - y0 as f32).clamp(0.0, 1.0);
        let wy0 = 1.0 - fy;
        let row0 = y0 * wi;
        let row1 = y1 * wi;
        for x in 0..nwi {
            let u = ((x as f32 + 0.5) / nw as f32) * w as f32 - 0.5;
            let x0 = u.floor().clamp(0.0, (wi - 1) as f32) as usize;
            let x1 = (x0 + 1).min(wi - 1);
            let fx = (u - x0 as f32).clamp(0.0, 1.0);
            let wx0 = 1.0 - fx;
            let o00 = (row0 + x0) * 4;
            let o10 = (row0 + x1) * 4;
            let o01 = (row1 + x0) * 4;
            let o11 = (row1 + x1) * 4;
            let dst = x * 4;
            for ch in 0..4 {
                let top = rgba[o00 + ch] as f32 * wx0 + rgba[o10 + ch] as f32 * fx;
                let bot = rgba[o01 + ch] as f32 * wx0 + rgba[o11 + ch] as f32 * fx;
                row[dst + ch] = (top * wy0 + bot * fy + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    });
    out
}

/// Rayon-parallel nearest-neighbor resize for discrete-ID RGBA8 maps
/// (such as `speculartex2`, whose `G` channel holds discrete region IDs).
pub fn resize_rgba_nearest(rgba: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    if w == 0 || h == 0 || nw == 0 || nh == 0 {
        return Vec::new();
    }
    if w == nw && h == nh {
        return rgba.to_vec();
    }
    let (wi, hi) = (w as usize, h as usize);
    let (nwi, nhi) = (nw as usize, nh as usize);
    let mut out = vec![0u8; nwi * nhi * 4];
    out.par_chunks_exact_mut(nwi * 4).enumerate().for_each(|(y, row)| {
        let sy = ((y as u64 * h as u64) / nh as u64).min((hi - 1) as u64) as usize;
        let srow = sy * wi;
        for x in 0..nwi {
            let sx = ((x as u64 * w as u64) / nw as u64).min((wi - 1) as u64) as usize;
            let src = (srow + sx) * 4;
            let dst = x * 4;
            row[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    });
    out
}

/// Rayon-parallel resize for tangent-space RGBA8 normal maps with per-texel
/// unit-length renormalization. When upscaling (`nw > w || nh > h`), applies
/// edge-preserving 4x4 BC-block-boundary deblocking + separable Mitchell-Netravali
/// (`B=1/3, C=1/3`) bicubic resampling on split R/G tangent channels with exact
/// unit-length Z reconstruction (`Z = sqrt(max(0, 1 - X^2 - Y^2))`).
pub fn resize_normal_rgba(rgba: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    if w == 0 || h == 0 || nw == 0 || nh == 0 {
        return Vec::new();
    }
    if w == nw && h == nh {
        return rgba.to_vec();
    }
    let (wi, hi) = (w as usize, h as usize);
    let (nwi, nhi) = (nw as usize, nh as usize);
    if nw > w || nh > h {
        let src_rg = deblock_4x4_normal_rg(rgba, wi, hi);
        let x_taps = build_mitchell_taps(wi, nwi);
        let y_taps = build_mitchell_taps(hi, nhi);
        // Horizontal pass on split R/G: `wi x hi` -> `nwi x hi`.
        let mut tmp_rg = vec![0.0f32; nwi * hi * 2];
        tmp_rg.par_chunks_exact_mut(nwi * 2).enumerate().for_each(|(y, dst_row)| {
            let src_row = &src_rg[y * wi * 2..(y + 1) * wi * 2];
            for (x, tap) in x_taps.iter().enumerate() {
                let o0 = tap.idx[0] * 2;
                let o1 = tap.idx[1] * 2;
                let o2 = tap.idx[2] * 2;
                let o3 = tap.idx[3] * 2;
                let [w0, w1, w2, w3] = tap.w;
                let d = x * 2;
                dst_row[d] = src_row[o0] * w0 + src_row[o1] * w1 + src_row[o2] * w2 + src_row[o3] * w3;
                dst_row[d + 1] = src_row[o0 + 1] * w0
                    + src_row[o1 + 1] * w1
                    + src_row[o2 + 1] * w2
                    + src_row[o3 + 1] * w3;
            }
        });
        // Vertical pass on split R/G + exact unit-length Z reconstruction.
        let mut out = vec![0u8; nwi * nhi * 4];
        let tmp_stride = nwi * 2;
        out.par_chunks_exact_mut(nwi * 4).enumerate().for_each(|(y, out_row)| {
            let tap = &y_taps[y];
            let r0 = &tmp_rg[tap.idx[0] * tmp_stride..(tap.idx[0] + 1) * tmp_stride];
            let r1 = &tmp_rg[tap.idx[1] * tmp_stride..(tap.idx[1] + 1) * tmp_stride];
            let r2 = &tmp_rg[tap.idx[2] * tmp_stride..(tap.idx[2] + 1) * tmp_stride];
            let r3 = &tmp_rg[tap.idx[3] * tmp_stride..(tap.idx[3] + 1) * tmp_stride];
            let [w0, w1, w2, w3] = tap.w;
            for x in 0..nwi {
                let s = x * 2;
                let rx = r0[s] * w0 + r1[s] * w1 + r2[s] * w2 + r3[s] * w3;
                let gy = r0[s + 1] * w0 + r1[s + 1] * w1 + r2[s + 1] * w2 + r3[s + 1] * w3;
                let nx = (rx * (2.0 / 255.0) - 1.0).clamp(-1.0, 1.0);
                let ny = (gy * (2.0 / 255.0) - 1.0).clamp(-1.0, 1.0);
                let r2_xy = nx * nx + ny * ny;
                let (ux, uy, uz) = if r2_xy >= 1.0 {
                    let inv = r2_xy.sqrt().recip();
                    (nx * inv, ny * inv, 0.0)
                } else {
                    (nx, ny, (1.0 - r2_xy).sqrt())
                };
                let dst = x * 4;
                out_row[dst] = ((ux * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                out_row[dst + 1] = ((uy * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                out_row[dst + 2] = ((uz * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                out_row[dst + 3] = 255;
            }
        });
        return out;
    }
    let mut out = vec![0u8; nwi * nhi * 4];
    out.par_chunks_exact_mut(nwi * 4).enumerate().for_each(|(y, row)| {
        let v = ((y as f32 + 0.5) / nh as f32) * h as f32 - 0.5;
        let y0 = v.floor().clamp(0.0, (hi - 1) as f32) as usize;
        let y1 = (y0 + 1).min(hi - 1);
        let fy = (v - y0 as f32).clamp(0.0, 1.0);
        let wy0 = 1.0 - fy;
        let row0 = y0 * wi;
        let row1 = y1 * wi;
        for x in 0..nwi {
            let u = ((x as f32 + 0.5) / nw as f32) * w as f32 - 0.5;
            let x0 = u.floor().clamp(0.0, (wi - 1) as f32) as usize;
            let x1 = (x0 + 1).min(wi - 1);
            let fx = (u - x0 as f32).clamp(0.0, 1.0);
            let wx0 = 1.0 - fx;
            let o00 = (row0 + x0) * 4;
            let o10 = (row0 + x1) * 4;
            let o01 = (row1 + x0) * 4;
            let o11 = (row1 + x1) * 4;
            let sample = |ch: usize| -> f32 {
                let top = rgba[o00 + ch] as f32 * wx0 + rgba[o10 + ch] as f32 * fx;
                let bot = rgba[o01 + ch] as f32 * wx0 + rgba[o11 + ch] as f32 * fx;
                (top * wy0 + bot * fy) / 255.0
            };
            let nx = sample(0) * 2.0 - 1.0;
            let ny = sample(1) * 2.0 - 1.0;
            let nz = (sample(2) * 2.0 - 1.0).max(0.0);
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            let (ux, uy, uz) = if len > 1e-5 { (nx / len, ny / len, nz / len) } else { (0.0, 0.0, 1.0) };
            let dst = x * 4;
            row[dst] = ((ux * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            row[dst + 1] = ((uy * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            row[dst + 2] = ((uz * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            row[dst + 3] = 255;
        }
    });
    out
}

/// Resolution suffix folded into disk cache filenames only when `bake_res != 0`
/// (preserving 100% of existing `Auto` cache filenames).
pub(crate) fn bake_res_suffix(bake_res: u32) -> String {
    if bake_res == 0 {
        String::new()
    } else {
        format!("_r{bake_res}")
    }
}

fn deco_bake_cache_key(skin_tone: u32, names: &[u32], bake_res: u32) -> u64 {
    let mut key = [skin_tone].iter().chain(names).fold(
        (0xcbf2_9ce4_8422_2325u64 ^ crate::peddeco::BAKE_RULE as u64).wrapping_mul(0x100_0000_01b3),
        |h, &n| (h ^ n as u64).wrapping_mul(0x100_0000_01b3),
    );
    if bake_res != 0 {
        key = (key ^ (0xba4e_0000_0000_0000u64 | bake_res as u64)).wrapping_mul(0x100_0000_01b3);
    }
    key
}

/// One key per slot or parameter: its name, else its hash; a second use of
/// a name gets its hash appended, and any key still taken gets a number, so
/// no entry replaces another.
fn unique_key(map: &serde_json::Map<String, serde_json::Value>, name: Option<String>, hash: &str) -> String {
    let k = match name {
        Some(n) if !map.contains_key(&n) => n,
        Some(n) => format!("{n} ({hash})"),
        None => hash.to_string(),
    };
    match (2..).map(|i| format!("{k} #{i}")).find(|c| !map.contains_key(c)) {
        Some(c) if map.contains_key(&k) => c,
        _ => k,
    }
}

/// A material's constant values by parameter name (hash where the name is
/// not known), with their real types: a scalar as a number, a vector as its
/// own 2 to 4 components, integers and booleans as such. Second: the
/// parameters whose values lie outside the material's constant block.
fn parameter_values(s: &crate::drawable::Shader) -> (serde_json::Map<String, serde_json::Value>, Vec<String>) {
    let (mut values, mut unread) = (serde_json::Map::new(), Vec::new());
    for c in &s.constants {
        match c.json() {
            Some(v) => {
                let k = unique_key(&values, crate::names::param(&c.hash), &c.hash);
                values.insert(k, v);
            }
            None => unread.push(crate::names::param(&c.hash).unwrap_or_else(|| c.hash.clone())),
        }
    }
    (values, unread)
}

/// `materials.json`, written beside a model: per material its shader, its
/// textures by slot and its parameter values, keyed by name where the name
/// is known and by hash where it is not. The same facts as model.json's
/// `materials` and `drawable.shaders`, laid out to be read.
fn readable_materials(model: &str, shaders: &[crate::drawable::Shader], mats: &serde_json::Value) -> serde_json::Value {
    let list: Vec<serde_json::Value> = shaders
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let m = &mats[i];
            let mut textures = serde_json::Map::new();
            for t in m["textures"].as_array().into_iter().flatten() {
                let hash = t["param_hash"].as_str().unwrap_or("");
                let mut rec = serde_json::Map::new();
                for (to, from) in [("file", "png"), ("role", "role_guess"), ("status", "status"), ("width", "width"), ("height", "height"), ("format", "format"), ("texture_hash", "hash64"), ("slices", "slices")] {
                    if !t[from].is_null() {
                        rec.insert(to.to_string(), t[from].clone());
                    }
                }
                rec.insert("slot_hash".to_string(), hash.into());
                let k = unique_key(&textures, t["param_name"].as_str().map(str::to_string), hash);
                textures.insert(k, rec.into());
            }
            let (values, unread) = parameter_values(s);
            let mut out = serde_json::json!({
                "index": i,
                "shader": crate::names::shader(&s.name_hash).unwrap_or_else(|| s.name_hash.clone()),
                "shader_hash": s.name_hash,
                "class": m["classification"]["class"],
                "base_color": m["base_color"],
                "normal": m["normal"],
                "metallic_roughness": m["metallic_roughness"],
                "textures": textures,
                "parameters": values,
                "parameters_not_read": unread,
            });
            for k in [
                "emissive_source",
                "emissive_strength",
                "emissive_animated",
                "interior_parallax",
                "parallax",
                "foliage_cutout",
                "fur_shell",
                "water_surface",
                "breakable_glass",
                "paint",
                "multilayer",
                "stitches",
                "texture_fallback",
            ] {
                if !m[k].is_null() {
                    out[k] = m[k].clone();
                }
            }
            out
        })
        .collect();
    serde_json::json!({
        "model": model,
        "note": "One record per material, in the order of the GLB's materials. shader and the keys of textures and parameters are names where the name is known, else the 8-digit hash (joaat of the lower-case name). A texture's file is relative to the export folder, and so are its slices when the texture is an array (file is slice 0); base_color and normal are the paths the GLB uses, relative to this folder. role is a guess from the slot and the format. A parameter's value is the four floats the material stores for it (a scalar uses the first, a colour the first three); what each parameter does is not decoded, and the names are the game's own. parameters_not_read are parameters the shader lists whose values lie outside the material's constant block. Normal maps are DirectX style (green = +v down). model.json holds the same data with the full technical record.",
        "materials": list,
    })
}

/// Coordinate-system note written into every model.json / GLB.
pub const COORDS: &str = "units: metres (1 unit = 1 m). Source data is RAGE Z-up right-handed. model.glb and points.glb are glTF Y-up: glb(x, y, z) = rage(x, z, -y) (positions and normals); UVs as stored (top-left origin). Blender's glTF importer converts back to Z-up.";

/// Name-based guess at the driving surface of a model, for track builders
/// (e.g. Assetto Corsa 1ROAD/1GRASS/1KERB). Not from collision data.
pub fn surface_hint(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    let has = |ks: &[&str]| ks.iter().any(|k| n.contains(k));
    if has(&["kerb", "curb"]) {
        Some("kerb")
    } else if has(&["sidewalk", "pavement", "footpath", "_pave"]) {
        Some("sidewalk")
    } else if has(&["road", "_rd_", "_rd", "street", "hwy", "highway", "freeway", "motorway", "junction", "carpark", "parking", "tunnel", "bridge", "ramp", "asphalt"]) {
        Some("road")
    } else if has(&["grass", "lawn", "field", "meadow", "turf"]) {
        Some("grass")
    } else if has(&["dirt", "sand", "gravel", "mud", "beach", "track_dirt"]) {
        Some("dirt")
    } else if has(&["veg_", "tree", "bush", "hedge", "foliage", "plant"]) {
        Some("vegetation")
    } else {
        None
    }
}

/// Built-in categories. Returns (archive id substring, filter) pairs.
pub fn category(name: &str) -> Result<Vec<(String, Filter)>> {
    let txd = Filter { rtypes: vec!["txd".into()], ..Default::default() };
    Ok(match name {
        "textures" => vec![("textures.rpf".into(), txd.clone()), ("levels.rpf".into(), txd.clone()), ("packs.rpf".into(), txd)],
        "map" => vec![
            ("levels.rpf".into(), Filter { rtypes: vec!["dr".into(), "dd".into()], ..Default::default() }),
            ("levels.rpf".into(), Filter { kinds: vec![Kind::Pso, Kind::Rbf, Kind::Xml], ..Default::default() }),
        ],
        "vehicles" => vec![(
            "levels.rpf".into(),
            Filter { rtypes: vec!["ft".into()], exclude_name: Some(NON_VEHICLE_FT.into()), ..Default::default() },
        )],
        "meta" => {
            let f = Filter { kinds: vec![Kind::Xml, Kind::Pso, Kind::Rbf, Kind::Text], ..Default::default() };
            vec![("data.rpf".into(), f.clone()), ("common.rpf".into(), f)]
        }
        _ => return Err(anyhow!("unknown category {name} (textures|map|vehicles|meta)")),
    })
}

/// Which LOD level(s) to write on export.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LodSelection {
    /// Default behaviour: `extract` writes every populated internal LOD
    /// (`model.glb`, `model_lodN.glb`), while `outfit` and `vehicle` write
    /// LOD 0 (highest detail).
    #[default]
    Default,
    /// Export every available LOD level (including sibling `_hi` / `_mid` /
    /// base or duplicate-named LOD copies when an archive index is available).
    All,
    /// Export only these specific LOD levels (0 = highest detail), in order,
    /// deduplicated.
    Only(Vec<usize>),
}

impl LodSelection {
    /// Parse a CLI `--lod` specification: `"all"` or comma-separated level
    /// numbers (`"0"`, `"2"`, `"0,2"`, `"1,2,3"`). Levels are 0..=7.
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("--lod cannot be empty (use 0..7, a comma-separated list like 0,2, or \"all\")".into());
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::All);
        }
        let mut levels = Vec::new();
        for tok in trimmed.split(',') {
            let tok = tok.trim();
            if tok.is_empty() {
                return Err(format!("--lod: empty entry in {s:?} (use 0..7, comma-separated, or \"all\")"));
            }
            let n: usize = tok
                .parse()
                .map_err(|_| format!("--lod: expected a LOD number (0..7) or \"all\", got {tok:?}"))?;
            if n > 7 {
                return Err(format!("--lod: level {n} is out of range (expected 0..=7)"));
            }
            if !levels.contains(&n) {
                levels.push(n);
            }
        }
        Ok(Self::Only(levels))
    }

    pub fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }

    /// JSON representation stored in `model.json` as `requested_lods` (`null`
    /// for `Default` so existing exports stay unchanged).
    pub fn requested_json(&self) -> serde_json::Value {
        match self {
            Self::Default => serde_json::Value::Null,
            Self::All => serde_json::json!("all"),
            Self::Only(v) => serde_json::json!(v),
        }
    }

    /// Target LOD levels for single-GLB-per-LOD exporters (`outfit`, `vehicle`),
    /// given how many LOD tiers exist.
    pub fn resolve_levels(&self, available: usize) -> Vec<usize> {
        match self {
            Self::Default => vec![0],
            Self::All => (0..available.max(1)).collect(),
            Self::Only(v) if v.is_empty() => vec![0],
            Self::Only(v) => v.clone(),
        }
    }

    /// Output `.glb` path for one LOD level when exporting `multi` LODs to
    /// `base`: single-LOD exports always write directly to `base`; multi-LOD
    /// exports write `base` for LOD 0 and `<stem>_lod<N>.<ext>` for LOD > 0.
    pub fn glb_path_for_lod(base: &Path, lod: usize, multi: bool) -> PathBuf {
        if !multi || lod == 0 {
            return base.to_path_buf();
        }
        let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("model");
        let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("glb");
        base.with_file_name(format!("{stem}_lod{lod}.{ext}"))
    }
}

/// Drain the primitives of the requested internal LOD slot from `lod_groups`,
/// falling back to the highest populated slot `<= want` (else the lowest
/// populated slot). Returns `(actual_slot, prims)`.
pub(crate) fn pick_lod_prims(lod_groups: &mut [Vec<crate::gltf::NodeGroup>], want: usize) -> (usize, Vec<crate::gltf::TriPrim>) {
    let avail: Vec<usize> = lod_groups
        .iter()
        .enumerate()
        .filter(|(_, gs)| gs.iter().any(|g| !g.prims.is_empty()))
        .map(|(i, _)| i)
        .collect();
    let Some(&first) = avail.first() else {
        return (0, Vec::new());
    };
    let chosen = avail.iter().copied().rfind(|&i| i <= want).unwrap_or(first);
    let prims = std::mem::take(&mut lod_groups[chosen]).into_iter().flat_map(|g| g.prims).collect();
    (chosen, prims)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOptions {
    pub out: PathBuf,
    /// Write PNG for textures.
    pub png: bool,
    /// Write linear DDS (mip 0) for textures.
    pub dds: bool,
    /// Also dump the decompressed entry bytes.
    pub raw: bool,
    /// Re-export even if outputs exist.
    pub force: bool,
    /// Skip textures in drawables (only metadata).
    pub skip_embedded_textures: bool,
    /// LOD level(s) to export (default: all internal LODs for `extract`, LOD 0
    /// for `outfit` and `vehicle`).
    #[serde(default)]
    pub lod: LodSelection,
    /// Also write Wavefront `.obj` + `.mtl` beside each exported `.glb`.
    #[serde(default)]
    pub obj: bool,
    /// Body shape for ped clothing (`bodyshape::parse_spec` output): the
    /// shared ped skeleton is posed with the game's body-shape rig. Empty =
    /// neutral body.
    pub body_shape: Vec<(String, f32)>,
    /// Head skin variant for ped heads (`headskin`): index into the faces
    /// linked to the head, or into the automatic candidates; wraps around.
    #[serde(default)]
    pub head_skin: usize,
    /// Animal coat variation index (`partskin`): 0 = default skin/coat,
    /// 1+ cycles through the part's material preset coat variations (wraps around).
    #[serde(default)]
    pub animal_coat: usize,
    /// Body colour for car-paint materials (linear RGB 0..1), e.g. a wreck's
    /// colour from `sixng vehicles`. None = neutral grey stand-in.
    #[serde(default)]
    pub paint: Option<[f32; 3]>,
    /// Texture replacements by 64-bit store hash (old -> new), applied where
    /// a material's textures are resolved: ped variation overrides (skin,
    /// dirt, blood) from `ped-variations`.
    #[serde(default)]
    pub tex_remap: std::collections::HashMap<u64, u64>,
    /// Ped clothing tints by drawable name (`outfit --tint`, from
    /// `ped-variations`): palette name hash and the rows of tint 0, 1, 2.
    /// Parts without one are shaded grey (`pedtint`).
    #[serde(default)]
    pub ped_tints: std::collections::HashMap<String, (u32, [u8; 3])>,
    /// Colour and normal textures (store hashes) for drawables that bind no
    /// colour texture, by lower-case drawable name, best first: a head's
    /// face from its outfit item (`pedlook`). The first one found in a
    /// store is used; without one the head-skin table decides.
    #[serde(default)]
    pub part_skins: std::collections::HashMap<String, Vec<(u64, u64)>>,
    /// Decorations (tattoos, makeup, body marks) to bake into a part's
    /// colour texture, by lower-case drawable name: `peddeco` record names,
    /// in order (`pedlook::LookPart::decorations`).
    #[serde(default)]
    pub part_decorations: std::collections::HashMap<String, Vec<u32>>,
    /// The ped's skin tone (`peddeco::SKIN_TONE_TAG` name; 0: none), which
    /// head makeup in `part_decorations` starts from.
    #[serde(default)]
    pub skin_tone: u32,
    /// Ped clothing colours by lower-case drawable name: the base colour
    /// (sRGB) per sub-material of the item's garment preset (`pedlook`,
    /// `matlib`). Where a part has one it wins over `ped_tints`.
    #[serde(default)]
    pub part_colours: std::collections::HashMap<String, Vec<Option<[u8; 3]>>>,
    /// The garment preset (name hash) of a part in `part_colours`, by
    /// lower-case drawable name: its fabric (tiling textures, tint-mask
    /// layers such as prints and trims) is baked into the colour texture
    /// (`fabric`), as the viewer shows it.
    #[serde(default)]
    pub part_presets: std::collections::HashMap<String, u32>,
    /// Stored flat colours (sRGB) by lower-case drawable name: the colour of
    /// the item's state, which wins over its preset and its tint palette
    /// (`pedlook::LookPart::colour`), times the fabric shade.
    #[serde(default)]
    pub part_flat_colours: std::collections::HashMap<String, [u8; 3]>,
    /// Hide masks by lower-case drawable name (`pedlook::hidden_masks_for_lod`):
    /// `(cross-layer masks for stream 13 byte 0, own self masks for byte 1)`.
    /// `outfit` export drops the triangles whose vertices all lie in hidden
    /// regions (the part's `_REGION` stream).
    #[serde(default)]
    pub part_hidden: std::collections::HashMap<String, (Vec<String>, Vec<String>)>,
    /// Layer facts by lower-case drawable name, for hiding the anatomical
    /// inserts under clothes (`outfit::hide_inserts`).
    #[serde(default)]
    pub part_layers: std::collections::HashMap<String, PartLayer>,
}

/// A worn part's hide-mask layer, its kind and the layers it hides.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartLayer {
    pub layer: String,
    /// An anatomical insert drawn over the body skin (`pedlook::is_skin_insert`).
    pub insert: bool,
    /// Clothing or an accessory (not skin, head, eyes or teeth).
    pub garment: bool,
    /// Layers this part's hide masks name.
    pub hides: Vec<String>,
    /// Cross-layer hide masks contributed specifically by worn footwear
    /// (`slot == "feet"`) onto this non-skin garment; gated by the footwear
    /// top height in `outfit::cull_footwear_masks` so alternate-cut trousers
    /// are not over-culled above the boot shaft.
    #[serde(default)]
    pub feet_masks: Vec<String>,
    /// Optional worn Layer-1 upper garment drawable name (`top`/`full`) whose
    /// non-cull `GarmentSurface` + `Garment_Shapes` rig chain poses this part's
    /// `GM_U01_*` helper bones when this part has no own `PROP_RIGSETS` entry
    /// (e.g. shirt badges, ties, name tags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rig_source_upper: Option<String>,
    /// Optional worn Layer-1 lower garment drawable name (`bottom`/`full`)
    /// whose non-cull `GarmentSurface` + `Garment_Shapes` rig chain poses this
    /// part's `GM_L01_*` helper bones when this part has no own `PROP_RIGSETS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rig_source_lower: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedItem {
    pub id: String,
    pub archive: String,
    pub kind: String,
    pub rtype: Option<String>,
    pub name: Option<String>,
    pub status: String,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Non-fatal problems (e.g. one texture in an unsupported format).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' { c } else { '_' }).collect()
}

/// Game root for an archive (the folder its id is relative to).
pub fn game_root(a: &ArchiveInfo) -> PathBuf {
    let depth = a.id.split('/').count();
    let mut p = a.path.clone();
    for _ in 0..depth {
        p.pop();
    }
    p
}

/// Parameter hashes whose texture is the albedo / colour map.
const ALBEDO_PARAMS: &[&str] = &["c8e8c282"];
/// Parameter hashes whose texture is a tangent-space normal map.
const NORMAL_PARAMS: &[&str] = &["84c69350", "58b6e707", "1e77bf4c"];
/// The vehicle material palette (128x256 sRGB colour bands shared by the
/// two-layer vehicle shaders). Its lookup is not decoded, and as the only
/// sRGB texture of a tyre or trim material it must not become the base colour.
const VEHICLE_PALETTE: &str = "19df25d7";
/// `lyr0diffusetex`, `lyr1diffusetex`: a layer's detail map (linear: grey
/// detail in R and G around 0.5, a wear mask in B), not a colour.
const LAYER_DETAIL: [&str; 2] = ["346394ea", "7d4f12e2"];
/// `lyr0materialatex`: red blends metalness, green roughness.
const LAYER_MATERIAL_A: &str = "2bb2ede8";
/// `speculartex`: packed PBR material data (`R = metallic, G = linear roughness`
/// on `standard*` and non-skin/non-MUV `ped_standard*`; shader-specific elsewhere).
const SPEC_PARAM: &str = "c6f46e79";
/// `speculartex2`: secondary packed material / tint mask / POM height map.
const SPEC2_PARAM: &str = "739e3d0d";
/// Vehicle bones whose meshes are not body panels (substring of the bone
/// name): interior, lamps, mechanical parts.
const NOT_BODY_BONES: [&str; 22] = [
    "interior", "steering", "doorcard", "seat", "sunvisor", "dash", "pedal", "handbrake", "gear", "headrest", "brake", "gas", "clutch", "winder", "light", "siren", "indicator", "lamp", "engine", "exhaust", "suspension", "axle",
];
/// `emissivetex`: the lit parts of a lamp or panel.
const EMISSIVE_PARAM: &str = "8e0d63ee";
/// `emissiveanimatedtexture`: the animated emissive layer of `standard_emissive_animated*`.
const EMISSIVE_ANIMATED_PARAM: &str = "e5b043d3";
/// `emissivedistortiontexture`: RG UV-distortion map of `standard_emissive_animated_distortion`.
const EMISSIVE_DISTORTION_PARAM: &str = "6f5ab90c";
/// Third RGBA emissive layer of `standard_emissive_animated_3lyr` (blended with `emissivetex`).
const EMISSIVE_3LYR_PARAM: &str = "5737dcca";
/// Building fake-interior TextureCube slots (`interiordiffusemap` & `interiordiffusemaskmap`).
const INTERIOR_CUBEMAP_PARAMS: [&str; 2] = ["17d3b5c2", "633aef4d"];
/// Building fake-interior mid-plane 2x2 quadrant curtain/blind atlas (`interiorlayerdiffusemap`).
const INTERIOR_CURTAIN_ATLAS_PARAM: &str = "6994ef3f";
/// `standard_vehicle_2lyr_emissive_brakedisc_inst`: the LED strip of a rim
/// light ring. It has no `emissivetex`; the alpha of its `diffusetex` is 255
/// on the LED packages and 0 on the board between them.
const LED_STRIP_SHADER: &str = "f3ad0561";
/// `standard_vehicle_emissive_animated_bones`: spot, flood and marker
/// lamps. Some bind the LED strip's colour map and light by it.
const VEHICLE_LAMP_SHADER: &str = "29648098";
/// `diffusetex`.
const DIFFUSE_PARAM: &str = "c8e8c282";
/// The texture the game draws vehicle screens into while it runs (dials,
/// needles, navigation): bound as the colour and emissive map of a second
/// `standard_vehicle_emissive_layer` mesh that lies about 1 mm in front of
/// the screen's stored picture. No store holds it (552 vehicle models bind
/// it), so that overlay is left out and the stored picture shows.
const RUNTIME_SCREEN: &str = "a800afccf01aa36b";
/// `standard_vehicle_2lyr_wheel_inst`, the shader of the shared `rim_*`
/// models. Its embedded tint palette (129 x 1, the same in every rim) is a
/// placeholder: entries 0-7 are pure red, yellow, green, blue, magenta,
/// grey, orange and cyan, then shades of them. The game writes the wheel
/// colours over it, so it is not multiplied into the rim.
const WHEEL_RIM: &str = "c5cdbdd2";
/// The tyre shaders (`material::is_tyre_shader`): the shared `tyre_*`
/// models carry the same placeholder palette.

#[derive(Default)]
struct ShaderTextures {
    base: Option<String>,
    normal: Option<String>,
    /// Baked or repacked glTF 2.0 `metallicRoughnessTexture` URI
    /// (`G = roughness, B = metallic`).
    metallic_roughness: Option<String>,
    /// The `emissivetex` map, when the shader has one that decodes.
    emissive: Option<String>,
    /// The `emissiveanimatedtexture` map (`e5b043d3`), used as fallback when `emissivetex` is absent.
    emissive_animated: Option<String>,
    /// The third emissive layer (`5737dcca`) of `standard_emissive_animated_3lyr`.
    emissive_layer3: Option<String>,
    entries: Vec<serde_json::Value>,
    /// Flat base colour (0..1) when the base-colour texture is BCPack-only.
    base_factor: Option<[f32; 4]>,
    /// The `texture_fallback` record for that base colour.
    fallback: Option<serde_json::Value>,
    /// Alpha range of the base-colour texture.
    base_alpha: Option<[u8; 2]>,
    /// The model's tint palette (sRGB RGBA8), indexed by vertex colour blue.
    tint_palette: Option<Vec<[u8; 4]>>,
    /// Ped clothing colour baked from the shade map (`bake_ped_tint`).
    ped_tint: Option<serde_json::Value>,
    /// Animal coat colour baked from a linear tint mask (`bake_animal_tint_png`).
    animal_tint: Option<serde_json::Value>,
    /// `weapon` shaders: the model's layered-material preset and the base
    /// colour (sRGB) of each sub-material (`weapon_preset`); the preset is
    /// null when the weapon library names none for the model.
    weapon_preset: Option<serde_json::Value>,
    /// The vehicle material palette (128 x 256 sRGB RGBA8), when this
    /// shader binds it and it decoded.
    vehicle_palette: Option<Vec<[u8; 4]>>,
    /// The meshes of this shader are coloured per part id from the vehicle's
    /// part set (`vehcolour`). Set once the meshes are decoded.
    vehicle_parts: Option<String>,
    /// Vehicles: most of the bones this shader's meshes hang on are
    /// interior, lamp or mechanical bones (`NOT_BODY_BONES`), so it is not
    /// body paint. Set once the meshes are decoded.
    not_body: bool,
    /// Ped skin: the decorations baked into the base colour (`peddeco`).
    decorations: Option<serde_json::Value>,
    /// The UV set the base colour is laid out in (0; 3 for an upper body
    /// whose decorations are baked into its fourth set, `peddeco::Space`).
    base_uv: u32,
    /// Garment preset dielectric `KHR_materials_specular.specularFactor`
    /// (`clamp(1.0 + specularfresnel, 0.0, 2.0)` when != 1.0).
    muv_specular_factor: Option<f32>,
}

/// Shader slot of the per-model tint palette.
const TINT_PALETTE: &str = "2c8d7182";

/// Referenced textures that no store or resource of the install holds and
/// that stand for an engine default: (hash, value, note). `5d7a3a87cc19967d`
/// is the engine's built-in 1x1 opaque white `R8G8B8A8_UNORM` default
/// texture (`g_DefaultTexture`, 85.5 % of non-palette unstored references);
/// `1e2c9340e14a7d07` sits in base colour and other colour slots of every
/// shader family, with and without a tint palette, so it is taken as white too.
const ENGINE_DEFAULTS: &[(&str, [f64; 4], &str)] = &[
    ("5d7a3a87cc19967d", [255.0, 255.0, 255.0, 255.0], "engine built-in 1x1 white default texture"),
    ("1e2c9340e14a7d07", [255.0, 255.0, 255.0, 255.0], "engine default texture, assumed white (used in colour slots of every shader family)"),
];

/// Typical value of data slots (median mean colour of the decoded textures
/// in that slot over 3,000 sampled map models), for unresolved references.
const SLOT_TYPICAL: &[(&str, [f64; 4])] = &[
    ("c6f46e79", [0.0, 150.0, 224.0, 255.0]),
    ("739e3d0d", [0.0, 0.0, 0.0, 255.0]),
    ("38ebcdb3", [85.0, 84.0, 91.0, 255.0]),
    ("3c4af3d4", [0.0, 0.0, 123.0, 255.0]),
    ("2bb2ede8", [0.0, 172.0, 128.0, 255.0]),
    ("4d56d7fe", [0.0, 176.0, 129.0, 255.0]),
];

/// Role of a texture slot whose texture is not in the install (no format to
/// go by): from the known slots.
fn unresolved_role(param_hash: &str) -> &'static str {
    let sr = crate::material::slot_role(param_hash).unwrap_or("");
    if param_hash == TINT_PALETTE {
        "tint palette"
    } else if param_hash == VEHICLE_PALETTE {
        "palette"
    } else if ALBEDO_PARAMS.contains(&param_hash) {
        "base_color"
    } else if NORMAL_PARAMS.contains(&param_hash) || sr.starts_with("normal") {
        "normal"
    } else if sr.contains("sRGB") {
        "colour (sRGB)"
    } else {
        "data (linear)"
    }
}

const UNRESOLVED: &str = "not in the install: no store or resource holds this hash";

/// Per-vertex tint from a palette: entry `colour.b` of row 0 (the default
/// tint), as linear RGBA8 for glTF COLOR_0. Indices past the palette are
/// white (no tint).
fn tint_colours(palette: &[[u8; 4]], colours: &[[u8; 4]]) -> Vec<[u8; 4]> {
    tint_colours_row(palette, colours, 0)
}

fn tint_colours_row(palette: &[[u8; 4]], colours: &[[u8; 4]], tint_row: u32) -> Vec<[u8; 4]> {
    let (row_len, rows) = texture::tint_layout(palette.len() as u32);
    let row = if rows > 0 { tint_row.min(rows - 1) } else { 0 };
    let base = (row as usize) * (row_len as usize);
    let lin = |v: u8| {
        let c = v as f32 / 255.0;
        let l = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
        (l * 255.0 + 0.5) as u8
    };
    colours
        .iter()
        .map(|c| {
            let idx = base + (c[2] as usize);
            palette
                .get(idx)
                .or_else(|| palette.get(c[2] as usize))
                .map_or([255; 4], |p| [lin(p[0]), lin(p[1]), lin(p[2]), 255])
        })
        .collect()
}

/// Classification of a shader, corrected by its base-colour texture: an
/// alpha-bucket material whose colour alpha is one constant value (ped
/// clothing holds 64 or 128 there) is not see-through, so it is drawn opaque.
/// Shader name hash of `weapon`.
const WEAPON_SHADER: &str = "e68a4a98";

/// The layered-material preset of a weapon model and its sub-material base
/// colours (sRGB), from the weapon library (`matlib`).
/// Metalness and roughness of a weapon sub-material as the alpha byte of
/// its vertex colour, the code the viewer already reads for vehicle parts:
/// metalness in four steps x 50 + roughness in 50 steps (0..=199).
pub fn surface_code(s: [f32; 2]) -> u8 {
    ((s[0].clamp(0.0, 1.0) * 3.0).round() * 50.0 + (s[1].clamp(0.0, 1.0) * 49.0).round()) as u8
}

fn weapon_preset(a: &ArchiveInfo, name: &str) -> Option<(String, Vec<Option<[u8; 3]>>, Vec<[f32; 2]>)> {
    static PRESETS: std::sync::OnceLock<Option<crate::matlib::Index>> = std::sync::OnceLock::new();
    let ix = PRESETS.get_or_init(|| crate::matlib::Index::load_or_build(&Workspace::new(game_root(a), crate::names::work_dir()?)).ok()).as_ref()?;
    let preset = ix.weapon_presets(name).first()?.clone();
    let subs: Vec<Option<[u8; 3]>> = ix.colours(&preset)?.iter().map(|c| c.map(|c| [c[0], c[1], c[2]])).collect();
    let surf = ix.surface(&preset).map(<[_]>::to_vec).unwrap_or_default();
    subs.iter().any(|c| c.is_some()).then_some((preset, subs, surf))
}

fn classify_shader(s: &crate::drawable::Shader, st: &ShaderTextures) -> serde_json::Value {
    let mut c = crate::material::classify(&s.name_hash, &s.flags);
    if st.weapon_preset.as_ref().is_some_and(|w| w["preset"].is_string()) {
        c["stand_in"] = "weapon_parts".into();
    }
    if let Some([lo, hi]) = st.base_alpha {
        // Not for the forward-alpha shader families (`standard_alpha` …:
        // bulb glass, glazing), whose constant alpha is their opacity.
        let alpha_family = c["source"].as_str().is_some_and(|s| s.starts_with("known shader family"));
        if c["alpha_mode"] == "BLEND" && c["class"] == "alpha" && hi.saturating_sub(lo) <= 12 && !alpha_family {
            c["alpha_mode"] = "OPAQUE".into();
            c["alpha_note"] = format!("colour texture alpha is constant ({lo}-{hi}), not opacity: drawn opaque").into();
        }
    }
    // Animal coats (`ped_standard_animal`, `ped_standard_iridescence`) whose
    // colour texture is in a linear format hold a tint mask, not a colour:
    // R and B are patch masks and G the palette u coordinate. When a matching
    // preset palette was baked (`st.animal_tint`), `st.base` is already sRGB
    // colour; only an unbaked mask stays flagged here.
    let mask = st.animal_tint.is_none()
        && (s.name_hash == "295b85a9" || s.name_hash == "d00219c7")
        && st.entries.iter().any(|e| e["role_guess"] == "base_color" && e["status"].as_str().is_some_and(|x| x.starts_with("ok")) && e["format"].as_str().is_some_and(|f| !f.ends_with("_SRGB")));
    if mask {
        c["tint_mask"] = true.into();
        c["tint_mask_note"] = "the colour texture is a linear tint mask (R, B: patch masks; G: palette u), with no matching animal tint preset available: show G as grey".into();
    }
    // The two-layer vehicle shaders cover the whole car (body panels,
    // interior, mechanical parts). What colours each part is not decoded:
    // vertex colour alpha is a part id (0-255) into the material palette
    // (slot 19df25d7), whose stored texture is a placeholder the game
    // replaces. Two usable differences: plain body panels bind no layer
    // detail texture (`lyr0diffusetex` / `lyr1diffusetex` are engine
    // defaults) where interior and mechanical materials do, and body
    // panels hang on body bones (bodyshell, doors, wings, bonnet) where
    // seats, the steering wheel and lamp housings hang on their own. Only
    // untextured materials on body bones are taken as body paint; the rest
    // gets a neutral stand-in.
    if let Some(set) = &st.vehicle_parts {
        if c["class"] == "car_paint" || c["stand_in"] == "trim" {
            c["class"] = "opaque".into();
            c["stand_in"] = "parts".into();
            c["family"] = "vehicle body, interior and mechanical parts (two-layer shader), coloured per part id".into();
            c["part_set"] = set.clone().into();
            c["parts_note"] = "GLB COLOR_0 holds each vertex's colour (linear): the vehicle's part set names a colour record per part id (vertex colour alpha, kept in _COLOR0); fixed materials take the middle of their row of the material palette, paints the record's own colour. COLOR_0 alpha 254 marks the primary body paint (the stored default is a dark grey; a configuration's body colour replaces it), other values are metalness in four steps x 50 + roughness in 50 steps, from the part's surface record (the middle of its low / high pairs). The position along a palette row is the mean green of the model's layer detail textures (in game it is that texture's green channel per pixel). Not decoded: the palette's array slices, the wear layers, dirt and liveries".into();
        }
    } else if c["class"] == "car_paint" {
        let textured = st.entries.iter().any(|e| LAYER_DETAIL.iter().any(|h| e["param_hash"] == *h) && e["status"].as_str().is_some_and(|x| x.starts_with("ok")));
        c["paint_rule"] = "body paint only where neither layer has a detail texture (lyr0diffusetex, lyr1diffusetex) and the meshes hang on body bones; an inference, the per-part colours are not decoded".into();
        if textured || st.not_body {
            c["class"] = "opaque".into();
            c["stand_in"] = "trim".into();
            c["family"] = if textured { "vehicle interior, trim and mechanical parts (two-layer shader with a layer detail texture)" } else { "vehicle interior, lamp housings and mechanical parts (two-layer shader on interior, lamp or mechanical bones)" }.into();
        }
    }
    // Shared wheel rims (`standard_vehicle_2lyr_wheel_inst`): the colour is
    // set per vehicle while the game runs; nothing stored gives it.
    if s.name_hash == WHEEL_RIM {
        c["class"] = "opaque".into();
        c["stand_in"] = "rim".into();
        c["family"] = "wheel rim (standard_vehicle_2lyr_wheel_inst)".into();
        c["rim_note"] = "rim colour is set per vehicle at runtime and is not decoded: a plain alloy stand-in. The embedded tint palette is a placeholder of marker colours (red, yellow, green, ...) and is not applied".into();
    }
    if is_hidden_screen(st) {
        c["stand_in"] = "hidden".into();
        c["hidden_note"] = "runtime screen overlay: its colour map is drawn by the game while it runs (dials, needles, navigation) and is not in the files; left out so the stored screen picture under it shows".into();
    }
    c
}

/// A screen overlay whose picture only exists at runtime (`RUNTIME_SCREEN`).
fn is_hidden_screen(st: &ShaderTextures) -> bool {
    st.entries.iter().any(|e| e["role_guess"] == "base_color" && e["hash64"] == RUNTIME_SCREEN && !e["status"].as_str().is_some_and(|x| x.starts_with("ok")))
}

/// Not a visible surface: no colour, normal or emissive map is written.
fn is_hidden(s: &crate::drawable::Shader, st: &ShaderTextures) -> bool {
    classify_shader(s, st)["stand_in"] == "hidden"
}

/// The roof clip of a convertible as a glTF animation `va_<model>/roof`, and what model.json says
/// about it (null for other models).
fn roof_animation(a: &ArchiveInfo, name: &str, joints: &[crate::gltf::Joint]) -> (Vec<crate::gltf::Animation>, serde_json::Value) {
    // vehicles only (not every convertible has a `convertible_roof` bone)
    if !joints.iter().any(|j| j.name.eq_ignore_ascii_case("convertible_roof") || is_wheel_mount(&j.name)) {
        return (Vec::new(), serde_json::Value::Null);
    }
    let Some(work) = crate::names::work_dir() else {
        return (Vec::new(), serde_json::json!({"status": "not looked up: no work directory is set"}));
    };
    match crate::anim::vehicle_clips(&game_root(a), &work, name) {
        Ok(Some((de, d))) => {
            // every clip of the vehicle's dictionary; the roof clip first
            let mut anims = Vec::new();
            let mut list = Vec::new();
            let mut clips: Vec<&crate::anim::Clip> = d.clips.iter().filter(|c| c.kind == 1).collect();
            clips.sort_by_key(|c| !c.short_name().eq_ignore_ascii_case("roof"));
            for c in clips {
                let (channels, stats) = crate::outfit::clip_channels(&d, c, joints);
                if channels.is_empty() {
                    continue;
                }
                let name = format!("{}/{}", d.name, c.short_name());
                list.push(serde_json::json!({"name": name, "clip": c.short_name(), "duration": c.duration, "channels": channels.len(), "coverage": stats}));
                anims.push(crate::gltf::Animation { name, channels, morph_channels: Vec::new() });
            }
            let roof = list.iter().find(|x| x["clip"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("roof"))).cloned();
            let info = serde_json::json!({
                "status": if roof.is_some() { "ok" } else if list.is_empty() { "the vehicle's clip dictionary has no clip on this skeleton" } else { "no roof clip (other clips, see animations)" },
                "name": roof.as_ref().map(|r| r["name"].clone()), "dictionary": d.name, "source": de.id,
                "duration": roof.as_ref().map(|r| r["duration"].clone()), "channels": roof.as_ref().map(|r| r["channels"].clone()), "coverage": roof.as_ref().map(|r| r["coverage"].clone()),
                "animations": list,
                "note": "The model info names the roof clip as in GTA V (animConvRoofDictName = joaat of va_<model>, animConvRoofName = joaat of roof). Time 0 is the roof up, the end the roof stowed. Every clip of the vehicle's va_<model> dictionary is written into the GLB as a glTF animation of the joint nodes.",
            });
            (anims, info)
        }
        Ok(None) => (Vec::new(), serde_json::json!({"status": "no va_<model> clip dictionary with a roof clip in levels.rpf"})),
        Err(e) => (Vec::new(), serde_json::json!({"status": format!("not read: {e:#}")})),
    }
}

/// A wheel bone that carries a wheel: `wheel_lf`, `wheel_rm1`, and the inner
/// wheel of a dual pair, `wheel_lr_inr`. Not the helpers (`wheel_turn_lf`,
/// `wheel_lr_drive`, `wheel_parent_lr`).
pub(crate) fn is_wheel_mount(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let Some(r) = n.strip_prefix("wheel_") else { return false };
    let r = r.strip_suffix("_inr").unwrap_or(r);
    let b = r.as_bytes();
    b.len() >= 2 && matches!(b[0], b'l' | b'r') && matches!(b[1], b'f' | b'm' | b'r') && b[2..].iter().all(|c| c.is_ascii_digit())
}

/// Shaders drawn with the runtime body colour (see `classify_shader`).
fn is_paint(s: &crate::drawable::Shader, st: &ShaderTextures) -> bool {
    classify_shader(s, st)["class"] == "car_paint"
}

/// Default wardrobe fallback resolved by `clothskin` for standalone all-white
/// `ped_standard_muv*` drawables when no outfit override is provided.
#[derive(Default, Clone, Copy)]
struct ClothSkinFallback {
    tint: Option<(u32, [u8; 3])>,
    flat_colour: Option<[u8; 3]>,
    preset: Option<u32>,
}

impl ClothSkinFallback {
    fn from_head(head: Option<&(Vec<crate::drawable::Shader>, serde_json::Value)>) -> Self {
        let Some((_, rec)) = head else { return Self::default() };
        let tint = rec.get("cloth_tint").and_then(|t| {
            let pal = t["palette"].as_u64()? as u32;
            let r = t["rows"].as_array()?;
            if r.len() < 3 {
                return None;
            }
            Some((pal, [r[0].as_u64()? as u8, r[1].as_u64()? as u8, r[2].as_u64()? as u8]))
        });
        let flat_colour = rec.get("cloth_flat_colour").and_then(|c| {
            let a = c.as_array()?;
            if a.len() < 3 {
                return None;
            }
            Some([a[0].as_u64()? as u8, a[1].as_u64()? as u8, a[2].as_u64()? as u8])
        });
        let preset = rec["cloth_preset"].as_u64().map(|v| v as u32).filter(|&v| v != 0);
        Self { tint, flat_colour, preset }
    }
}

/// Resolve each shader's texture references in the ttpf stores, write the
/// decodable ones as shared PNGs, and pick base-colour and normal maps.
#[allow(clippy::too_many_arguments)]
fn write_embedded_dds(r: &Resource, et: &texture::TexInfo, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(Some((fmt, sl))) = texture::slices_linear(r, et) {
        return texture::save_dds_slices(path, et, fmt, &sl);
    }
    let (fmt, lin) = texture::mip0_linear(r, et, et.height == 1)?;
    let mut mips = vec![lin];
    if et.height > 1 {
        for m in 1..texture::exportable_mips(et) {
            match texture::mip_linear(r, et, m) {
                Ok((_, d, _, _)) => mips.push(d),
                Err(_) => break,
            }
        }
    }
    texture::save_dds_mips(path, et, fmt, &mips)
}

fn link_textures(
    a: &ArchiveInfo,
    shaders: &[crate::drawable::Shader],
    r: &Resource,
    embedded: &[texture::TexInfo],
    model_dir: &Path,
    o: &ExportOptions,
    part: Option<&str>,
    animal_tints: &[Option<(u32, [u8; 3])>],
    cloth_fallback: ClothSkinFallback,
) -> Vec<ShaderTextures> {
    let set = crate::ttpf::global(&game_root(a));
    // Textures embedded in the model itself (tint palettes), by store key.
    let emb: std::collections::HashMap<u64, &texture::TexInfo> = embedded.iter().filter_map(|t| texture::embedded_hash(r, t).map(|h| (h, t))).collect();
    let tdir = o.out.join("textures").join("ttpf");
    let uri_of = |p: &Path| -> String {
        // relative from the model folder: models/<archive>/<name>/ -> ../../../textures/ttpf/x.png
        let up = model_dir.strip_prefix(&o.out).map(|r| r.components().count()).unwrap_or(3);
        format!("{}{}", "../".repeat(up), rel(&o.out, p))
    };
    let mut out: Vec<ShaderTextures> = shaders
        .iter()
        .enumerate()
        .map(|(si, s)| {
            let mut st = ShaderTextures::default();
            let mut srgb_fallback: Option<Option<String>> = None; // first sRGB slot only
            let mut srgb_alpha = None;
            let mut lyr0_srgb: Option<(String, Option<[u8; 2]>)> = None; // sRGB lyr0diffusetex (346394ea)
            let mut normal_fallback = None;
            for t in &s.textures {
                let h0 = u64::from_str_radix(&t.hash64, 16).unwrap_or(0);
                let h = o.tex_remap.get(&h0).copied().unwrap_or(h0);
                let mut e = serde_json::json!({"param": t.param, "param_hash": t.param_hash, "param_name": crate::names::param(&t.param_hash), "hash64": t.hash64, "hash32": t.hash32});
                if h != h0 {
                    e["replaced_by"] = format!("{h:016x}").into();
                }
                let Some((store, tx)) = set.get(h) else {
                    match emb.get(&h) {
                        Some(et) => {
                            e["status"] = "embedded in the model".into();
                            e["width"] = et.width.into();
                            e["height"] = et.height.into();
                            e["format"] = et.format.clone().into();
                            if let Some(sr) = crate::material::slot_role_in(&s.name_hash, &t.param_hash) {
                                e["slot_role"] = sr.into();
                            }
                            match texture::embedded_rgba(r, et) {
                                Ok(rgba) => {
                                    if t.param_hash == TINT_PALETTE && et.height == 1 && (s.name_hash == WHEEL_RIM || crate::material::is_tyre_shader(&s.name_hash)) {
                                        e["applied"] = "not applied: a placeholder of marker colours that the game replaces with the wheel colours".into();
                                    } else if t.param_hash == TINT_PALETTE && et.height == 1 {
                                        st.tint_palette = Some(rgba.chunks(4).map(|p| [p[0], p[1], p[2], p[3]]).collect());
                                        let (len, rows) = texture::tint_layout(et.width);
                                        e["tint_row_length"] = len.into();
                                        e["tint_rows"] = rows.into();
                                        e["applied"] = "GLB COLOR_0 = palette entry at vertex colour blue (row 0), multiplied into the base colour. Placed instances pick a row: entry tint_row * tint_row_length + COLOR0.b (tint_row from the placement, assumed to clamp at tint_rows - 1)".into();
                                    }
                                    e["status"] = "ok (embedded in the model)".into();
                                    if o.png {
                                        let p = model_dir.join("textures").join(format!("{}.png", t.hash64));
                                        let w = (p.exists() && !(o.force && crate::ttpf::first_write_this_run(&p))) || fs::create_dir_all(model_dir.join("textures")).map_err(anyhow::Error::from).and_then(|_| texture::save_png(&p, &rgba, et.width, et.height)).is_ok();
                                        if w {
                                            e["png"] = rel(&o.out, &p).into();
                                            if let Some(sink) = crate::rawtex::current() {
                                                let slot = crate::names::param(&t.param_hash)
                                                    .unwrap_or_else(|| t.param_hash.clone());
                                                let note = match crate::material::slot_role_in(&s.name_hash, &t.param_hash) {
                                                    Some(sr) => format!("embedded; {sr}"),
                                                    None => "embedded".into(),
                                                };
                                                let _ = sink.copy_png(
                                                    "base",
                                                    &format!("{}.png", t.hash64),
                                                    &p,
                                                    Some(et.width),
                                                    Some(et.height),
                                                    crate::rawtex::RawTexMeta {
                                                        part: part.map(str::to_string),
                                                        material: Some(format!("shader_{si}_{}", s.name_hash)),
                                                        slot: Some(slot),
                                                        hash: Some(t.hash64.clone()),
                                                        note: Some(note),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                                Err(err) => e["status"] = format!("embedded in the model, not decoded: {err}").into(),
                            }
                            if o.dds {
                                let p = model_dir.join("textures").join(format!("{}.dds", t.hash64));
                                let w = (p.exists() && !(o.force && crate::ttpf::first_write_this_run(&p)))
                                    || write_embedded_dds(r, et, &p).is_ok();
                                if w {
                                    e["dds"] = rel(&o.out, &p).into();
                                    if !o.png && e["status"] == "embedded in the model" {
                                        e["status"] = "ok (embedded DDS)".into();
                                    }
                                    if let Some(sink) = crate::rawtex::current() {
                                        let slot = crate::names::param(&t.param_hash)
                                            .unwrap_or_else(|| t.param_hash.clone());
                                        let note = match crate::material::slot_role_in(&s.name_hash, &t.param_hash) {
                                            Some(sr) => format!("embedded; {sr}"),
                                            None => "embedded".into(),
                                        };
                                        let _ = sink.copy_file(
                                            "base",
                                            &format!("{}.dds", t.hash64),
                                            &p,
                                            Some(et.width),
                                            Some(et.height),
                                            crate::rawtex::RawTexMeta {
                                                part: part.map(str::to_string),
                                                material: Some(format!("shader_{si}_{}", s.name_hash)),
                                                slot: Some(slot),
                                                hash: Some(t.hash64.clone()),
                                                note: Some(note),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        None => {
                            e["status"] = "not in any ttpf store".into();
                            let role = unresolved_role(&t.param_hash);
                            e["role_guess"] = role.into();
                            if let Some(sr) = crate::material::slot_role_in(&s.name_hash, &t.param_hash) {
                                e["slot_role"] = sr.into();
                            }
                            e["texture_fallback"] = serde_json::json!({"reason": UNRESOLVED, "pending_role": role});
                        }
                    }
                    st.entries.push(e);
                    continue;
                };
                e["store"] = store.label().into();
                if tx.hash != h {
                    // a de-duplicated texture: stored once under another hash
                    e["stored_as"] = format!("{:016x}", tx.hash).into();
                }
                e["width"] = tx.width.into();
                e["height"] = tx.height.into();
                e["format"] = texture::dxgi_name(tx.dxgi_format).into();
                e["tile_mode"] = tx.tile_mode().into();
                let srgb = matches!(tx.dxgi_format, 29 | 72 | 75 | 78 | 91 | 99);
                let is_packed_spec = matches!(t.param_hash.as_str(), SPEC_PARAM | SPEC2_PARAM | LAYER_MATERIAL_A);
                let role = if ALBEDO_PARAMS.contains(&t.param_hash.as_str()) {
                    "base_color"
                } else if NORMAL_PARAMS.contains(&t.param_hash.as_str()) || (tx.dxgi_format == 83 && !is_packed_spec) {
                    "normal"
                } else if t.param_hash == VEHICLE_PALETTE {
                    "palette"
                } else if srgb {
                    "colour (sRGB)"
                } else {
                    "data (linear)"
                };
                e["role_guess"] = role.into();
                if let Some(r) = crate::material::slot_role_in(&s.name_hash, &t.param_hash) {
                    e["slot_role"] = r.into();
                }
                if !o.png && !o.dds {
                    e["status"] = "found (texture output off)".into();
                    st.entries.push(e);
                    continue;
                }
                // Tiny sRGB textures (4x4 defaults such as a black dirt map) are
                // never a usable base colour.
                let first_srgb = role == "colour (sRGB)" && srgb_fallback.is_none() && tx.width >= 32 && tx.height >= 32;
                if o.png {
                    match crate::ttpf::write_png(store, tx, &tdir, o.force) {
                        Ok((p, stt)) => {
                            let u = uri_of(&p);
                            e["png"] = rel(&o.out, &p).into();
                            if let Some(sink) = crate::rawtex::current() {
                                let slot = crate::names::param(&t.param_hash)
                                    .unwrap_or_else(|| role.to_string());
                                let role_note = crate::material::slot_role_in(&s.name_hash, &t.param_hash);
                                let note = match (stt.mip > 0, role_note) {
                                    (true, Some(sr)) => Some(format!("mip_{}; {sr}", stt.mip)),
                                    (true, None) => Some(format!("mip_{}", stt.mip)),
                                    (false, Some(sr)) => Some(sr.to_string()),
                                    (false, None) => None,
                                };
                                let _ = sink.copy_png(
                                    "base",
                                    &format!("{:016x}.png", tx.hash),
                                    &p,
                                    Some(tx.width),
                                    Some(tx.height),
                                    crate::rawtex::RawTexMeta {
                                        part: part.map(str::to_string),
                                        material: Some(format!("shader_{si}_{}", s.name_hash)),
                                        slot: Some(slot),
                                        hash: Some(format!("{:016x}", tx.hash)),
                                        note,
                                    },
                                );
                            }
                            e["status"] = "ok".into();
                            if stt.mip > 0 {
                                e["status"] = format!("ok (mip {} of {}x{}: top mips are BCPack)", stt.mip, tx.width, tx.height).into();
                                e["mip_used"] = stt.mip.into();
                            }
                            e["mean_rgba"] = serde_json::json!(stt.mean_rgba.map(|x| x.round()));
                            // export all slices for head-preset wrinkle arrays and building fake-interior 6-face cubemaps
                            if tx.slices() > 1
                                && (INTERIOR_CUBEMAP_PARAMS.contains(&t.param_hash.as_str())
                                    || u32::from_str_radix(&t.param_hash, 16).ok().and_then(crate::headskin::extra_role).is_some())
                            {
                                match crate::ttpf::write_png_slices(store, tx, &tdir) {
                                    Ok(ps) => e["slices"] = ps.iter().map(|p| rel(&o.out, p)).collect::<Vec<_>>().into(),
                                    Err(err) => e["slices_error"] = err.to_string().into(),
                                }
                            }
                            if t.param_hash == VEHICLE_PALETTE && tx.width == 128 && tx.height == 256 && stt.mip == 0 {
                                // every slice of the array, one after the other
                                // (the PNG is slice 0 only)
                                st.vehicle_palette = store.data(tx).ok().map(|d| {
                                    (0..tx.slices().max(1))
                                        .flat_map(|sl| crate::ttpf::decode_rgba_slice(tx, &d, 0, sl).map(|x| x.0).unwrap_or_else(|_| vec![0; 128 * 256 * 4]))
                                        .collect::<Vec<u8>>()
                                        .chunks_exact(4)
                                        .map(|c| [c[0], c[1], c[2], c[3]])
                                        .collect()
                                });
                            }
                            let normal_like = stt.normal_like && !is_packed_spec;
                            if normal_like {
                                e["looks_like_normal_map"] = true.into();
                            }
                            if !normal_like {
                                if t.param_hash == EMISSIVE_PARAM && st.emissive.is_none() {
                                    st.emissive = Some(u.clone());
                                } else if t.param_hash == EMISSIVE_ANIMATED_PARAM && st.emissive_animated.is_none() {
                                    st.emissive_animated = Some(u.clone());
                                } else if t.param_hash == EMISSIVE_3LYR_PARAM && st.emissive_layer3.is_none() {
                                    st.emissive_layer3 = Some(u.clone());
                                }
                            }
                            match role {
                                _ if normal_like => {
                                    if role == "normal" && st.normal.is_none() {
                                        st.normal = Some(u);
                                    } else if normal_fallback.is_none() {
                                        normal_fallback = Some(u);
                                    }
                                    if first_srgb {
                                        srgb_fallback = Some(None);
                                    }
                                }
                                "base_color" if st.base.is_none() => {
                                    st.base = Some(u);
                                    st.base_alpha = stt.alpha_range;
                                }
                                "normal" if st.normal.is_none() => st.normal = Some(u),
                                "colour (sRGB)" => {
                                    if t.param_hash == LAYER_DETAIL[0] && lyr0_srgb.is_none() && tx.width >= 32 && tx.height >= 32 {
                                        lyr0_srgb = Some((u.clone(), stt.alpha_range));
                                    }
                                    if first_srgb {
                                        srgb_fallback = Some(Some(u));
                                        srgb_alpha = stt.alpha_range;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(err) => {
                            e["status"] = format!("not decoded: {err}").into();
                            if err.to_string().contains("BCPack") {
                                // Filled in below once the model's decoded colours are known.
                                e["texture_fallback"] = serde_json::json!({"reason": "BCPack: no mip outside BCPack chunks", "pending_role": if first_srgb { "base_color" } else { role }});
                            }
                            if first_srgb {
                                srgb_fallback = Some(None);
                            }
                        }
                    }
                }
                if o.dds {
                    match crate::ttpf::write_dds(store, tx, &tdir, o.force) {
                        Ok(p) => {
                            e["dds"] = rel(&o.out, &p).into();
                            if !o.png {
                                e["status"] = "ok (DDS)".into();
                            }
                            if let Some(sink) = crate::rawtex::current() {
                                let slot = crate::names::param(&t.param_hash)
                                    .unwrap_or_else(|| role.to_string());
                                let note = crate::material::slot_role_in(&s.name_hash, &t.param_hash)
                                    .map(str::to_string);
                                let _ = sink.copy_file(
                                    "base",
                                    &format!("{:016x}.dds", tx.hash),
                                    &p,
                                    Some(tx.width),
                                    Some(tx.height),
                                    crate::rawtex::RawTexMeta {
                                        part: part.map(str::to_string),
                                        material: Some(format!("shader_{si}_{}", s.name_hash)),
                                        slot: Some(slot),
                                        hash: Some(format!("{:016x}", tx.hash)),
                                        note,
                                    },
                                );
                            }
                        }
                        Err(err) => {
                            if !o.png {
                                e["status"] = format!("not decoded (DDS): {err}").into();
                            } else {
                                e["dds_error"] = err.to_string().into();
                            }
                        }
                    }
                }
                st.entries.push(e);
            }
            // Vehicle two-layer shaders: the base colour slot often binds the
            // layer's gradient-position map (`lyr0diffusetex`, a linear data
            // texture whose green picks the palette column). That is not a
            // colour: shown as one it turned parts olive. An sRGB texture in
            // that slot is left alone, and so is one with an alpha channel in
            // use (the decal shaders).
            // (done once every material is read, below: the same texture
            // may sit in the layer slot of another material only)
            if st.base.is_none() {
                if let Some((u, alpha)) = lyr0_srgb {
                    st.base = Some(u);
                    st.base_alpha = alpha;
                    // Respect `lyr0uvset` (`3f4b6d62`, 1-based) when layer 0 is laid out in UV1/UV2.
                    if let Some(uv) = s.constants.iter().find(|c| c.hash == "3f4b6d62").and_then(|c| c.components()).and_then(|v| v.first().copied()) {
                        if (uv - 2.0).abs() < 0.5 {
                            st.base_uv = 1;
                        } else if (uv - 3.0).abs() < 0.5 {
                            st.base_uv = 2;
                        }
                    }
                } else {
                    st.base = srgb_fallback.flatten();
                    if st.base.is_some() {
                        st.base_alpha = srgb_alpha;
                    }
                }
            }
            // An LED strip lights where its colour map's alpha says, not
            // the whole board.
            // The same goes for a lamp that lights by its colour map (no
            // `emissivetex`, or the colour map bound there again). A map
            // with one alpha all over stays as it is.
            if lights_by_alpha(&s.name_hash, &st) && o.png {
                if let Some(p) = lit_by_alpha(&st, o, &tdir) {
                    st.emissive = Some(uri_of(&p));
                }
            }
            if st.normal.is_none() {
                st.normal = normal_fallback;
            }
            if st.base.is_none() && o.png {
                if let Some((p, rec)) = bake_ped_tint(&st, s, part, o, &tdir, &game_root(a), cloth_fallback) {
                    st.base = Some(uri_of(&p));
                    st.ped_tint = Some(rec);
                }
            }
            if o.png {
                if let Some((pal_hash, rows)) = animal_tints.get(si).copied().flatten() {
                    if let Some((p, rec)) = bake_animal_tint_png(&st, pal_hash, rows, o, &tdir, &game_root(a)) {
                        st.base = Some(uri_of(&p));
                        st.animal_tint = Some(rec);
                    }
                } else if st.animal_tint.is_none()
                    && st.ped_tint.is_none()
                    && !crate::fabric::is_muv_shader(&s.name_hash)
                    && !crate::skinspec::is_skin_shader(&s.name_hash)
                    && !crate::skinspec::is_eye_or_cap_shader(&s.name_hash)
                {
                    // `ped_standard*` (non-skin/non-eye/non-MUV) with a linear
                    // non-sRGB `diffusetex` 3-channel tint mask (e.g.
                    // `costumeanimal_mr1_004/005` after `tex_remap`) uses the
                    // exact RDNA2 `PS_DeferredPedTexturedNC` 3-row palette
                    // formula (`pedtint::bake_tint_3row`).
                    let tint = part
                        .and_then(|p| o.ped_tints.get(p).or_else(|| o.ped_tints.get(&p.to_ascii_lowercase())))
                        .copied()
                        .or(cloth_fallback.tint);
                    if let Some((pal_hash, rows)) = tint.filter(|&(_, r)| r[0] != 255) {
                        if let Some((p, rec)) = bake_ped_3row_diffuse_png(&st, s, pal_hash, rows, o, &tdir, &game_root(a)) {
                            st.base = Some(uri_of(&p));
                            st.ped_tint = Some(rec);
                        }
                    }
                }
            }
            st
        })
        .collect();
    // Vehicle two-layer shaders: the base colour slot often binds a layer's
    // gradient-position map (`lyr0diffusetex`, a linear data texture whose
    // green picks the palette column). That is not a colour: shown as one
    // it turned parts olive. The maps are known by sitting in a layer slot
    // of any material of the model; an sRGB texture is left alone, and so
    // is one with an alpha channel in use (the decal shaders).
    let data_maps: std::collections::HashSet<String> = out
        .iter()
        .filter(|st| st.vehicle_palette.is_some())
        .flat_map(|st| st.entries.iter())
        .filter(|e| LAYER_DETAIL.iter().any(|h| e["param_hash"] == *h) && e["role_guess"] == "data (linear)" && e["mean_rgba"][3].as_f64().is_none_or(|a| a >= 250.0))
        .filter_map(|e| e["png"].as_str().map(|p| p.rsplit(['/', '\\']).next().unwrap_or(p).to_string()))
        .collect();
    for st in out.iter_mut().filter(|st| st.vehicle_palette.is_some()) {
        let file = st.base.as_deref().map(|b| b.rsplit(['/', '\\']).next().unwrap_or(b).to_string());
        if file.is_some_and(|f| data_maps.contains(&f)) {
            st.base = None;
        }
    }
    // BCPack-only textures: a flat colour. Colour slots take the average of
    // the model's decoded colour textures (same asset family), else a
    // neutral value by role; normal maps get a flat normal.
    let decoded: Vec<[f64; 4]> = out
        .iter()
        .flat_map(|st| st.entries.iter())
        .filter(|e| matches!(e["role_guess"].as_str(), Some("base_color") | Some("colour (sRGB)")) && e["looks_like_normal_map"].is_null())
        .filter_map(|e| serde_json::from_value::<[f64; 4]>(e["mean_rgba"].clone()).ok())
        .collect();
    let avg = (!decoded.is_empty()).then(|| {
        let mut a = [0.0; 4];
        for d in &decoded {
            for k in 0..4 {
                a[k] += d[k] / decoded.len() as f64;
            }
        }
        a.map(|x| x.round())
    });
    for (st, s) in out.iter_mut().zip(shaders) {
        let mut base_fb = None;
        let tinted = st.tint_palette.is_some();
        let decal = crate::material::classify(&s.name_hash, &s.flags)["class"] == "decal";
        for e in st.entries.iter_mut() {
            let Some(role) = e["texture_fallback"]["pending_role"].as_str().map(|x| x.to_string()) else { continue };
            let unresolved = e["texture_fallback"]["reason"] == UNRESOLVED;
            let colour = matches!(role.as_str(), "base_color" | "colour (sRGB)");
            let dflt = ENGINE_DEFAULTS.iter().find(|d| e["hash64"] == d.0);
            let typical = SLOT_TYPICAL.iter().find(|d| e["param_hash"] == d.0);
            let white = [255.0; 4];
            let (mut rgba, mut source) = match (colour, role.as_str(), avg) {
                (_, _, _) if unresolved && dflt.is_some() => (dflt.unwrap().1, dflt.unwrap().2.to_string()),
                (_, "tint palette", _) => (white, "white (no tint)".to_string()),
                (true, "base_color", _) if unresolved && tinted => (white, "white: the model's tint palette gives the colour".to_string()),
                (true, _, Some(a)) => (a, format!("average of {} decoded colour textures in this model", decoded.len())),
                (true, _, None) => ([128.0, 128.0, 128.0, 255.0], "neutral grey (no decoded colour texture in this model)".to_string()),
                (false, "normal", _) => ([128.0, 128.0, 255.0, 255.0], "flat normal".to_string()),
                _ if unresolved && typical.is_some() => (typical.unwrap().1, "typical value of this slot (median over decoded textures in it)".to_string()),
                _ => ([128.0, 128.0, 128.0, 255.0], "neutral mid value (linear data map)".to_string()),
            };
            // A decal without its colour texture would paint a flat patch.
            if role == "base_color" && decal && unresolved {
                rgba[3] = 0.0;
                source += "; alpha 0: decal hidden without its texture";
            }
            let reason = if unresolved { UNRESOLVED } else { "BCPack: no mip outside BCPack chunks (Xbox hardware texture codec; only BC1 decodes so far)" };
            let fb = serde_json::json!({"reason": reason, "role": role, "rgba": rgba, "source": source});
            e["texture_fallback"] = fb.clone();
            if role == "base_color" && base_fb.is_none() {
                base_fb = Some((rgba, fb));
            }
        }
        if let (None, Some((rgba, fb))) = (&st.base, base_fb) {
            st.base_factor = Some(rgba.map(|x| (x / 255.0) as f32));
            st.fallback = Some(fb);
        }
    }
    out
}

/// Ped clothing without a colour texture: colour its shade map (slot
/// `739e3d0d`: R = 255, G = shade, alpha about 127) through the part's tint
/// palette row (`ExportOptions::ped_tints`, tint 0), or as grey when the
/// part has no tint. Writes `<shade>_tint_<palette>_<row>.png` or
/// `<shade>_shade.png` next to the store textures; returns its path and the
/// model.json record.
/// The colour map times its alpha (see `lit_map`), written next to it as
/// `<hash>_lit.png`. None when the map is not there or its alpha is one
/// value all over.
fn lit_by_alpha(st: &ShaderTextures, o: &ExportOptions, tdir: &Path) -> Option<PathBuf> {
    let src = st.entries.iter().find(|x| x["param_hash"] == DIFFUSE_PARAM && x["status"].as_str().is_some_and(|s| s.starts_with("ok")) && x["png"].is_string())?;
    let from = o.out.join(src["png"].as_str()?);
    let p = tdir.join(format!("{}_lit.png", from.file_stem()?.to_string_lossy()));
    if !p.exists() {
        let img = image::open(&from).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let lit = lit_map(img.as_raw())?;
        texture::save_png(&p, &lit, w, h).ok()?;
    }
    Some(p)
}

/// What lights an emissive material in the glTF.
#[derive(Debug, Clone, Copy, PartialEq)]
enum EmissiveSource {
    /// Its own emissive map (`emissivetex`, or a lit map made from the
    /// colour map's alpha).
    Map,
    /// The colour map: shaders with no `emissivetex` input
    /// (`signs_emissive`, `standard_emissive`, the LED strip).
    ColourMap,
    /// It has an `emissivetex` that did not decode: not lit.
    Missing,
}

/// Whether a material lights: its class is `emissive`, or its shader is one
/// of the emissive shaders by name (`standard_emissive`,
/// `standard_emissive_layer` …), which sit in any render bucket. Hidden
/// materials never light.
fn is_lit(s: &crate::drawable::Shader, c: &serde_json::Value) -> bool {
    c["stand_in"] != "hidden" && (c["class"] == "emissive" || crate::names::shader(&s.name_hash).is_some_and(|n| n.contains("emissive")))
}

/// `emissive_source` of a model.json material and of the GLB extras.
fn emissive_source_json(s: &crate::drawable::Shader, st: &ShaderTextures, c: &serde_json::Value) -> serde_json::Value {
    match lit_source(s, st, c) {
        Some(EmissiveSource::Map) => "emissive_map".into(),
        Some(EmissiveSource::ColourMap) => "colour_map".into(),
        Some(EmissiveSource::Missing) => "none".into(),
        None => serde_json::Value::Null,
    }
}

/// How bright a material lights, from its `emissivemultiplier` constant.
fn emissive_strength(s: &crate::drawable::Shader) -> crate::material::EmissiveStrength {
    let value = |h: &str| s.constants.iter().find(|c| c.hash == h).and_then(|c| c.components());
    let m = value(crate::material::EMISSIVE_MULTIPLIER_PARAM).and_then(|v| v.first().copied());
    crate::material::EmissiveStrength::from_multiplier(m).with_tint(value(crate::material::EMISSIVE_TINT_PARAM))
}

/// `emissive_strength` of a model.json material and of the GLB extras:
/// null for materials that do not light (or whose emissive map did not
/// decode).
/// `speculartex2`: the map whose alpha masks the tint palette.
const TINT_MASK: &str = "739e3d0d";
/// Shared tint-mask / inverse-translucency switch on `speculartex2.a` and
/// `lyr{0,1}materialbtex.a` (name not recovered).
const TINT_STRENGTH: &str = "381999f3";
/// `enabletintsplit`: smooths the tint weight and blends toward `tintsplitcolor`.
const TINT_SMOOTH: &str = "73511514";
/// `tintsplitcolor`: sRGB colour `enabletintsplit` blends toward.
const TINT_TARGET: &str = "b1b16aaf";
/// Two-layer per-layer tint weights (`lyr0tint`, `lyr1tint`) and their
/// `lyr{0,1}materialbtex` mask slots.
const LYR0_TINT: &str = "52d8a564";
const LYR1_TINT: &str = "6f07eed1";
const LYR0_MATB: &str = "3c4af3d4";
const LYR1_MATB: &str = "fa0446c7";

/// `tint_weight` of a material with a tint palette: how much of the palette
/// colour the game applies at each pixel. Read in the deferred pixel shaders
/// of `prop_batch_dirt`, `standard`, `standard_dirt`, `standard_decal_blend`
/// (single-layer: `w = 1 - (1 - speculartex2.a) * strength`) and
/// `standard_2lyr` / `prop_2lyr_batch` (two-layer: per layer `i`,
/// `w_i = lyr{i}tint * (1 - (1 - lyr{i}materialbtex.a) * strength)`). Null
/// without a palette; other shaders report status not decoded.
fn tint_weight_json(s: &crate::drawable::Shader, st: &ShaderTextures) -> serde_json::Value {
    if st.tint_palette.is_none() {
        return serde_json::Value::Null;
    }
    let get = |h: &str| s.constants.iter().find(|c| c.hash == h).and_then(|c| c.components()).map(|v| v.to_vec());
    let find_tex = |h: &str| st.entries.iter().find(|e| e["param_hash"] == h);
    if let (Some(strength), Some(smooth), Some(mask)) = (get(TINT_STRENGTH), get(TINT_SMOOTH), find_tex(TINT_MASK)) {
        let (k, c) = (strength[0], smooth[0]);
        return serde_json::json!({
            "status": "decoded",
            "strength": k,
            "smooth": c,
            "smooth_target": get(TINT_TARGET).map(|v| v[..v.len().min(3)].to_vec()),
            "mask": {"param_hash": TINT_MASK, "param_name": "speculartex2", "channel": "a", "png": mask["png"], "hash64": mask["hash64"]},
            "full_palette": k == 0.0 && c == 0.0,
            "formula": "a = mask alpha (speculartex2.a, first UV set); w = 1 - (1 - a) * strength; with smooth = s (enabletintsplit): w += s * (smoothstep(saturate(2 w)) - w); t = lerp(1, palette colour, w); t = lerp(t, linear(tintsplitcolor), s * smoothstep(saturate(1 - 2 (1 - a) * strength))); albedo *= t. With strength 0 and smooth 0 the full palette colour applies; with strength 1 and smooth 0, w = a.",
        });
    }
    if let (Some(strength), Some(t0), Some(t1)) = (get(TINT_STRENGTH), get(LYR0_TINT), get(LYR1_TINT)) {
        let (k, l0, l1) = (strength[0], t0[0], t1[0]);
        let mask_obj = |h: &str, name: &str| {
            find_tex(h).map(|m| serde_json::json!({"param_hash": h, "param_name": name, "channel": "a", "png": m["png"], "hash64": m["hash64"]}))
        };
        return serde_json::json!({
            "status": "decoded",
            "family": "two_layer",
            "strength": k,
            "layers": [
                {"name": "base", "tint": l0, "mask": mask_obj(LYR0_MATB, "lyr0materialbtex")},
                {"name": "layer2", "tint": l1, "mask": mask_obj(LYR1_MATB, "lyr1materialbtex")},
            ],
            "full_palette": k == 0.0 && l0 == 1.0 && l1 == 1.0,
            "formula": "per layer i in {0, 1}: w_i = lyr{i}tint * (1 - (1 - lyr{i}materialbtex.a) * strength); albedo_i *= lerp(1, palette colour, w_i). With strength 0, tint is unmasked (w_i = lyr{i}tint) and (1 - matB.a) adds to translucency; with strength 1, matB.a masks the tint and zeroes matB.a translucency.",
        });
    }
    serde_json::json!({"status": "not decoded for this shader: the albedo is multiplied by the full palette colour here, which may be too strong"})
}

fn emissive_strength_json(s: &crate::drawable::Shader, st: &ShaderTextures, c: &serde_json::Value) -> serde_json::Value {
    match lit_source(s, st, c) {
        Some(EmissiveSource::Map | EmissiveSource::ColourMap) => emissive_strength(s).json(),
        _ => serde_json::Value::Null,
    }
}

/// Whether a shader is a character's glow layer (`ped_standard_emissive_layer_alpha`
/// and kin, on the one ghost character): the game lights it through a
/// layer blended in at run time (`diffusetexanimatedblend`, not in the
/// install), not through its colour map, so it is drawn unlit.
fn is_ped_glow_layer(s: &crate::drawable::Shader) -> bool {
    // ped_standard_emissive_layer_alpha, ped_standard_emissive_layer
    ["b8916043", "2e920e9f"].contains(&s.name_hash.as_str()) || crate::names::shader(&s.name_hash).is_some_and(|n| n.starts_with("ped_") && n.contains("emissive_layer"))
}

/// `emissive_source` of a material: a character's glow layer does not light
/// (`is_ped_glow_layer`).
fn lit_source(s: &crate::drawable::Shader, st: &ShaderTextures, c: &serde_json::Value) -> Option<EmissiveSource> {
    match emissive_source(st, is_lit(s, c)) {
        Some(_) if is_ped_glow_layer(s) => Some(EmissiveSource::Missing),
        x => x,
    }
}

/// Primary emissive texture URI for a material: prefers `emissivetex`
/// (`8e0d63ee`), falling back to `emissiveanimatedtexture` (`e5b043d3`) and
/// the 3rd animated emissive layer (`5737dcca`) when `emissivetex` is absent.
fn effective_emissive(st: &ShaderTextures) -> Option<&str> {
    st.emissive.as_deref().or(st.emissive_animated.as_deref()).or(st.emissive_layer3.as_deref())
}

/// `lit`: the material lights (`is_lit`). None for materials that do not.
fn emissive_source(st: &ShaderTextures, lit: bool) -> Option<EmissiveSource> {
    if !lit {
        return None;
    }
    let has_emissive_slot = st
        .entries
        .iter()
        .any(|e| matches!(e["param_hash"].as_str(), Some(EMISSIVE_PARAM | EMISSIVE_ANIMATED_PARAM | EMISSIVE_3LYR_PARAM)));
    Some(match (effective_emissive(st), has_emissive_slot) {
        (Some(_), _) => EmissiveSource::Map,
        (None, true) => EmissiveSource::Missing,
        (None, false) => EmissiveSource::ColourMap,
    })
}

/// Decoded `standard_emissive_animated*` metadata (animated UV-rotated map,
/// distortion map, 3-layer Photoshop blend mode, day/night multiplier, gamma,
/// and angular view falloff). `None` on non-animated materials.
fn emissive_animated_json(s: &crate::drawable::Shader, st: &ShaderTextures) -> Option<serde_json::Value> {
    let find_tex = |h: &str| st.entries.iter().find(|e| e["param_hash"] == h);
    let anim = find_tex(EMISSIVE_ANIMATED_PARAM);
    let dist = find_tex(EMISSIVE_DISTORTION_PARAM);
    let lyr3 = find_tex(EMISSIVE_3LYR_PARAM);
    if anim.is_none() && dist.is_none() && lyr3.is_none() {
        return None;
    }
    let get = |h: &str| s.constants.iter().find(|c| c.hash == h).and_then(|c| c.components());
    let tex_ref = |e: &serde_json::Value| serde_json::json!({"param_hash": e["param_hash"], "png": e["png"], "hash64": e["hash64"]});
    let mut out = serde_json::Map::new();
    if let Some(a) = anim {
        out.insert("animated_map".into(), tex_ref(a));
    }
    if let Some(d) = dist {
        out.insert("distortion_map".into(), tex_ref(d));
    }
    if let Some(l) = lyr3 {
        out.insert("layer3_map".into(), tex_ref(l));
        if let Some(v) = get("b62a61fc").and_then(|v| v.first().copied()) {
            let mode_id = v.round() as i32;
            let mode = match mode_id {
                0 => "replace",
                1 => "darken",
                2 => "multiply",
                3 => "screen",
                4 => "overlay",
                _ => "unknown",
            };
            out.insert("layer3_blend_mode".into(), serde_json::json!({"id": mode_id, "name": mode}));
        }
    }
    if let Some(v) = get("605d899e").and_then(|v| v.first().copied()).filter(|&v| v >= 0.0) {
        out.insert("night_multiplier".into(), serde_json::json!(v));
    }
    if let Some(v) = get("aee83fa0").filter(|v| v.len() >= 2) {
        out.insert("uv_rotation".into(), serde_json::json!([v[0], v[1]]));
    }
    if let Some(v) = get("5fcb8723").filter(|v| v.len() >= 3) {
        out.insert("gamma_rgb".into(), serde_json::json!([v[0], v[1], v[2]]));
    }
    if let Some(v) = get("7fbc292c").and_then(|v| v.first().copied()).filter(|&v| v > 0.0) {
        out.insert("view_falloff_power".into(), serde_json::json!(v));
    }
    Some(serde_json::Value::Object(out))
}

/// Decoded `standard_*interior*` fake-interior room-box parallax metadata
/// (room albedo cubemap, lit-room mask cubemap, and 2x2 mid-plane curtain atlas).
fn interior_parallax_json(st: &ShaderTextures) -> Option<serde_json::Value> {
    let find_tex = |h: &str| st.entries.iter().find(|e| e["param_hash"] == h);
    let room = find_tex(INTERIOR_CUBEMAP_PARAMS[0])?;
    let tex_ref = |e: &serde_json::Value| {
        let mut r = serde_json::json!({"param_hash": e["param_hash"], "png": e["png"], "hash64": e["hash64"]});
        if !e["slices"].is_null() {
            r["slices"] = e["slices"].clone();
        }
        r
    };
    let mut out = serde_json::Map::new();
    out.insert("room_cubemap".into(), tex_ref(room));
    if let Some(mask) = find_tex(INTERIOR_CUBEMAP_PARAMS[1]) {
        out.insert("mask_cubemap".into(), tex_ref(mask));
    }
    if let Some(curtain) = find_tex(INTERIOR_CURTAIN_ATLAS_PARAM) {
        out.insert("curtain_atlas_2x2".into(), tex_ref(curtain));
    }
    out.insert(
        "mip_bias_sentinel".into(),
        serde_json::json!("dir (-0.99, -0.99, -1.0) mip 0: 0.4335 -> 0, 0.20898 -> -1, 0.03 -> -2, <0.01 -> -3"),
    );
    Some(serde_json::Value::Object(out))
}

/// Decoded `standard_*pxm*` parallax occlusion mapping metadata (`speculartex2.b`
/// height channel, distance-adaptive raymarch fading over `3..18 m`).
fn parallax_json(s: &crate::drawable::Shader, st: &ShaderTextures) -> Option<serde_json::Value> {
    let get = |h: &str| s.constants.iter().find(|c| c.hash == h).and_then(|c| c.components()).and_then(|v| v.first().copied());
    let scale = get("38757622"); // heightscale
    let bias = get("13ba4503"); // heightbias
    let pxm_sb = get("81db4c55"); // parallaxscalebias
    let is_pxm_shader = crate::names::shader(&s.name_hash).is_some_and(|n| n.contains("_pxm"));
    if !is_pxm_shader && scale.is_none() && pxm_sb.is_none() {
        return None;
    }
    let mut out = serde_json::Map::new();
    if let Some(m) = st.entries.iter().find(|e| e["param_hash"] == TINT_MASK) {
        out.insert(
            "height_map".into(),
            serde_json::json!({"param_hash": TINT_MASK, "param_name": "speculartex2", "channel": "b", "png": m["png"], "hash64": m["hash64"]}),
        );
    }
    if let Some(v) = scale {
        out.insert("height_scale".into(), serde_json::json!(v));
    }
    if let Some(v) = bias {
        out.insert("height_bias".into(), serde_json::json!(v));
    }
    if let Some(v) = pxm_sb {
        out.insert("parallax_scale_bias".into(), serde_json::json!(v));
    }
    out.insert("fade_range_m".into(), serde_json::json!([3.0, 18.0]));
    Some(serde_json::Value::Object(out))
}

/// Decoded `trees_standard_wind` view-angle foliage alpha-thinning and region
/// tint parameters (`cutoff = min(alphamin, alphaoffset + (1 - |Ng·V|^alphapower))`).
fn foliage_cutout_json(s: &crate::drawable::Shader) -> Option<serde_json::Value> {
    let get = |h: &str| s.constants.iter().find(|c| c.hash == h).and_then(|c| c.components()).and_then(|v| v.first().copied());
    let offset = get("99e1491e"); // alphaoffset
    let power = get("115c0c4d"); // alphapower
    let min_a = get("3d5582bc"); // alphamin
    if offset.is_none() && power.is_none() && min_a.is_none() {
        return None;
    }
    let mut out = serde_json::Map::new();
    if let Some(v) = offset {
        out.insert("alpha_offset".into(), serde_json::json!(v));
    }
    if let Some(v) = power {
        out.insert("alpha_power".into(), serde_json::json!(v));
    }
    if let Some(v) = min_a {
        out.insert("alpha_min".into(), serde_json::json!(v));
    }
    if let Some(v) = get("295d6036") {
        out.insert("region_tint_amount".into(), serde_json::json!(v));
    }
    if let Some(v) = get("408e3b3c") {
        out.insert("region_tint_intensity".into(), serde_json::json!(v));
    }
    out.insert(
        "formula".into(),
        serde_json::json!("discard when alpha < min(alphamin, alphaoffset + (1 - |dot(Ng, V)|^alphapower))"),
    );
    Some(serde_json::Value::Object(out))
}

/// Decoded `standard_fur*` / `standard_with_fur*` / `standard_alpha_with_fur*`
/// shell-layer shading metadata (verified against `shaders.rpf` `PS_DeferredTextured`).
fn fur_shell_json(s: &crate::drawable::Shader) -> Option<serde_json::Value> {
    let is_fur = matches!(
        s.name_hash.as_str(),
        "4fd1f714" | "9b45dc3d" | "6a00337c" | "038e4490"
    ) || crate::names::shader(&s.name_hash)
        .is_some_and(|n| n.starts_with("standard_fur") || n.contains("_with_fur"));
    if !is_fur {
        return None;
    }
    Some(serde_json::json!({
        "shell_offset": "0.33 - layer",
        "root_to_tip_ao": "1.0 - 0.25 * ao",
        "tip_alpha_fade": "saturate(1.0 - 10.0 * t)",
        "rain_slope_scale": 1.538462,
    }))
}

/// Decoded `standard_alpha_water*` / `water_*` optical surface constants
/// (verified against `shaders.rpf` `PS_AlphaTransmission` & `PS_WaterReflectionMap`).
fn water_surface_json(s: &crate::drawable::Shader) -> Option<serde_json::Value> {
    let is_water = matches!(s.name_hash.as_str(), "97596162" | "735d2de6")
        || crate::names::shader(&s.name_hash)
            .is_some_and(|n| n.starts_with("standard_alpha_water") || n.starts_with("water_"));
    if !is_water {
        return None;
    }
    Some(serde_json::json!({
        "ior": 1.333,
        "fresnel_f0": 0.02,
        "specular_aa_cap": 0.18,
        "ripple_lattice": "simplex/triangular",
    }))
}

/// Decoded `standard_glass_breakable*` crack/dirt transmission metadata
/// (verified against `shaders.rpf` `PS_BreakableGlass_AlphaTransmission_Bump`).
fn breakable_glass_json(s: &crate::drawable::Shader) -> Option<serde_json::Value> {
    let is_glass = matches!(s.name_hash.as_str(), "298c4c0f" | "653582a4" | "6a817597")
        || crate::names::shader(&s.name_hash)
            .is_some_and(|n| n.starts_with("standard_glass_breakable"));
    if !is_glass {
        return None;
    }
    Some(serde_json::json!({
        "crack_alpha_ramp": "saturate((x - 0.8) * 10.0)",
        "specular_aa_cap": 0.18,
    }))
}

/// Whether a shader lights where the alpha of its colour map says: the LED
/// strip without an `emissivetex`, and a vehicle lamp without one or with
/// its colour map bound there again.
fn lights_by_alpha(shader: &str, st: &ShaderTextures) -> bool {
    match shader {
        LED_STRIP_SHADER => st.emissive.is_none(),
        VEHICLE_LAMP_SHADER => st.emissive.is_none() || st.emissive == st.base,
        _ => false,
    }
}

/// RGBA pixels with the colour scaled by the alpha, opaque: what an
/// emissive map made of a colour map and its alpha mask looks like. None
/// when the alpha is the same everywhere (no mask in it).
fn lit_map(rgba: &[u8]) -> Option<Vec<u8>> {
    let first = rgba.get(3).copied()?;
    if rgba.chunks_exact(4).all(|c| c[3] == first) {
        return None;
    }
    Some(rgba.chunks_exact(4).flat_map(|c| [0, 1, 2].map(|i| ((c[i] as u32 * c[3] as u32 + 127) / 255) as u8).into_iter().chain([255])).collect())
}

/// True when a linear RGBA8 shade/mask map uses zero-based RGB mask channels
/// (`R = row 1`, `B = row 2`, with at least 25% of pixels having `R < 16 && B < 16`),
/// as opposed to a standard `ped_standard_muv` curvature/abrasion `speculartex`
/// whose `B` channel is centered near 128 for Linear Light blending.
fn is_three_row_tint_mask(rgba: &[u8]) -> bool {
    let n = rgba.len() / 4;
    if n == 0 {
        return false;
    }
    let zero_rb = rgba.chunks_exact(4).filter(|p| p[0] < 16 && p[2] < 16).count();
    zero_rb * 4 >= n
}

fn bake_ped_tint(
    st: &ShaderTextures,
    shader: &crate::drawable::Shader,
    part: Option<&str>,
    o: &ExportOptions,
    tdir: &Path,
    game: &Path,
    cloth_fallback: ClothSkinFallback,
) -> Option<(PathBuf, serde_json::Value)> {
    let is_muv = crate::fabric::is_muv_shader(&shader.name_hash);
    let spec2 = st
        .entries
        .iter()
        .find(|e| e["param_hash"] == crate::pedtint::SHADE_PARAM && e["status"].as_str().is_some_and(|x| x.starts_with("ok")) && e["png"].is_string());
    // For non-MUV shaders, keep the strict `speculartex2` heuristic so world /
    // prop / weapon maps are never mistaken for ped clothing. Known
    // `ped_standard_*muv*` shaders may bind `5d7a3a87cc19967d` in `speculartex2`
    // (e.g. novelty gloves/shoes/tails) or have `mean_r < 240` (e.g. balaclavas)
    // while carrying a valid `speculartex` map.
    if !is_muv {
        let e = spec2?;
        let m: [f64; 4] = serde_json::from_value(e["mean_rgba"].clone()).ok()?;
        if m[0] < 240.0 || !(96.0..=160.0).contains(&m[3]) {
            return None;
        }
    }
    // The fabric's own shading (seams, folds) is the green channel of the
    // garment's packed map (`speculartex`, slot c6f46e79): the clothing
    // shader overlays it on the base colour (and adds B as linear light,
    // which is not applied here). The small map that marks ped clothing
    // (`speculartex2`) never enters the colour in the shader: its green
    // modulates gloss, and used as the shade it mottles every garment. It
    // stays the fallback for garments without a packed map.
    let packed = st
        .entries
        .iter()
        .find(|x| x["param_hash"] == SPEC_PARAM && x["status"].as_str().is_some_and(|s| s.starts_with("ok")) && x["png"].is_string());
    let (src, source) = match (packed, spec2) {
        (Some(x), _) => (x, "speculartex.g"),
        (None, Some(e)) => (e, "speculartex2.g"),
        (None, None) => return None,
    };
    // Cutout and alpha MUV clothing shaders (`ped_standard_muv_cutout*` /
    // `ped_standard_muv_alpha*`, or render bucket cutout/alpha) mask holes
    // with `speculartex.A`. Keep that alpha instead of flattening to 255, and
    // suffix `_a` so opaque and cutout materials sharing one `speculartex`
    // never overwrite each other's baked PNG.
    let keep_alpha = source == "speculartex.g"
        && (crate::fabric::is_muv_cutout_or_alpha(&shader.name_hash) || shader.flags.get(4).is_some_and(|&b| b & 0x0a != 0));
    let asuf = if keep_alpha { "_a" } else { "" };
    let shade = o.out.join(src["png"].as_str()?);
    let stem = format!("{}_g", shade.file_stem()?.to_string_lossy());
    // Garment preset colours win over the stored swatch/average flat colour
    // (`46d26d93`): one base colour per sub-material, the sub-material of a
    // texel from the material's `materialid` texture (red x 63, as the
    // clothing shader reads it).
    let part_get_colours = part.and_then(|p| o.part_colours.get(p).or_else(|| o.part_colours.get(&p.to_ascii_lowercase())));
    if let Some(subs) = part_get_colours.filter(|s| s.iter().any(|c| c.is_some())) {
        let first = subs.iter().flatten().next().copied()?;
        let idp = format!("{:08x}", crate::meta7a::joaat("materialid"));
        let ids = st.entries.iter().find(|x| x["param_hash"] == idp.as_str() && x["png"].is_string()).and_then(|x| image::open(o.out.join(x["png"].as_str()?)).ok()).map(|i| i.to_rgba8());
        let key = crate::meta7a::joaat(&format!("v2:{subs:?}{}", ids.is_some()));
        let p = tdir.join(format!("{stem}_preset_{key:08x}{asuf}.png"));
        // Skip writing the intermediate flat-colour PNG when `bake_fabric` is
        // about to replace it with the full fabric bake (avoids dead white
        // intermediate PNGs on per-vertex garments like bandanas & lenses).
        let will_bake = part
            .and_then(|n| o.part_presets.get(n).or_else(|| o.part_presets.get(&n.to_ascii_lowercase())))
            .copied()
            .or(cloth_fallback.preset)
            .is_some_and(|preset| crate::fabric::fabric(game, preset).is_some());
        if !will_bake && (o.force || !p.exists()) {
            let mut img = image::open(&shade).ok()?.to_rgba8();
            let (w, h) = img.dimensions();
            for (x, y, t) in img.enumerate_pixels_mut() {
                let s = ids.as_ref().map_or(0, |m| {
                    let (iw, ih) = m.dimensions();
                    ((m.get_pixel((x * iw / w).min(iw - 1), (y * ih / h).min(ih - 1)).0[0] as u32 * 63 + 127) / 255).min(7) as usize
                });
                // without the texture the parts are numbered per vertex: the
                // texture keeps the shade, COLOR_0 carries the colour
                let c = if ids.is_some() { subs.get(s).copied().flatten().or(subs[0]).unwrap_or(first) } else { [255; 3] };
                // the fabric shade is mid grey (about 125) on plain cloth
                let g = t.0[1] as f32 / 125.0;
                t.0 = [(c[0] as f32 * g).min(255.0) as u8, (c[1] as f32 * g).min(255.0) as u8, (c[2] as f32 * g).min(255.0) as u8, if keep_alpha { t.0[3] } else { 255 }];
            }
            texture::save_png(&p, img.as_raw(), w, h).ok()?;
        }
        let rec = serde_json::json!({"shade_texture": src["png"], "shade_source": source, "alpha_preserved": keep_alpha, "png": rel(&o.out, &p), "preset_colours": subs, "per_vertex": ids.is_none(),
            "applied": if ids.is_some() { "base colour = the garment preset's colour of each texel's sub-material (materialid texture, red x 63), times the fabric shade (G / 125); the preset's gradient stops and fabric weave are not applied" } else { "base colour = the fabric shade (G / 125) only; GLB COLOR_0 holds each vertex's garment preset colour (linear), multiplied in: this material has no materialid texture and its parts are numbered per vertex (raw vertex colour green = 4 x id + 2, kept in _COLOR0). The preset's gradient stops and fabric weave are not applied" }});
        return Some((p, rec));
    }
    // Standalone `clothskin` garment preset fallback (no outfit `part_colours`):
    // emit a stub record so `bake_fabric` bakes the full layered preset.
    if let Some(cp) = cloth_fallback.preset.filter(|&preset| crate::fabric::fabric(game, preset).is_some()) {
        let p = tdir.join(format!("{stem}_cpreset_{cp:08x}{asuf}.png"));
        let rec = serde_json::json!({
            "shade_texture": src["png"],
            "shade_source": source,
            "alpha_preserved": keep_alpha,
            "png": rel(&o.out, &p),
            "cloth_preset": cp,
            "applied": "standalone clothskin garment preset queued for fabric bake"
        });
        return Some((p, rec));
    }
    // A stored flat colour (the item state's own swatch/fallback colour) when
    // the item has no garment preset.
    let part_get_flat = part
        .and_then(|p| o.part_flat_colours.get(p).or_else(|| o.part_flat_colours.get(&p.to_ascii_lowercase())))
        .copied()
        .or(cloth_fallback.flat_colour);
    if let Some(c) = part_get_flat {
        let p = tdir.join(format!("{stem}_flat_{:02x}{:02x}{:02x}{asuf}.png", c[0], c[1], c[2]));
        if o.force || !p.exists() {
            let mut img = image::open(&shade).ok()?.to_rgba8();
            let (w, h) = img.dimensions();
            for t in img.pixels_mut() {
                // the fabric shade is mid grey (about 125) on plain cloth
                let g = t.0[1] as f32 / 125.0;
                t.0 = [(c[0] as f32 * g).min(255.0) as u8, (c[1] as f32 * g).min(255.0) as u8, (c[2] as f32 * g).min(255.0) as u8, if keep_alpha { t.0[3] } else { 255 }];
            }
            texture::save_png(&p, img.as_raw(), w, h).ok()?;
        }
        let rec = serde_json::json!({"shade_texture": src["png"], "shade_source": source, "alpha_preserved": keep_alpha, "png": rel(&o.out, &p), "flat_colour": c,
            "applied": "base colour = the item's stored flat colour times the fabric shade (G / 125)"});
        return Some((p, rec));
    }
    let tint = part
        .and_then(|p| o.ped_tints.get(p).or_else(|| o.ped_tints.get(&p.to_ascii_lowercase())))
        .copied()
        .or(cloth_fallback.tint);
    let pals = tint.map(|_| crate::pedtint::palettes(game));
    let pal = match (tint, &pals) {
        (Some((h, r)), Some(Ok(ps))) if r[0] != 255 => ps.get(&h).map(|p| (p, r)),
        _ => None,
    };
    let img = image::open(&shade).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    // Non-preset `ped_standard_muv` 3-channel tint masks (e.g. novelty tails,
    // gloves, shoes) pack G = shade, R = row-1 mask, B = row-2 mask rather than
    // a 128-centered Linear Light abrasion map.
    let use_3row = pal.is_some()
        && source == "speculartex.g"
        && (spec2.is_none() || is_three_row_tint_mask(img.as_raw()));
    let p = tdir.join(match (tint, pal, use_3row) {
        (Some((ph, r)), Some(_), true) => format!("{stem}_tint_3row_{ph:08x}_{:02x}_{:02x}_{:02x}{asuf}.png", r[0], r[1], r[2]),
        (Some((ph, r)), Some(_), false) => format!("{stem}_tint_{ph:08x}_{:02x}{asuf}.png", r[0]),
        _ => format!("{stem}_shade{asuf}.png"),
    });
    if o.force || !p.exists() {
        let baked = match (pal, use_3row) {
            (Some((pl, r)), true) => crate::pedtint::bake_tint_3row(img.as_raw(), pl, r, keep_alpha),
            (Some((pl, r)), false) => crate::pedtint::bake_alpha(img.as_raw(), Some((pl, r[0])), keep_alpha),
            (None, _) => crate::pedtint::bake_alpha(img.as_raw(), None, keep_alpha),
        };
        texture::save_png(&p, &baked, w, h).ok()?;
    }
    let mut rec = serde_json::json!({"shade_texture": src["png"], "shade_source": source, "alpha_preserved": keep_alpha, "png": rel(&o.out, &p)});
    match (tint, pal) {
        (Some((ph, r)), Some((pl, _))) => {
            rec["palette"] = format!("{ph:08x}").into();
            rec["palette_name"] = crate::pedtint::palette_name(ph).into();
            rec["rows"] = serde_json::json!(r);
            rec["mid_colour"] = serde_json::json!(pl.sample(r[0], 128));
            rec["applied"] = if use_3row {
                "base colour = 3-row direct-UV palette tint (col = palette(G, r0), lerp to palette(G, r1) by R, lerp to palette(G, r2) by B)"
            } else {
                "base colour = palette row tint 0 at the shade map's G (texel 2 + G * 53 / 255)"
            }
            .into();
        }
        (Some((ph, r)), None) => {
            rec["palette"] = format!("{ph:08x}").into();
            rec["rows"] = serde_json::json!(r);
            rec["applied"] = match &pals {
                Some(Err(err)) => format!("grey shade only: palettes not loaded ({err})"),
                _ if r[0] == 255 => "grey shade only: tint 0 is off (255)".to_string(),
                _ => "grey shade only: this palette is not in textures.rpf's ped tint dictionary".to_string(),
            }
            .into();
        }
        _ => rec["applied"] = "grey shade only: no tint for this part (outfit --tint, from ped-variations); in game the colour comes from a tint palette".into(),
    }
    Some((p, rec))
}

/// `diffusetex` 3-channel tint mask on `ped_standard*`:
/// - Linear non-sRGB `diffusetex` (e.g. `costumeanimal_mr1_004/005` after
///   wardrobe `tex_remap`): coloured via `pedtint::bake_tint_3row`.
/// - sRGB neutral-greyscale `diffusetex` (e.g. `ped_standard_cutout_secmo`
///   metallic chains/jewelry with a non-placeholder wardrobe tint): coloured
///   via `pedtint::bake_tint_3row_srgb` (hardware sRGB-to-linear before palette
///   lookup, matching RDNA2 `PS_DeferredPedTextured_AlphaClipNC_Tint`).
fn bake_ped_3row_diffuse_png(
    st: &ShaderTextures,
    shader: &crate::drawable::Shader,
    pal_hash: u32,
    rows: [u8; 3],
    o: &ExportOptions,
    tdir: &Path,
    game: &Path,
) -> Option<(PathBuf, serde_json::Value)> {
    if rows[0] == 255 {
        return None;
    }
    let src = st.entries.iter().find(|e| {
        e["role_guess"] == "base_color"
            && e["status"].as_str().is_some_and(|x| x.starts_with("ok"))
            && e["png"].is_string()
    })?;
    let is_srgb = src["format"].as_str().is_some_and(|f| f.ends_with("_SRGB"));
    if is_srgb && pal_hash == 0xa7c8_d8e0 {
        return None;
    }
    let pals = crate::pedtint::palettes(game).ok()?;
    let pal = pals.get(&pal_hash)?;
    let mask_path = o.out.join(src["png"].as_str()?);
    let img_opt = if is_srgb {
        let img = image::open(&mask_path).ok()?.to_rgba8();
        if !crate::pedtint::is_neutral_greyscale_mask(img.as_raw()) {
            return None;
        }
        Some(img)
    } else {
        None
    };
    let keep_alpha = shader.flags.get(4).is_some_and(|&b| b & 0x0a != 0)
        || src["alpha_range"].as_array().is_some_and(|a| a.first().and_then(|v| v.as_u64()).unwrap_or(255) < 250);
    let asuf = if keep_alpha { "_a" } else { "" };
    let stem = mask_path.file_stem()?.to_string_lossy();
    let tag = if is_srgb { "tint_3row_srgb" } else { "tint_3row" };
    let p = tdir.join(format!("{stem}_{tag}_{pal_hash:08x}_{:02x}_{:02x}_{:02x}{asuf}.png", rows[0], rows[1], rows[2]));
    if !p.exists() || (o.force && crate::ttpf::first_write_this_run(&p)) {
        let img = match img_opt {
            Some(i) => i,
            None => image::open(&mask_path).ok()?.to_rgba8(),
        };
        let (w, h) = img.dimensions();
        let baked = if is_srgb {
            crate::pedtint::bake_tint_3row_srgb(img.as_raw(), pal, rows, keep_alpha)
        } else {
            crate::pedtint::bake_tint_3row(img.as_raw(), pal, rows, keep_alpha)
        };
        texture::save_png(&p, &baked, w, h).ok()?;
    }
    let rec = serde_json::json!({
        "shade_texture": src["png"],
        "shade_source": if is_srgb { "diffusetex (sRGB greyscale 3-row tint)" } else { "diffusetex (linear 3-row tint mask)" },
        "alpha_preserved": keep_alpha,
        "png": rel(&o.out, &p),
        "palette": format!("{pal_hash:08x}"),
        "palette_name": crate::pedtint::palette_name(pal_hash),
        "rows": rows,
        "mid_colour": pal.sample(rows[0], 128),
        "applied": if is_srgb {
            "base colour = ped_standard sRGB 3-row direct-UV palette tint (hardware sRGB->linear on R/G/B before palette(G, r0) + lerp(r1, R) + lerp(r2, B))"
        } else {
            "base colour = ped_standard 3-row direct-UV palette tint (col = palette(G, r0), lerp to palette(G, r1) by R, lerp to palette(G, r2) by B)"
        }
    });
    Some((p, rec))
}

/// Animal coat tint mask (`diffusetex`, linear RGBA8): colour through the
/// material preset's `animal_tint_*` palette and three rows `[r0, r1, r2]`
/// (`pedtint::bake_animal_tint`, matching `ped_standard_animal`). Writes
/// `<mask>_atint_<palette>_<r0>_<r1>_<r2>.png` next to the store textures.
fn bake_animal_tint_png(
    st: &ShaderTextures,
    pal_hash: u32,
    rows: [u8; 3],
    o: &ExportOptions,
    tdir: &Path,
    game: &Path,
) -> Option<(PathBuf, serde_json::Value)> {
    if rows[0] == 255 {
        return None;
    }
    let src = st.entries.iter().find(|e| {
        e["role_guess"] == "base_color"
            && e["status"].as_str().is_some_and(|x| x.starts_with("ok"))
            && e["png"].is_string()
    })?;
    let pals = crate::pedtint::palettes(game).ok()?;
    let pal = pals.get(&pal_hash)?;
    let mask_path = o.out.join(src["png"].as_str()?);
    let stem = mask_path.file_stem()?.to_string_lossy();
    let p = tdir.join(format!("{stem}_atint_{pal_hash:08x}_{:02x}_{:02x}_{:02x}.png", rows[0], rows[1], rows[2]));
    if !p.exists() || (o.force && crate::ttpf::first_write_this_run(&p)) {
        let img = image::open(&mask_path).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let baked = crate::pedtint::bake_animal_tint(img.as_raw(), pal, rows);
        texture::save_png(&p, &baked, w, h).ok()?;
    }
    let rec = serde_json::json!({
        "mask_texture": src["png"],
        "png": rel(&o.out, &p),
        "palette": format!("{pal_hash:08x}"),
        "palette_name": crate::pedtint::palette_name(pal_hash),
        "rows": rows,
        "applied": "ped_standard_animal tint mask: col = palette(G, r0), lerp toward palette(G, r1) by R (if r1 != 255 and r1 != r0), lerp toward palette(G, r2) by B (if r2 != 255), sampled at direct u = G in linear space",
    });
    Some((p, rec))
}

fn rel(out: &Path, p: &Path) -> String {
    p.strip_prefix(out).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// Indexed resolution shared by all model-id consumers. Accepts full ids or bare hex offsets.
pub struct ModelResolver {
    entries: std::collections::HashMap<u64, usize>,
}
impl ModelResolver {
    pub fn new(entries: &[Entry]) -> Self {
        Self { entries: entries.iter().enumerate().map(|(i, e)| (e.off, i)).collect() }
    }
    pub fn resolve<'a, 's>(&self, entries: &'a [Entry], id: &'s str) -> Result<(&'a Entry, Option<&'s str>)> {
        let (base, member) = id.split_once('#').map_or((id, None), |(b, m)| (b, Some(m)));
        let hex = base.rsplit_once('@').map_or(base, |(_, off)| off);
        let off = u64::from_str_radix(hex.trim_start_matches("0x"), 16)?;
        let e = self.entries.get(&off).and_then(|&i| entries.get(i)).ok_or_else(|| anyhow!("no entry {base}"))?;
        if let Some((archive, _)) = base.rsplit_once('@') {
            let source_archive = e.id.rsplit_once('@').map_or("", |(a, _)| a);
            anyhow::ensure!(archive.eq_ignore_ascii_case(source_archive) || game::index_stem(archive).eq_ignore_ascii_case(&game::index_stem(source_archive)), "no entry {base}");
        }
        if let Some(name) = member {
            anyhow::ensure!(matches!(e.kind, Kind::RageObj | Kind::Resource) && matches!(e.rtype.as_deref(), Some("dr" | "dd")), "{} is not a drawable dictionary", e.id);
            member_entry(e, name)?;
        }
        Ok((e, member))
    }
}

/// Select a dictionary member while retaining stream metadata.
/// The member is validated against the resource when exported.
pub fn member_entry(e: &Entry, member: &str) -> Result<Entry> {
    if member.len() < 2 || !member.bytes().all(crate::resource::is_name_char) {
        return Err(anyhow!("invalid drawable member name: {member}"));
    }
    let mut selected = e.clone();
    selected.id = format!("{}#{member}", e.id.split('#').next().unwrap());
    selected.name = Some(member.to_string());
    Ok(selected)
}

/// Shared cache directory name for whole resources and selected members.
pub fn export_base_name(e: &Entry) -> String {
    let member = e.id.split_once('#').map(|(_, name)| name);
    let name = member.or(e.name.as_deref()).unwrap_or("unnamed");
    format!("{}_{:x}{}", sanitize(name), e.off, if member.is_some() { "_member" } else { "" })
}

/// Lock an export folder against other runs (and other threads of this
/// one), then clear the temp files killed runs left in it.
fn lock_export_dir(dir: &Path) -> Result<crate::atomic::DirLock> {
    let lock = crate::atomic::lock_dir(dir)?;
    crate::atomic::clean_temps(dir);
    Ok(lock)
}

/// Export one entry. Returns the files written.
pub fn export_entry(a: &ArchiveInfo, e: &Entry, o: &ExportOptions) -> Result<ExportedItem> {
    // Callers may pass a suffixed id directly on a cloned index entry.
    let selected = e.id.split_once('#').map(|(_, member)| member_entry(e, member)).transpose()?;
    let e = selected.as_ref().unwrap_or(e);
    let requested_member = e.id.split_once('#').map(|(_, member)| member);
    let astem = game::index_stem(&a.id);
    let mut item = ExportedItem {
        id: e.id.clone(),
        archive: a.id.clone(),
        kind: e.kind.name(),
        rtype: e.rtype.clone(),
        name: e.name.clone(),
        status: "ok".into(),
        files: vec![],
        error: None,
        warnings: vec![],
    };
    let base_name = export_base_name(e);
    // Unnamed carved resources have no type; those with shaders are drawables
    // (reached through archetype links, `sixng link-archetypes`).
    let drawable_like = e.kind == Kind::RageObj && e.rtype.is_none() && Resource::load_sys(&a.path, e).map(|r| !crate::drawable::find_shaders(&r).is_empty()).unwrap_or(false);
    match (e.kind, if drawable_like { Some("dr") } else { e.rtype.as_deref() }) {
        (Kind::RageObj | Kind::Resource, Some("txd")) => {
            let dir = o.out.join("textures").join(&astem).join(&base_name);
            let marker = dir.join("dictionary.json");
            // An unreadable marker (cut short or zero-filled) counts as missing.
            if !o.force && crate::atomic::json_ok(&marker) {
                item.status = "skipped".into();
                return Ok(item);
            }
            let _lock = lock_export_dir(&dir)?;
            let r = Resource::load(&a.path, e)?;
            let texs = texture::find_textures(&r);
            let mut out_tex = Vec::new();
            for t in &texs {
                // One undecodable texture (e.g. R32_FLOAT) must not fail the dictionary.
                match export_texture(&r, t, &dir, o, &mut item) {
                    Ok(files) => out_tex.push(serde_json::json!({ "info": t, "files": files })),
                    Err(err) => {
                        item.warnings.push(format!("{}: {err}", t.name));
                        out_tex.push(serde_json::json!({ "info": t, "files": [], "error": err.to_string() }))
                    }
                }
            }
            let j = serde_json::json!({
                "source": { "archive": a.id, "id": e.id, "offset": e.off },
                "name": e.name, "textures": out_tex,
            });
            crate::atomic::write(&marker, serde_json::to_vec_pretty(&j)?)?;
            item.files.push(rel(&o.out, &marker));
        }
        (Kind::RageObj | Kind::Resource, Some(_)) => {
            let dir = o.out.join("models").join(&astem).join(&base_name);
            let marker = dir.join("model.json");
            if !o.force && model_cache_ok(&dir, &marker, &o.lod, o.obj, requested_member.is_some()) {
                item.status = "skipped".into();
                return Ok(item);
            }
            let _lock = lock_export_dir(&dir)?;
            fs::create_dir_all(dir.join("buffers"))?;
            crate::atomic::clean_temps(&dir.join("buffers"));
            crate::atomic::clean_temps(&dir.join("textures"));
            let r = Resource::load(&a.path, e)?;
            let mut info = crate::drawable::describe(&r);
            // each constant's type, from the shader archive's tables (the drawable does not store it)
            if let Ok(ix) = crate::shaderfx::ParamIndex::get(&game_root(a)) {
                for s in &mut info.shaders {
                    for c in &mut s.constants {
                        c.ty = ix.kind(&s.name_hash, &c.hash).map(|k| crate::shaderfx::member_type(k).to_string());
                    }
                }
            }
            let wheel_discs = if info.skeleton.iter().any(|b| b.name.starts_with("wheel_")) { crate::bounds::wheel_discs(&r) } else { Vec::new() };
            if let Some(name) = requested_member {
                crate::drawable::select_member(&r, &mut info, name)?;
            }
            let mut bufs = Vec::new();
            for (i, b) in info.buffers.iter().enumerate() {
                let end = (b.gfx_off + b.bytes).min(r.gfx.len() as u64) as usize;
                let p = dir.join("buffers").join(format!("{:02}_{:x}.bin", i, b.gfx_off));
                crate::atomic::write(&p, &r.gfx[b.gfx_off as usize..end])?;
                bufs.push(rel(&dir, &p));
                item.files.push(rel(&o.out, &p));
            }
            let mut tex_files = Vec::new();
            if !o.skip_embedded_textures && !info.embedded_textures.is_empty() {
                let tdir = dir.join("textures");
                fs::create_dir_all(&tdir)?;
                for t in &info.embedded_textures {
                    match export_texture(&r, t, &tdir, o, &mut item) {
                        Ok(f) => tex_files.push(f),
                        Err(err) => item.warnings.push(format!("{}: {err}", t.name)),
                    }
                }
            }
            crate::atomic::write(dir.join("sys.bin"), &r.sys)?;
            item.files.push(rel(&o.out, &dir.join("sys.bin")));
            let BuiltDrawable { lod_groups, part_groups, materials: mats, joints, mesh_meta, shader_tex, part_looks, head, garment_rigs } = build_drawable(a, e, &r, &info, &dir, requested_member.is_some(), o, &mut item);
            let available_lods: Vec<usize> = lod_exports(&lod_groups).into_iter().map(|(l, _)| l).collect();
            let (lods, lod_warns) = select_lod_exports(&lod_groups, &o.lod);
            item.warnings.extend(lod_warns);
            let write_parts = part_groups.iter().any(|g| !g.prims.is_empty())
                && match &o.lod {
                    LodSelection::Default | LodSelection::All => true,
                    LodSelection::Only(v) => v.contains(&0),
                };
            let selected_prims = || {
                lods.iter()
                    .flat_map(|(lod, _)| lod_groups[*lod].iter())
                    .chain(write_parts.then_some(part_groups.iter()).into_iter().flatten())
                    .flat_map(|g| &g.prims)
            };
            let ntris: usize = selected_prims().map(|p| p.indices.len() / 3).sum();
            let nverts: usize = selected_prims().map(|p| p.positions.len()).sum();
            let extras = serde_json::json!({
                "source_id": e.id, "type": e.rtype, "coordinate_system": COORDS,
                "surface_hint": e.name.as_deref().and_then(surface_hint),
            });
            let mut glb_file = None;
            let mut lod_files = Vec::new();
            let mut obj_file = None;
            let mut lod_objs = Vec::new();
            let mut parts_file = None;
            let mut parts_obj = None;
            let mut points_file = None;
            for old in fs::read_dir(&dir)?.flatten() {
                let n = old.file_name().to_string_lossy().to_string();
                let is_mesh_file = matches!(n.as_str(), "model.glb" | "model_parts.glb" | "model.obj" | "model.mtl" | "model_parts.obj" | "model_parts.mtl")
                    || (n.starts_with("model_lod") && (n.ends_with(".glb") || n.ends_with(".obj") || n.ends_with(".mtl")));
                if is_mesh_file {
                    let _ = fs::remove_file(old.path());
                }
            }
            let primary = lods.first().map_or(0, |l| l.0);
            // Convertibles: the roof-folding clip as a glTF animation.
            let (roof_anims, roof_info) = roof_animation(a, e.name.as_deref().unwrap_or(""), &joints);
            if ntris > 0 {
                let active_rig = rig_mode();
                for (lod, fname) in &lods {
                    let lod = *lod;
                    let groups = &lod_groups[lod];
                    let p = dir.join(&fname);
                    let mut ex = extras.clone();
                    ex["lod"] = serde_json::json!(lod);
                    let nm = format!("{}{}", e.name.as_deref().unwrap_or("model"), if lod == 0 { String::new() } else { format!("_lod{lod}") });
                    ex["roof_animation"] = roof_info.clone();
                    let opt = crate::gltf::GlbOptions { animations: &roof_anims, ..Default::default() };
                    let simplified = maybe_simplify_lod_rig(groups, &joints, active_rig);
                    let (use_groups, use_joints) = if let Some((g, j, rep)) = &simplified {
                        ex["rig"] = serde_json::json!({
                            "mode": active_rig.as_str(),
                            "original_joints": rep.original_joints,
                            "kept_joints": rep.kept_joints,
                        });
                        (g.as_slice(), j.as_slice())
                    } else {
                        (groups.as_slice(), joints.as_slice())
                    };
                    crate::atomic::write(&p, crate::gltf::mesh_glb_with(&nm, use_groups, &mats, use_joints, ex, &opt))?;
                    item.files.push(rel(&o.out, &p));
                    if glb_file.is_none() {
                        glb_file = Some(rel(&dir, &p));
                    }
                    lod_files.push(rel(&dir, &p));
                    if o.obj {
                        let (op, mp) = crate::obj::write_obj_mtl(&p.with_extension("obj"), &nm, use_groups, &mats)?;
                        item.files.push(rel(&o.out, &op));
                        item.files.push(rel(&o.out, &mp));
                        if obj_file.is_none() {
                            obj_file = Some(rel(&dir, &op));
                        }
                        lod_objs.push(rel(&dir, &op));
                    }
                }
                if write_parts {
                    let p = dir.join("model_parts.glb");
                    let mut ex = extras.clone();
                    ex["parts"] = serde_json::json!(true);
                    let pnm = format!("{}_parts", e.name.as_deref().unwrap_or("model"));
                    let simplified = maybe_simplify_lod_rig(&part_groups, &joints, active_rig);
                    let (use_groups, use_joints) = if let Some((g, j, rep)) = &simplified {
                        ex["rig"] = serde_json::json!({
                            "mode": active_rig.as_str(),
                            "original_joints": rep.original_joints,
                            "kept_joints": rep.kept_joints,
                        });
                        (g.as_slice(), j.as_slice())
                    } else {
                        (part_groups.as_slice(), joints.as_slice())
                    };
                    crate::atomic::write(&p, crate::gltf::mesh_glb(&pnm, use_groups, &mats, use_joints, ex))?;
                    item.files.push(rel(&o.out, &p));
                    parts_file = Some(rel(&dir, &p));
                    if o.obj {
                        let (op, mp) = crate::obj::write_obj_mtl(&dir.join("model_parts.obj"), &pnm, use_groups, &mats)?;
                        item.files.push(rel(&o.out, &op));
                        item.files.push(rel(&o.out, &mp));
                        parts_obj = Some(rel(&dir, &op));
                    }
                }
            }
            // Fallback: point cloud for mesh blobs without an index buffer.
            let paired: std::collections::HashSet<usize> = info.geometries.iter().map(|g| g.vertex_buffer).collect();
            let mut prims = Vec::new();
            for (i, b) in info.buffers.iter().enumerate() {
                if let (Some(h), false, true) = (&b.mesh_blob, paired.contains(&i), requested_member.is_none()) {
                    let end = (b.gfx_off + b.bytes).min(r.gfx.len() as u64) as usize;
                    let pos = crate::drawable::decode_positions(&r.gfx[(b.gfx_off as usize).min(end)..end], h);
                    prims.push(crate::gltf::PointPrim { name: format!("blob{:02}_{:x}", i, b.gfx_off), positions: pos });
                }
            }
            let _ = fs::remove_file(dir.join("points.glb")); // stale from older runs
            if prims.iter().any(|p| !p.positions.is_empty()) {
                let p = dir.join("points.glb");
                crate::atomic::write(&p, crate::gltf::points_glb(e.name.as_deref().unwrap_or("model"), &prims, extras))?;
                item.files.push(rel(&o.out, &p));
                points_file = Some(rel(&dir, &p));
            }
            let geometry_bbox = {
                let mut g = [[f32::MAX; 3], [f32::MIN; 3]];
                let mut any = false;
                let bbox_lod = if requested_member.is_some() || !o.lod.is_default() { primary as u64 } else { 0 };
                for mm in mesh_meta.iter().filter(|mm| mm["lod"].as_u64().unwrap_or(0) == bbox_lod) {
                    if let Ok(b) = serde_json::from_value::<[[f32; 3]; 2]>(mm["bbox"].clone()) {
                        any = true;
                        for k in 0..3 {
                            g[0][k] = g[0][k].min(b[0][k]);
                            g[1][k] = g[1][k].max(b[1][k]);
                        }
                    }
                }
                if any { serde_json::json!(g) } else { serde_json::Value::Null }
            };
            // physics (SIX-188): a fragment's physics LOD, a drawable's embedded bound
            let physics = match (e.rtype.as_deref(), requested_member) {
                (Some("ft"), None) => crate::fragphys::decode(&r).map(|p| crate::fragphys::fragment_json(&p, &info.skeleton.iter().map(|b| b.name.clone()).collect::<Vec<_>>())),
                (Some("dr"), None) => crate::fragphys::drawable_bound(&r).map(|b| serde_json::json!({"version": crate::fragphys::EXPORT_VERSION, "kind": "drawable", "bound": b,
                    "note": "Embedded collision of the drawable (composite bound at root+0xC8): child types, local boxes, volumes (m^3) and placements, RAGE Z-up. Drawables carry no physics archetype: mass and inertia are not stored with them (see archetype.tunable for a per-model mass override)."})),
                _ => None,
            };
            let archetype = if matches!(e.rtype.as_deref(), Some("ft" | "dr")) && requested_member.is_none() { e.name.as_deref().and_then(|n| crate::fragphys::archetype_json(a, n)) } else { None };
            let j = serde_json::json!({
                "source": { "archive": a.id, "id": e.id, "offset": e.off, "streams": e.streams },
                "name": e.name, "type": e.rtype,
                "geometry": "triangle meshes, one GLB per LOD (model.glb = lowest populated LOD, model_lodN.glb). Y-up, metres; one node per geometry grouped by model; fragments carry the skeleton as glTF joints and a rigid skin (JOINTS_0 = bone). Mesh blobs without an index buffer go to points.glb. Material names are shader index + unresolved name hash.",
                "glb": glb_file, "lod_glbs": lod_files, "parts_glb": parts_file,
                "parts_note": "model_parts.glb: models of embedded drawables (fragment children at root+0x10, nested sub-drawables), not LODs. LOD levels come from the main drawable's LOD group (+0x50 + 8*k). Placement of fragment-child parts is unverified.", "points_glb": points_file, "vertex_count": nverts, "triangle_count": ntris,
                "coordinate_system": COORDS,
                "surface_hint": e.name.as_deref().and_then(surface_hint),
                "surface_hint_source": "model name (collision/material surface types are not decoded yet)",
                "geometry_bbox": geometry_bbox,
                "geometry_bbox_note": "RAGE model space (Z-up) [min, max] over the primary meshes (LOD0, or the lowest populated LOD for a dictionary member), from the decoded vertices. Prefer it to drawable.bounds / bounds_raw: on some fragments and drawables the stored bbox is offset or rotated (route-sign prefabs, dn_20_scaffolding_02); the archetype definitions agree with the geometry.",
                "meshes": mesh_meta,
                "wheel_mounts": info.skeleton.iter().filter(|b| is_wheel_mount(&b.name) && b.pivot.is_some()).map(|b| {
                    // the wheel's collision disc: the largest one on this axle
                    // line (it can sit a few cm in or out of the bone's pivot)
                    let p = b.pivot.unwrap_or_default();
                    // (of two equally large, the nearer: the outer and inner wheel of a dual pair can be 12 cm apart)
                    let near: Vec<&crate::bounds::WheelDisc> = wheel_discs.iter().filter(|d| (d.centre[0] - p[0]).abs() < 0.15 && (d.centre[1] - p[1]).abs() < 0.03 && (d.centre[2] - p[2]).abs() < 0.03).collect();
                    let big = near.iter().map(|d| d.radius).fold(0.0f32, f32::max);
                    let d = near.iter().filter(|d| d.radius > big - 1e-3).min_by(|a, b| (a.centre[0] - p[0]).abs().total_cmp(&(b.centre[0] - p[0]).abs())).copied();
// the brake disc: the largest of the clearly smaller discs there
                    let brake = near.iter().filter(|x| x.radius < 0.75 * big).max_by(|a, b| a.radius.total_cmp(&b.radius));
                    serde_json::json!({"bone": b.name, "pivot": b.pivot, "radius": d.map(|d| d.radius), "half_width": d.map(|d| d.half_width), "centre": d.map(|d| d.centre),
                        "brake_radius": brake.map(|d| d.radius), "brake_centre": brake.map(|d| d.centre)})
                }).collect::<Vec<_>>(),
                "wheel_mounts_version": 3,
                "part_colours_version": crate::vehcolour::EXPORT_VERSION,
                "part_colours": shader_tex.iter().any(|st| st.vehicle_palette.is_some()).then(|| match shader_tex.iter().find_map(|st| st.vehicle_parts.as_ref()) {
                    Some(set) => {
                        let mut v = serde_json::json!({"status": "applied", "part_set": set, "shared_part": part_looks["shared"], "shared_part_note": "true for a library part's model (a truck bed or box, a light bar ...), which several vehicles fit: its part ids mean the same piece in every vehicle's part set, and it takes the colours of the vehicle and configuration it is on. This export uses the set of the first configuration found that names the part (the vehicle is the 8 hex digits after + in part_set).", "looks": part_looks["looks"], "part_patches": part_looks["part_patches"], "tyre_colour_note": "the tyre colour slot (f3bd038d: ten parts that give the tyre, part id 35, one of ten colours; fitted by some configurations of boxville, burrito, journey, rentalbus and stanier) is not applied: what the game does with it is not decoded, and applied to the whole tyre it would make it red or light grey. Tyres keep the rubber of the part set.", "part_patches_note": "what fitting one more of the vehicle's own parts changes (part name -> ids and their look entries, 8 hex digits each, encoded like looks): a body kit's part rebinds the part ids of its panels, mostly to the body paint (alpha 254). Computed on top of the default look.", "rows": part_looks["rows"], "wear": part_looks["wear"], "wear_note": "per look, the second layer of each part id's surface (256 x 8 hex digits: palette row as in rows, then roughness and metalness, 0 to 255). Every surface record names a second colour and material (rust brown under paint, grey under bare metal, mostly rough and not metallic). It is not applied to the GLB. Where and how much the game shows it is not decoded; the blue channel of the layer detail texture looks like an edge wear mask.", "palette": part_looks["rows"].is_array().then_some("vehicle_palette.png"), "rows_note": "per look, the palette row of each part id (256 x 4 hex digits: slice x 256 + row; ffff = the part has a colour of its own, the one in looks). palette is the material palette beside this file, 128 columns wide, its slices one below the other (256 rows each). The game reads a part's row at the column the green channel of the material's layer detail texture (lyr0diffusetex) gives per pixel; looks and COLOR_0 hold the row at that texture's mean green instead.", "configs": part_looks["configs"], "default": part_looks["default"], "paint_finish": part_looks["paint_finish"], "paint_finish_note": "the body paint's finish: metalness and roughness of the surfaces of the primary-paint parts (COLOR_0 alpha 254), averaged over their vertices of every LOD; null when the model has none", "looks_note": "looks: the part colours each distinct configuration result gives, 256 x RGBA per look as hex (encoded like GLB COLOR_0, indexed by part id = _COLOR0 alpha); configs: a configuration's parts_key (vehicles.json) -> look; default: the look baked into the GLB", "note": "each vertex of the two-layer vehicle materials takes the colour of its part id (GLB COLOR_0; see the materials' classification.parts_note)"});
                        v["coat"] = part_looks["coat"].clone();
                        v["wear_records"] = part_looks["wear_records"].clone();
                        v["wear_records_note"] = serde_json::Value::from("the game's wear records the parts reach (vehicle material library, as stored; links as 8 hex digits). Each part id's surface names a wear ladder and a detail set: ladder_by_look and detail_by_look give per look the index into ladders and details of each part id (256 x 2 hex digits, ff = none). A ladder lists six surfaces (materialPresets) and six wear presets (wearPresets, see presets: dustIntensity, rust, primer and control intensities). A preset names an age record (ageWearHash: in ages, or in age_ranges with minWear / maxWear), an edge record (7f1fe0a2, in edges) and two colour range records (879774bd, 02a27216, in colour_ranges). details: detailIndex0 / 1 are probably slices of the detail texture arrays (0cd27763, 7c0055b9), which no material binds. global: the library's shared dirt settings. levels_by_config (configuration key, as in configs) gives each part id's wear level and primer sets under that configuration (256 x 4 hex digits: level 0 to 5, then a bit mask; ffff = none); the level is the entry of its ladder's materialPresets and wearPresets. levels_default is the levels most configurations give. The configuration parts that set the levels sit in slots named wear, wear_interior, wear_engine, wear_wheels and six more. A dirt level and what the shader does with these values are not decoded; nothing here is applied to the GLB.");
                        v["primer"] = part_looks["primer"].clone();
                        v["wear_tint"] = part_looks["wear_tint"].clone();
                        v["wear_tint_note"] = serde_json::Value::from("per look, the colour of each part id's second layer (256 x 6 hex digits, sRGB red, green, blue): the colour of the colour record its surface names for the layer (5cffe5e0). The game packs it as that layer's tint (rva 0x37766a0, surface record +16, in linear); its paint shader shows the tint where the layer's palette weight is low and the palette row (wear) where it is high.");
                        v["primer_note"] = serde_json::Value::from("per look, the palette rows of each part id's primer (the game's second wear layer) for primer sets 0, 1 and 2 (256 x 12 hex digits: three rows as in rows, ffff = none). They are the part's colour record's primer entries of its surface's primerType; a set the record leaves empty takes set 0. A part's set is the first of a per-vehicle random order of 0, 1, 2 that its primerSets mask (levels_by_config) allows. The shader reads the row at the column the primer's summed mask gives through the wear preset's primerGradientStart / primerGradientEnd window. Not applied to the GLB.");
                        v["surfaces"] = part_looks["surfaces"].clone();
                        v["surfaces_note"] = serde_json::Value::from("per look, the first layer of each part id's surface (256 x 8 hex digits: metalness low, metalness high, roughness low, roughness high, 0 to 255). The paint shader blends low to high by the red (metalness) and green (roughness) channel of a material's lyr0materialatex (slot 2bb2ede8, sampled with the first UV set) at each pixel. The alpha of a look entry holds the same pair blended once, by the mean of that texture over the model's materials; a material whose map is not in the install has only that. A part patch has the same for its ids (surfaces).");
                        v
                    }
                    None => serde_json::json!({"status": "no part set found for this model: the two-layer materials keep their stand-in colours"}),
                }),
                "roof_animation": roof_info,
                "wheel_discs": wheel_discs,
                "wheel_discs_note": "Disc bounds of the fragment's physics (type 8 children of its composite bound): centre, radius and half width in metres. The largest disc on a wheel bone's axle line is the wheel (its centre, radius and half_width are repeated in wheel_mounts); a thinner one is the brake disc.",
                "wheel_mounts_note": "Wheel centres (model space, RAGE Z-up). Rims and tyres are shared models (rim_<class>_NNN, tyre_<class>_NNN) authored for the left-front at unit scale (rim radius 0.5); mirror X for right-hand wheels and scale by the vehicle's wheel size (not decoded yet).",
                "drawable": info, "buffer_files": bufs, "texture_files": tex_files,
                "materials": info.shaders.iter().zip(shader_tex.iter()).enumerate().map(|(si, (s, st))| {
                    let c = classify_shader(s, st);
                    let mr_uri = st.metallic_roughness.clone().or_else(|| {
                        mats.get(si)
                            .and_then(|gm| gm.gltf["pbrMetallicRoughness"]["metallicRoughnessTexture"]["uri"].as_str())
                            .map(str::to_string)
                    });
                    let mut m = serde_json::json!({
                        "shader": s.index, "shader_name_hash": s.name_hash, "shader_name": crate::names::shader(&s.name_hash), "classification": c,
                        "base_color": if is_paint(s, st) { None } else { st.base.clone() }, "normal": st.normal, "metallic_roughness": mr_uri, "normal_green": "directx (+Y down); invert G for glTF/OpenGL",
                        "textures": st.entries,
                    });
                    let (values, unread) = parameter_values(s);
                    m["parameters"] = values.into();
                    m["parameters_not_read"] = unread.into();
                    m["emissive_source"] = emissive_source_json(s, st, &c);
                    m["emissive_strength"] = emissive_strength_json(s, st, &c);
                    if let Some(ea) = emissive_animated_json(s, st) {
                        m["emissive_animated"] = ea;
                    }
                    if let Some(ip) = interior_parallax_json(st) {
                        m["interior_parallax"] = ip;
                    }
                    if let Some(px) = parallax_json(s, st) {
                        m["parallax"] = px;
                    }
                    if let Some(fc) = foliage_cutout_json(s) {
                        m["foliage_cutout"] = fc;
                    }
                    if let Some(fs) = fur_shell_json(s) {
                        m["fur_shell"] = fs;
                    }
                    if let Some(ws) = water_surface_json(s) {
                        m["water_surface"] = ws;
                    }
                    if let Some(bg) = breakable_glass_json(s) {
                        m["breakable_glass"] = bg;
                    }
                    m["tint_weight"] = tint_weight_json(s, st);
                    if let Some(fb) = &st.fallback {
                        m["texture_fallback"] = fb.clone();
                    }
                    if let Some(d) = &st.decorations {
                        m["decorations"] = d.clone();
                    }
                    if let Some(t) = &st.ped_tint {
                        m["ped_tint"] = t.clone();
                    }
                    if let Some(t) = &st.animal_tint {
                        m["animal_tint"] = t.clone();
                    }
                    if st.base_uv != 0 {
                        m["base_uv"] = st.base_uv.into();
                    }
                    if let Some(mut l) = crate::material::multilayer(s, &st.entries, || material_uv_fit(&lod_groups, si)) {
                        crate::material::four_layer_vertex_weights(&mut l, material_colours1(&lod_groups, si));
                        m["multilayer"] = l;
                    }
                    if let Some(x) = crate::material::stitches(&s.name_hash, material_uv2(&lod_groups, si)) {
                        m["stitches"] = x;
                    }
                    if m["classification"]["class"] == "car_paint" {
                        m["paint"] = crate::material::paint_block();
                        if let Some(c) = o.paint {
                            m["paint"]["colour"] = serde_json::json!(c);
                            m["paint"]["colour_source"] = serde_json::json!("--paint (linear RGB, also the glTF baseColorFactor)");
                        }
                    }
                    m
                }).collect::<Vec<_>>(),
                "materials_note": "parameters: every constant value of the material, keyed by the parameter's name (its 8-digit hash where the name is not known; a repeated name gets the hash appended), with the type from the shader archive (a scalar as a number, a vector as its 2 to 4 components, int and bool as such); drawable.shaders[].constants has the same values with buffer and byte offset. parameters_not_read: parameters whose values lie outside the material's constant block. emissive_source: what lights an emissive material in the GLB (emissive_map, colour_map, or none when the shader's emissivetex did not decode), null for materials that do not light. emissive_strength: how bright a lit material is in the GLB, from its emissivemultiplier constant (multiplier, as read). strength = multiplier / 100 (the values read like nits; 1.0 = 100 nits), at most 100; up to 1 it is the GLB emissiveFactor, above 1 the factor is 1 and KHR_materials_emissive_strength holds the strength. tint: the light's colour (linear RGB, constant 7ab0fd74, emissivecolormultiplier; neon tubes have their colour here over a white emissive map), multiplied into the GLB emissiveFactor; null when the material has none. source: multiplier, capped (over 100), default (no multiplier: strength 1) or runtime (multiplier 0: a light the game switches on while it runs, kept lit at strength 1). Null for materials that do not light. Textures come from the data/ttdb/*.ttpf stores by 64-bit hash and are written once to <out>/textures/ttpf/<hash>.png. Roles are guessed from the shader parameter hash and the format (sRGB = colour, BC5 / known normal slots = normal map). classification.class is one of opaque/alpha/cutout/decal/glass/window/emissive/water/terrain_multilayer/car_paint, from the shader record flags and known shader families. shader_name and param_name are joaat names from <work>/names/names.json (`sixng names`), null when unknown. slot_role names the PBR map a known parameter slot holds. tint_weight: for a material with a tint palette, how much of the palette colour the game applies per pixel (mask texture, strength, formula; see the record), null without a palette; COLOR_0 in the GLB holds the full palette colour.",
            });
            let mut j = j;
            if physics.is_some() || archetype.is_some() {
                j["physics"] = serde_json::json!(physics);
                j["archetype"] = serde_json::json!(archetype);
            }
            let sliding: Vec<String> = info.skeleton.iter().filter(|b| crate::drawable::slides(b)).map(|b| b.name.clone()).collect::<Vec<_>>();
            if !sliding.is_empty() {
                j["sliding_doors"] = serde_json::json!(sliding);
                j["sliding_doors_note"] = "Door bones that slide instead of turning: their bone flags allow a limited translation (0x80) and no limited rotation (0x08 clear), where a hinged door has 0x7f. The track is the bone's own Y axis (the bone is turned about the vertical so that the door moves out as it moves back). How far a door slides is not stored in the model.".into();
            }
            if !garment_rigs.is_empty() {
                j["garment_rigs"] = serde_json::json!(garment_rigs);
            }
            if let Some((_, rec)) = head.as_ref().filter(|h| !h.1["preset"].is_null()) {
                j["part_skin"] = rec.clone();
                j["part_skin_note"] = "Animal parts: the colour texture comes from the part's material preset (packs.rpf meta, struct f795e8ba) when the drawable's own one is in no store or is a linear tint mask. Ready-painted sRGB presets are linked directly; tint-mask presets are baked through their animal_tint_* palette using the ped_standard_animal formula (col = palette(G, r0), lerp toward palette(G, r1) by R, lerp toward palette(G, r2) by B at direct u = G). preset: name hash of the preset used; slot_presets: how many presets (variations) the part has; replaced: the texture the drawable binds.".into();
            } else if e.name.as_deref().is_some_and(|n| crate::partskin::animal_root(n).is_some()) {
                // null: an animal part that needed no preset (dates the export)
                j["part_skin"] = serde_json::Value::Null;
            }
            if let Some((_, rec)) = head.as_ref().filter(|h| h.1["preset"].is_null()) {
                j["head_skin"] = rec.clone();
                j["head_skin_note"] = "Heads bind no textures; the face comes from the material preset whose drawable tag lists this head (source \"linked\"), else from the faces of linked heads with the same sex, body type and ethnicity code (\"auto\"). index / count: the variant chosen with --head-skin. extra_textures: the keyed textures of the face's preset, its own before those of its template (the male or female base head); they are added to the material's textures under their key as param_hash. The key names are not recovered and no shader slot is known for them, so the GLB material does not use them.".into();
            }
            if !o.lod.is_default() {
                j["requested_lods"] = o.lod.requested_json();
                j["available_lods"] = serde_json::json!(available_lods);
            }
            if o.obj {
                j["obj"] = serde_json::json!(obj_file);
                j["lod_objs"] = serde_json::json!(lod_objs);
                if parts_obj.is_some() {
                    j["parts_obj"] = serde_json::json!(parts_obj);
                }
            }
            crate::atomic::write(&marker, serde_json::to_vec_pretty(&j)?)?;
            item.files.push(rel(&o.out, &marker));
            let mats = dir.join("materials.json");
            crate::atomic::write(&mats, serde_json::to_vec_pretty(&readable_materials(&base_name, &info.shaders, &j["materials"]))?)?;
            item.files.push(rel(&o.out, &mats));
        }
        _ => {
            let dir = o.out.join("raw").join(&astem);
            let p = dir.join(format!("{}.{}", base_name, e.ext));
            if p.exists() && !o.force {
                item.status = "skipped".into();
                return Ok(item);
            }
            fs::create_dir_all(&dir)?;
            let data = scan::read_entry(&a.path, e)?;
            crate::atomic::write(&p, &data)?;
            item.files.push(rel(&o.out, &p));
        }
    }
    if o.raw && matches!(e.kind, Kind::RageObj | Kind::Resource) {
        let dir = o.out.join("raw").join(&astem);
        fs::create_dir_all(&dir)?;
        let p = dir.join(format!("{base_name}.{}", e.ext));
        if !p.exists() || o.force {
            crate::atomic::write(&p, scan::read_entry(&a.path, e)?)?;
        }
        item.files.push(rel(&o.out, &p));
    }
    Ok(item)
}

/// A drawable's meshes, materials and skin, ready for `gltf::mesh_glb`.
/// Measured UV mapping of one material over the first populated LOD.
/// The second colour stream of every vertex of a material, in the first
/// populated LOD.
fn material_colours1(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize) -> impl Iterator<Item = [u8; 4]> + '_ {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    lod.into_iter().flatten().flat_map(|n| &n.prims).filter(move |p| p.material == Some(shader)).filter_map(|p| p.colors1.as_ref()).flatten().copied()
}

/// The third UV set of every vertex of a material, in the first populated
/// LOD.
fn material_uv2(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize) -> impl Iterator<Item = [f32; 2]> + '_ {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    lod.into_iter().flatten().flat_map(|n| &n.prims).filter(move |p| p.material == Some(shader)).filter_map(|p| p.uvs.get(2)).flatten().copied()
}

fn material_uv_fit(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize) -> serde_json::Value {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    crate::material::uv_fit(lod.into_iter().flatten().flat_map(|n| &n.prims).filter(|p| p.material == Some(shader)))
}

pub(crate) struct BuiltDrawable {
    /// Node groups per LOD (index = LOD level).
    pub lod_groups: Vec<Vec<crate::gltf::NodeGroup>>,
    /// Models of embedded drawables (fragment children, sub-drawables).
    pub part_groups: Vec<crate::gltf::NodeGroup>,
    pub materials: Vec<crate::gltf::Material>,
    pub joints: Vec<crate::gltf::Joint>,
    /// model.json `meshes` records.
    pub mesh_meta: Vec<serde_json::Value>,
    shader_tex: Vec<ShaderTextures>,
    /// Vehicles: the part colours of each configuration (`vehcolour::Tables::looks_json`).
    pub(crate) part_looks: serde_json::Value,
    /// Head skin shaders and the model.json record, for heads.
    head: Option<(Vec<crate::drawable::Shader>, serde_json::Value)>,
    /// Garment/accessory shaping rigs applied to this drawable's helper bones.
    pub garment_rigs: Vec<String>,
}

impl BuiltDrawable {
    /// Re-bake vertex tint `COLOR_0` for a placed entity's `tint_row` (> 0).
    /// Returns `None` if no material on this drawable uses a multi-row tint palette.
    pub(crate) fn re_tint_groups(&self, groups: &[crate::gltf::NodeGroup], tint_row: u32) -> Option<Vec<crate::gltf::NodeGroup>> {
        if tint_row == 0 {
            return None;
        }
        let has_palette = groups.iter().flat_map(|g| &g.prims).any(|p| {
            p.material
                .and_then(|s| self.shader_tex.get(s))
                .filter(|st| st.vehicle_palette.is_none() && st.ped_tint.is_none() && st.weapon_preset.is_none())
                .and_then(|st| st.tint_palette.as_ref())
                .is_some_and(|pal| texture::tint_layout(pal.len() as u32).1 > 1)
                && p.colors.is_some()
        });
        if !has_palette {
            return None;
        }
        let mut out = groups.to_vec();
        for g in &mut out {
            for p in &mut g.prims {
                if let (Some(pal), Some(c)) = (
                    p.material
                        .and_then(|s| self.shader_tex.get(s))
                        .filter(|st| st.vehicle_palette.is_none() && st.ped_tint.is_none() && st.weapon_preset.is_none())
                        .and_then(|st| st.tint_palette.as_ref()),
                    &p.colors,
                ) {
                    p.tint = Some(tint_colours_row(pal, c, tint_row));
                }
            }
        }
        Some(out)
    }
}

/// Decode a drawable's geometry, skin and materials. Texture URIs are
/// relative to `dir` (a folder under `o.out`); textures are written under
/// `o.out`. `member`: `info` is one drawable-dictionary member
/// (`drawable::select_member`), so geometries outside its models are left out.
pub(crate) fn build_drawable(a: &ArchiveInfo, e: &Entry, r: &Resource, info: &crate::drawable::DrawableInfo, dir: &Path, member: bool, o: &ExportOptions, item: &mut ExportedItem) -> BuiltDrawable {
    let (head, animal_tints) = match head_skin_shaders(a, e, &info.shaders, o, item) {
        Some(h) => (Some(h), Vec::new()),
        None => match part_skin_shaders(a, e, &info.shaders, o, item) {
            Some((sh, rec, tints)) => (Some((sh, rec)), tints),
            None => (None, Vec::new()),
        },
    };
    let cloth_fallback = ClothSkinFallback::from_head(head.as_ref());
    let mut shader_tex = link_textures(a, head.as_ref().map_or(&info.shaders[..], |h| &h.0[..]), r, &info.embedded_textures, dir, o, e.name.as_deref(), &animal_tints, cloth_fallback);
    // Weapons: the `weapon` shader binds no colour map; a part's colours are
    // those of its layered-material preset, one per sub-material, and a
    // vertex names its sub-material in the green byte of the raw colour
    // stream (4 x id + 2).
    if info.shaders.iter().any(|s| s.name_hash == WEAPON_SHADER) {
        let wp = e.name.as_deref().and_then(|n| weapon_preset(a, n));
        for (s, st) in info.shaders.iter().zip(shader_tex.iter_mut()).filter(|(s, _)| s.name_hash == WEAPON_SHADER) {
            let _ = s;
            st.weapon_preset = Some(match &wp {
                Some((p, subs, surf)) => serde_json::json!({"preset": p, "sub_material_colours": subs, "sub_material_surface": surf,
                    "applied": "COLOR_0 = the preset's base colour of each vertex's sub-material (green byte of the raw colour stream / 4), linear; the base colour factor is white. COLOR_0 alpha = the sub-material's metalness and roughness (`sub_material_surface`: [metalness, roughness], inferred from two unnamed library parameters) as a code: round(metalness x 3) x 50 + round(roughness x 49). The material's own metallic and roughness factors stay one stand-in. The tile texture, the gradient and the tint-mask, dirt and wear layers are not applied."}),
                None => serde_json::json!({"preset": null}),
            });
        }
    }
    // Vehicles (models whose shaders bind the material palette): the part
    // set that colours each part id.
    let part_tables = shader_tex.iter().any(|st| st.vehicle_palette.is_some()).then(crate::names::work_dir).flatten().and_then(|w| crate::vehcolour::tables(&game_root(a), &w).ok());
    let part_set: Option<(String, Vec<crate::vehcolour::Part>)> = part_tables.as_ref().zip(e.name.as_deref()).and_then(|(t, n)| t.for_model(n)).map(|(k, v)| (k.to_string(), v.to_vec()));
    // The position along a palette row is the green channel of the layer
    // detail texture; one value per model: the mean green of the detail
    // textures its materials bind (0.5 when none decoded).
    let ramp_u = {
        let g: Vec<f64> = shader_tex
            .iter()
            .filter(|st| st.vehicle_palette.is_some())
            .flat_map(|st| st.entries.iter())
            .filter(|e| e["param_hash"] == LAYER_DETAIL[0] && e["status"].as_str().is_some_and(|x| x.starts_with("ok")) && e["width"].as_u64().is_some_and(|w| w >= 32))
            .filter_map(|e| e["mean_rgba"][1].as_f64())
            .collect();
        if g.is_empty() { 0.5 } else { (g.iter().sum::<f64>() / g.len() as f64 / 255.0) as f32 }
    };
    // Metalness and roughness sit between a surface's low and high by the
    // red and green of the layer's material map (`lyr0materialatex`): its
    // mean over the model's materials (0.5 when none decoded).
    let mat_blend: [f32; 2] = {
        let e: Vec<&serde_json::Value> = shader_tex
            .iter()
            .filter(|st| st.vehicle_palette.is_some())
            .flat_map(|st| st.entries.iter())
            .filter(|e| e["param_hash"] == LAYER_MATERIAL_A && e["status"].as_str().is_some_and(|x| x.starts_with("ok")) && e["width"].as_u64().is_some_and(|w| w >= 32))
            .collect();
        std::array::from_fn(|k| {
            let v: Vec<f64> = e.iter().filter_map(|e| e["mean_rgba"][k].as_f64()).collect();
            if v.is_empty() { 0.5 } else { (v.iter().sum::<f64>() / v.len() as f64 / 255.0) as f32 }
        })
    };
    let mut part_looks = match (&part_tables, e.name.as_deref(), shader_tex.iter().find_map(|st| st.vehicle_palette.as_ref())) {
        (Some(t), Some(n), Some(pal)) => t.looks_json(n, pal, ramp_u, mat_blend),
        _ => serde_json::Value::Null,
    };
    // a library part's model (a truck bed or box, a light bar): its part
    // set is that of one vehicle it can be fitted to
    // The material palette, every slice one below the other (128 wide, 256
    // rows a slice): a part without a colour of its own reads its row of
    // the slice its colour record names, at the column the layer detail
    // texture's green gives per pixel.
    if let Some(pal) = shader_tex.iter().find_map(|st| st.vehicle_palette.as_ref()).filter(|p| !p.is_empty() && p.len() % (128 * 256) == 0) {
        let bytes: Vec<u8> = pal.iter().flatten().copied().collect();
        let _ = image::save_buffer(dir.join("vehicle_palette.png"), &bytes, 128, (pal.len() / 128) as u32, image::ColorType::Rgba8);
    }
    if part_looks.is_null() && part_tables.as_ref().zip(e.name.as_deref()).is_some_and(|(t, n)| t.is_shared(n)) {
        part_looks = serde_json::json!({"shared": true});
    }
    // vertices per part id, for the body paint's finish
    let part_id_counts = std::cell::RefCell::new([0u64; 256]);
    let slice = |i: usize| {
        let b = &info.buffers[i];
        let end = (b.gfx_off + b.bytes).min(r.gfx.len() as u64) as usize;
        &r.gfx[(b.gfx_off as usize).min(end)..end]
    };
    let skin = ped_skin(a, e, r, info, o, item);
    // Ped heads: the face network's expression shape keys (`facegraph`),
    // named from the head's paired ComputeScheme + Formula solver when present.
    let face_nets = match e.name.as_deref() {
        Some(n) if n.to_ascii_lowercase().contains("head") => crate::facegraph::nets_for_head(a, n),
        _ => Vec::new(),
    };
    let face_names: Option<Vec<String>> = if !face_nets.is_empty() {
        e.name.as_deref().and_then(|n| {
            crate::facegraph::solver_for_head(a, n, false)
                .or_else(|| crate::facegraph::solver_for_head(a, n, true))
                .map(|s| s.morph_names())
        })
    } else {
        None
    };
    // Other ped parts: shape keys from the character's pose network, named
    // after the ped model (`facegraph::surface_map`); only parts whose
    // stream 8 is a surface map use it.
    let pose_nets = std::cell::OnceCell::new();
    let pose_nets_of = || pose_nets.get_or_init(|| e.name.as_deref().map(|n| crate::facegraph::nets_for_part(a, n)).unwrap_or_default());
    // Triangle meshes: one primitive per geometry, grouped by model.
    let mut mesh_meta = Vec::new();
    let prims_of = |gi: usize, material: Option<usize>, mesh_meta: &mut Vec<serde_json::Value>| -> Option<crate::gltf::TriPrim> {
        let g = &info.geometries[gi];
        let h = info.buffers[g.vertex_buffer].mesh_blob.as_ref()?;
        let mut m = crate::drawable::decode_mesh(slice(g.vertex_buffer), h, slice(g.index_buffer));
        let stream8 = || h.sections.iter().find(|s| s.0 == 8 && s.2 == 0x8c).map(|s| slice(g.vertex_buffer).get(s.1 as usize..).unwrap_or(&[]));
        let morphs = if !face_nets.is_empty() {
            stream8()
                .and_then(|b| crate::facegraph::vertex_map(b, m.positions.len()))
                .map(|map| crate::facegraph::morph_targets_named(&face_nets, &map, face_names.as_deref()))
                .unwrap_or_default()
        } else if let Some(map) = (skin.geometry_map.contains_key(&gi) || m.joints.is_some()).then(stream8).flatten().and_then(|b| crate::facegraph::surface_map(b, m.positions.len())) {
            crate::facegraph::pose_targets(pose_nets_of(), &map)
        } else if let Some(head_name) = e.name.as_deref().filter(|n| n.to_ascii_lowercase().contains("head")) {
            crate::facegraph::base_head_morph_targets(a, head_name, &m)
        } else {
            Vec::new()
        };
        // Ped clothing: joint index -> bone palette -> joint list.
        if let Some(map) = skin.geometry_map.get(&gi) {
            let remap = |js: &mut Vec<[u16; 4]>| js.iter_mut().flatten().for_each(|j| *j = map.get(*j as usize).copied().unwrap_or(u16::MAX));
            m.joints.as_mut().map(remap);
            m.joints1.as_mut().map(remap);
            // rigid part (one-bone palette): every vertex on that bone
            if m.joints.is_none() && map.len() == 1 && map[0] != u16::MAX {
                m.joints = Some(vec![[map[0], 0, 0, 0]; m.positions.len()]);
                m.weights = Some(vec![[255, 0, 0, 0]; m.positions.len()]);
            }
        }
        // Bone indices with non-zero weight in either influence set.
        let skin_used: Option<Vec<u16>> = m.joints.as_ref().map(|js| {
            let w0 = m.weights.as_ref().unwrap();
            let mut u: Vec<u16> = Vec::new();
            for (i, j) in js.iter().enumerate() {
                u.extend((0..4).filter(|&k| w0[i][k] > 0).map(|k| j[k]));
                if let (Some(j1), Some(w1)) = (&m.joints1, &m.weights1) {
                    u.extend((0..4).filter(|&k| w1[i][k] > 0).map(|k| j1[i][k]));
                }
            }
            u.sort();
            u.dedup();
            u
        });
        let name = format!("geom{:02}_{:x}", gi, info.buffers[g.vertex_buffer].gfx_off);
        let mut bb = [[f32::MAX; 3], [f32::MIN; 3]];
        for p in &m.positions {
            for k in 0..3 {
                bb[0][k] = bb[0][k].min(p[k]);
                bb[1][k] = bb[1][k].max(p[k]);
            }
        }
        mesh_meta.push(serde_json::json!({
            "name": name, "geometry": gi, "vertex_count": m.positions.len(), "triangle_count": m.indices.len() / 3,
            "bbox": if m.positions.is_empty() { serde_json::Value::Null } else { serde_json::json!(bb) },
            "exceeds_kn5_16bit_limit": m.positions.len() > 65535,
            "material": material.and_then(|s| info.shaders.get(s)).map(|s| format!("shader{:02}_{}", s.index, s.name_hash)),
            "shader_index": material,
            "uv_sets": m.uvs.len(), "uv_slots": m.uvs.iter().map(|u| u.0).collect::<Vec<_>>(),
            "normals": m.normals.is_some(), "vertex_colors_raw": m.colors.is_some(),
            "triangles_flipped_to_match_normals": m.flipped, "triangles_dropped": m.dropped, "normals_rebuilt_from_faces": m.rebuilt_normals,
            "position_axis_order": m.axis_order, "skinned": m.joints.is_some(), "joint_format": m.joint_format.map(|f| format!("{f:02x}")),
            "skin_influences": m.joints.as_ref().map(|j| j.iter().zip(m.weights.as_ref().unwrap()).enumerate().map(|(i, (a, w))| w.iter().filter(|&&x| x > 0).count().max(1).min(a.len()) + m.weights1.as_ref().map_or(0, |w1| w1[i].iter().filter(|&&x| x > 0).count())).max().unwrap_or(1)),
            "bones": skin_used.as_ref().map(|u| u.iter().filter_map(|&i| skin.joints.get(i as usize).map(|x| x.name.clone())).collect::<Vec<_>>()),
            // Joint indices with no bone (out of range, or a palette
            // bone that is in neither skeleton); their weight is moved
            // to the largest kept influence in the GLB.
            "unresolved_joints": skin_used.as_ref().map(|u| u.iter().filter(|&&i| i as usize >= skin.joints.len()).count()),
            // ped heads: expression shape keys of the face network; other
            // ped parts: pose correctives of the character's network
            "face_morphs": morphs.iter().filter(|m| !m.0.starts_with("pose_")).count(),
            "pose_morphs": morphs.iter().filter(|m| m.0.starts_with("pose_")).count(),
        }));
        // The placement tint of props (a palette embedded in the model,
        // picked by the vertex colours). Not on the vehicle shaders: their
        // vertex colours carry part ids, and a vehicle part without a part
        // set (the shared truck beds) came out in rainbow bands.
        let mut tint = match (material.and_then(|s| shader_tex.get(s)).filter(|st| st.vehicle_palette.is_none()).and_then(|st| st.tint_palette.as_ref()), &m.colors) {
            (Some(p), Some(c)) => Some(tint_colours(p, c)),
            _ => None,
        };
        // Ped clothing with parts numbered per vertex: each vertex takes
        // its part's garment preset colour (`bake_ped_tint`).
        if let (Some(t), Some(c)) = (material.and_then(|s| shader_tex.get(s)).and_then(|st| st.ped_tint.as_ref()).filter(|t| t["per_vertex"] == true), &m.colors) {
            let subs: Vec<Option<[u8; 3]>> = serde_json::from_value(t["preset_colours"].clone()).unwrap_or_default();
            if let Some(first) = subs.iter().flatten().next().copied() {
                let lin = |v: u8| ((v as f32 / 255.0).powf(2.2) * 255.0).round() as u8;
                tint = Some(c.iter().map(|c| {
                    let k = subs.get(((c[1] >> 2) & 7) as usize).copied().flatten().or(subs[0]).unwrap_or(first);
                    [lin(k[0]), lin(k[1]), lin(k[2]), 255]
                }).collect());
            }
        }
        // Weapon parts: each vertex takes its sub-material's preset colour.
        if let (Some(w), Some(c)) = (material.and_then(|s| shader_tex.get(s)).and_then(|st| st.weapon_preset.as_ref()).filter(|w| w["preset"].is_string()), &m.colors) {
            let subs: Vec<Option<[u8; 3]>> = serde_json::from_value(w["sub_material_colours"].clone()).unwrap_or_default();
            if let Some(first) = subs.iter().flatten().next().copied() {
                let lin = |v: u8| {
                    let x = v as f32 / 255.0;
                    ((if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }) * 255.0 + 0.5) as u8
                };
                let surf: Vec<[f32; 2]> = serde_json::from_value(w["sub_material_surface"].clone()).unwrap_or_default();
                tint = Some(c.iter().map(|c| {
                    let s = ((c[1] >> 2) & 7) as usize;
                    let k = subs.get(s).copied().flatten().unwrap_or(first);
                    [lin(k[0]), lin(k[1]), lin(k[2]), surf.get(s).map_or(255, |&x| surface_code(x))]
                }).collect());
            }
        }
        if let Some(mm) = mesh_meta.last_mut() {
            mm["tint_applied"] = tint.is_some().into();
        }
        // Vehicles: the colour of each part id from the vehicle's part set.
        if let (Some((_, parts)), Some(pal), Some(c)) = (&part_set, material.and_then(|s| shader_tex.get(s)).and_then(|st| st.vehicle_palette.as_ref()), &m.colors) {
            tint = Some(crate::vehcolour::vertex_colours(parts, pal, ramp_u, mat_blend, c.iter().map(|c| c[3])));
            for c in c {
                part_id_counts.borrow_mut()[c[3] as usize] += 1;
            }
            if let Some(mm) = mesh_meta.last_mut() {
                mm["part_colours_applied"] = true.into();
            }
        }
        Some(crate::gltf::TriPrim {
            name, positions: m.positions, normals: m.normals, tangents: m.tangents, uvs: m.uvs.into_iter().map(|u| u.1).collect(),
            colors: m.colors, colors1: m.colors1, regions: m.regions, tint, indices: m.indices, material, joints: m.joints, weights: m.weights, joints1: m.joints1, weights1: m.weights1, morphs,
        })
    };
    let nlod = info.models.iter().filter(|m| !m.part).map(|m| m.lod + 1).max().unwrap_or(1);
    let mut lod_groups: Vec<Vec<crate::gltf::NodeGroup>> = (0..nlod).map(|_| Vec::new()).collect();
    // models of embedded drawables (fragment children, sub-drawables)
    let mut part_groups: Vec<crate::gltf::NodeGroup> = Vec::new();
    let mut used = vec![false; info.geometries.len()];
    for (mi, md) in info.models.iter().enumerate() {
        let mut prims = Vec::new();
        for (k, &gi) in md.geometries.iter().enumerate() {
            used[gi] = true;
            let sh = md.shader_indices.get(k).map(|&s| s as usize).filter(|&s| s < info.shaders.len());
            let before = mesh_meta.len();
            prims.extend(prims_of(gi, sh, &mut mesh_meta));
            for mm in mesh_meta[before..].iter_mut() {
                mm["lod"] = if md.part { serde_json::Value::Null } else { serde_json::json!(md.lod) };
                mm["model"] = serde_json::json!(mi);
                if md.part {
                    mm["part"] = serde_json::json!(true);
                }
            }
        }
        if md.part {
            part_groups.push(crate::gltf::NodeGroup { name: format!("model{mi}"), prims });
        } else {
            lod_groups[md.lod].push(crate::gltf::NodeGroup { name: format!("model{mi}"), prims });
        }
    }
    let rest: Vec<usize> = (0..info.geometries.len()).filter(|&i| !used[i]).collect();
    if !member && !rest.is_empty() {
        let prims = rest.into_iter().filter_map(|gi| prims_of(gi, None, &mut mesh_meta)).collect();
        lod_groups[0].push(crate::gltf::NodeGroup { name: "unassigned".into(), prims });
    }
    // Vehicles: shaders whose meshes hang mostly on interior, lamp or
    // mechanical bones are not body paint (see `classify_shader`).
    let mut shader_tex = shader_tex;
    // MUV wearables (non-preset jewellery/accessories or sRGB-painted
    // garments like novelty mascot masks) that carry an authored
    // Asset.Material spec map (`R = metallic`, `G = roughness`):
    // - When `o.png`: pack into glTF `metallicRoughnessTexture`
    //   (`G = roughness`, `B = metallic`) BEFORE `bake_fabric` so authored
    //   maps always win over preset MR fallbacks, and save the untouched raw
    //   source PNG into `raw_textures/base/` when `--raw-textures` is active.
    // - When `o.dds`: write lossless native DX10 `<hash>.dds` into
    //   `textures/ttpf/` (and copy into `raw_textures/base/` when
    //   `--raw-textures` is active).
    if let Some(spec_h) = head
        .as_ref()
        .and_then(|(_, rec)| rec["muv_pbr_spec"].as_str())
        .and_then(|s| u64::from_str_radix(s, 16).ok())
    {
        let set = crate::ttpf::global(&game_root(a));
        if let Some((store, t)) = set.get(spec_h) {
            let tdir = o.out.join("textures").join("ttpf");
            let _ = fs::create_dir_all(&tdir);
            let muv_mat = info
                .shaders
                .iter()
                .enumerate()
                .find(|(_, s)| crate::fabric::is_muv_shader(&s.name_hash))
                .map(|(si, s)| format!("shader_{si}_{}", s.name_hash));
            let muv_note = Some(
                "Asset.Material PBR spec map (linear): R = metallic, G = linear roughness (B/A unused; BC5 Z ignored)"
                    .to_string(),
            );
            if o.png {
                let mip = store.best_mip(t).unwrap_or(0);
                if let Ok((raw, sw, sh)) = store.data(t).and_then(|d| crate::ttpf::decode_rgba(t, &d, mip)) {
                    if let Some(sink) = crate::rawtex::current() {
                        let _ = sink.save_rgba(
                            "base",
                            &format!("{spec_h:016x}.png"),
                            &raw,
                            sw,
                            sh,
                            crate::rawtex::RawTexMeta {
                                part: e.name.clone(),
                                material: muv_mat.clone(),
                                slot: Some("muv_pbr_spec".to_string()),
                                hash: Some(format!("{spec_h:016x}")),
                                note: muv_note.clone(),
                            },
                        );
                    }
                    let p_mr = tdir.join(format!("{spec_h:016x}_muv_mr.png"));
                    let ok = if !o.force && p_mr.exists() {
                        true
                    } else {
                        let mr = pack_rg_to_gltf_mr(&raw);
                        texture::save_png(&p_mr, &mr, sw, sh).is_ok()
                    };
                    if ok {
                        let up = dir.strip_prefix(&o.out).map_or(0, |p| p.components().count());
                        let mr_uri = format!("{}{}", "../".repeat(up), rel(&o.out, &p_mr));
                        for (s, st) in info.shaders.iter().zip(shader_tex.iter_mut()) {
                            if crate::fabric::is_muv_shader(&s.name_hash) && st.metallic_roughness.is_none() {
                                st.metallic_roughness = Some(mr_uri.clone());
                            }
                        }
                    }
                }
            }
            if o.dds {
                if let Ok(p_dds) = crate::ttpf::write_dds(store, t, &tdir, o.force) {
                    if let Some(sink) = crate::rawtex::current() {
                        let _ = sink.copy_file(
                            "base",
                            &format!("{spec_h:016x}.dds"),
                            &p_dds,
                            Some(t.width),
                            Some(t.height),
                            crate::rawtex::RawTexMeta {
                                part: e.name.clone(),
                                material: muv_mat,
                                slot: Some("muv_pbr_spec".to_string()),
                                hash: Some(format!("{spec_h:016x}")),
                                note: muv_note,
                            },
                        );
                    }
                }
            }
        }
    }
    // garment fabric, once the meshes are decoded: the preset's tiles,
    // patterns, tint-mask layers and `speculartex` R/G/B shading over its
    // colours, laid out in UV0
    let part_preset = e
        .name
        .as_deref()
        .and_then(|n| o.part_presets.get(n).or_else(|| o.part_presets.get(&n.to_ascii_lowercase())))
        .copied()
        .or(cloth_fallback.preset);
    let mut fabric_udim2: Vec<usize> = Vec::new();
    if let Some(preset) = part_preset.filter(|&p| p != 0 && o.png) {
        let (baked, tiled_uv1, udim2_unfolded) = bake_fabric(
            a,
            &mut shader_tex,
            &info.shaders,
            preset,
            e.name.as_deref().unwrap_or(""),
            dir,
            o,
            &mut item.warnings,
            &|si| fabric_triangles(&lod_groups, si),
            &|si| stitch_triangles(&lod_groups, si),
        );
        fabric_udim2.extend(udim2_unfolded.iter().map(|&(si, _)| si));
        // the colour is in the texture now: no per-vertex preset colour on top
        for p in lod_groups.iter_mut().flatten().chain(part_groups.iter_mut()).flat_map(|g| g.prims.iter_mut()) {
            if p.material.is_some_and(|m| baked.contains(&m)) {
                p.tint = None;
            }
            if let Some(&(_, scale, rot)) = p.material.and_then(|m| tiled_uv1.iter().find(|&&(si, _, _)| si == m)) {
                if let Some(u1) = p.uvs.get_mut(1) {
                    for uv in u1.iter_mut() {
                        *uv = crate::fabric::transform_tile_uv(*uv, scale, rot);
                    }
                }
            }
            if let Some(&(_, base)) = p.material.and_then(|m| udim2_unfolded.iter().find(|&&(si, _)| si == m)) {
                if let Some(u0) = p.uvs.first_mut() {
                    for uv in u0.iter_mut() {
                        uv[0] = crate::fabric::unfold_udim2_u(uv[0], base);
                    }
                }
            }
        }
        for mm in mesh_meta.iter_mut() {
            if mm["shader_index"].as_u64().is_some_and(|s| baked.contains(&(s as usize))) {
                mm["tint_applied"] = false.into();
            }
        }
    }
    // Skin detail micronormals (`DETAIL_NORMAL_ATLAS`) and micro-cavity contrast
    // (`DETAIL_CONTROL_ATLAS`) for CLI / GUI exports (skipped during live 3D
    // viewer previews so the GPU shader keeps per-pixel `skin_detail` + toggle).
    // Runs in UV0 BEFORE `bake_decorations` so tattooed upper-body parts
    // (`base_uv == 1`) inherit micro-cavity contrast when UV0 -> UV1 resamples,
    // and decal/overlay normals composite cleanly on top of baked micronormals.
    let mut skin_detail_baked: Vec<(bool, bool)> = vec![(false, false); info.shaders.len()];
    if o.png && !is_viewer_preview() {
        let root = game_root(a);
        let cur_bake_res = bake_res();
        let up = dir.strip_prefix(&o.out).map_or(0, |p| p.components().count());
        let prefix = "../".repeat(up);
        for (si, (s, st)) in info.shaders.iter().zip(shader_tex.iter_mut()).enumerate() {
            if is_hidden(s, st) {
                continue;
            }
            let Some(cfg) = crate::skinspec::DetailConfig::of(&s.name_hash, &s.constants) else {
                continue;
            };
            let Some(spec2_rel) = st.entries.iter().find_map(|e| {
                if e["param_hash"] != crate::skinspec::SLOT_SPEC2 {
                    return None;
                }
                if e["width"].as_u64().is_some_and(|w| w <= 8) && e["height"].as_u64().is_some_and(|h| h <= 8) {
                    return None;
                }
                e["png"].as_str().map(str::to_string)
            }) else {
                continue;
            };
            // Run normal pass and control pass sequentially so >=4K working buffers never overlap.
            if let Some(nrm_uri) = st.normal.clone() {
                let nrm_rel = nrm_uri.strip_prefix(&prefix).unwrap_or(&nrm_uri);
                if let Some(baked_nrm) = crate::skinspec::write_baked_detail_normal_png(
                    &root,
                    &o.out,
                    nrm_rel,
                    &spec2_rel,
                    &cfg,
                    cur_bake_res,
                    o.force,
                ) {
                    st.normal = Some(format!("{prefix}{baked_nrm}"));
                    skin_detail_baked[si].0 = true;
                }
            }
            if let Some(base_uri) = st.base.clone() {
                let base_rel = base_uri.strip_prefix(&prefix).unwrap_or(&base_uri);
                if let Some(baked_base) = crate::skinspec::write_baked_detail_control_png(
                    &root,
                    &o.out,
                    base_rel,
                    &spec2_rel,
                    &cfg,
                    cur_bake_res,
                    o.force,
                ) {
                    st.base = Some(format!("{prefix}{baked_base}"));
                    skin_detail_baked[si].1 = true;
                }
            }
        }
    }
    // decorations, once the meshes and garment fabric are decoded: skin
    // tattoos/makeup bake into the head/body diffuse (upper body in UV1);
    // garment prints (shirt logos, patches) bake on top of the garment's
    // fabric/tinted UV0 diffuse via its record UV set (typically TEXCOORD_1).
    if let Some(names) = e.name.as_deref().and_then(|n| o.part_decorations.get(&n.to_ascii_lowercase())).filter(|n| !n.is_empty() && o.png) {
        let udim_unfolded = bake_decorations(a, &mut shader_tex, &info.shaders, names, e.name.as_deref(), dir, o, &fabric_udim2, &|si, set| decoration_triangles(&lod_groups, si, set), &|si, set| decoration_corners(&lod_groups, si, set));
        if !udim_unfolded.is_empty() {
            for p in lod_groups.iter_mut().flatten().chain(part_groups.iter_mut()).flat_map(|g| g.prims.iter_mut()) {
                if p.material.is_some_and(|m| udim_unfolded.contains(&m)) {
                    if let Some(u0) = p.uvs.first_mut() {
                        for uv in u0.iter_mut() {
                            uv[0] = crate::peddeco::unfold_udim_u(uv[0]);
                        }
                    }
                }
            }
        }
    }
    for (si, st) in shader_tex.iter_mut().enumerate() {
        let mut bones: Vec<&str> = mesh_meta.iter().filter(|m| m["shader_index"] == si).flat_map(|m| m["bones"].as_array().into_iter().flatten()).filter_map(|b| b.as_str()).collect();
        bones.sort();
        bones.dedup();
        let off = bones.iter().filter(|b| NOT_BODY_BONES.iter().any(|k| b.contains(k))).count();
        st.not_body = !bones.is_empty() && off * 10 >= bones.len() * 7;
        if st.vehicle_palette.is_some() && mesh_meta.iter().any(|m| m["shader_index"] == si && m["part_colours_applied"] == true) {
            st.vehicle_parts = part_set.as_ref().map(|p| p.0.clone());
        }
    }
    // Repack verified `R = metallic, G = linear roughness` `speculartex`
    // (`c6f46e79`) and non-vehicle `lyr0materialatex` (`2bb2ede8`) maps into
    // glTF 2.0 `metallicRoughnessTexture` (`R = 255, G = roughness, B = metallic`)
    // for `standard*`, non-vehicle 2-layer, `prop_batch*`, `weapon_standard*`,
    // and non-skin/non-MUV/non-eye `ped_standard*` shaders so glTF/Blender get
    // real metallic & roughness maps instead of default matte clay.
    if o.png {
        let up = dir.strip_prefix(&o.out).map_or(0, |p| p.components().count());
        let prefix = "../".repeat(up);
        for (s, st) in info.shaders.iter().zip(shader_tex.iter_mut()) {
            if st.metallic_roughness.is_some()
                || is_hidden(s, st)
                || is_paint(s, st)
                || st.vehicle_palette.is_some()
                || st.vehicle_parts.is_some()
            {
                continue;
            }
            let Some(slot) = crate::material::rg_pbr_spec_slot(&s.name_hash) else { continue };
            let Some(src_png) = st.entries.iter().find_map(|e| {
                if e["param_hash"] != slot {
                    return None;
                }
                if !e["status"].as_str().is_some_and(|x| x.starts_with("ok")) {
                    return None;
                }
                // Skip tiny engine-default placeholder stubs (<= 8x8), matching glb.rs.
                if e["width"].as_u64().is_some_and(|w| w <= 8)
                    && e["height"].as_u64().is_some_and(|h| h <= 8)
                {
                    return None;
                }
                e["png"].as_str()
            }) else {
                continue;
            };
            if let Some(mr_rel) = write_rg_mr_png(&o.out, src_png, o.force) {
                st.metallic_roughness = Some(format!("{prefix}{mr_rel}"));
            }
        }
    }
    let mats: Vec<crate::gltf::Material> = info.shaders.iter().zip(shader_tex.iter()).enumerate().map(|(si, (s, st))| crate::gltf::Material {
        name: format!("shader{:02}_{}", s.index, s.name_hash),
        // Paint: the colour slot is the engine-default white; any sRGB
        // fallback (decal layer, masks) would be wrong as albedo.
        base_color_uri: if is_paint(s, st) || is_hidden(s, st) { None } else { st.base.clone() },
        normal_uri: if is_hidden(s, st) { None } else { st.normal.clone() },
        gltf: if is_hidden(s, st) {
            crate::material::gltf_fields(&classify_shader(s, st), false)
        } else {
            let cls = classify_shader(s, st);
            let mut g = crate::material::gltf_fields(&cls, st.base.is_some() && !is_paint(s, st));
            // Lamps, neon, screens: the emissive shaders (`standard_emissive`,
            // `standard_emissive_layer` …, by recovered name) sit in any
            // render bucket; their colour map is what lights up.
            if g["emissiveFactor"].is_null() && crate::names::shader(&s.name_hash).is_some_and(|n| n.contains("emissive")) {
                g["emissiveFactor"] = serde_json::json!([1.0, 1.0, 1.0]);
                g["emissiveTexture"] = serde_json::json!("base");
            }
            // A shader with its own emissive map lights only what that map
            // shows (lamp bulbs, not the whole lamp unit). One whose
            // `emissivetex` did not decode does not light at all: its colour
            // map is not the light.
            match lit_source(s, st, &cls) {
                Some(EmissiveSource::Map) => g["emissiveTexture"] = serde_json::json!({"uri": effective_emissive(st)}),
                Some(EmissiveSource::Missing) => {
                    if let Some(o) = g.as_object_mut() {
                        o.remove("emissiveFactor");
                        o.remove("emissiveTexture");
                    }
                }
                _ => {}
            }
            // How bright: the material's `emissivemultiplier`.
            if !g["emissiveFactor"].is_null() {
                emissive_strength(s).apply(&mut g);
            }
            if let (Some(p), true) = (o.paint, is_paint(s, st)) {
                g["pbrMetallicRoughness"]["baseColorFactor"] = serde_json::json!([p[0], p[1], p[2], 1.0]);
            }
            if let (Some(f), false) = (st.base_factor, is_paint(s, st)) {
                if g["pbrMetallicRoughness"].is_null() {
                    g["pbrMetallicRoughness"] = serde_json::json!({});
                }
                if g["pbrMetallicRoughness"]["baseColorFactor"].is_null() {
                    g["pbrMetallicRoughness"]["baseColorFactor"] = serde_json::json!(f);
                }
            }
            if let Some(mr) = &st.metallic_roughness {
                if !g["pbrMetallicRoughness"].is_object() {
                    g["pbrMetallicRoughness"] = serde_json::json!({});
                }
                g["pbrMetallicRoughness"]["metallicRoughnessTexture"] = serde_json::json!({"uri": mr});
                g["pbrMetallicRoughness"]["metallicFactor"] = serde_json::json!(1.0);
                g["pbrMetallicRoughness"]["roughnessFactor"] = serde_json::json!(1.0);
            }
            crate::material::apply_pbr_extensions(s, &cls, &st.entries, &mut g);
            if let Some(sf) = st.muv_specular_factor {
                if g["extensions"]["KHR_materials_specular"].is_null() {
                    g["extensions"]["KHR_materials_specular"] = serde_json::json!({"specularFactor": sf});
                }
            }
            if water_surface_json(s).is_some() {
                if g["extensions"]["KHR_materials_ior"].is_null() {
                    g["extensions"]["KHR_materials_ior"] = serde_json::json!({"ior": 1.333});
                }
                if g["extensions"]["KHR_materials_transmission"].is_null() {
                    g["extensions"]["KHR_materials_transmission"] = serde_json::json!({"transmissionFactor": 0.85});
                }
            }
            g
        },
        extras: {
            let c = classify_shader(s, st);
            let mut x = serde_json::json!({"shader_name_hash": s.name_hash, "shader_name": crate::names::shader(&s.name_hash), "emissive_source": emissive_source_json(s, st, &c), "emissive_strength": emissive_strength_json(s, st, &c), "classification": c, "textures": st.entries, "texture_fallback": st.fallback});
            // the base colour laid out in another UV set (glTF texCoord)
            if st.base_uv != 0 {
                x["base_uv"] = st.base_uv.into();
            }
            if let Some(t) = &st.ped_tint {
                x["ped_tint"] = t.clone();
            }
            if let Some(d) = &st.decorations {
                x["decorations"] = d.clone();
            }
            if let Some(t) = &st.animal_tint {
                x["animal_tint"] = t.clone();
            }
            if let Some(w) = &st.weapon_preset {
                x["weapon_preset"] = w.clone();
            }
            if let Some(mut l) = crate::material::multilayer(s, &st.entries, || material_uv_fit(&lod_groups, si)) {
                        crate::material::four_layer_vertex_weights(&mut l, material_colours1(&lod_groups, si));
                x["multilayer"] = l;
            }
            if let Some(l) = crate::material::stitches(&s.name_hash, material_uv2(&lod_groups, si)) {
                x["stitches"] = l;
            }
            if let Some(ea) = emissive_animated_json(s, st) {
                x["emissive_animated"] = ea;
            }
            if let Some(ip) = interior_parallax_json(st) {
                x["interior_parallax"] = ip;
            }
            if let Some(px) = parallax_json(s, st) {
                x["parallax"] = px;
            }
            if let Some(fc) = foliage_cutout_json(s) {
                x["foliage_cutout"] = fc;
            }
            if let Some(fs) = fur_shell_json(s) {
                x["fur_shell"] = fs;
            }
            if let Some(ws) = water_surface_json(s) {
                x["water_surface"] = ws;
            }
            if let Some(bg) = breakable_glass_json(s) {
                x["breakable_glass"] = bg;
            }
            x
        },
    }).collect();
    // Skin, head, eye, and tear-meniscus: decoded spec maps as glTF PBR channels.
    let mut mats = mats;
    for (si, (m, (s, st))) in mats.iter_mut().zip(info.shaders.iter().zip(shader_tex.iter())).enumerate() {
        if !is_hidden(s, st) {
            if crate::skinspec::is_skin_shader(&s.name_hash) {
                let k = crate::skinspec::SkinConsts::of(&s.constants);
                let tdir = o.out.join("textures").join("ttpf");
                let mut detail = if o.png { crate::skinspec::detail_json(&s.name_hash, &s.constants, &game_root(a), &tdir, &|p| rel(&o.out, p)) } else { None };
                if let Some(d) = detail.as_mut() {
                    let (baked_n, baked_c) = skin_detail_baked.get(si).copied().unwrap_or((false, false));
                    if baked_n || baked_c {
                        d["baked_normal"] = baked_n.into();
                        d["baked_control"] = baked_c.into();
                        d["baked"] = (baked_n && baked_c).into();
                    }
                }
                let occ = (o.png && k.occlusion.is_some_and(|x| x > 0.0))
                    .then(|| st.entries.iter().find(|t| t["param_hash"] == crate::skinspec::SLOT_SPEC).and_then(|t| t["png"].as_str()))
                    .flatten()
                    .and_then(|p| crate::skinspec::write_occlusion_png(&o.out, p));
                // translucency through the skin_default profile (absent where no pixel is translucent)
                let sss = o
                    .png
                    .then(|| st.entries.iter().find(|t| t["param_hash"] == crate::skinspec::SLOT_SPEC).and_then(|t| t["png"].as_str()))
                    .flatten()
                    .and_then(|p| crate::skinspec::write_translucency_png(&o.out, p, k.translucency_bias.unwrap_or(0.0), &crate::skinspec::SKIN_DEFAULT));
                crate::skinspec::apply_gltf(&mut m.gltf, &mut m.extras, &s.name_hash, &st.entries, &k, detail, occ.as_deref(), sss.as_deref());
            } else if crate::skinspec::is_eye_or_cap_shader(&s.name_hash) {
                let k = crate::skinspec::EyeConsts::of(&s.constants);
                let cap_mr = (o.png && crate::skinspec::is_eye_cap_shader(&s.name_hash))
                    .then(|| st.entries.iter().find(|t| t["param_hash"] == crate::skinspec::SLOT_SPEC).and_then(|t| t["png"].as_str()))
                    .flatten()
                    .and_then(|p| crate::skinspec::write_eye_cap_mr_png(&o.out, p));
                crate::skinspec::apply_eye_gltf(&mut m.gltf, &mut m.extras, &s.name_hash, &st.entries, &k, cap_mr.as_deref());
            }
        }
    }
    if let (Some(o), Some(f)) = (part_looks.as_object_mut(), part_set.as_ref().and_then(|(_, parts)| crate::vehcolour::paint_finish(parts, mat_blend, &part_id_counts.borrow()))) {
        o.insert("paint_finish".into(), serde_json::json!({"metalness": f[0], "roughness": f[1]}));
    }
    if let (Some(o), Some(t), Some(c)) = (part_looks.as_object_mut(), part_tables.as_ref(), part_set.as_ref().and_then(|(_, parts)| crate::vehcolour::paint_coat(parts, &part_id_counts.borrow()))) {
        o.insert("paint_coat".into(), t.coat_json(c));
    }
    if let Some(o) = part_looks.as_object_mut() {
        // by `get`: a map panics on a key it does not have, and a model without
        // a body paint or with looks from an older table has none of these
        let of = |k: &str| o.get(k).cloned().unwrap_or(serde_json::Value::Null);
        let coat = serde_json::json!({"paint": of("paint_coat"), "paint_by_look": of("paint_coats"), "by_look": of("coats"), "records": of("coat_records"), "note": "the coat (paint layers) of each part id. records: the library's coat records the looks use (name = record name hash; clear coat, flakes, film, sheen and anisotropy values as stored, see vehcolour::Coat). by_look: per look 256 x 2 hex digits, the index into records of each part id (ff = none). paint_by_look: per look the index of the record of the primary-paint parts (null = none). paint: that record for the look in the GLB, weighted by vertices. A configuration's paint type part gives the body paint its coat. What the game's shader does with each value is not decoded."});
        o.insert("coat".into(), coat);
    }
    BuiltDrawable { lod_groups, part_groups, materials: mats, joints: skin.joints, mesh_meta, shader_tex, part_looks, head, garment_rigs: skin.garment_rigs }
}

/// Repack linear RGBA8 `R = metallic, G = roughness` pixels into glTF 2.0
/// `metallicRoughnessTexture` RGBA8 (`R = 255, G = roughness, B = metallic, A = 255`),
/// dropping source `B`/`A` (including any BC5 reconstructed Z).
fn pack_rg_to_gltf_mr(raw: &[u8]) -> Vec<u8> {
    let mut px = vec![255u8; raw.len()];
    for (dst_p, src_p) in px.chunks_exact_mut(4).zip(raw.chunks_exact(4)) {
        dst_p[0] = 255;
        dst_p[1] = src_p[1]; // G = linear roughness
        dst_p[2] = src_p[0]; // B = metallic (from R)
        dst_p[3] = 255;
    }
    px
}

/// Repack a linear `R = metallic, G = roughness` map (`speculartex` or
/// non-vehicle `lyr0materialatex`) into a glTF 2.0 `metallicRoughnessTexture`
/// PNG (`R = 255, G = roughness, B = metallic, A = 255`) saved beside `src_rel`
/// as `<stem>_mr.png`. Ignores source `B`/`A` (including any BC5 reconstructed Z).
fn write_rg_mr_png(out: &Path, src_rel: &str, force: bool) -> Option<String> {
    let mr_rel = format!("{}_mr.png", src_rel.strip_suffix(".png")?);
    let dst = out.join(&mr_rel);
    if !dst.exists() || (force && crate::ttpf::first_write_this_run(&dst)) {
        let img = image::open(out.join(src_rel)).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let px = pack_rg_to_gltf_mr(img.as_raw());
        texture::save_png(&dst, &px, w, h).ok()?;
    }
    Some(mr_rel)
}

/// Whether standalone `cloth_skins` fallback should apply to a drawable:
/// - Always applies when any MUV shader binds only placeholder textures.
/// - Also applies to non-placeholder MUV shaders missing an albedo (e.g.
///   novelty mascot masks binding their own curvature `speculartex`/`bumptex`)
///   when the catalog entry carries a ready-painted `srgb_albedo`.
fn clothskin_applies(any_placeholder_muv: bool, any_unpainted_muv: bool, srgb_albedo: bool) -> bool {
    any_placeholder_muv || (any_unpainted_muv && srgb_albedo)
}

/// Whether `part_skins` may inject a linear (non-sRGB) packed shade/spec map
/// into an MUV drawable: always for non-preset MUV wearables, and also for
/// preset variations on all-placeholder MUV drawables (which otherwise bind no
/// real `speculartex`/`bumptex` at all).
fn part_skin_allows_linear_muv(has_preset: bool, any_placeholder_muv: bool) -> bool {
    !has_preset || any_placeholder_muv
}

/// Whether the `cloth_skins` fallback block should run for an MUV drawable:
/// - Always runs on all-placeholder MUV drawables (even when an outfit/catalog
///   variation sets its own preset/tint/colour, so missing placeholder
///   `speculartex`/`bumptex`/`speculartex2` slots are still populated without
///   overwriting the variation's own styling).
/// - Runs on non-placeholder unpainted MUV drawables only when no outfit/catalog
///   style is active.
fn clothskin_should_run(has_outfit_style: bool, any_placeholder_muv: bool, any_unpainted_muv: bool) -> bool {
    any_placeholder_muv || (!has_outfit_style && any_unpainted_muv)
}

/// Joint list of a drawable's GLB skin, and for ped clothing the joint
/// index remap of each geometry.
struct SkinSetup {
    joints: Vec<crate::gltf::Joint>,
    /// geometry index -> (vertex joint index -> joint list index; u16::MAX = none)
    geometry_map: std::collections::HashMap<usize, Vec<u16>>,
    garment_rigs: Vec<String>,
}

/// Bake an outfit's decorations (tattoos, makeup, body marks; `peddeco`)
/// into the base colour of each of a skin part's shaders that has one. The
/// baked texture is written next to the plain one, named after it and the
/// decoration list, and the material's `decorations` record says what went
/// in and what did not.
/// The first LOD's triangles of a shader's meshes, each corner (UV0, UV
/// set `set`); none when the meshes have no such set.
fn decoration_triangles(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize, set: usize) -> Vec<[([f32; 2], [f32; 2]); 3]> {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    let mut out = Vec::new();
    for p in lod.into_iter().flatten().flat_map(|n| &n.prims).filter(|p| p.material == Some(shader)) {
        let (Some(u0), Some(uk)) = (p.uvs.first(), p.uvs.get(set)) else { continue };
        for t in p.indices.chunks_exact(3) {
            out.push(std::array::from_fn(|k| (u0[t[k] as usize], uk[t[k] as usize])));
        }
    }
    out
}

/// The first LOD's triangles of a shader's meshes for the fabric bake: UV0,
/// UV1 (the tiling space) and the part number of the first vertex (raw
/// vertex colour green / 4). None of a mesh without a second UV set.
fn fabric_triangles(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize) -> Vec<crate::fabric::Tri> {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    let mut out = Vec::new();
    for p in lod.into_iter().flatten().flat_map(|n| &n.prims).filter(|p| p.material == Some(shader)) {
        let (Some(u0), Some(u1)) = (p.uvs.first(), p.uvs.get(1)) else { continue };
        for t in p.indices.chunks_exact(3) {
            let i = [t[0] as usize, t[1] as usize, t[2] as usize];
            let subs = i.map(|k| p.colors.as_ref().and_then(|c| c.get(k)).map_or(0, |c| (c[1] >> 2) & 7));
            out.push(crate::fabric::Tri {
                uv0: i.map(|k| u0[k]),
                uv1: i.map(|k| u1[k]),
                sub: subs[0],
                mixed_sub: subs[0] != subs[1] || subs[0] != subs[2],
                per_vertex: false,
                glass: false,
                cutout: false,
                hard_alpha: 0.0,
            });
        }
    }
    out
}

/// The first LOD's triangles of a shader's meshes carrying both UV0 and UV2
/// (the seam-stitch atlas coordinates for `ped_standard_muv*`).
fn stitch_triangles(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize) -> Vec<crate::fabric::StitchTri> {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    let mut out = Vec::new();
    for p in lod.into_iter().flatten().flat_map(|n| &n.prims).filter(|p| p.material == Some(shader)) {
        let (Some(u0), Some(u2)) = (p.uvs.first(), p.uvs.get(2)) else { continue };
        for t in p.indices.chunks_exact(3) {
            let i = [t[0] as usize, t[1] as usize, t[2] as usize];
            out.push(crate::fabric::StitchTri {
                uv0: i.map(|k| u0[k]),
                uv2: i.map(|k| u2[k]),
            });
        }
    }
    out
}

/// Bake the fabric of garment preset `preset` into the colour texture of
/// each shader that `bake_ped_tint` coloured from that preset's colours
/// (`fabric::bake`): the preset's tiles under its colour gradients, then
/// its tint-mask layers, times the fabric shade, and seam stitches
/// (`fabric::bake_stitches`) on UV2 where present. The sub-material of a
/// texel comes from the shader's `materialid` texture, else from the
/// triangle's part number. A lens (`ped_standard_muv_alpha`) takes the
/// tile's material map alpha as its alpha. Returns the shaders baked.
#[allow(clippy::too_many_arguments)]
fn bake_fabric(
    a: &ArchiveInfo,
    shader_tex: &mut [ShaderTextures],
    shaders: &[crate::drawable::Shader],
    preset: u32,
    part: &str,
    dir: &Path,
    o: &ExportOptions,
    warnings: &mut Vec<String>,
    triangles: &dyn Fn(usize) -> Vec<crate::fabric::Tri>,
    stitch_tris: &dyn Fn(usize) -> Vec<crate::fabric::StitchTri>,
) -> (Vec<usize>, Vec<(usize, f32, (f32, f32))>, Vec<(usize, i32)>) {
    let mut done = Vec::new();
    let mut tiled_uv1 = Vec::new();
    let mut udim2_unfolded = Vec::new();
    let bake_res = bake_res();
    let root = game_root(a);
    let Some(fab) = crate::fabric::fabric(&root, preset) else {
        if let Some(err) = crate::fabric::library_error(&root) {
            warnings.push(format!("fabric bake skipped for {part} (preset {preset:08x}): {err}"));
        } else {
            warnings.push(format!("fabric bake skipped for {part}: preset {preset:08x} not found in layered-material library"));
        }
        return (done, tiled_uv1, udim2_unfolded);
    };
    let stitch_atlas = (fab.stitches.blend > 0.0).then(|| crate::fabric::stitch_atlas(&root).ok()).flatten();
    let mut any_stitches = false;
    let tdir = o.out.join("textures").join("ttpf");
    let up = dir.strip_prefix(&o.out).map(|r| r.components().count()).unwrap_or(3);
    let idp = format!("{:08x}", crate::meta7a::joaat("materialid"));
    for (si, st) in shader_tex.iter_mut().enumerate() {
        let Some(rec) = st.ped_tint.as_mut().filter(|r| r["preset_colours"].is_array() || r["cloth_preset"].is_number()) else {
            // MR-only preset fallback for `srgb_painted` MUV wearables whose
            // painted diffuse is already bound and that have no authored
            // `Asset.Material` (`*_muv_mr.png`) spec map: bake only `_mr`
            // without touching `st.base`. Skip grey-shade `ped_tint` materials
            // (which the live viewer will fabric-bake in `colour_part`).
            let shader = shaders.get(si);
            if st.base.is_some()
                && st.ped_tint.is_none()
                && st.metallic_roughness.is_none()
                && shader.is_some_and(|s| crate::fabric::is_muv_shader(&s.name_hash))
            {
                let spec_img = st
                    .entries
                    .iter()
                    .find(|x| x["param_hash"] == crate::fabric::SPECULAR_PARAM && x["png"].is_string())
                    .and_then(|x| image::open(o.out.join(x["png"].as_str()?)).ok())
                    .map(|i| i.to_rgba8());
                let spec2_img = st
                    .entries
                    .iter()
                    .find(|x| x["param_hash"] == crate::fabric::SPECULAR2_PARAM && x["png"].is_string())
                    .and_then(|x| image::open(o.out.join(x["png"].as_str()?)).ok())
                    .map(|i| i.to_rgba8());
                let Some((w, h)) = spec_img
                    .as_ref()
                    .or(spec2_img.as_ref())
                    .map(|i| i.dimensions())
                    .filter(|&(w, h)| w > 8 && h > 8)
                else {
                    continue;
                };
                let tris = triangles(si);
                let ids_png = st.entries.iter().find(|x| x["param_hash"] == idp.as_str()).and_then(|x| x["png"].as_str()).map(|p| o.out.join(p));
                let ids = |iw: u32, ih: u32| -> Option<Vec<u8>> {
                    let m = image::open(ids_png.as_ref()?).ok()?.to_rgba8();
                    let m = image::imageops::resize(&m, iw, ih, image::imageops::FilterType::Nearest);
                    Some(m.pixels().map(|p| ((p.0[0] as u32 * 63 + 127) / 255).min(7) as u8).collect())
                };
                let res_tag = bake_res_suffix(bake_res);
                let key = crate::meta7a::joaat(&format!("v8mr:{part}/{si}/{preset:08x}/{}/{}/{}{res_tag}", ids_png.is_some(), spec_img.is_some(), spec2_img.is_some()));
                let p_mr = tdir.join(format!("fabric_{preset:08x}_{key:08x}_mr.png"));
                if o.force || !p_mr.exists() {
                    let flat_shade = vec![128u8, 128, 128, 255].repeat((w as usize) * (h as usize));
                    let spec_arg = spec_img.as_ref().map(|i| (i.width(), i.height(), i.as_raw().as_slice()));
                    let spec2_arg = spec2_img.as_ref().map(|i| (i.width(), i.height(), i.as_raw().as_slice()));
                    if let Some(b) = crate::fabric::bake(w, h, &flat_shade, spec_arg, spec2_arg, &tris, &fab, &ids, false, true) {
                        if let Some(mr) = &b.mr_px {
                            let _ = texture::save_png(&p_mr, mr, b.w, b.h);
                        }
                    }
                }
                if p_mr.exists() {
                    st.metallic_roughness = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p_mr)));
                }
                let sf = fab.specular_factor(0);
                if (sf - 1.0).abs() > 0.01 {
                    st.muv_specular_factor = Some(sf);
                }
            }
            continue;
        };
        let Some(shade) = rec["shade_texture"].as_str().and_then(|p| image::open(o.out.join(p)).ok()).map(|i| i.to_rgba8()) else { continue };
        let spec_img = if rec["shade_source"] == "speculartex.g" {
            Some(shade.clone())
        } else {
            st.entries
                .iter()
                .find(|x| x["param_hash"] == crate::fabric::SPECULAR_PARAM && x["png"].is_string())
                .and_then(|x| image::open(o.out.join(x["png"].as_str()?)).ok())
                .map(|i| i.to_rgba8())
        };
        let spec2_img = if rec["shade_source"] == "speculartex2.g" {
            Some(shade.clone())
        } else {
            st.entries
                .iter()
                .find(|x| x["param_hash"] == crate::fabric::SPECULAR2_PARAM && x["png"].is_string())
                .and_then(|x| image::open(o.out.join(x["png"].as_str()?)).ok())
                .map(|i| i.to_rgba8())
        };
        let shader = shaders.get(si);
        let cutout = shader.is_some_and(|s| {
            crate::fabric::is_muv_cutout(&s.name_hash)
                || (s.flags.get(4).is_some_and(|&b| b & 0x08 != 0) && !crate::fabric::is_muv_alpha(&s.name_hash))
        });
        let glass = !cutout
            && shader.is_some_and(|s| {
                crate::fabric::is_muv_alpha(&s.name_hash) || s.flags.get(4).is_some_and(|&b| b & 0x02 != 0)
            });
        let hard_alpha = if cutout {
            shader
                .and_then(|s| s.constants.iter().find(|c| c.hash == crate::fabric::HARD_ALPHA_BLEND_PARAM))
                .and_then(|c| c.values)
                .map_or(0.0, |v| v[0])
        } else {
            0.0
        };
        let mut tris = triangles(si);
        tris.iter_mut().for_each(|t| {
            t.glass = glass;
            t.cutout = cutout;
            t.hard_alpha = hard_alpha;
        });
        let st_tris = if stitch_atlas.is_some() && shader.is_none_or(|s| crate::material::is_clothing_shader(&s.name_hash)) {
            stitch_tris(si)
        } else {
            Vec::new()
        };
        let has_stitches = stitch_atlas.is_some() && !st_tris.is_empty();
        any_stitches |= has_stitches;
        let ids_png = st.entries.iter().find(|x| x["param_hash"] == idp.as_str()).and_then(|x| x["png"].as_str()).map(|p| o.out.join(p));
        let ids = |w: u32, h: u32| -> Option<Vec<u8>> {
            let m = image::open(ids_png.as_ref()?).ok()?.to_rgba8();
            let m = image::imageops::resize(&m, w, h, image::imageops::FilterType::Nearest);
            Some(m.pixels().map(|p| ((p.0[0] as u32 * 63 + 127) / 255).min(7) as u8).collect())
        };
        let res_tag = bake_res_suffix(bake_res);
        let want_tile_nrm = fab.has_tile_normal() && !is_viewer_preview();
        let udim2_base = crate::fabric::detect_udim2_u_base(&tris);
        let udim_tag = match udim2_base {
            Some(b) => format!("u{b}"),
            None => String::new(),
        };
        let key = crate::meta7a::joaat(&format!(
            "v11:{part}/{si}/{preset:08x}/{}/{}/{}/{}/{}/{:.4}/{}/{}/{udim_tag}{res_tag}",
            ids_png.is_some(),
            spec_img.is_some(),
            spec2_img.is_some(),
            glass,
            cutout,
            hard_alpha,
            has_stitches,
            want_tile_nrm
        ));
        let p = tdir.join(format!("fabric_{preset:08x}_{key:08x}.png"));
        let p_mr = tdir.join(format!("fabric_{preset:08x}_{key:08x}_mr.png"));
        let p_nrm = tdir.join(format!("fabric_{preset:08x}_{key:08x}_nrm.png"));
        let spec_arg = spec_img.as_ref().map(|i| (i.width(), i.height(), i.as_raw().as_slice()));
        let spec2_arg = spec2_img.as_ref().map(|i| (i.width(), i.height(), i.as_raw().as_slice()));
        // Single-sub `ped_standard_muv_cutout*` primitives whose cutout alpha comes
        // from `tilematerialmap.A` and whose `UV0` cards overlap with conflicting
        // `UV1` coordinates (e.g. stacked frayed denim hems) cannot be rasterized
        // into `UV0` without later cards overwriting earlier cards' cutout alpha.
        // Bake the repeating tile directly and bind `baseColorTexture` to
        // pre-scaled/rotated `TEXCOORD_1` instead.
        if cutout {
            if let Some(tile) = fab.bake_cutout_tile(&tris, spec_arg, spec2_arg, &ids, true) {
                let p_tile = tdir.join(format!("fabric_{preset:08x}_{key:08x}_tileuv1.png"));
                let p_tile_mr = tdir.join(format!("fabric_{preset:08x}_{key:08x}_tileuv1_mr.png"));
                if o.force || !p_tile.exists() {
                    if texture::save_png(&p_tile, &tile.px, tile.w, tile.h).is_err() {
                        continue;
                    }
                }
                if let Some((mw, mh, ref mr)) = tile.mr_px {
                    if o.force || !p_tile_mr.exists() {
                        let _ = texture::save_png(&p_tile_mr, mr, mw, mh);
                    }
                }
                let sf = fab.specular_factor(tile.sub);
                if (sf - 1.0).abs() > 0.01 {
                    st.muv_specular_factor = Some(sf);
                    rec["specular_factor"] = serde_json::json!(sf);
                }
                st.base = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p_tile)));
                st.base_uv = 1;
                if p_tile_mr.exists() {
                    st.metallic_roughness = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p_tile_mr)));
                    rec["metallic_roughness_png"] = rel(&o.out, &p_tile_mr).into();
                }
                rec["png"] = rel(&o.out, &p_tile).into();
                rec["per_vertex"] = false.into();
                rec["preset"] = format!("{preset:08x}").into();
                rec["tiled_cutout_uv1"] = true.into();
                rec["applied"] = "base colour = direct repeating cutout tile (single-sub ped_standard_muv_cutout with overlapping UV0 cards, sampled on pre-scaled/rotated TEXCOORD_1 so stacked fringe cards keep independent tilematerialmap.A cutout alpha); metallicRoughnessTexture = uniform sub-material roughness/metallic".into();
                tiled_uv1.push((si, tile.scale, tile.rot));
                done.push(si);
                continue;
            }
        }
        let mut main_sub: Option<usize> = None;
        let need_nrm = want_tile_nrm && !p_nrm.exists();
        if o.force || !p.exists() || !p_mr.exists() || need_nrm {
            let (w, h) = shade.dimensions();
            let base_nrm_img = want_tile_nrm
                .then(|| st.normal.as_ref().and_then(|uri| image::open(dir.join(uri)).ok()).map(|im| im.to_rgba8()))
                .flatten();
            let base_nrm_arg = base_nrm_img.as_ref().map(|i| (i.width(), i.height(), i.as_raw().as_slice()));
            let Some(mut b) = crate::fabric::bake_with_normal_udim(
                w,
                h,
                shade.as_raw(),
                spec_arg,
                spec2_arg,
                base_nrm_arg,
                &tris,
                &fab,
                &ids,
                false,
                true,
                want_tile_nrm,
                bake_res,
                udim2_base,
            ) else {
                // `bake_ped_tint` deferred writing the fallback PNG when `fab` loaded;
                // write it now so the GLB never references a missing file if no UV1 tris exist.
                let keep_alpha = rec["alpha_preserved"].as_bool().unwrap_or(false);
                if let Some(fp) = rec["png"].as_str().map(|s| o.out.join(s)).filter(|fp| o.force || !fp.exists()) {
                    let mut fb = shade.clone();
                    let subs = rec["preset_colours"].as_array();
                    let idm = ids_png.as_ref().and_then(|ip| image::open(ip).ok()).map(|i| i.to_rgba8());
                    let first = subs
                        .into_iter()
                        .flatten()
                        .find_map(|v| Some([v[0].as_u64()? as u8, v[1].as_u64()? as u8, v[2].as_u64()? as u8]))
                        .unwrap_or([255; 3]);
                    for (x, y, t) in fb.enumerate_pixels_mut() {
                        let c = match (&idm, subs) {
                            (Some(m), Some(ss)) => {
                                let (iw, ih) = m.dimensions();
                                let s = ((m.get_pixel((x * iw / w).min(iw - 1), (y * ih / h).min(ih - 1)).0[0] as u32 * 63 + 127) / 255).min(7) as usize;
                                ss.get(s)
                                    .and_then(|v| Some([v[0].as_u64()? as u8, v[1].as_u64()? as u8, v[2].as_u64()? as u8]))
                                    .unwrap_or(first)
                            }
                            _ => [255; 3],
                        };
                        let g = t.0[1] as f32 / 125.0;
                        t.0 = [(c[0] as f32 * g).min(255.0) as u8, (c[1] as f32 * g).min(255.0) as u8, (c[2] as f32 * g).min(255.0) as u8, if keep_alpha { t.0[3] } else { 255 }];
                    }
                    let _ = texture::save_png(&fp, fb.as_raw(), w, h);
                }
                continue;
            };
            drop(base_nrm_img);
            let mut nrm_to_save: Option<(u32, u32, Vec<u8>)> = b.nrm_px.take().map(|px| (b.w, b.h, px));
            if let Some(atlas) = stitch_atlas.filter(|_| !st_tris.is_empty()) {
                let st_tris_mapped: Vec<crate::fabric::StitchTri> = if let Some(base) = udim2_base {
                    st_tris
                        .iter()
                        .map(|t| crate::fabric::StitchTri {
                            uv0: t.uv0.map(|q| [crate::fabric::unfold_udim2_u(q[0], base), q[1]]),
                            uv2: t.uv2,
                        })
                        .collect()
                } else {
                    st_tris.clone()
                };
                let mut nrm_buf: (u32, u32, Vec<u8>) = nrm_to_save.take().unwrap_or_else(|| {
                    st.normal
                        .as_ref()
                        .and_then(|uri| image::open(dir.join(uri)).ok())
                        .map(|im| {
                            let rgba = im.to_rgba8();
                            let (nw, nh) = rgba.dimensions();
                            let raw = rgba.into_raw();
                            if udim2_base.is_some() {
                                let tile_w = (b.w / 2).max(1);
                                let (sw, sh, single) = if nw.max(nh) < tile_w.max(b.h) {
                                    (tile_w, b.h, resize_normal_rgba(&raw, nw, nh, tile_w, b.h))
                                } else {
                                    (nw, nh, raw)
                                };
                                (sw * 2, sh, crate::fabric::tile_rgba_2x_wide(&single, sw, sh))
                            } else if nw.max(nh) < b.w.max(b.h) {
                                (b.w, b.h, resize_normal_rgba(&raw, nw, nh, b.w, b.h))
                            } else {
                                (nw, nh, raw)
                            }
                        })
                        .unwrap_or_else(|| {
                            let mut px = vec![0u8; (b.w as usize) * (b.h as usize) * 4];
                            for chunk in px.chunks_exact_mut(4) {
                                chunk.copy_from_slice(&[128, 128, 255, 255]);
                            }
                            (b.w, b.h, px)
                        })
                });
                let had_tile_nrm = want_tile_nrm && fab.has_tile_normal();
                let painted = crate::fabric::bake_stitches(
                    b.w,
                    b.h,
                    &mut b.px,
                    b.mr_px.as_deref_mut(),
                    Some((&mut nrm_buf.2, nrm_buf.0, nrm_buf.1)),
                    &st_tris_mapped,
                    atlas,
                    &fab.stitches,
                );
                if painted > 0 || had_tile_nrm {
                    nrm_to_save = Some(nrm_buf);
                }
            }
            if let Some((nw, nh, ref npx)) = nrm_to_save {
                let _ = texture::save_png(&p_nrm, npx, nw, nh);
            }
            if texture::save_png(&p, &b.px, b.w, b.h).is_err() {
                continue;
            }
            if let Some(mr) = &b.mr_px {
                let _ = texture::save_png(&p_mr, mr, b.w, b.h);
            }
            main_sub = b.main;
        }
        let sf = fab.specular_factor(main_sub.unwrap_or(0));
        if (sf - 1.0).abs() > 0.01 {
            st.muv_specular_factor = Some(sf);
            rec["specular_factor"] = serde_json::json!(sf);
        }
        st.base = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p)));
        if p_mr.exists() {
            st.metallic_roughness = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p_mr)));
            rec["metallic_roughness_png"] = rel(&o.out, &p_mr).into();
        }
        if p_nrm.exists() {
            st.normal = Some(format!("{}{}", "../".repeat(up), rel(&o.out, &p_nrm)));
            rec["normal_png"] = rel(&o.out, &p_nrm).into();
        } else if udim2_base.is_some() {
            // When UV0 is unfolded 2x wide (e.g. live viewer preview with no
            // baked fabric normal or stitches), tile the raw bumptex 2x wide
            // horizontally so normals stay aligned with remapped TEXCOORD_0.u.
            if let Some(nrm_uri) = st.normal.clone() {
                let nsrc = dir.join(&nrm_uri);
                let nstem = nsrc.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let nout_name = format!("{nstem}_udim2.png");
                let nout = nsrc.with_file_name(&nout_name);
                if o.force || !nout.exists() {
                    if let Ok(im) = image::open(&nsrc) {
                        let rgba = im.to_rgba8();
                        let (nw, nh) = rgba.dimensions();
                        let wide = crate::fabric::tile_rgba_2x_wide(rgba.as_raw(), nw, nh);
                        let _ = texture::save_png(&nout, &wide, nw * 2, nh);
                    }
                }
                if nout.exists() {
                    st.normal = Some(replace_uri_filename(&nrm_uri, &nout_name));
                }
            }
        }
        if let Some(base) = udim2_base {
            udim2_unfolded.push((si, base));
            rec["udim2_unfolded"] = true.into();
        }
        rec["png"] = rel(&o.out, &p).into();
        rec["per_vertex"] = false.into();
        rec["preset"] = format!("{preset:08x}").into();
        rec["applied"] = "base colour = the garment preset's fabric: each sub-material's tile (second UV set) under its colour gradient, optional tintablepatternmap, tint-mask layers (prints, trims), speculartex R/G/B (Colour Set B wear blend, curvature S-curve + Overlay, Linear Light), and seam stitches (ped_stitches_d/ma/n on TEXCOORD_2 via stitchesblendamount + stitchtint[0..2]); metallicRoughnessTexture (G = roughness, B = metallic) = tilematerialmap.R * tileroughnessmultiplier (and tilemetallic, or tilematerialmap.B when tileflags/tilepresetflags bit 0x10000 is set), speculartex2.G pivoted Overlay, tint-mask roughness/metallic layers, and stitch metallic/roughness; normal = garment bumptex RNM-blended with mip-filtered tilenormalmap (detailnormalblendamount) and ped_stitches_n on stitched seams; the sub-material of a texel from the materialid texture (red x 63) or the vertex's part number. Not applied: layer flags other than invert, dirt and sheen".into();
        done.push(si);
    }
    if !done.is_empty() {
        if let Some(sink) = crate::rawtex::current() {
            crate::fabric::export_preset_raw_textures(
                &sink,
                &root,
                preset,
                part,
                if any_stitches { stitch_atlas } else { None },
            );
        }
    }
    (done, tiled_uv1, udim2_unfolded)
}

/// A shader's triangle corners for the bake's region caps, placed in UV
/// set `set` (the layout the texture is baked in), with the two vertex
/// colour streams (a missing stream reads as 255, no cap).
fn decoration_corners(lod_groups: &[Vec<crate::gltf::NodeGroup>], shader: usize, set: usize) -> Vec<[crate::peddeco::Corner; 3]> {
    let lod = lod_groups.iter().find(|g| g.iter().any(|n| !n.prims.is_empty()));
    let mut out = Vec::new();
    for p in lod.into_iter().flatten().flat_map(|n| &n.prims).filter(|p| p.material == Some(shader)) {
        let Some(at) = p.uvs.get(set) else { continue };
        let col = |c: &Option<Vec<[u8; 4]>>, i: usize| c.as_ref().and_then(|c| c.get(i)).copied().unwrap_or([255; 4]);
        for t in p.indices.chunks_exact(3) {
            out.push(std::array::from_fn(|k| {
                let i = t[k] as usize;
                let (c0, c1) = (col(&p.colors, i), col(&p.colors1, i));
                crate::peddeco::Corner { at: at[i], colours: [c0[0], c0[1], c0[2], c0[3], c1[0], c1[1], c1[2], c1[3]] }
            }));
        }
    }
    out
}

fn replace_uri_filename(uri: &str, name: &str) -> String {
    match uri.rfind('/') {
        Some(i) => format!("{}{name}", &uri[..=i]),
        None => name.to_string(),
    }
}

/// Export native-resolution source PNGs for every decoration record (skin
/// tattoos, head makeup, scars, body marks, and garment decals) into
/// `<raw_textures>/tattoos/` when `--raw-textures` / `+Raw tex` is active.
fn export_decorations_raw_textures<F>(
    sink: &crate::rawtex::RawTexSink,
    found: &[&crate::peddeco::Decoration],
    part: Option<&str>,
    mut decal: F,
) where
    F: FnMut(u64) -> Option<std::sync::Arc<crate::peddeco::Image>>,
{
    let slot_name = |idx: usize, is_mask: bool| -> String {
        if is_mask {
            return match idx {
                0 => "mask".into(),
                _ => format!("mask_slot_{idx}"),
            };
        }
        match idx {
            0 => "diffuse".into(),
            1 => "normal".into(),
            2 => "spec".into(),
            3 => "spec_aux".into(),
            4 => "spec2".into(),
            _ => format!("slot_{idx}"),
        }
    };
    for d in found {
        let kind = match crate::peddeco::skin_slot(d.category) {
            Some(s) => format!("ped decoration ({s})"),
            None => "garment decal".into(),
        };
        let mat = format!("deco_{:08x}", d.name);
        for (l, mask) in crate::peddeco::masked(&d.layers) {
            for (is_mask, layer) in std::iter::once((false, l)).chain(mask.map(|m| (true, m))) {
                for (idx, &h) in layer.textures.iter().enumerate() {
                    if h == 0 {
                        continue;
                    }
                    let Some(im) = decal(h).filter(|im| im.w > 0 && im.h > 0) else { continue };
                    let _ = sink.save_rgba(
                        "tattoos",
                        &format!("{h:016x}.png"),
                        &im.rgba,
                        im.w,
                        im.h,
                        crate::rawtex::RawTexMeta {
                            part: part.map(str::to_string),
                            material: Some(mat.clone()),
                            slot: Some(slot_name(idx, is_mask)),
                            hash: Some(format!("{h:016x}")),
                            note: Some(kind.clone()),
                        },
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bake_decorations(a: &ArchiveInfo, shader_tex: &mut [ShaderTextures], shaders: &[crate::drawable::Shader], names: &[u32], part: Option<&str>, dir: &Path, o: &ExportOptions, fabric_udim2: &[usize], triangles: &dyn Fn(usize, usize) -> Vec<[([f32; 2], [f32; 2]); 3]>, region_corners: &dyn Fn(usize, usize) -> Vec<[crate::peddeco::Corner; 3]>) -> Vec<usize> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    let root = game_root(a);
    let Some(cat) = crate::peddeco::get(&root) else {
        for st in shader_tex.iter_mut().filter(|st| st.base.is_some()) {
            st.decorations = Some(serde_json::json!({"names": names.iter().map(|n| format!("{n:08x}")).collect::<Vec<_>>(), "applied": false, "why": "the decoration catalogue (data.rpf) is not indexed"}));
        }
        return Vec::new();
    };
    let set = crate::ttpf::global(&root);
    let found: Vec<&crate::peddeco::Decoration> = names.iter().filter_map(|&n| cat.get(n)).collect();
    let unknown: Vec<String> = names.iter().filter(|&&n| cat.get(n).is_none()).map(|n| format!("{n:08x}")).collect();
    let layers: Vec<(&crate::peddeco::Layer, Option<&crate::peddeco::Layer>)> = found.iter().flat_map(|d| crate::peddeco::masked(&d.layers)).collect();
    // each drawn layer's region cap (from its record) and mode
    let regions: Vec<Option<(crate::peddeco::Region, u32)>> = found.iter().flat_map(|d| {
        let r = crate::peddeco::Region::of(&d.layers);
        crate::peddeco::masked(&d.layers).into_iter().map(move |(l, _)| r.map(|r| (r, l.mode)))
    }).collect();
    let capped = regions.iter().flatten().count();
    // records baked on their projection mesh (peddeco module notes): a head
    // record on set 0 in the head's UV0, an upper body or legs record on
    // set 1 in the part's UV1; per layer (projection, record set, layer set)
    let projected: Vec<Option<(u64, usize, usize)>> = found
        .iter()
        .flat_map(|d| {
            let set = match crate::peddeco::skin_slot(d.category) {
                Some("head") => Some(0),
                Some("body upper") | Some("body lower") => Some(1),
                _ => None,
            };
            let on = d.projection != 0 && set.is_some();
            crate::peddeco::masked(&d.layers).into_iter().map(move |(l, _)| (on && Some(l.record_uv) == set && l.mode < 6).then_some((d.projection, l.record_uv as usize, l.mode as usize)))
        })
        .collect();
    let projections: HashMap<u64, Option<Arc<crate::tattooproj::Projection>>> = projected.iter().flatten().map(|p| (p.0, crate::tattooproj::get(&root, p.0))).collect();
    let unprojected = projected.iter().flatten().filter(|p| p.1 != p.2 && projections.get(&p.0).is_none_or(|m| m.is_none())).count();
    // decal textures, decoded once per part
    let cache: Mutex<HashMap<u64, Option<Arc<crate::peddeco::Image>>>> = Mutex::new(HashMap::new());
    let decal = |h: u64| -> Option<Arc<crate::peddeco::Image>> {
        if let Some(x) = cache.lock().unwrap().get(&h) {
            return x.clone();
        }
        let img = set.get(h).and_then(|(store, tx)| {
            let (data, skipped) = store.data_ex(tx).ok()?;
            let mip = if skipped == 0 { 0 } else { store.best_mip(tx)? };
            let (rgba, w, h) = crate::ttpf::decode_rgba(tx, &data, mip).ok()?;
            Some(Arc::new(crate::peddeco::Image { w, h, rgba, srgb: crate::peddeco::dxgi_is_srgb(tx.dxgi_format) }))
        });
        cache.lock().unwrap().insert(h, img.clone());
        img
    };
    // the same name for the same list, so a part shared by outfits keeps one file per list
    // head makeup starts from the skin tone (the game's default when the
    // look names none)
    let tone = cat.skin_tone_word(if o.skin_tone == 0 { crate::peddeco::DEFAULT_SKIN_TONE } else { o.skin_tone });
    let bake_res = bake_res();
    let key = deco_bake_cache_key(o.skin_tone, names, bake_res);
    let body = found.iter().any(|d| crate::peddeco::is_body_upper(d.category));
    let legs = found.iter().any(|d| crate::peddeco::skin_slot(d.category) == Some("body lower") && d.projection != 0);
    // Per layer: for non-skin (garment) decorations whose record lives in a
    // secondary UV set (typically TEXCOORD_1), the UV set index to map from
    // the garment's own UV0 mesh triangles.
    let garment_uv: Vec<Option<usize>> = found
        .iter()
        .flat_map(|d| {
            let garment = crate::peddeco::skin_slot(d.category).is_none();
            crate::peddeco::masked(&d.layers).into_iter().map(move |(l, _)| (garment && l.record_uv > 0).then_some(l.record_uv as usize))
        })
        .collect();
    let any_garment = found.iter().any(|d| crate::peddeco::skin_slot(d.category).is_none());
    let any_normal = layers.iter().any(|(l, _)| l.has_normal_target());
    let any_spec = layers.iter().any(|(l, _)| l.has_spec_target());
    let any_spec2 = layers.iter().any(|(l, _)| l.has_spec2_target());
    // When `--raw-textures` / `+Raw tex` is active, save every decoration's
    // native-resolution source PNGs (skin tattoos, head makeup, body marks,
    // and garment decals) into `<raw_textures>/tattoos/`.
    if let Some(sink) = crate::rawtex::current() {
        export_decorations_raw_textures(&sink, &found, part, &decal);
    }
    // For garment prints, also export the raw source decal PNG(s) into
    // `<out>/textures/ttpf/<hash>.png` so artists can grab the original logo
    // (and any normal/spec decal maps) directly alongside the baked maps.
    let mut garment_decals: Vec<serde_json::Value> = Vec::new();
    if any_garment {
        let tdir = o.out.join("textures").join("ttpf");
        let mut seen_h = std::collections::BTreeSet::new();
        for &(l, mask) in &layers {
            let entries = l
                .diffuse_texture()
                .map(|h| (h, None))
                .into_iter()
                .chain(mask.and_then(|m| m.diffuse_texture()).map(|h| (h, None)))
                .chain(l.normal_texture().map(|h| (h, Some("normal"))))
                .chain(l.spec_texture().map(|h| (h, Some("spec"))));
            for (h, slot) in entries {
                if !seen_h.insert(h) {
                    continue;
                }
                let p = tdir.join(format!("{h:016x}.png"));
                if o.force || !p.exists() {
                    if let Some(im) = decal(h) {
                        let _ = texture::save_png(&p, &im.rgba, im.w, im.h);
                    }
                }
                if p.exists() {
                    let mut v = serde_json::json!({
                        "hash": format!("{h:016x}"),
                        "png": rel(&o.out, &p),
                    });
                    if let Some(s) = slot {
                        v["slot"] = s.into();
                    }
                    garment_decals.push(v);
                }
            }
        }
    }
    let mut udim_unfolded = Vec::new();
    for (si, st) in shader_tex.iter_mut().enumerate() {
        let Some(base) = st.base.clone() else { continue };
        let src = dir.join(&base);
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        // body-upper decorations on a part whose fourth UV set is UV0 at
        // half width, by side (the upper body): bake into the layout of its
        // second set, which gives each side its own islands
        let tris = if body { triangles(si, 3) } else { Vec::new() };
        let corners: Vec<([f32; 2], [f32; 2])> = tris.iter().flatten().copied().collect();
        // legs records on their projection mesh: bake into the layout of the
        // part's second set (their record set) at the same width
        let is_fabric_udim2 = fabric_udim2.contains(&si);
        let space = if body && crate::peddeco::is_split_layout(&corners) {
            crate::peddeco::Space::BodyUpper
        } else if legs && !triangles(si, 1).is_empty() {
            crate::peddeco::Space::SecondSet
        } else if is_fabric_udim2 {
            crate::peddeco::Space::Tiled2X
        } else {
            crate::peddeco::Space::Part
        };
        let second = matches!(space, crate::peddeco::Space::BodyUpper | crate::peddeco::Space::SecondSet);
        let mut garment_tris: HashMap<usize, Vec<[([f32; 2], [f32; 2]); 3]>> = HashMap::new();
        if !second && any_garment {
            for &set in garment_uv.iter().flatten() {
                garment_tris.entry(set).or_insert_with(|| triangles(si, set));
            }
        }
        let udim_unfold = !second && !is_fabric_udim2 && any_garment && garment_tris.values().any(|t| crate::peddeco::has_negative_u_udim(t));
        let bake_space = if !second && (is_fabric_udim2 || udim_unfold) {
            crate::peddeco::Space::Tiled2X
        } else {
            space
        };
        let is_skin = shaders.get(si).is_some_and(|s| crate::skinspec::is_skin_shader(&s.name_hash));
        let is_eye = shaders.get(si).is_some_and(|s| crate::skinspec::is_eye_or_cap_shader(&s.name_hash));
        let suf = if second { "_uv1" } else if udim_unfold { "_udim2" } else { "" };
        let out = src.with_file_name(format!("{stem}_deco{key:016x}{suf}.png"));
        let ov_out = src.with_file_name(format!("{stem}_deco{key:016x}{suf}_overlay.png"));
        // Auxiliary PBR targets are only baked in UV0 (`Space::Part`) and never
        // on eye/eye-cap shaders (whose UV0 is separate from head skin).
        // When `udim_unfold` doubles UV0 width to 2W, any existing UV0 normal /
        // MR maps must also be tiled 2x wide so they stay aligned with the
        // remapped UV0 coordinates even if the decal does not write those targets.
        let nrm_paths: Option<(Option<String>, Option<std::path::PathBuf>, std::path::PathBuf)> = if !second && !is_eye && (any_normal || (udim_unfold && st.normal.is_some())) {
            if let Some(uri) = st.normal.clone() {
                let nsrc = dir.join(&uri);
                let nstem = nsrc.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let nout = nsrc.with_file_name(format!("{nstem}_deco{key:016x}{suf}.png"));
                Some((Some(uri), Some(nsrc), nout))
            } else {
                let nout = src.with_file_name(format!("{stem}_deco{key:016x}{suf}_normal.png"));
                Some((None, None, nout))
            }
        } else {
            None
        };
        let mr_paths: Option<(Option<String>, Option<std::path::PathBuf>, std::path::PathBuf)> = if !second && !is_eye && any_garment && (any_spec || (udim_unfold && st.metallic_roughness.is_some())) {
            if let Some(uri) = st.metallic_roughness.clone() {
                let msrc = dir.join(&uri);
                let mstem = msrc.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let mout = msrc.with_file_name(format!("{mstem}_deco{key:016x}{suf}.png"));
                Some((Some(uri), Some(msrc), mout))
            } else {
                let mout = src.with_file_name(format!("{stem}_deco{key:016x}{suf}_mr.png"));
                Some((None, None, mout))
            }
        } else {
            None
        };
        let find_slot = |slot: &str| -> Option<(usize, std::path::PathBuf, std::path::PathBuf)> {
            st.entries.iter().enumerate().find_map(|(ei, e)| {
                if e["param_hash"] != slot {
                    return None;
                }
                let p = e["png"].as_str()?;
                let ssrc = o.out.join(p);
                let sstem = ssrc.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let sout = ssrc.with_file_name(format!("{sstem}_deco{key:016x}.png"));
                Some((ei, ssrc, sout))
            })
        };
        let spec_paths = if !second && !any_garment && is_skin && any_spec { find_slot(crate::skinspec::SLOT_SPEC) } else { None };
        let spec2_paths = if !second && !any_garment && is_skin && any_spec2 { find_slot(crate::skinspec::SLOT_SPEC2) } else { None };
        let mut rec = serde_json::json!({
            "names": names.iter().map(|n| format!("{n:08x}")).collect::<Vec<_>>(),
            "categories": found.iter().map(|d| format!("{:08x}", d.category)).collect::<Vec<_>>(),
            "layers": layers.len(),
            "source": base,
            "rule": "decal UV = part UV (row vector) x the layer matrix (projective), clipped by the layer's edge quad in part UV; colour = ink 0's gradient at decal green x ink 0 alpha (the decal's own colour when ink 0 is off), covered by ink 1 by alpha x red and ink 2 by alpha x blue, then the layer's saturation (HSV); coverage = decal alpha x opacity; blended (normal, multiply, screen or overlay by the flags) in linear light",
            "ink_rule": "ink word 0xAAVVSSHH (HSV + alpha); stops in sRGB: 0.1V x lerp(1, hue, S), V x lerp(1, hue, S) with alpha A, (0.45 + 0.55V) x lerp(1, hue, 0.55S); each to linear and quantised to a byte; a layer with flag 0x4 is a mask on the layer before it in its record (its decal alpha a, inverted with flag 0x80000000, scales that layer's coverage by 1 - (1 - a) x opacity; it is not drawn itself); other mask decals on layers with no ink are left out",
            "region_rule": "a record with a layer flagged 0x2 limits every layer to the part's mesh coverage: z = 1 at a vertex whose mask texels (x-1, y-1), (x-1, y), (x, y+1), (x+1, y+1) all lie on the mesh, else 0, interpolated over the triangles; otherwise one flagged 0x40 sets z to a vertex colour channel picked by each layer's mode (0-3 _COLOR0 rgba, 4-7 _COLOR1 rgba, / 255; 8 and up: 1); coverage starts at min(opacity, z)",
            "makeup_rule": "an ink whose p3 row (dL, da, db, w) has w != 0 is first moved w of the way (in sRGB) toward the skin tone shifted by (dL, da, db) in CIELAB (D65), then repacked as HSV",
            "skin_tone": format!("{:08x}", if o.skin_tone == 0 { crate::peddeco::DEFAULT_SKIN_TONE } else { o.skin_tone }),
            "space": match space {
                crate::peddeco::Space::Part if garment_uv.iter().any(|u| u.is_some()) => "part UV0 (garment print mapped from its record UV set, typically TEXCOORD_1)",
                crate::peddeco::Space::Part => "part UV0",
                crate::peddeco::Space::Tiled2X if garment_uv.iter().any(|u| u.is_some()) => "part UV0 (2-tile unfolded UDIM fabric canvas; record-UV prints mapped via mesh)",
                crate::peddeco::Space::Tiled2X => "part UV0 (2-tile unfolded UDIM fabric canvas; UV0 decals tiled per half)",
                crate::peddeco::Space::BodyUpper => "upper body space (2 u1, v1): the texture is laid out in TEXCOORD_1 (twice the plain texture's width), and the material reads it there; gutters take the nearest covered texel's skin",
                crate::peddeco::Space::SecondSet => "part UV1: the texture is laid out in TEXCOORD_1 (the plain texture's width), and the material reads it there; gutters take the nearest covered texel's skin",
            },
        });
        if !garment_decals.is_empty() {
            rec["decal_textures"] = serde_json::json!(garment_decals);
        }
        if capped > 0 {
            rec["region_capped_layers"] = capped.into();
        }
        if projected.iter().any(|p| p.is_some()) {
            rec["projected_layers"] = projected.iter().flatten().count().into();
            rec["projection_rule"] = "a record that names a projection mesh (head: a_head_base_mr1_cau_000_m_tattooprojection on set 0, the head's UV0; upper body: hand_mr1_000_nude_full_tattooprojection on set 1, the upper body's UV1; legs: feet_mr1_000_nude_full_tattooprojection on set 1, the legs' UV1) is baked in that set's layout: the record UV is the texel's UV times the record matrix; a layer on the record's set reads it, a layer on another set takes that set of the projection mesh where the mesh's record set is the texel; then the layer's clip, fold and matrix as usual".into();
            if unprojected > 0 {
                rec["projection_mesh_missing_layers"] = unprojected.into();
            }
        }
        if !unknown.is_empty() {
            rec["not_in_catalogue"] = unknown.clone().into();
        }
        if tone.is_none() && layers.iter().all(|(l, _)| l.is_makeup()) {
            rec["makeup_layers_left_out"] = layers.len().into();
            rec["applied"] = false.into();
            st.decorations = Some(rec);
            continue;
        }
        let cached = out.exists() && !(o.force && crate::ttpf::first_write_this_run(&out));
        let made = if cached {
            Ok(crate::peddeco::PbrStats::default())
        } else {
            (|| -> anyhow::Result<crate::peddeco::PbrStats> {
                let img = image::open(&src)?.to_rgba8();
                let (w, h) = img.dimensions();
                let (target_w, target_h) = match space {
                    crate::peddeco::Space::BodyUpper => bake_wide_target_dims(w, h, 2, bake_res),
                    crate::peddeco::Space::SecondSet => bake_target_dims(w, h, bake_res),
                    crate::peddeco::Space::Part if udim_unfold => bake_wide_target_dims(w, h, 2, bake_res),
                    crate::peddeco::Space::Part | crate::peddeco::Space::Tiled2X => bake_target_dims(w, h, bake_res),
                };
                let _high_res_guard = high_res_bake_guard(target_w, target_h);
                let mut skin = crate::peddeco::Image { w, h, rgba: img.into_raw(), srgb: true };
                match space {
                    crate::peddeco::Space::BodyUpper => {
                        skin = if bake_res == 0 {
                            crate::peddeco::uv_layout(&skin, &triangles(si, 1))
                        } else {
                            crate::peddeco::uv_layout_to(&skin, &triangles(si, 1), target_w, target_h, 2)
                        };
                    }
                    crate::peddeco::Space::SecondSet => {
                        skin = if bake_res == 0 {
                            crate::peddeco::uv_layout_wide(&skin, &triangles(si, 1), 1)
                        } else {
                            crate::peddeco::uv_layout_to(&skin, &triangles(si, 1), target_w, target_h, 1)
                        };
                    }
                    crate::peddeco::Space::Part if udim_unfold => {
                        if bake_res == 0 {
                            skin = crate::peddeco::tile_image_2x_wide(&skin);
                        } else {
                            let half_w = (target_w / 2).max(1);
                            let half_rgba = resize_rgba_bilinear(&skin.rgba, skin.w, skin.h, half_w, target_h);
                            let half = crate::peddeco::Image { w: half_w, h: target_h, rgba: half_rgba, srgb: skin.srgb };
                            skin = crate::peddeco::tile_image_2x_wide(&half);
                        }
                    }
                    crate::peddeco::Space::Part | crate::peddeco::Space::Tiled2X => {
                        if (target_w, target_h) != (skin.w, skin.h) {
                            skin.rgba = resize_rgba_bilinear(&skin.rgba, skin.w, skin.h, target_w, target_h);
                            skin.w = target_w;
                            skin.h = target_h;
                        }
                    }
                }
                let caps: std::collections::HashMap<(crate::peddeco::Region, u32), Vec<u8>> = if capped == 0 {
                    std::collections::HashMap::new()
                } else {
                    let tris = region_corners(si, if second { 1 } else { 0 });
                    let want: std::collections::BTreeSet<(crate::peddeco::Region, u32)> = regions.iter().flatten().copied().collect();
                    want.into_iter().map(|(r, m)| ((r, m), crate::peddeco::region_cap(skin.w as usize, skin.h as usize, &tris, r, m))).collect()
                };
                let per_layer: Vec<Option<&[u8]>> = regions.iter().map(|x| x.and_then(|k| caps.get(&k)).map(|v| v.as_slice())).collect();
                // the texture's layout is the record set's: UV0 for a part
                // in its own UV, UV1 for the upper body and the legs
                let layout = if second { 1 } else { 0 };
                let mine = |p: &(u64, usize, usize)| p.1 == layout;
                let dilate_px = (8 * (skin.w.max(skin.h) / 2048).max(1)).min(16) as usize;
                let mut maps: HashMap<(u64, usize, usize), crate::peddeco::UvMap> = HashMap::new();
                for &(id, at, carry) in projected.iter().flatten().filter(|p| mine(p) && p.1 != p.2) {
                    let Some(Some(m)) = projections.get(&id) else { continue };
                    maps.entry((id, at, carry)).or_insert_with(|| {
                        let mut map = crate::peddeco::UvMap::new(skin.w as usize, skin.h as usize, &m.pairs(at, carry));
                        map.dilate_gutters(&m.at_tris(at), dilate_px);
                        map
                    });
                }
                // Garment prints on secondary UV sets (TEXCOORD_1 / TEXCOORD_2)
                // mapped onto the garment's UV0 fabric texture via its own mesh.
                let mut part_maps: HashMap<usize, crate::peddeco::UvMap> = HashMap::new();
                for &set in garment_uv.iter().flatten() {
                    part_maps.entry(set).or_insert_with(|| {
                        let mut t = garment_tris.get(&set).cloned().unwrap_or_else(|| triangles(si, set));
                        if udim_unfold {
                            for tri in &mut t {
                                for (uv0, _) in tri.iter_mut() {
                                    uv0[0] = crate::peddeco::unfold_udim_u(uv0[0]);
                                }
                            }
                        }
                        let at_tris: Vec<[[f32; 2]; 3]> = t.iter().map(|tri| [tri[0].0, tri[1].0, tri[2].0]).collect();
                        let mut map = crate::peddeco::UvMap::new(skin.w as usize, skin.h as usize, &t);
                        map.dilate_gutters(&at_tris, dilate_px);
                        map
                    });
                }
                // a projected layer without its mesh is left out (an empty map)
                let empty = crate::peddeco::UvMap { w: skin.w as usize, h: skin.h as usize, uv: vec![None; (skin.w * skin.h) as usize] };
                let per_uv: Vec<crate::peddeco::LayerUv> = projected
                    .iter()
                    .zip(&garment_uv)
                    .map(|(p, g)| match (p, g) {
                        (Some(k), _) if mine(k) && k.1 == k.2 => crate::peddeco::LayerUv::Own,
                        (Some(k), _) if mine(k) => crate::peddeco::LayerUv::Map(maps.get(k).unwrap_or(&empty)),
                        (_, Some(set)) => crate::peddeco::LayerUv::MappedRecord(part_maps.get(set).unwrap_or(&empty)),
                        _ => crate::peddeco::LayerUv::Space,
                    })
                    .collect();
                let load_linear = |p: &Path| -> Option<crate::peddeco::Image> {
                    let im = image::open(p).ok()?.to_rgba8();
                    let (iw, ih) = im.dimensions();
                    Some(crate::peddeco::Image { w: iw, h: ih, rgba: im.into_raw(), srgb: false })
                };
                let mut overlay = any_garment.then(|| vec![0u8; (skin.w as usize) * (skin.h as usize) * 4]);
                let mut nrm_synthesized = false;
                let mut nrm_img = nrm_paths.as_ref().and_then(|(_, nsrc, _)| match nsrc {
                    Some(p) => load_linear(p).map(|mut im| {
                        if udim_unfold {
                            if bake_res == 0 {
                                crate::peddeco::tile_image_2x_wide(&im)
                            } else {
                                let (ntw, nth) = bake_wide_target_dims(im.w, im.h, 2, bake_res);
                                let half_w = (ntw / 2).max(1);
                                let half_rgba = resize_normal_rgba(&im.rgba, im.w, im.h, half_w, nth);
                                let half = crate::peddeco::Image { w: half_w, h: nth, rgba: half_rgba, srgb: false };
                                crate::peddeco::tile_image_2x_wide(&half)
                            }
                        } else {
                            let (ntw, nth) = bake_target_dims(im.w, im.h, bake_res);
                            if (ntw, nth) != (im.w, im.h) {
                                im.rgba = resize_normal_rgba(&im.rgba, im.w, im.h, ntw, nth);
                                im.w = ntw;
                                im.h = nth;
                            }
                            im
                        }
                    }),
                    None => {
                        nrm_synthesized = true;
                        let mut rgba = vec![0u8; (skin.w as usize) * (skin.h as usize) * 4];
                        for px in rgba.chunks_exact_mut(4) {
                            px.copy_from_slice(&[128, 128, 255, 255]);
                        }
                        Some(crate::peddeco::Image { w: skin.w, h: skin.h, rgba, srgb: false })
                    }
                });
                let mut mr_synthesized = false;
                let mut mr_img = mr_paths.as_ref().and_then(|(_, msrc, _)| match msrc {
                    Some(p) => load_linear(p).map(|mut im| {
                        if udim_unfold {
                            if bake_res == 0 {
                                crate::peddeco::tile_image_2x_wide(&im)
                            } else {
                                let (mtw, mth) = bake_wide_target_dims(im.w, im.h, 2, bake_res);
                                let half_w = (mtw / 2).max(1);
                                let half_rgba = resize_rgba_bilinear(&im.rgba, im.w, im.h, half_w, mth);
                                let half = crate::peddeco::Image { w: half_w, h: mth, rgba: half_rgba, srgb: false };
                                crate::peddeco::tile_image_2x_wide(&half)
                            }
                        } else {
                            let (mtw, mth) = bake_target_dims(im.w, im.h, bake_res);
                            if (mtw, mth) != (im.w, im.h) {
                                im.rgba = resize_rgba_bilinear(&im.rgba, im.w, im.h, mtw, mth);
                                im.w = mtw;
                                im.h = mth;
                            }
                            im
                        }
                    }),
                    None => {
                        mr_synthesized = true;
                        let mut rgba = vec![0u8; (skin.w as usize) * (skin.h as usize) * 4];
                        for px in rgba.chunks_exact_mut(4) {
                            px.copy_from_slice(&[255, 217, 0, 255]);
                        }
                        Some(crate::peddeco::Image { w: skin.w, h: skin.h, rgba, srgb: false })
                    }
                });
                let mut spec_img = spec_paths.as_ref().and_then(|(_, ssrc, _)| {
                    load_linear(ssrc).map(|mut im| {
                        let (stw, sth) = bake_target_dims(im.w, im.h, bake_res);
                        if (stw, sth) != (im.w, im.h) {
                            im.rgba = resize_rgba_bilinear(&im.rgba, im.w, im.h, stw, sth);
                            im.w = stw;
                            im.h = sth;
                        }
                        im
                    })
                });
                let mut spec2_img = spec2_paths.as_ref().and_then(|(_, s2src, _)| {
                    load_linear(s2src).map(|mut im| {
                        // `speculartex2.G` carries discrete detail-atlas region IDs and MUST use Nearest.
                        let (s2w, s2h) = bake_target_dims(im.w, im.h, bake_res);
                        if (s2w, s2h) != (im.w, im.h) {
                            im.rgba = resize_rgba_nearest(&im.rgba, im.w, im.h, s2w, s2h);
                            im.w = s2w;
                            im.h = s2h;
                        }
                        im
                    })
                });
                let spec_target = if let Some(im) = mr_img.as_mut() {
                    Some(crate::peddeco::SpecTarget::GltfMetallicRoughness(im))
                } else {
                    spec_img.as_mut().map(crate::peddeco::SpecTarget::SkinSpec)
                };
                let stats = crate::peddeco::bake_pbr_mapped(
                    &mut skin,
                    crate::peddeco::PbrTargets {
                        overlay: overlay.as_deref_mut(),
                        normal: nrm_img.as_mut(),
                        spec: spec_target,
                        spec2: spec2_img.as_mut(),
                    },
                    &layers,
                    &per_layer,
                    &per_uv,
                    &decal,
                    tone,
                    bake_space,
                );
                texture::save_png(&out, &skin.rgba, skin.w, skin.h)?;
                if let Some(ov) = overlay.filter(|b| b.chunks_exact(4).any(|p| p[3] > 0)) {
                    let _ = texture::save_png(&ov_out, &ov, skin.w, skin.h);
                }
                if stats.normal_layers > 0 || (udim_unfold && !nrm_synthesized) {
                    if let (Some((_, _, nout)), Some(im)) = (&nrm_paths, &nrm_img) {
                        let changed = !nrm_synthesized || im.rgba.chunks_exact(4).any(|p| p[0] != 128 || p[1] != 128 || p[2] != 255);
                        if changed {
                            let _ = texture::save_png(nout, &im.rgba, im.w, im.h);
                        }
                    }
                }
                if stats.spec_layers > 0 || (udim_unfold && !mr_synthesized) {
                    if let (Some((_, _, mout)), Some(im)) = (&mr_paths, &mr_img) {
                        let changed = !mr_synthesized || im.rgba.chunks_exact(4).any(|p| p[1] != 217 || p[2] != 0);
                        if changed {
                            let _ = texture::save_png(mout, &im.rgba, im.w, im.h);
                        }
                    }
                    if let (Some((_, _, sout)), Some(im)) = (&spec_paths, &spec_img) {
                        let _ = texture::save_png(sout, &im.rgba, im.w, im.h);
                    }
                }
                if stats.spec2_layers > 0 {
                    if let (Some((_, _, s2out)), Some(im)) = (&spec2_paths, &spec2_img) {
                        let _ = texture::save_png(s2out, &im.rgba, im.w, im.h);
                    }
                }
                Ok(stats)
            })()
        };
        let done = match made {
            Ok(stats) => {
                if stats.skipped.missing > 0 {
                    rec["layers_without_decal"] = stats.skipped.missing.into();
                }
                if !cached {
                    rec["makeup_layers_left_out"] = stats.skipped.makeup.into();
                    rec["uncoloured_masks_left_out"] = stats.skipped.uncoloured_masks.into();
                    if stats.normal_layers > 0 {
                        rec["normal_layers"] = stats.normal_layers.into();
                    }
                    if stats.spec_layers > 0 {
                        rec["spec_layers"] = stats.spec_layers.into();
                    }
                    if stats.spec2_layers > 0 {
                        rec["spec2_layers"] = stats.spec2_layers.into();
                    }
                }
                true
            }
            Err(e) => {
                rec["error"] = e.to_string().into();
                false
            }
        };
        rec["applied"] = done.into();
        if done {
            st.base = Some(replace_uri_filename(&base, &out.file_name().unwrap().to_string_lossy()));
            rec["png"] = rel(&o.out, &out).into();
            if any_garment && ov_out.exists() {
                rec["overlay_png"] = rel(&o.out, &ov_out).into();
            }
            let mut any_pbr_written = false;
            if let Some((nrm_uri, _, nrm_out)) = &nrm_paths {
                if nrm_out.exists() {
                    let base_uri = nrm_uri.as_deref().unwrap_or(&base);
                    st.normal = Some(replace_uri_filename(base_uri, &nrm_out.file_name().unwrap().to_string_lossy()));
                    rec["normal_png"] = rel(&o.out, nrm_out).into();
                    any_pbr_written = true;
                }
            }
            if let Some((mr_uri, _, mr_out)) = &mr_paths {
                if mr_out.exists() {
                    let base_uri = mr_uri.as_deref().unwrap_or(&base);
                    st.metallic_roughness = Some(replace_uri_filename(base_uri, &mr_out.file_name().unwrap().to_string_lossy()));
                    rec["metallic_roughness_png"] = rel(&o.out, mr_out).into();
                    any_pbr_written = true;
                }
            }
            if let Some((ei, _, spec_out)) = &spec_paths {
                if spec_out.exists() {
                    let rel_p = rel(&o.out, spec_out);
                    st.entries[*ei]["png"] = rel_p.clone().into();
                    rec["spec_png"] = rel_p.into();
                    any_pbr_written = true;
                }
            }
            if let Some((ei, _, spec2_out)) = &spec2_paths {
                if spec2_out.exists() {
                    let rel_p = rel(&o.out, spec2_out);
                    st.entries[*ei]["png"] = rel_p.clone().into();
                    rec["spec2_png"] = rel_p.into();
                    any_pbr_written = true;
                }
            }
            if any_pbr_written {
                rec["pbr_rule"] = "PS_BakeDecorations multi-target PBR bake (UV0): SV_Target1 normal (textures[1] RG / CONST_NORMAL 0x00200000) rotated by UV Jacobian and blended via RNM (or linear replace for 0x8000 / flat 0x00200200); SV_Target2 spec/roughness (textures[2] / CONST_SPEC 0x00400000) linearly lerped into skin speculartex (R translucency, G roughness, B occlusion) or garment glTF metallicRoughness (G roughness, B metallic from RT2.R); SV_Target4 speculartex2 (textures[4] / CONST_SPEC2 0x01000000) linearly lerped on R/B with discrete overwrite on G (detail-atlas region ID)".into();
            }
            if second {
                st.base_uv = 1;
            }
            if udim_unfold {
                udim_unfolded.push(si);
                rec["udim_unfolded"] = true.into();
            }
        }
        st.decorations = Some(rec);
    }
    udim_unfolded
}

/// Whether `ExportOptions::part_skins` should inject/replace the albedo texture
/// on `shader_hash` of `drawable_name`: always when the shader has no stored
/// albedo, and also on ped eye drawables (`*_eyes*`) using `ped_standard_eye*`
/// shaders, whose drawables bind a default iris texture that per-ped wardrobe
/// eye items override.
pub(crate) fn should_apply_part_skin(drawable_name: &str, shader_hash: &str, has_albedo: bool) -> bool {
    if !has_albedo {
        return true;
    }
    drawable_name.to_ascii_lowercase().contains("_eyes") && crate::skinspec::is_eye_shader(shader_hash)
}

/// Resolve the best stored normal hash from a `part_skins` `(albedo, normal)` list:
/// prefer an entry matching `alb`, then fall back to the first stored non-zero
/// parent-state normal in `list` (when a child state overrides `Albedo` with `Normal = 0`).
pub(crate) fn resolve_part_skin_normal(alb: u64, list: &[(u64, u64)], has_tex: impl Fn(u64) -> bool) -> u64 {
    list.iter()
        .find(|s| s.0 == alb && s.1 != 0 && has_tex(s.1))
        .or_else(|| list.iter().find(|s| s.1 != 0 && has_tex(s.1)))
        .map_or(0, |s| s.1)
}

/// True when a `ped_standard_head*` shader that already binds a stored
/// `diffusetex` still lacks a stored `bumptex`, `speculartex`, or `speculartex2`.
pub(crate) fn head_needs_spec_or_normal_fill(s: &crate::drawable::Shader, has_tex: impl Fn(&crate::drawable::TexRef) -> bool) -> bool {
    if !crate::skinspec::HEAD_SHADERS.contains(&s.name_hash.as_str()) {
        return false;
    }
    let has_slot = |slot: &str| s.textures.iter().any(|t| t.param_hash == slot && has_tex(t));
    !has_slot("1e77bf4c")
        || !has_slot(crate::skinspec::SLOT_SPEC)
        || !has_slot(crate::skinspec::SLOT_SPEC2)
}

/// Ped heads bind no textures: add the face (albedo and normal map) chosen
/// by `headskin` to their texture-less shaders, with the choice record for
/// model.json. None when not a head.
fn head_skin_shaders(a: &ArchiveInfo, e: &Entry, shaders: &[crate::drawable::Shader], o: &ExportOptions, item: &mut ExportedItem) -> Option<(Vec<crate::drawable::Shader>, serde_json::Value)> {
    let name = e.name.as_deref()?;
    let tex = |param_hash: &str, h: u64| crate::drawable::TexRef { param: 0, param_hash: param_hash.into(), hash64: format!("{h:016x}"), hash32: String::new() };
    // the keyed textures of the face's preset (wrinkle region masks, face
    // region mask ...): no shader slot is known for them, so each goes in
    // under its key as the parameter hash. Then the undecoded face map the
    // face's material record pairs with its normal map (`skinspec`), under
    // its record key, raw.
    let extras = |albedo: u64, normal: u64| -> Vec<(u32, u64)> {
        if !crate::headskin::is_head(name) {
            return Vec::new();
        }
        let mut v = crate::headskin::get(&game_root(a)).map(|t| t.extras_of(albedo).to_vec()).unwrap_or_default();
        if let Some(&m) = crate::skinspec::face_maps(&game_root(a)).ok().and_then(|t| t.get(&normal)) {
            v.push((crate::skinspec::KEY_FACE_MAP, m));
        }
        v
    };
    let extras_json = |albedo: u64, normal: u64| -> serde_json::Value {
        let set = crate::ttpf::global(&game_root(a));
        extras(albedo, normal)
            .iter()
            .map(|&(k, h)| {
                let mut x = serde_json::json!({"key": format!("{k:08x}"), "texture": format!("{h:016x}"), "in_game_files": set.get(h).is_some(), "what": crate::material::slot_role(&format!("{k:08x}"))});
                if k == crate::skinspec::KEY_FACE_MAP {
                    x["decoded"] = true.into();
                    x["shader_slot"] = "materialctexture".into();
                    x["paired_with"] = serde_json::json!({"key": format!("{:08x}", crate::skinspec::KEY_FACE_NORMAL), "texture": format!("{normal:016x}"), "is": "this face's normal map"});
                }
                x
            })
            .collect()
    };
    // the face the outfit item names, on every shader without a colour texture
    if let Some(list) = o.part_skins.get(&name.to_ascii_lowercase()) {
        let set = crate::ttpf::global(&game_root(a));
        // a shader has its colour texture when the one it binds is in a store
        let stored = |t: &crate::drawable::TexRef| u64::from_str_radix(&t.hash64, 16).is_ok_and(|h| set.get(h).is_some());
        let has_albedo = |s: &crate::drawable::Shader| s.textures.iter().any(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str()) && stored(t));
        let any_muv = shaders.iter().any(|s| crate::fabric::is_muv_shader(&s.name_hash));
        // Non-preset `ped_standard_*muv*` wearables (e.g. jewellery/bracelets
        // with `GarmentPreset == 0` whose drawable binds a generic noise
        // `speculartex` and a 4x4 flat placeholder `bumptex`) carry their real
        // packed shade/alpha map in `Asset.Albedo`, tangent normal in
        // `Asset.Normal`, and metallic/roughness spec map in `Asset.Material`
        // (`skinspec`). Inject them into `speculartex` + `bumptex` so both
        // `bake_ped_tint` and glTF PBR metallicRoughness render them cleanly.
        let low_name = name.to_ascii_lowercase();
        let has_preset = o.part_presets.contains_key(&low_name);
        if any_muv && !shaders.iter().any(|s| crate::skinspec::is_skin_shader(&s.name_hash)) {
            let is_all_placeholder_muv = |s: &crate::drawable::Shader| {
                crate::fabric::is_muv_shader(&s.name_hash) && !s.textures.iter().any(stored)
            };
            let any_placeholder_muv = shaders.iter().any(is_all_placeholder_muv);
            let slot_is_placeholder = |s: &crate::drawable::Shader, param: &str| {
                s.textures
                    .iter()
                    .find(|t| t.param_hash == param)
                    .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
                    .and_then(|h| set.get(h))
                    .is_none_or(|(_, t)| t.width <= 8 && t.height <= 8)
            };
            let is_srgb_painted_tex = |h: u64| {
                !crate::clothskin::is_placeholder_albedo(h)
                    && set.get(h).is_some_and(|(_, t)| {
                        crate::clothskin::is_srgb_format(t.dxgi_format) && t.width > 8 && t.height > 8
                    })
            };
            let needs_muv_inject = |s: &crate::drawable::Shader| {
                crate::fabric::is_muv_shader(&s.name_hash)
                    && (slot_is_placeholder(s, "1e77bf4c") || slot_is_placeholder(s, crate::skinspec::SLOT_SPEC))
            };
            // Preset MUV wearables: inspect only the item's own `skins[0]`
            // (never parent fallback `skins[1..]`) for a ready-painted `*_SRGB > 8x8`
            // diffuse, and on all-placeholder MUV drawables also allow linear
            // packed shade/spec/normal injection so selecting a preset variation
            // does not leave every slot at placeholder textures.
            // Non-preset MUV wearables: bind a stored `*_SRGB > 8x8` diffuse
            // directly even when `bumptex`/`speculartex` are non-placeholders, or
            // fall back to linear packed shade/alpha injection (`needs_muv_inject`).
            let srgb_skin = if has_preset {
                list.first().filter(|&&(alb, _)| is_srgb_painted_tex(alb))
            } else {
                list.iter().find(|&&(alb, _)| is_srgb_painted_tex(alb))
            };
            let real_skin = if let Some(s) = srgb_skin {
                Some((s, true))
            } else if part_skin_allows_linear_muv(has_preset, any_placeholder_muv) {
                list.iter()
                    .find(|&&(alb, _)| !crate::clothskin::is_placeholder_albedo(alb) && set.get(alb).is_some())
                    .map(|s| (s, false))
            } else {
                None
            };
            let target_shader = |s: &crate::drawable::Shader, is_srgb: bool| {
                if is_srgb {
                    crate::fabric::is_muv_shader(&s.name_hash) && !has_albedo(s)
                } else if has_preset {
                    is_all_placeholder_muv(s)
                } else {
                    needs_muv_inject(s)
                }
            };
            if let Some((&(alb, _), is_srgb)) = real_skin {
                if shaders.iter().any(|s| target_shader(s, is_srgb)) {
                    // Child states often override `Albedo` with `Normal = 0`,
                    // inheriting the BC5 normal map from their parent state entry.
                    let nrm = list
                        .iter()
                        .find(|s| s.0 == alb && !crate::clothskin::is_placeholder_normal(s.1) && set.get(s.1).is_some())
                        .or_else(|| list.iter().find(|s| !crate::clothskin::is_placeholder_normal(s.1) && set.get(s.1).is_some()))
                        .map_or(0, |s| s.1);
                    let spec = crate::skinspec::get(&game_root(a)).ok().and_then(|t| t.of_albedo(alb));
                    let cs_fallback = crate::clothskin::get(&game_root(a)).ok().and_then(|t| t.of_drawable(name));
                    let eff_spec = spec
                        .map(|sp| sp.spec)
                        .filter(|&h| h != 0 && set.get(h).is_some())
                        .or_else(|| cs_fallback.map(|c| c.spec).filter(|&h| h != 0 && set.get(h).is_some()))
                        .unwrap_or(0);
                    let eff_spec2 = spec
                        .map(|sp| sp.spec2)
                        .filter(|&h| h != 0 && set.get(h).is_some())
                        .or_else(|| cs_fallback.map(|c| c.spec2).filter(|&h| h != 0 && set.get(h).is_some()))
                        .unwrap_or(0);
                    let nrm = if nrm != 0 && set.get(nrm).is_some() {
                        nrm
                    } else {
                        cs_fallback
                            .map(|c| c.normal)
                            .filter(|&h| h != 0 && set.get(h).is_some())
                            .unwrap_or(0)
                    };
                    let shade_h = if !is_srgb && has_preset {
                        if eff_spec != 0 { eff_spec } else { alb }
                    } else {
                        alb
                    };
                    let sh = shaders
                        .iter()
                        .map(|s| {
                            let mut s = s.clone();
                            if target_shader(&s, is_srgb) {
                                if is_srgb {
                                    // Ready-painted sRGB albedo (e.g. novelty masks,
                                    // non-preset patterned garments): bind directly as
                                    // `diffusetex` rather than tint-masking or fabric-baking.
                                    s.textures.retain(|t| !ALBEDO_PARAMS.contains(&t.param_hash.as_str()));
                                    s.textures.push(tex(ALBEDO_PARAMS[0], alb));
                                    if eff_spec != 0 && slot_is_placeholder(&s, crate::skinspec::SLOT_SPEC) {
                                        s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC);
                                        s.textures.push(tex(crate::skinspec::SLOT_SPEC, eff_spec));
                                    }
                                    if eff_spec2 != 0 && slot_is_placeholder(&s, crate::skinspec::SLOT_SPEC2) {
                                        s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC2);
                                        s.textures.push(tex(crate::skinspec::SLOT_SPEC2, eff_spec2));
                                    }
                                } else {
                                    s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC);
                                    s.textures.push(tex(crate::skinspec::SLOT_SPEC, shade_h));
                                    if eff_spec2 != 0 && slot_is_placeholder(&s, crate::skinspec::SLOT_SPEC2) {
                                        s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC2);
                                        s.textures.push(tex(crate::skinspec::SLOT_SPEC2, eff_spec2));
                                    }
                                }
                                if nrm != 0 && set.get(nrm).is_some() && slot_is_placeholder(&s, "1e77bf4c") {
                                    s.textures.retain(|t| t.param_hash != "1e77bf4c");
                                    s.textures.push(tex("1e77bf4c", nrm));
                                }
                            }
                            s
                        })
                        .collect();
                    let mut rec = serde_json::json!({
                        "source": if has_preset { "outfit item (muv painted albedo)" } else { "outfit item (muv accessory)" },
                        "group": "",
                        "index": 0,
                        "count": 1,
                        "albedo": format!("{alb:016x}"),
                        "normal": format!("{nrm:016x}"),
                        "srgb_painted": is_srgb,
                    });
                    let spec_is_drawable_muv_curvature = |h: u64| {
                        let hex = format!("{h:016x}");
                        shaders.iter().any(|s| {
                            crate::fabric::is_muv_shader(&s.name_hash)
                                && s.textures.iter().any(|t| t.param_hash == crate::skinspec::SLOT_SPEC && t.hash64 == hex)
                                && !slot_is_placeholder(s, crate::skinspec::SLOT_SPEC)
                        })
                    };
                    if eff_spec != 0 || eff_spec2 != 0 {
                        if eff_spec != 0
                            && (is_srgb || (!has_preset && eff_spec != shade_h))
                            && !spec_is_drawable_muv_curvature(eff_spec)
                        {
                            rec["muv_pbr_spec"] = format!("{eff_spec:016x}").into();
                        }
                        rec["spec"] = serde_json::json!({
                            "material": format!("{:016x}", spec.map_or(cs_fallback.map_or(0, |c| c.material), |sp| sp.material)),
                            "speculartex": format!("{eff_spec:016x}"),
                            "speculartex2": format!("{eff_spec2:016x}"),
                        });
                    }
                    return Some((sh, rec));
                }
            }
            // If all-placeholder MUV shaders still have no injected textures, fall
            // through to `cloth_skins` below so placeholder slots still get populated.
            if !any_placeholder_muv {
                return None;
            }
        } else {
            let can_apply_skin = |s: &crate::drawable::Shader| should_apply_part_skin(name, &s.name_hash, has_albedo(s));
            let needs_head_fill = |s: &crate::drawable::Shader| head_needs_spec_or_normal_fill(s, stored);
            if let (Some(&(alb, _)), true) = (
                list.iter().find(|s| set.get(s.0).is_some()),
                shaders.iter().any(|s| can_apply_skin(s) || needs_head_fill(s)),
            ) {
                // Body/head child states may override `Albedo` with `Normal = 0`,
                // inheriting their normal from a parent entry in `list` (or `headskin`).
                let mut nrm = resolve_part_skin_normal(alb, list, |h| set.get(h).is_some());
                if nrm == 0 && crate::headskin::is_head(name) {
                    nrm = crate::headskin::get(&game_root(a))
                        .ok()
                        .and_then(|t| t.choose(name, o.head_skin, |h| set.get(h).is_some()))
                        .map(|c| c.skin.normal)
                        .filter(|&h| h != 0 && set.get(h).is_some())
                        .unwrap_or(0);
                }
                // the spec maps of the item's material asset (`skinspec`), for
                // the slots the shader has whose bound texture is in no store
                let spec = crate::skinspec::get(&game_root(a)).ok().and_then(|t| t.of_albedo(alb));
                let put_spec = |s: &mut crate::drawable::Shader, sp_opt: Option<crate::skinspec::Spec>| {
                    let Some(sp) = sp_opt else { return };
                    let head_sh = crate::skinspec::HEAD_SHADERS.contains(&s.name_hash.as_str());
                    for (slot, h) in [(crate::skinspec::SLOT_SPEC, sp.spec), (crate::skinspec::SLOT_SPEC2, sp.spec2)] {
                        let can_inject = if head_sh {
                            !s.textures.iter().any(|t| t.param_hash == slot && stored(t))
                        } else {
                            s.textures.iter().any(|t| t.param_hash == slot && !stored(t))
                        };
                        if h != 0 && set.get(h).is_some() && can_inject {
                            s.textures.retain(|t| t.param_hash != slot);
                            s.textures.push(tex(slot, h));
                        }
                    }
                };
                let sh = shaders
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        if can_apply_skin(&s) {
                            s.textures.retain(|t| !ALBEDO_PARAMS.contains(&t.param_hash.as_str()));
                            s.textures.push(tex(ALBEDO_PARAMS[0], alb));
                            // the item's normal map over the mesh's: the mesh binds a smooth
                            // generic body, the items the character's own (muscle, ribs, age)
                            if nrm != 0 && set.get(nrm).is_some() {
                                s.textures.retain(|t| t.param_hash != "1e77bf4c");
                                s.textures.push(tex("1e77bf4c", nrm));
                            }
                            s.textures.extend(extras(alb, nrm).iter().map(|&(k, h)| tex(&format!("{k:08x}"), h)));
                            put_spec(&mut s, spec);
                        } else if needs_head_fill(&s) {
                            // Head drawables that already bind `diffusetex` directly may still omit
                            // still need missing `bumptex`, `speculartex`, `speculartex2`, and face extras.
                            let bound_alb = s
                                .textures
                                .iter()
                                .find(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str()) && stored(t))
                                .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
                                .unwrap_or(alb);
                            let bound_nrm = s
                                .textures
                                .iter()
                                .find(|t| t.param_hash == "1e77bf4c" && stored(t))
                                .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
                                .unwrap_or(nrm);
                            if nrm != 0 && set.get(nrm).is_some() && !s.textures.iter().any(|t| t.param_hash == "1e77bf4c" && stored(t)) {
                                s.textures.retain(|t| t.param_hash != "1e77bf4c");
                                s.textures.push(tex("1e77bf4c", nrm));
                            }
                            let head_spec = crate::skinspec::get(&game_root(a))
                                .ok()
                                .and_then(|t| t.of_albedo(bound_alb))
                                .or(spec);
                            put_spec(&mut s, head_spec);
                            for (k, h) in extras(bound_alb, bound_nrm) {
                                let kh = format!("{k:08x}");
                                if !s.textures.iter().any(|t| t.param_hash == kh) {
                                    s.textures.push(tex(&kh, h));
                                }
                            }
                        }
                        s
                    })
                    .collect();
                let mut rec = serde_json::json!({"source": "outfit item", "group": "", "index": 0, "count": 1, "albedo": format!("{alb:016x}"), "normal": format!("{nrm:016x}"), "extra_textures": extras_json(alb, nrm)});
                if let Some(sp) = spec {
                    rec["spec"] = serde_json::json!({
                        "material": format!("{:016x}", sp.material),
                        "speculartex": format!("{:016x}", sp.spec),
                        "speculartex2": format!("{:016x}", sp.spec2),
                        "in_game_files": [set.get(sp.spec).is_some(), set.get(sp.spec2).is_some()],
                        "note": "the spec maps of the wardrobe state's material asset (skinspec), put in the shader's speculartex (c6f46e79) and speculartex2 (739e3d0d) slots where the mesh binds a texture that is in no store. Channels (skin pixel program): speculartex R translucency mask, G roughness, B occlusion; speculartex2 R detail strength mask, G skin region (high nibble) that picks the detail atlas layer. The maps are as stored."
                    });
                }
                return Some((sh, rec));
            }
        }
    }
    // A head needs a face when no shader has a colour texture that is in a
    // store: heads that bind nothing, and heads that name a face texture the
    // install does not have.
    let set = crate::ttpf::global(&game_root(a));
    let stored = |t: &crate::drawable::TexRef| u64::from_str_radix(&t.hash64, 16).is_ok_and(|h| set.get(h).is_some());
    let has_albedo = |s: &crate::drawable::Shader| s.textures.iter().any(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str()) && stored(t));
    // Standalone `ped_standard_*muv*` clothing/accessory drawables:
    // - All-placeholder drawables (`5d7a3a87cc19967d` in every slot, e.g.
    //   `masksnovelty_mr1_005_hc_un_full`): resolve textures, normal map,
    //   material spec, and default tint/preset from `cloth_skins`.
    // - Non-placeholder drawables missing an albedo (e.g. novelty mascot masks
    //   like `masksnovelty_mr1_060_hc_un_full` that bind their own curvature
    //   `speculartex`/`bumptex`): apply `cloth_skins` when the catalog entry
    //   carries a ready-painted sRGB albedo, injecting `diffusetex` and
    //   exposing `muv_pbr_spec` without overwriting non-placeholder shader slots.
    let is_all_placeholder_muv = |s: &crate::drawable::Shader| {
        crate::fabric::is_muv_shader(&s.name_hash) && !s.textures.iter().any(stored)
    };
    let can_srgb_muv = |s: &crate::drawable::Shader| {
        crate::fabric::is_muv_shader(&s.name_hash) && !has_albedo(s)
    };
    let slot_is_placeholder = |s: &crate::drawable::Shader, param: &str| {
        s.textures
            .iter()
            .find(|t| t.param_hash == param)
            .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
            .and_then(|h| set.get(h))
            .is_none_or(|(_, t)| t.width <= 8 && t.height <= 8)
    };
    let low_name = name.to_ascii_lowercase();
    let has_outfit_style = o.part_presets.contains_key(name)
        || o.part_presets.contains_key(&low_name)
        || o.part_colours.contains_key(name)
        || o.part_colours.contains_key(&low_name)
        || o.part_flat_colours.contains_key(name)
        || o.part_flat_colours.contains_key(&low_name)
        || o.ped_tints.contains_key(name)
        || o.ped_tints.contains_key(&low_name);
    let any_placeholder_muv = shaders.iter().any(is_all_placeholder_muv);
    let any_unpainted_muv = shaders.iter().any(can_srgb_muv);
    if !crate::headskin::is_head(name) && clothskin_should_run(has_outfit_style, any_placeholder_muv, any_unpainted_muv) {
        if let Some(cs) = crate::clothskin::get(&game_root(a)).ok().and_then(|t| t.of_drawable(name)) {
            let has_tex = |h: u64| h != 0 && set.get(h).is_some();
            // When an outfit/catalog variation supplies its own preset/tint/colour
            // on an all-placeholder MUV drawable, only fill the missing placeholder
            // spec/normal/spec2 slots — never overwrite the variation's styling with
            // `cloth_skins`'s default sRGB albedo, preset, tint, or flat colour.
            let srgb_albedo = !has_outfit_style && cs.srgb_painted && has_tex(cs.albedo);
            let shade_h = if !srgb_albedo {
                if cs.preset != 0 || has_outfit_style {
                    if has_tex(cs.spec) { cs.spec } else if has_tex(cs.albedo) { cs.albedo } else { 0 }
                } else if has_tex(cs.albedo) {
                    cs.albedo
                } else if has_tex(cs.spec) {
                    cs.spec
                } else {
                    0
                }
            } else {
                0
            };
            if clothskin_applies(any_placeholder_muv, any_unpainted_muv, srgb_albedo)
                && (srgb_albedo || shade_h != 0 || has_tex(cs.normal) || has_tex(cs.spec2))
            {
                let sh = shaders
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        let placeholder = is_all_placeholder_muv(&s);
                        if placeholder || (srgb_albedo && can_srgb_muv(&s)) {
                            if srgb_albedo {
                                s.textures.retain(|t| !ALBEDO_PARAMS.contains(&t.param_hash.as_str()));
                                s.textures.push(tex(ALBEDO_PARAMS[0], cs.albedo));
                                if has_tex(cs.spec) && slot_is_placeholder(&s, crate::skinspec::SLOT_SPEC) {
                                    s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC);
                                    s.textures.push(tex(crate::skinspec::SLOT_SPEC, cs.spec));
                                }
                            } else if placeholder && shade_h != 0 {
                                s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC);
                                s.textures.push(tex(crate::skinspec::SLOT_SPEC, shade_h));
                            }
                            if has_tex(cs.spec2) && (placeholder || slot_is_placeholder(&s, crate::skinspec::SLOT_SPEC2)) {
                                s.textures.retain(|t| t.param_hash != crate::skinspec::SLOT_SPEC2);
                                s.textures.push(tex(crate::skinspec::SLOT_SPEC2, cs.spec2));
                            }
                            if has_tex(cs.normal) && (placeholder || slot_is_placeholder(&s, "1e77bf4c")) {
                                s.textures.retain(|t| t.param_hash != "1e77bf4c");
                                s.textures.push(tex("1e77bf4c", cs.normal));
                            }
                        }
                        s
                    })
                    .collect();
                let mut rec = serde_json::json!({
                    "source": if cs.from_pso { "cloth_skins (PSO catalog)" } else { "cloth_skins (wardrobe)" },
                    "kit": format!("{:08x}", cs.kit),
                    "albedo": format!("{:016x}", cs.albedo),
                    "normal": format!("{:016x}", cs.normal),
                    "srgb_painted": srgb_albedo,
                });
                if !has_outfit_style && cs.preset != 0 && !srgb_albedo {
                    rec["cloth_preset"] = serde_json::json!(cs.preset);
                }
                let spec_is_drawable_muv_curvature = |h: u64| {
                    let hex = format!("{h:016x}");
                    shaders.iter().any(|s| {
                        crate::fabric::is_muv_shader(&s.name_hash)
                            && s.textures.iter().any(|t| t.param_hash == crate::skinspec::SLOT_SPEC && t.hash64 == hex)
                            && !slot_is_placeholder(s, crate::skinspec::SLOT_SPEC)
                    })
                };
                if has_tex(cs.spec)
                    && (srgb_albedo || (!has_outfit_style && cs.preset == 0 && cs.spec != shade_h))
                    && !spec_is_drawable_muv_curvature(cs.spec)
                {
                    rec["muv_pbr_spec"] = format!("{:016x}", cs.spec).into();
                }
                if cs.material != 0 || has_tex(cs.spec) || has_tex(cs.spec2) {
                    rec["spec"] = serde_json::json!({
                        "material": format!("{:016x}", cs.material),
                        "speculartex": format!("{:016x}", cs.spec),
                        "speculartex2": format!("{:016x}", cs.spec2),
                    });
                }
                if !has_outfit_style && cs.has_tint() && !srgb_albedo {
                    rec["cloth_tint"] = serde_json::json!({"palette": cs.palette, "rows": cs.rows});
                }
                if !has_outfit_style {
                    if let Some(fc) = cs.flat_colour.filter(|_| !srgb_albedo) {
                        rec["cloth_flat_colour"] = serde_json::json!(fc);
                    }
                }
                return Some((sh, rec));
            }
        }
        return None;
    }
    if !crate::headskin::is_head(name) {
        return None;
    }
    if shaders.iter().any(has_albedo) {
        // Standalone head drawables that already bind `diffusetex` directly still
        // need missing `bumptex`, `speculartex`, `speculartex2`, and face extras.
        if !shaders.iter().any(|s| head_needs_spec_or_normal_fill(s, stored)) {
            return None;
        }
        let fallback_nrm = crate::headskin::get(&game_root(a))
            .ok()
            .and_then(|t| t.choose(name, o.head_skin, |h| set.get(h).is_some()))
            .map(|c| c.skin.normal)
            .filter(|&h| h != 0 && set.get(h).is_some())
            .unwrap_or(0);
        let mut filled_alb = 0u64;
        let mut filled_nrm = 0u64;
        let sh = shaders
            .iter()
            .map(|s| {
                let mut s = s.clone();
                if head_needs_spec_or_normal_fill(&s, stored) {
                    let bound_alb = s
                        .textures
                        .iter()
                        .find(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str()) && stored(t))
                        .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
                        .unwrap_or(0);
                    let mut bound_nrm = s
                        .textures
                        .iter()
                        .find(|t| t.param_hash == "1e77bf4c" && stored(t))
                        .and_then(|t| u64::from_str_radix(&t.hash64, 16).ok())
                        .unwrap_or(0);
                    if bound_nrm == 0 && fallback_nrm != 0 {
                        s.textures.retain(|t| t.param_hash != "1e77bf4c");
                        s.textures.push(tex("1e77bf4c", fallback_nrm));
                        bound_nrm = fallback_nrm;
                    }
                    if bound_alb != 0 {
                        if let Some(sp) = crate::skinspec::get(&game_root(a)).ok().and_then(|t| t.of_albedo(bound_alb)) {
                            for (slot, h) in [(crate::skinspec::SLOT_SPEC, sp.spec), (crate::skinspec::SLOT_SPEC2, sp.spec2)] {
                                if h != 0 && set.get(h).is_some() && !s.textures.iter().any(|t| t.param_hash == slot && stored(t)) {
                                    s.textures.retain(|t| t.param_hash != slot);
                                    s.textures.push(tex(slot, h));
                                }
                            }
                        }
                        for (k, h) in extras(bound_alb, bound_nrm) {
                            let kh = format!("{k:08x}");
                            if !s.textures.iter().any(|t| t.param_hash == kh) {
                                s.textures.push(tex(&kh, h));
                            }
                        }
                    }
                    filled_alb = bound_alb;
                    filled_nrm = bound_nrm;
                }
                s
            })
            .collect();
        let rec = serde_json::json!({"source": "bound head (spec/normal fill)", "group": "", "index": 0, "count": 1, "albedo": format!("{filled_alb:016x}"), "normal": format!("{filled_nrm:016x}"), "extra_textures": extras_json(filled_alb, filled_nrm)});
        return Some((sh, rec));
    }
    let t = match crate::headskin::get(&game_root(a)) {
        Ok(t) => t,
        Err(err) => {
            item.warnings.push(format!("head skin: {err}"));
            return None;
        }
    };
    let Some(c) = t.choose(name, o.head_skin, |h| set.get(h).is_some()) else {
        item.warnings.push("head skin: no face texture found".into());
        return None;
    };
    let rec = serde_json::json!({"source": c.source, "group": c.group, "index": c.index, "count": c.count, "albedo": format!("{:016x}", c.skin.albedo), "normal": format!("{:016x}", c.skin.normal), "extra_textures": extras_json(c.skin.albedo, c.skin.normal)});
    let sh = shaders
        .iter()
        .map(|s| {
            let mut s = s.clone();
            // only the skin shaders: those that name a colour texture slot, or nothing at all
            if s.textures.is_empty() || s.textures.iter().any(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str())) {
                s.textures.retain(|t| !ALBEDO_PARAMS.contains(&t.param_hash.as_str()));
                s.textures.push(tex(ALBEDO_PARAMS[0], c.skin.albedo));
                if c.skin.normal != 0 && !s.textures.iter().any(|t| t.param_hash == "1e77bf4c" && stored(t)) {
                    s.textures.retain(|t| t.param_hash != "1e77bf4c");
                    s.textures.push(tex("1e77bf4c", c.skin.normal));
                }
                s.textures.extend(extras(c.skin.albedo, c.skin.normal).iter().map(|&(k, h)| tex(&format!("{k:08x}"), h)));
                // the face's material asset spec maps (heads bind no textures of their own)
                if let Some(sp) = crate::skinspec::get(&game_root(a)).ok().and_then(|t| t.of_albedo(c.skin.albedo)) {
                    let head_sh = crate::skinspec::HEAD_SHADERS.contains(&s.name_hash.as_str());
                    for (slot, h) in [(crate::skinspec::SLOT_SPEC, sp.spec), (crate::skinspec::SLOT_SPEC2, sp.spec2)] {
                        let can_inject = if head_sh {
                            !s.textures.iter().any(|t| t.param_hash == slot && stored(t))
                        } else {
                            s.textures.iter().any(|t| t.param_hash == slot && !stored(t))
                        };
                        if h != 0 && set.get(h).is_some() && can_inject {
                            s.textures.retain(|t| t.param_hash != slot);
                            s.textures.push(tex(slot, h));
                        }
                    }
                }
            }
            s
        })
        .collect();
    Some((sh, rec))
}

/// Shaders of an animal part with the colour texture of its material preset
/// (`partskin`), where the drawable's own one is in no store or is a tint
/// mask (a linear format), with the choice record for model.json and per-shader
/// `(palette, rows)` tints to bake when the chosen preset is a tint mask.
fn part_skin_shaders(
    a: &ArchiveInfo,
    e: &Entry,
    shaders: &[crate::drawable::Shader],
    o: &ExportOptions,
    item: &mut ExportedItem,
) -> Option<(Vec<crate::drawable::Shader>, serde_json::Value, Vec<Option<(u32, [u8; 3])>>)> {
    let name = e.name.as_deref()?;
    crate::partskin::animal_root(name)?;
    let set = crate::ttpf::global(&game_root(a));
    let painted = |h: u64| set.get(h).is_some_and(|(_, t)| matches!(t.dxgi_format, 29 | 72 | 75 | 78 | 91 | 99));
    let bound = |s: &crate::drawable::Shader| s.textures.iter().find(|t| ALBEDO_PARAMS.contains(&t.param_hash.as_str())).and_then(|t| u64::from_str_radix(&t.hash64, 16).ok());
    if o.animal_coat == 0 && !shaders.iter().any(|s| bound(s).is_some_and(|h| !painted(h))) {
        return None;
    }
    let t = match crate::partskin::get(&game_root(a)) {
        Ok(t) => t,
        Err(err) => {
            item.warnings.push(format!("part skin: {err}"));
            return None;
        }
    };
    let pals = crate::pedtint::palettes(&game_root(a)).ok();
    let tintable = |p: &crate::partskin::Preset| {
        !p.untinted()
            && p.tint[0] != 255
            && set.get(p.albedo).is_some()
            && pals.as_ref().is_some_and(|ps| ps.contains_key(&p.palette))
    };
    let mut recs = Vec::new();
    let mut tints = Vec::with_capacity(shaders.len());
    let sh = shaders
        .iter()
        .map(|s| {
            let mut s = s.clone();
            let Some(b) = bound(&s).filter(|&h| o.animal_coat > 0 || !painted(h)) else {
                tints.push(None);
                return s;
            };
            let Some(c) = t.choose_skin_index(name, b, painted, tintable, o.animal_coat) else {
                tints.push(None);
                return s;
            };
            tints.push(c.tinted.then_some((c.palette, c.tint)));
            for tx in s.textures.iter_mut() {
                let new = if ALBEDO_PARAMS.contains(&tx.param_hash.as_str()) {
                    c.albedo
                } else if tx.param_hash == "1e77bf4c" && c.normal != 0 && set.get(c.normal).is_some() {
                    c.normal
                } else {
                    continue;
                };
                tx.hash64 = format!("{new:016x}");
                tx.hash32 = String::new();
            }
            recs.push(serde_json::json!({
                "shader": s.index, "preset": format!("{:08x}", c.preset), "slot_source": c.slot_source, "slot_presets": c.count,
                "index": c.index, "usable_presets": c.usable,
                "albedo": format!("{:016x}", c.albedo), "normal": format!("{:016x}", c.normal), "replaced": format!("{b:016x}"),
                "replaced_was": if painted(b) { "painted (variation selected)" } else if set.get(b).is_some() { "a tint mask (linear format)" } else { "in no store" },
                "tint": c.tint, "tint_palette": format!("{:08x}", c.palette),
                "tint_baked": c.tinted,
            }));
            s
        })
        .collect();
    if recs.is_empty() {
        if o.animal_coat == 0 {
            item.warnings.push("part skin: no preset with a painted or tint-mask colour texture for this part".into());
        }
        return None;
    }
    Some((sh, serde_json::json!({"preset": recs[0]["preset"], "index": recs[0]["index"], "count": recs[0]["usable_presets"], "shaders": recs}), tints))
}

/// Skin joints for a drawable. Normally the drawable's own skeleton, bone k =
/// joint k. Ped clothing (models with a bone palette that names the
/// drawable's own bones) and ped heads (no skeleton of their own, palette
/// bones in the shared skeleton) index the palette instead; the joint list is
/// then the shared ped skeleton followed by the drawable's own bones. The own
/// `GM_U01_*` helper bones hang under the shared bone their record names
/// (`Bone::parent_hash`), with their parent-relative bind moved to model space.
fn ped_skin(a: &ArchiveInfo, e: &Entry, r: &Resource, info: &crate::drawable::DrawableInfo, o: &ExportOptions, item: &mut ExportedItem) -> SkinSetup {
    use crate::gltf::Joint;
    let joint = |b: &crate::drawable::Bone, off: usize| Joint { name: b.name.clone(), parent: b.parent.map(|p| p as usize + off), bind: b.bind_matrix.unwrap(), pose: None };
    let ped_name = crate::pedskel::is_ped_name(e.name.as_deref().unwrap_or(""));
    // Ped parts can hold several bone arrays (torso, upper-arm and forearm
    // helper sets); their palettes name bones of all of them.
    let all_bones: Vec<crate::drawable::Bone>;
    let skeleton: &[crate::drawable::Bone] = if ped_name {
        let mut v = Vec::new();
        for mut arr in crate::drawable::find_skeletons(r) {
            let off = v.len() as u16;
            arr.iter_mut().for_each(|b| b.parent = b.parent.map(|p| p + off));
            v.extend(arr);
        }
        all_bones = v;
        &all_bones
    } else {
        &info.skeleton
    };
    let own_ok = skeleton.iter().all(|b| b.bind_matrix.is_some());
    let own: Vec<Joint> = if own_ok { skeleton.iter().map(|b| joint(b, 0)).collect() } else { Vec::new() };
    let mut out = SkinSetup { joints: own, geometry_map: Default::default(), garment_rigs: Vec::new() };
    let mut own_hash: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (i, b) in skeleton.iter().enumerate() {
        own_hash.entry(crate::meta7a::joaat(&b.name)).or_insert(i);
    }
    // An animal part's shared skeleton is its root fragment's (extended with
    // the head drawable's facial skeleton when a skeletonless sub-part like
    // `teeth_00` or `eye_00` references `FACIAL_*` bones in its palette).
    let dname = e.name.as_deref().unwrap_or("");
    let mut animal = crate::pedskel::animal(&game_root(a), dname);
    // one-bone (rigid) palettes only on ped and animal parts
    let cand: Vec<(&crate::drawable::Model, &Vec<u32>)> =
        info.models.iter().filter_map(|m| m.bone_palette.as_ref().map(|p| (m, p))).filter(|(_, p)| p.len() > 1 || ped_name || animal.is_some()).collect();
    if !own_ok || cand.is_empty() {
        return out;
    }
    if let Some(base) = animal {
        if skeleton.is_empty() && cand.iter().any(|(_, p)| p.iter().any(|h| !base.by_hash.contains_key(h))) {
            if let Some(full) = crate::pedskel::animal_with_head(&game_root(a), dname) {
                animal = Some(full);
            }
        }
    }
    let female = crate::pedskel::is_female_name(e.name.as_deref().unwrap_or(""));
    // A ped drawable: some palette names one of the drawable's own bones
    // (the ascending check alone is not proof), or a ped part's palette
    // names shared ped skeleton bones only (heads, low-detail copies).
    let names_own = cand.iter().any(|(_, p)| p.iter().any(|h| own_hash.contains_key(h)));
    let ped = if animal.is_some() {
        animal
    } else if names_own || ped_name {
        crate::pedskel::get_for(&game_root(a), e.name.as_deref().unwrap_or(""))
    } else {
        None
    };
    let in_ped = |p: &Vec<u32>| ped.is_some_and(|s| !p.is_empty() && p.iter().filter(|h| s.by_hash.contains_key(h)).count() * 10 >= p.len() * 9);
    if !names_own && !cand.iter().any(|(_, p)| in_ped(p)) {
        return out;
    }
    let n_ped = ped.map_or(0, |p| p.bones.len());
    // Each model's palette is used when most of its bones resolve (lower LODs
    // may name only shared-skeleton bones). With the shared skeleton loaded,
    // a palette that names any known bone is used even when some of its
    // bones are in neither skeleton: reading the vertex joints as skeleton
    // indices instead binds whole meshes to unrelated bones (a field jacket
    // with 16 of 118 palette bones unknown came out bound to the legs).
    let known = |h: &u32| own_hash.contains_key(h) || ped.is_some_and(|p| p.by_hash.contains_key(h));
    let pal: Vec<_> = cand
        .into_iter()
        .filter(|(_, p)| {
            let k = p.iter().filter(|h| known(h)).count();
            k * 10 >= p.len() * 9 || (ped.is_some() && k > 0) || (ped.is_none() && p.iter().any(|h| own_hash.contains_key(h)))
        })
        .collect();
    if let Some(p) = ped {
        let mut j: Vec<Joint> = p.bones.iter().map(|b| joint(b, 0)).collect();
        // kid and infant bodies have no body-shape rig (only Mouth_Shapes_Kid / Mouth_Shapes_Infant)
        let dname = e.name.as_deref().unwrap_or("");
        let child = crate::pedskel::is_child_name(dname);
        let has_body_controls = o.body_shape.iter().any(|(k, _)| !k.starts_with("rig:"));
        if child && has_body_controls && animal.is_none() {
            item.warnings.push("body shape: kid and infant bodies have no body-shape rig; neutral body exported".into());
        }
        // Clothing / accessory helper bones posed by the drawable's rig-set
        // chain (`GarmentSurface*` -> `Garment_Shapes*` / `Accessory_Shapes*`),
        // falling back to the generic garment surface rig if the drawable has
        // no `rigsets` registry entry.
        let mut garment: Vec<Option<[f32; 16]>> = Vec::new();
        let mut bake_rest_body: Vec<(String, String)> = Vec::new(); // OBSCURA patch C
        if !o.body_shape.is_empty() && animal.is_none() {
            let mut rest_paths: Vec<(String, String)> = Vec::new(); // OBSCURA patch C
            let root = game_root(a);
            let inputs = crate::bodyshape::input_values(&o.body_shape);
            let mut rigs: Vec<&crate::bodyshape::Rig> = Vec::new();
            let mut body_ran = false;
            if has_body_controls && !child {
                match crate::bodyshape::get(&root, female) {
                    Ok(rig) => {
                        rigs.push(rig);
                        body_ran = true;
                        rest_paths.push(("generated@source".into(), crate::bodyshape::rig_path(female).into()));
                    }
                    Err(err) => item.warnings.push(format!("body shape: {err}; neutral body exported")),
                }
            }
            if let Ok(mouth) = crate::bodyshape::get_mouth_for(&root, dname) {
                if mouth.inputs.keys().any(|h| inputs.contains_key(h)) {
                    rigs.push(mouth);
                    rest_paths.push(("canonical@source".into(), crate::bodyshape::mouth_rig_path_for(dname).into()));
                }
            }
            if !child {
                if let Ok(teeth) = crate::bodyshape::get_teeth(&root) {
                    if teeth.inputs.keys().any(|h| inputs.contains_key(h)) {
                        rigs.push(teeth);
                        rest_paths.push(("canonical@source".into(), crate::bodyshape::teeth_rig_path().into()));
                    }
                }
            }
            let has_garment_helpers = skeleton.iter().any(|b| b.parent.is_none() && b.parent_hash.is_some());
            let layer_src = o.part_layers.get(&dname.to_ascii_lowercase());
            let upper_src = layer_src.and_then(|l| l.rig_source_upper.as_deref());
            let lower_src = layer_src.and_then(|l| l.rig_source_lower.as_deref());
            let mut garment_rigs_loaded = if !child {
                crate::bodyshape::garment_rigs_for_skeleton_with_fallback(&root, dname, skeleton, upper_src, lower_src)
                    .ok()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let garment_uses_inputs = garment_rigs_loaded.iter().any(|(_, r)| crate::bodyshape::rig_uses_inputs(r, &inputs));
            let run_garment_chain = !child && ((body_ran && (has_garment_helpers || !garment_rigs_loaded.is_empty())) || garment_uses_inputs);
            if !rigs.is_empty() || run_garment_chain {
                match crate::bodyshape::pose_chain(&p.bones, &rigs, &inputs) {
                    Some(posed) => {
                        bake_rest_body = rest_paths.clone(); // OBSCURA patch C
                        j.iter_mut().zip(&posed.matrices).for_each(|(j, m)| j.pose = Some(*m));
                        if run_garment_chain {
                            if !garment_rigs_loaded.is_empty() {
                                let refs: Vec<&crate::bodyshape::Rig> = garment_rigs_loaded.iter().map(|(_, r)| *r).collect();
                                let (shared_mats, own_mats) = posed.garment_chain_full(&p.bones, &refs, &inputs, skeleton);
                                if let Some(sm) = shared_mats {
                                    j.iter_mut().zip(&sm).for_each(|(j, m)| j.pose = Some(*m));
                                }
                                garment = own_mats;
                                out.garment_rigs = garment_rigs_loaded.drain(..).map(|(p, _)| p).collect();
                            } else if has_garment_helpers {
                                match crate::bodyshape::get_garment(&root, female) {
                                    Ok(g) => {
                                        garment = posed.garment_chain(&[g], &inputs, skeleton);
                                        out.garment_rigs.push(crate::bodyshape::garment_rig_path(female).to_string());
                                    }
                                    Err(err) => item.warnings.push(format!("body shape: {err}; clothing helper bones follow the body rigidly")),
                                }
                            }
                        }
                    }
                    None => item.warnings.push("body shape: shared skeleton has bones without a bind pose; neutral body exported".into()),
                }
            }
        }
        // OBSCURA patch C (`--bake-rigs`): what the per-frame bake needs.
        if crate::obscura_bake::current().bake && animal.is_none() {
            let layer = o.part_layers.get(&dname.to_ascii_lowercase());
            crate::obscura_bake::capture(crate::obscura_bake::PartCapture {
                name: dname.to_string(),
                ped: p.bones.clone(),
                own: skeleton.to_vec(),
                child,
                inputs: crate::bodyshape::input_values(&o.body_shape),
                rest_body: bake_rest_body,
                rest_garment: out.garment_rigs.clone(),
                upper_src: layer.and_then(|l| l.rig_source_upper.clone()),
                lower_src: layer.and_then(|l| l.rig_source_lower.clone()),
            });
        }
        let ped_joints = j.len();
        j.extend(skeleton.iter().map(|b| joint(b, n_ped)));
        // Helper bones (`GM_U01_*`) are roots of the drawable's skeleton that
        // name their parent in the shared skeleton (`Bone::parent_hash`);
        // their binds are relative to it. Hang them under that bone and put
        // their bind (and body-shape pose) in model space, so they follow
        // the body when it moves.
        let mut unattached = 0;
        for (k, b) in skeleton.iter().enumerate() {
            // the drawable root this bone hangs from, and its shared parent
            let mut root = k;
            while let Some(q) = skeleton[root].parent.map(|q| q as usize).filter(|&q| q < skeleton.len() && q != root) {
                root = q;
            }
            let Some(&pi) = skeleton[root].parent_hash.and_then(|h| p.by_hash.get(&h)) else {
                unattached += 1;
                continue;
            };
            let jt = &mut j[ped_joints + k];
            if b.parent.is_none() {
                jt.parent = Some(pi);
            }
            let (pb, pp) = (j[pi].bind, j[pi].pose);
            let jt = &mut j[ped_joints + k];
            let local = jt.bind;
            jt.bind = crate::gltf::mat_mul(&pb, &local);
            if let Some(gp) = garment.get(k).copied().flatten() {
                jt.pose = Some(gp);
            } else if let Some(pp) = pp {
                jt.pose = Some(crate::gltf::mat_mul(&pp, &local));
            }
        }
        if unattached > 0 {
            item.warnings.push(format!("ped clothing skin: {unattached} of the drawable's own bones name no parent in the shared skeleton; they are left at their stored (parent-relative) bind"));
        }
        out.joints = j;
    } else {
        item.warnings.push(format!("ped clothing skin: shared ped skeleton ({}) not found in the packs index; only the drawable's own bones are bound", crate::pedskel::source_for(e.name.as_deref().unwrap_or(""))));
    }
    let resolve = |h: &u32| -> u16 {
        if let Some(&i) = ped.and_then(|p| p.by_hash.get(h)) {
            return i as u16;
        }
        own_hash.get(h).map_or(u16::MAX, |&i| (i + n_ped) as u16)
    };
    let mut missing: Vec<u32> = Vec::new();
    for (m, p) in pal {
        let map: Vec<u16> = p.iter().map(resolve).collect();
        missing.extend(p.iter().zip(&map).filter(|(_, &x)| x == u16::MAX).map(|(h, _)| *h));
        for &g in &m.geometries {
            out.geometry_map.insert(g, map.clone());
        }
    }
    missing.sort();
    missing.dedup();
    if !missing.is_empty() && ped.is_some() {
        let hx: Vec<String> = missing.iter().map(|h| format!("{h:08x}")).collect();
        item.warnings.push(format!("ped clothing skin: {} palette bones are in neither skeleton (joaat {}); their weight goes to other influences", missing.len(), hx.join(" ")));
    }
    out
}

fn export_texture(r: &Resource, t: &texture::TexInfo, dir: &Path, o: &ExportOptions, item: &mut ExportedItem) -> Result<Vec<String>> {
    let stem = if t.name.is_empty() { format!("tex_{:x}", t.struct_off) } else { sanitize(&t.name) };
    let mut files = Vec::new();
    // one-row textures (tint palettes) are stored linear
    // Arrays, cubes and volumes: every slice, not just slice 0 (uncompressed
    // textures whose slice layout is mapped).
    let slices = match texture::slices_linear(r, t) {
        Ok(v) => v,
        Err(err) => {
            item.warnings.push(format!("{}: slices: {err}", t.name));
            None
        }
    };
    if let (Some((fmt, sl)), true) = (&slices, o.png) {
        // Slices stacked top to bottom, slice 0 first.
        match sl[0].iter().map(|d| texture::to_rgba(*fmt, d, t.width, t.height)).collect::<Result<Vec<_>>>() {
            Ok(rgba) => {
                let p = dir.join(format!("{stem}_slices.png"));
                texture::save_png(&p, &rgba.concat(), t.width, t.height * sl[0].len() as u32)?;
                files.push(rel(dir, &p));
                item.files.push(rel(&o.out, &p));
            }
            Err(err) => item.warnings.push(format!("{}: slices png: {err}", t.name)),
        }
    }
    match texture::mip0_linear(r, t, t.height == 1) {
        Ok((fmt, lin)) => {
            if o.png {
                match texture::to_rgba(fmt, &lin, t.width, t.height) {
                    Ok(rgba) => {
                        let p = dir.join(format!("{stem}.png"));
                        texture::save_png(&p, &rgba, t.width, t.height)?;
                        files.push(rel(dir, &p));
                        item.files.push(rel(&o.out, &p));
                    }
                    Err(err) => item.warnings.push(format!("{}: png: {err}", t.name)),
                }
            }
            if let (true, Some((_, sl))) = (o.dds, &slices) {
                let p = dir.join(format!("{stem}.dds"));
                texture::save_dds_slices(&p, t, fmt, sl)?;
                files.push(rel(dir, &p));
                item.files.push(rel(&o.out, &p));
            } else if o.dds {
                // Original BCn data, untiled, with the verified part of the mip chain.
                let p = dir.join(format!("{stem}.dds"));
                let mut mips = vec![lin.clone()];
                for m in 1..texture::exportable_mips(t) {
                    match texture::mip_linear(r, t, m) {
                        Ok((_, d, _, _)) => mips.push(d),
                        Err(_) => break,
                    }
                }
                texture::save_dds_mips(&p, t, fmt, &mips)?;
                files.push(rel(dir, &p));
                item.files.push(rel(&o.out, &p));
            }
        }
        Err(err) => item.warnings.push(format!("{}: {err}", t.name)),
    }
    let p = dir.join(format!("{stem}.json"));
    crate::atomic::write(&p, serde_json::to_vec_pretty(t)?)?;
    files.push(rel(dir, &p));
    Ok(files)
}

/// Export many entries in parallel, appending to `<out>/manifest.jsonl`.
pub fn export_many(a: &ArchiveInfo, entries: &[&Entry], o: &ExportOptions, progress: Progress) -> Result<Vec<ExportedItem>> {
    export_many_inner(a, None, entries, o, progress)
}

/// Export many entries in parallel with archive-index awareness so `--lod`
/// can resolve sibling LOD entries (`_hi`/`_mid`/base or duplicate-named
/// character/animal parts in `packs.rpf`) when requested.
pub fn export_many_in_index(a: &ArchiveInfo, ix: &ArchiveIndex, entries: &[&Entry], o: &ExportOptions, progress: Progress) -> Result<Vec<ExportedItem>> {
    let sibs = (!o.lod.is_default()).then(|| SiblingIndex::new(ix));
    export_many_inner(a, sibs.as_ref(), entries, o, progress)
}

fn export_many_inner(a: &ArchiveInfo, sibs: Option<&SiblingIndex<'_>>, entries: &[&Entry], o: &ExportOptions, progress: Progress) -> Result<Vec<ExportedItem>> {
    fs::create_dir_all(&o.out)?;
    let manifest = Mutex::new(
        fs::OpenOptions::new().create(true).append(true).open(o.out.join("manifest.jsonl"))?,
    );
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let items: Vec<ExportedItem> = entries
        .par_iter()
        .map(|e| {
            let res = match sibs {
                Some(s) => export_entry_in_siblings(a, s, e, o),
                None => export_entry(a, e, o),
            };
            let it = res.unwrap_or_else(|err| ExportedItem {
                id: e.id.clone(),
                archive: a.id.clone(),
                kind: e.kind.name(),
                rtype: e.rtype.clone(),
                name: e.name.clone(),
                status: "error".into(),
                files: vec![],
                error: Some(format!("{err:#}")),
                warnings: vec![],
            });
            if it.status != "skipped" {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&it) {
                    let _ = writeln!(manifest.lock().unwrap(), "{line}");
                }
            }
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            it
        })
        .collect();
    Ok(items)
}

/// Lookup table of sibling LOD copies in an archive index:
/// - duplicate-named `dr` entries (ped and animal parts in `packs.rpf`, where
///   LOD 0, LOD 1+2, and LOD 3 share one name), and
/// - `<stem>_hi` / `<stem>_mid` / `<stem>` sibling sets (vehicles, weapons,
///   vehicle parts and wheels in `levels.rpf` / `data.rpf`).
pub(crate) struct SiblingIndex<'a> {
    by_name: std::collections::HashMap<String, Vec<&'a Entry>>,
    by_stem: std::collections::HashMap<String, StemSiblings<'a>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct StemSiblings<'a> {
    pub hi: Option<&'a Entry>,
    pub mid: Option<&'a Entry>,
    pub low: Option<&'a Entry>,
}

impl<'a> StemSiblings<'a> {
    fn count(&self) -> usize {
        self.hi.is_some() as usize + self.mid.is_some() as usize + self.low.is_some() as usize
    }

    fn update(slot: &mut Option<&'a Entry>, e: &'a Entry) {
        if slot.map_or(true, |cur| (e.usize, std::cmp::Reverse(e.off)) > (cur.usize, std::cmp::Reverse(cur.off))) {
            *slot = Some(e);
        }
    }
}

impl<'a> SiblingIndex<'a> {
    pub(crate) fn new(ix: &'a ArchiveIndex) -> Self {
        let mut by_name: std::collections::HashMap<String, Vec<&'a Entry>> = std::collections::HashMap::new();
        let mut by_stem: std::collections::HashMap<String, StemSiblings<'a>> = std::collections::HashMap::new();
        for e in &ix.entries {
            if !matches!(e.rtype.as_deref(), Some("dr" | "ft")) {
                continue;
            }
            let Some(n) = e.name.as_deref() else { continue };
            let n = n.to_ascii_lowercase();
            if e.rtype.as_deref() == Some("dr") {
                by_name.entry(n.clone()).or_default().push(e);
            }
            if let Some(stem) = n.strip_suffix("_hi") {
                StemSiblings::update(&mut by_stem.entry(stem.to_string()).or_default().hi, e);
            } else if let Some(stem) = n.strip_suffix("_mid") {
                StemSiblings::update(&mut by_stem.entry(stem.to_string()).or_default().mid, e);
            } else {
                StemSiblings::update(&mut by_stem.entry(n).or_default().low, e);
            }
        }
        Self { by_name, by_stem }
    }

    /// Resolve a multi-entry LOD chain `(entry, internal_lod)` ordered from
    /// highest detail (LOD 0) to lowest detail, or `None` when `e` has no
    /// sibling LOD copies (ordinary single-entry model).
    fn chain(&self, a: &ArchiveInfo, e: &'a Entry) -> Option<Vec<(&'a Entry, usize)>> {
        if e.id.contains('#') || !matches!(e.rtype.as_deref(), Some("dr" | "ft")) {
            return None;
        }
        let name = e.name.as_deref()?.to_ascii_lowercase();
        // 1. Duplicate-named `dr` entries (packs.rpf ped/animal parts).
        if e.rtype.as_deref() == Some("dr") {
            if let Some(copies) = self.by_name.get(&name).filter(|v| v.len() > 1) {
                let chain = crate::outfit::rank_entries_lods(a, copies);
                if chain.len() > 1 {
                    return Some(chain);
                }
            }
        }
        // 2. `_hi` / `_mid` / plain sibling entries (vehicles, weapons, parts).
        let stem = name.strip_suffix("_hi").or_else(|| name.strip_suffix("_mid")).unwrap_or(&name);
        let sib = self.by_stem.get(stem).filter(|s| s.count() > 1)?;
        let mut chain = Vec::new();
        for copy in [sib.hi, sib.mid, sib.low].into_iter().flatten() {
            if let Ok(r) = Resource::load(&a.path, copy) {
                let info = crate::drawable::describe(&r);
                let mut slots: Vec<usize> = info.models.iter().filter(|m| !m.part && !m.geometries.is_empty()).map(|m| m.lod).collect();
                slots.sort_unstable();
                slots.dedup();
                if slots.is_empty() {
                    chain.push((copy, 0));
                } else {
                    for s in slots {
                        chain.push((copy, s));
                    }
                }
            }
        }
        (chain.len() > 1).then_some(chain)
    }
}

/// Export `e` using `sibs` when `o.lod` is explicitly set and `e` belongs to a
/// multi-entry LOD chain (`_hi`/`_mid`/base or duplicate-named copies). Falls
/// back to [`export_entry`] for ordinary single-entry models or `LodSelection::Default`.
fn export_entry_in_siblings(a: &ArchiveInfo, sibs: &SiblingIndex<'_>, e: &Entry, o: &ExportOptions) -> Result<ExportedItem> {
    if o.lod.is_default() {
        return export_entry(a, e, o);
    }
    let Some(chain) = sibs.chain(a, e) else {
        return export_entry(a, e, o);
    };
    let astem = game::index_stem(&a.id);
    let base_name = export_base_name(e);
    let dir = o.out.join("models").join(&astem).join(&base_name);
    let marker = dir.join("model.json");
    let mut item = ExportedItem {
        id: e.id.clone(),
        archive: a.id.clone(),
        kind: e.kind.name(),
        rtype: e.rtype.clone(),
        name: e.name.clone(),
        status: "ok".into(),
        files: vec![],
        error: None,
        warnings: vec![],
    };
    if !o.force && model_cache_ok(&dir, &marker, &o.lod, o.obj, false) {
        item.status = "skipped".into();
        return Ok(item);
    }
    let _lock = lock_export_dir(&dir)?;
    fs::create_dir_all(&dir)?;
    crate::atomic::clean_temps(&dir.join("textures"));
    for old in fs::read_dir(&dir)?.flatten() {
        let n = old.file_name().to_string_lossy().to_string();
        let is_mesh_file = matches!(n.as_str(), "model.glb" | "model_parts.glb" | "model.obj" | "model.mtl" | "model_parts.obj" | "model_parts.mtl")
            || (n.starts_with("model_lod") && (n.ends_with(".glb") || n.ends_with(".obj") || n.ends_with(".mtl")));
        if is_mesh_file {
            let _ = fs::remove_file(old.path());
        }
    }
    let mut picks: Vec<(usize, &Entry, usize)> = Vec::new();
    match &o.lod {
        LodSelection::Default | LodSelection::All => {
            for (lod_idx, &(src, ilod)) in chain.iter().enumerate() {
                picks.push((lod_idx, src, ilod));
            }
        }
        LodSelection::Only(want) => {
            for &req in want {
                let actual = req.min(chain.len() - 1);
                if actual != req {
                    item.warnings.push(format!("requested LOD {req} not present; exported LOD {actual} (model has {} LODs)", chain.len()));
                }
                if !picks.iter().any(|(l, _, _)| *l == actual) {
                    let (src, ilod) = chain[actual];
                    picks.push((actual, src, ilod));
                }
            }
        }
    }
    // Load and build each distinct source entry at most once (e.g. `_mid`
    // holds both logical LOD 1 and logical LOD 2).
    let mut built_cache: std::collections::HashMap<u64, (crate::drawable::DrawableInfo, BuiltDrawable)> = std::collections::HashMap::new();
    let mut primary_shaders: Option<Vec<crate::drawable::Shader>> = None;
    let mut primary_mats_json: Option<serde_json::Value> = None;
    let mut glb_file = None;
    let mut lod_files = Vec::new();
    let mut obj_file = None;
    let mut lod_objs = Vec::new();
    let mut lod_sources = serde_json::Map::new();
    let mut total_verts = 0usize;
    let mut total_tris = 0usize;
    let mut exported_meshes = Vec::new();
    for &(lod_idx, src, ilod) in &picks {
        if !built_cache.contains_key(&src.off) {
            let r = Resource::load(&a.path, src)?;
            let mut info = crate::drawable::describe(&r);
            if let Ok(ix) = crate::shaderfx::ParamIndex::get(&game_root(a)) {
                for s in &mut info.shaders {
                    for c in &mut s.constants {
                        c.ty = ix.kind(&s.name_hash, &c.hash).map(|k| crate::shaderfx::member_type(k).to_string());
                    }
                }
            }
            if !o.skip_embedded_textures && !info.embedded_textures.is_empty() {
                let tdir = dir.join("textures");
                fs::create_dir_all(&tdir)?;
                for t in &info.embedded_textures {
                    if let Err(err) = export_texture(&r, t, &tdir, o, &mut item) {
                        item.warnings.push(format!("{}: {err}", t.name));
                    }
                }
            }
            let b = build_drawable(a, src, &r, &info, &dir, false, o, &mut item);
            built_cache.insert(src.off, (info, b));
        }
        let (info, b) = &built_cache[&src.off];
        let avail: Vec<usize> = b.lod_groups.iter().enumerate().filter(|(_, gs)| gs.iter().any(|g| !g.prims.is_empty())).map(|(i, _)| i).collect();
        let Some(&first_slot) = avail.first() else { continue };
        let slot = avail.iter().copied().rfind(|&i| i <= ilod).unwrap_or(first_slot);
        let groups = &b.lod_groups[slot];
        let tris: usize = groups.iter().flat_map(|g| &g.prims).map(|p| p.indices.len() / 3).sum();
        let verts: usize = groups.iter().flat_map(|g| &g.prims).map(|p| p.positions.len()).sum();
        if tris == 0 {
            continue;
        }
        total_tris += tris;
        total_verts += verts;
        for mm in b.mesh_meta.iter().filter(|mm| mm["lod"].as_u64().unwrap_or(0) == slot as u64) {
            let mut m = mm.clone();
            m["lod"] = serde_json::json!(lod_idx);
            m["source_lod"] = serde_json::json!(slot);
            m["source_id"] = serde_json::json!(src.id);
            exported_meshes.push(m);
        }
        let fname = if lod_idx == 0 { "model.glb".to_string() } else { format!("model_lod{lod_idx}.glb") };
        let p = dir.join(&fname);
        let (roof_anims, roof_info) = roof_animation(a, src.name.as_deref().unwrap_or(""), &b.joints);
        let mut ex = serde_json::json!({
            "source_id": src.id, "type": src.rtype, "coordinate_system": COORDS,
            "surface_hint": src.name.as_deref().and_then(surface_hint),
            "lod": lod_idx, "source_lod": slot, "roof_animation": roof_info,
        });
        let nm = format!("{}{}", e.name.as_deref().unwrap_or("model"), if lod_idx == 0 { String::new() } else { format!("_lod{lod_idx}") });
        let opt = crate::gltf::GlbOptions { animations: &roof_anims, ..Default::default() };
        let active_rig = rig_mode();
        let simplified = maybe_simplify_lod_rig(groups, &b.joints, active_rig);
        let (use_groups, use_joints) = if let Some((g, j, rep)) = &simplified {
            ex["rig"] = serde_json::json!({
                "mode": active_rig.as_str(),
                "original_joints": rep.original_joints,
                "kept_joints": rep.kept_joints,
            });
            (g.as_slice(), j.as_slice())
        } else {
            (groups.as_slice(), b.joints.as_slice())
        };
        crate::atomic::write(&p, crate::gltf::mesh_glb_with(&nm, use_groups, &b.materials, use_joints, ex, &opt))?;
        item.files.push(rel(&o.out, &p));
        if o.obj {
            let (op, mp) = crate::obj::write_obj_mtl(&p.with_extension("obj"), &nm, use_groups, &b.materials)?;
            item.files.push(rel(&o.out, &op));
            item.files.push(rel(&o.out, &mp));
            if obj_file.is_none() {
                obj_file = Some(rel(&dir, &op));
            }
            lod_objs.push(rel(&dir, &op));
        }
        if glb_file.is_none() {
            glb_file = Some(rel(&dir, &p));
            primary_shaders = Some(info.shaders.clone());
            primary_mats_json = Some(serde_json::json!(info.shaders.iter().zip(b.shader_tex.iter()).enumerate().map(|(si, (s, st))| {
                let c = classify_shader(s, st);
                let mr_uri = st.metallic_roughness.clone().or_else(|| {
                    b.materials
                        .get(si)
                        .and_then(|gm| gm.gltf["pbrMetallicRoughness"]["metallicRoughnessTexture"]["uri"].as_str())
                        .map(str::to_string)
                });
                let mut m = serde_json::json!({
                    "shader": s.index, "shader_name_hash": s.name_hash, "shader_name": crate::names::shader(&s.name_hash), "classification": c,
                    "base_color": if is_paint(s, st) { None } else { st.base.clone() }, "normal": st.normal, "metallic_roughness": mr_uri, "normal_green": "directx (+Y down); invert G for glTF/OpenGL",
                    "textures": st.entries,
                });
                let (values, unread) = parameter_values(s);
                m["parameters"] = values.into();
                m["parameters_not_read"] = unread.into();
                if let Some(t) = &st.ped_tint {
                    m["ped_tint"] = t.clone();
                }
                m
            }).collect::<Vec<_>>()));
        }
        lod_files.push(rel(&dir, &p));
        lod_sources.insert(lod_idx.to_string(), serde_json::json!({"id": src.id, "name": src.name, "internal_lod": slot, "vertices": verts, "triangles": tris}));
    }
    let j = serde_json::json!({
        "source": { "archive": a.id, "id": e.id, "offset": e.off, "streams": e.streams },
        "name": e.name, "type": e.rtype,
        "glb": glb_file, "lod_glbs": lod_files,
        "obj": obj_file, "lod_objs": lod_objs,
        "requested_lods": o.lod.requested_json(),
        "available_lods": (0..chain.len()).collect::<Vec<_>>(),
        "lod_sources": lod_sources,
        "vertex_count": total_verts, "triangle_count": total_tris,
        "coordinate_system": COORDS,
        "meshes": exported_meshes,
        "materials": primary_mats_json.clone().unwrap_or_else(|| serde_json::json!([])),
    });
    crate::atomic::write(&marker, serde_json::to_vec_pretty(&j)?)?;
    item.files.push(rel(&o.out, &marker));
    if let (Some(shaders), Some(mats_v)) = (primary_shaders, primary_mats_json) {
        let mats = dir.join("materials.json");
        crate::atomic::write(&mats, serde_json::to_vec_pretty(&readable_materials(&base_name, &shaders, &mats_v))?)?;
        item.files.push(rel(&o.out, &mats));
    }
    Ok(item)
}

/// Rough output-size estimate: decompressed bytes of the selection (PNG of
/// BC textures is typically 2-4x the BC size; raw buffers are 1x).
pub fn estimate(entries: &[&Entry]) -> (u64, u64) {
    let dec: u64 = entries.iter().map(|e| e.usize).sum();
    let txd: u64 = entries.iter().filter(|e| e.rtype.as_deref() == Some("txd")).map(|e| e.usize).sum();
    (dec, dec + txd * 3)
}

/// joaat(name) → (name, entry id) for every named drawable / fragment /
/// drawable dictionary in all indexed archives (first match wins).
pub fn model_names(ws: &Workspace) -> std::collections::HashMap<u32, (String, String)> {
    model_names_linked(ws)
}

/// Named drawables only (no archetype links).
pub fn model_names_base(ws: &Workspace) -> std::collections::HashMap<u32, (String, String)> {
    let mut m = std::collections::HashMap::new();
    for a in ws.archives() {
        let Ok(ix) = ws.load_index(&a) else { continue };
        for e in &ix.entries {
            register_model_names(&mut m, e);
        }
    }
    m
}

fn register_model_names(m: &mut std::collections::HashMap<u32, (String, String)>, e: &Entry) {
    // Register members first: the entry name is often its first member's name.
    for n in &e.members {
        m.entry(crate::meta7a::joaat(n)).or_insert_with(|| (n.clone(), format!("{}#{n}", e.id)));
    }
    if let (Some(n), Some("dr" | "ft" | "dd")) = (&e.name, e.rtype.as_deref()) {
        m.entry(crate::meta7a::joaat(n)).or_insert_with(|| (n.clone(), e.id.clone()));
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlacementSummary {
    pub id: String,
    pub file: String,
    pub name_hash: String,
    pub parent_hash: String,
    /// Map file (entry id) whose `name_hash` is this file's `parent_hash`:
    /// the file that entities' `lod.parent_index` points into.
    pub parent_id: Option<String>,
    pub entities: usize,
    pub resolved: usize,
    /// Min / max entity position (RAGE world space; interior- or
    /// group-local when `space` says so).
    pub bbox: Option<[[f32; 3]; 2]>,
    /// world, interior (interior-local), world+interior or group (group-local).
    #[serde(default)]
    pub space: String,
}

/// Decode map placement files (0x7a meta resources with entities) from
/// `entries` into `<out>/placements/<archive>/<offset>.json` plus
/// `<out>/placements/<archive>/index.jsonl`. Non-placement resources are skipped.
pub fn export_placements(ws: &Workspace, a: &ArchiveInfo, entries: &[&Entry], out: &Path, progress: Progress) -> Result<Vec<PlacementSummary>> {
    let names = model_names(ws);
    // from `sixng lod-links` (empty when not run)
    let arch_lod = crate::lodlinks::load_archetype_lod(ws);
    let parents = crate::lodlinks::load_parents(ws);
    let dir = out.join("placements").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let mut v: Vec<PlacementSummary> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let r = Resource::load_sys(&a.path, e).ok()?;
            let mf = crate::meta7a::map_file(&r, &names)?;
            if mf.entities.is_empty() || (REGION.get().is_some() && !mf.entities.iter().any(|x| in_region(x.position, x.position))) {
                return None;
            }
            let p = dir.join(format!("{:x}.json", e.off));
            let mut doc = serde_json::to_value(&mf).ok()?;
            doc["id"] = serde_json::json!(e.id);
            let fi = crate::meta7a::Meta::parse(&r).map(|m| crate::interiorents::file_info(&m));
            let space = fi.as_ref().map(|f| f.space).unwrap_or("world");
            doc["space"] = serde_json::json!(space);
            if let Some(f) = fi.as_ref().filter(|f| !f.interiors.is_empty()) {
                doc["interiors"] = serde_json::json!(f.interiors);
            }
            if let Some(ents) = doc["entities"].as_array_mut() {
                if let Some(f) = &fi {
                    for (i, j) in ents.iter_mut().enumerate() {
                        if let Some(v) = f.entities.get(&i) {
                            let mut v = v.clone();
                            if let Some(o) = v.as_object_mut() {
                                o.remove("index");
                            }
                            j["interior"] = v;
                        }
                    }
                }
                let ps = parents.get(&e.id);
                for (i, (j, en)) in ents.iter_mut().zip(&mf.entities).enumerate() {
                    let lod = &mut j["lod"];
                    if let Some(al) = arch_lod.get(&en.archetype) {
                        let own = lod["lod_dist"].as_f64().unwrap_or(-1.0);
                        lod["archetype_lod_dist"] = serde_json::json!(al.lod_dist);
                        lod["hd_texture_dist"] = serde_json::json!(al.hd_texture_dist);
                        lod["effective_lod_dist"] = serde_json::json!(if own > 0.0 { own as f32 } else { al.lod_dist });
                    }
                    if let Some(p) = ps.and_then(|m| m.get(&(i as u64))) {
                        lod["parent"] = p.clone();
                    }
                    if let Some(t) = arch_lod.get(&en.archetype).and_then(|al| crate::lodlinks::time_json(al.time_flags)) {
                        j["time"] = t;
                    }
                }
            }
            doc["coordinate_system"] = serde_json::json!(match space {
                "interior" => "position: INTERIOR-LOCAL space (interior archetype file: these entities are an interior's contents, placed in the world only through interior instances, see `sixng interiors`), Z-up, right-handed, metres. rotation and gltf as for world files.",
                "group" => "position: GROUP-LOCAL space (named entity group; no map data places it), Z-up, right-handed, metres. rotation and gltf as for world files.",
                _ => "position: RAGE world space, Z-up, right-handed, metres. rotation: quaternion (x, y, z, w) as stored = inverse of the entity rotation (rotation_world is the entity rotation). gltf: node transform to place this entity's model.glb in a Y-up glTF scene (translation = (x, z, -y)). Checked visually on two map files.",
            });
            crate::atomic::write(&p, serde_json::to_vec(&doc).ok()?).ok()?;
            let mut lo = [f32::MAX; 3];
            let mut hi = [f32::MIN; 3];
            for en in &mf.entities {
                for k in 0..3 {
                    lo[k] = lo[k].min(en.position[k]);
                    hi[k] = hi[k].max(en.position[k]);
                }
            }
            Some(PlacementSummary {
                id: e.id.clone(),
                file: rel(out, &p),
                name_hash: format!("{:08x}", mf.name_hash),
                parent_hash: format!("{:08x}", mf.parent_hash),
                parent_id: None,
                entities: mf.entities.len(),
                resolved: mf.entities.iter().filter(|x| x.name.is_some()).count(),
                bbox: Some([lo, hi]),
                space: space.to_string(),
            })
        })
        .collect();
    v.sort_by(|x, y| x.id.cmp(&y.id));
    let by_name: std::collections::HashMap<String, String> =
        v.iter().filter(|x| x.name_hash != "00000000").map(|x| (x.name_hash.clone(), x.id.clone())).collect();
    for x in v.iter_mut() {
        if x.parent_hash != "00000000" {
            x.parent_id = by_name.get(&x.parent_hash).cloned();
        }
    }
    let mut s = String::new();
    for x in &v {
        s.push_str(&serde_json::to_string(x)?);
        s.push('\n');
    }
    crate::atomic::write(dir.join("index.jsonl"), s)?;
    Ok(v)
}

#[derive(Debug, Default, Serialize)]
pub struct BatchSummary {
    pub map_files: usize,
    pub prop_batches: usize,
    pub prop_instances: usize,
    pub grass_batches: usize,
    pub grass_instances: usize,
    pub resolved_batches: usize,
}

/// Instanced batches (props, grass) of every map file, in
/// `<out>/placements/<archive>/`:
/// * `batches.jsonl`: one line per batch (kind, map file id, archetype,
///   name, bbox, LOD distance, `first` / `count` into the instance file);
/// * `batch_props.bin`: 44 bytes per prop instance, little-endian:
///   position f32 x3, world rotation quaternion f32 x4 (x, y, z, w),
///   scale f32 x3, tint u8 x4 (RGBA);
/// * `batch_props_layer.bin`: 2 bytes per prop instance, same order as
///   `batch_props.bin`: `layer_blend` (the 2-layer shaders' per-instance
///   value b = byte / 255) and `layer_aux` (read beside it), see
///   `batches::PropInstance`; a separate file so the 44-byte records stay;
/// * `batch_grass.bin`: 20 bytes per grass instance: position f32 x3,
///   normal x / y u8 (n = b / 255 * 2 - 1, z positive), colour u8 x3,
///   scale u8, ambient occlusion u8, one pad byte.
/// Honours `--bbox` (per batch bbox).
pub fn export_batches(ws: &Workspace, a: &ArchiveInfo, entries: &[&Entry], out: &Path, progress: Progress) -> Result<BatchSummary> {
    use std::io::Write;
    let names = model_names(ws);
    let dir = out.join("placements").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    struct W {
        meta: crate::atomic::AtomicFile,
        props: crate::atomic::AtomicFile,
        props_layer: crate::atomic::AtomicFile,
        grass: crate::atomic::AtomicFile,
        np: usize,
        ng: usize,
        s: BatchSummary,
    }
    let w = std::sync::Mutex::new(W {
        meta: crate::atomic::AtomicFile::create(dir.join("batches.jsonl"))?,
        props: crate::atomic::AtomicFile::create(dir.join("batch_props.bin"))?,
        props_layer: crate::atomic::AtomicFile::create(dir.join("batch_props_layer.bin"))?,
        grass: crate::atomic::AtomicFile::create(dir.join("batch_grass.bin"))?,
        np: 0,
        ng: 0,
        s: BatchSummary::default(),
    });
    entries.par_iter().for_each(|e| {
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        progress(&e.id, d, total);
        let Ok(r) = Resource::load_sys(&a.path, e) else { return };
        let Some(m) = crate::meta7a::Meta::parse(&r) else { return };
        if m.objects(crate::batches::PROP_BATCH).is_empty() && m.objects(crate::batches::GRASS_BATCH).is_empty() {
            return;
        }
        let Ok(r) = Resource::load_meta(&a.path, e) else { return };
        let Some(m) = crate::meta7a::Meta::parse(&r) else { return };
        let props: Vec<_> = crate::batches::prop_batches(&r, &m).into_iter().filter(|b| in_region(b.bbox[0], b.bbox[1])).collect();
        let grass: Vec<_> = crate::batches::grass_batches(&r, &m).into_iter().filter(|b| in_region(b.bbox[0], b.bbox[1])).collect();
        if props.is_empty() && grass.is_empty() {
            return;
        }
        let mut w = w.lock().unwrap();
        w.s.map_files += 1;
        for b in props {
            let h = names.get(&b.archetype);
            let v = serde_json::json!({"kind": "prop", "map": e.id, "archetype": format!("{:08x}", b.archetype), "name": h.map(|x| &x.0), "model_id": h.map(|x| &x.1),
                "bbox": b.bbox, "lod_distance": b.lod_distance, "first": w.np, "count": b.instances.len()});
            let _ = writeln!(w.meta, "{v}");
            for i in &b.instances {
                let mut buf = Vec::with_capacity(44);
                for f in i.p.iter().chain(i.q.iter()).chain(i.s.iter()) {
                    buf.extend_from_slice(&f.to_le_bytes());
                }
                buf.extend_from_slice(&i.tint);
                let _ = w.props.write_all(&buf);
                let _ = w.props_layer.write_all(&[i.layer_blend, i.layer_aux]);
            }
            w.np += b.instances.len();
            w.s.prop_batches += 1;
            w.s.prop_instances += b.instances.len();
            w.s.resolved_batches += h.is_some() as usize;
        }
        for b in grass {
            let h = names.get(&b.archetype);
            let v = serde_json::json!({"kind": "grass", "map": e.id, "archetype": format!("{:08x}", b.archetype), "name": h.map(|x| &x.0), "model_id": h.map(|x| &x.1),
                "bbox": b.bbox, "scale_range": b.scale_range, "lod_distance": b.lod_distance, "first": w.ng, "count": b.instances.len()});
            let _ = writeln!(w.meta, "{v}");
            for i in &b.instances {
                let mut buf = Vec::with_capacity(20);
                for f in &i.p {
                    buf.extend_from_slice(&f.to_le_bytes());
                }
                let q = |x: f32| (((x + 1.0) * 0.5 * 255.0).round().clamp(0.0, 255.0)) as u8;
                buf.extend_from_slice(&[q(i.n[0]), q(i.n[1]), i.colour[0], i.colour[1], i.colour[2], i.scale, i.ao, 0]);
                let _ = w.grass.write_all(&buf);
            }
            w.ng += b.instances.len();
            w.s.grass_batches += 1;
            w.s.grass_instances += b.instances.len();
            w.s.resolved_batches += h.is_some() as usize;
        }
    });
    let w = w.into_inner().unwrap();
    w.meta.commit()?;
    w.props.commit()?;
    w.props_layer.commit()?;
    w.grass.commit()?;
    Ok(w.s)
}

/// Scan the self-describing meta resources (`0x7a`) of an archive: write
/// `<out>/meta/<archive>/index.jsonl` (one line per resource: id, root
/// struct, struct hashes with counts) and, when `dump` is set, the decoded
/// resource as `<off>.json` (with `instances`, also every struct instance
/// under "instances").
pub fn export_meta(a: &ArchiveInfo, entries: &[&Entry], out: &Path, dump: bool, instances: bool, progress: Progress) -> Result<usize> {
    let dump = dump || instances;
    let dir = out.join("meta").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let mut lines: Vec<(String, String)> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let r = if dump { Resource::load_meta(&a.path, e) } else { Resource::load_sys(&a.path, e) }.ok()?;
            let m = crate::meta7a::Meta::parse(&r)?;
            let root = m.root_block().or_else(|| m.blocks.first().map(|b| (b.0, 0))).map(|b| format!("{:08x}", b.0)).unwrap_or_default();
            let mut structs: Vec<_> = m.structs.keys().map(|h| (format!("{h:08x}"), m.objects(*h).len())).collect();
            structs.sort();
            if dump {
                let mut doc = m.dump();
                doc["id"] = serde_json::json!(e.id);
                if instances {
                    doc["instances"] = m.instances(100_000);
                }
                crate::atomic::write(dir.join(format!("{:x}.json", e.off)), serde_json::to_vec(&doc).ok()?).ok()?;
            }
            let line = serde_json::json!({"id": e.id, "name": e.name, "size": e.usize, "root": root, "structs": structs});
            Some((e.id.clone(), line.to_string()))
        })
        .collect();
    lines.sort();
    let n = lines.len();
    crate::atomic::write(dir.join("index.jsonl"), lines.into_iter().map(|x| x.1 + "\n").collect::<String>())?;
    Ok(n)
}

/// Shader census over many drawables: per shader-name hash, how often it is
/// used, its parameter list, the texture formats/sizes bound per parameter
/// (from the ttpf stores), the record's flag bytes and example model names.
/// Used to classify materials when shader names are unknown.
pub fn shader_census(a: &ArchiveInfo, entries: &[&Entry], progress: Progress) -> Result<serde_json::Value> {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Agg {
        count: usize,
        models: BTreeMap<String, usize>,
        params: BTreeMap<String, usize>,
        fmts: BTreeMap<String, BTreeMap<String, usize>>,
        sizes: BTreeMap<String, BTreeMap<u32, usize>>,
        rec: BTreeMap<String, usize>,
        cb: BTreeMap<String, usize>,
    }
    let set = crate::ttpf::global(&game_root(a));
    let agg: Mutex<HashMap<String, Agg>> = Mutex::new(HashMap::new());
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    entries.par_iter().for_each(|e| {
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        progress(&e.id, d, total);
        let Ok(r) = Resource::load_sys(&a.path, e) else { return };
        let shaders = crate::drawable::find_shaders(&r);
        let name = e.name.clone().unwrap_or_else(|| e.id.clone());
        let mut local: Vec<(String, Vec<String>, Vec<(String, String, u32)>, String, String)> = Vec::new();
        for s in &shaders {
            let o = s.record_off as usize;
            let rec = r.sys.get(o + 0x38..o + 0x40).map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>()).unwrap_or_default();
            // first 16 floats of the constant buffer (record +8 -> block; data after the self pointer)
            let cb = r
                .sys_off(r.u64(o + 8))
                .map(|c| (0..12).map(|k| format!("{}", (r.f32(c + 16 + 4 * k) * 1000.0).round() / 1000.0)).collect::<Vec<_>>().join(","))
                .unwrap_or_default();
            let tex = s
                .textures
                .iter()
                .map(|t| {
                    let h = u64::from_str_radix(&t.hash64, 16).unwrap_or(0);
                    match set.get(h) {
                        Some((_, tx)) => (t.param_hash.clone(), texture::dxgi_name(tx.dxgi_format).to_string(), tx.width.max(tx.height)),
                        None => (t.param_hash.clone(), "missing".to_string(), 0),
                    }
                })
                .collect();
            local.push((s.name_hash.clone(), s.param_hashes.clone(), tex, rec, cb));
        }
        let mut g = agg.lock().unwrap();
        for (h, params, tex, rec, cb) in local {
            let x = g.entry(h).or_default();
            x.count += 1;
            if x.models.len() < 40 {
                *x.models.entry(name.clone()).or_default() += 1;
            }
            *x.params.entry(params.join(" ")).or_default() += 1;
            for (p, f, sz) in tex {
                *x.fmts.entry(p.clone()).or_default().entry(f).or_default() += 1;
                *x.sizes.entry(p).or_default().entry(sz).or_default() += 1;
            }
            *x.rec.entry(rec).or_default() += 1;
            if x.cb.len() < 30 {
                *x.cb.entry(cb).or_default() += 1;
            }
        }
    });
    let g = agg.into_inner().unwrap();
    let mut out = serde_json::Map::new();
    for (h, x) in g {
        let param_names: std::collections::BTreeMap<String, String> = x.params.keys().flat_map(|k| k.split(' ')).filter_map(|p| Some((p.to_string(), crate::names::param(p)?))).collect();
        out.insert(
            h.clone(),
            serde_json::json!({"name": crate::names::shader(&h), "param_names": param_names, "count": x.count, "models": x.models, "params": x.params, "formats": x.fmts, "sizes": x.sizes, "record_38": x.rec, "cbuffer_head": x.cb}),
        );
    }
    Ok(serde_json::Value::Object(out))
}

/// Decode physics bounds (collision) from unnamed resources: write
/// `<out>/collision/<archive>/<off>.glb` (one primitive per surface id, RAGE
/// world coordinates converted to glTF Y-up) and `index.jsonl` (id, file,
/// bbox, polygon counts, materials, primitives). Returns (decoded, surface
/// id -> triangle count over all files).
pub fn export_collision(a: &ArchiveInfo, entries: &[&Entry], out: &Path, progress: Progress) -> Result<(usize, std::collections::BTreeMap<String, usize>)> {
    use std::sync::Mutex;
    let dir = out.join("collision").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let census: Mutex<std::collections::BTreeMap<String, usize>> = Mutex::new(Default::default());
    let mut lines: Vec<(String, String)> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let mut r = Resource::load_sys(&a.path, e).ok()?;
            let need = crate::bounds::sys_extent(&r);
            if need > r.sys.len() {
                r.extend_sys_tail(&a.path, e, need).ok()?;
            }
            let c = crate::bounds::decode(&r)?;
            if c.by_mat.values().all(|x| x.1.is_empty()) || !in_region(c.bbox[0], c.bbox[1]) {
                return None;
            }
            let mats = c.materials();
            {
                let mut g = census.lock().unwrap();
                for m in &mats {
                    *g.entry(m.id.clone()).or_default() += m.triangles;
                }
            }
            let p = dir.join(format!("{:x}.glb", e.off));
            let extras = serde_json::json!({"source": e.id, "coordinate_system": "RAGE world space converted to glTF Y-up (x, z, -y); no node transform needed"});
            crate::atomic::write(&p, c.glb(&format!("collision_{:x}", e.off), extras)).ok()?;
            let line = serde_json::json!({
                "id": e.id, "file": rel(out, &p), "bbox": c.bbox, "stats": c.stats,
                "materials": mats, "primitives": c.primitives,
            });
            Some((e.id.clone(), serde_json::to_string(&line).ok()?))
        })
        .collect();
    lines.sort();
    let n = lines.len();
    let mut s = String::new();
    for (_, l) in lines {
        s.push_str(&l);
        s.push('\n');
    }
    crate::atomic::write(dir.join("index.jsonl"), s)?;
    let census = census.into_inner().unwrap();
    crate::atomic::write(dir.join("surfaces.json"), serde_json::to_vec_pretty(&serde_json::json!({
        "note": "surface id = u16 at +0 of each 8-byte bound material: 18 + elf(material name) % 32749, the material names being those of common.rpf's material XML (`sixng annotate` adds them as names_by_surface_id). Values: triangles using it.",
        "triangles_by_surface_id": census,
    }))?)?;
    Ok((n, census))
}

/// Decode navmesh tiles: `<out>/navmesh/<archive>/<off>.glb` (one primitive
/// per polygon flag value; `roads_only` keeps road polygons only) and
/// `index.jsonl` (id, file, tile bbox, polygon counts by flag, road count).
pub fn export_navmesh(a: &ArchiveInfo, entries: &[&Entry], out: &Path, roads_only: bool, progress: Progress) -> Result<(usize, usize)> {
    let dir = out.join("navmesh").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let mut lines: Vec<(String, String, usize)> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let r = Resource::load_sys(&a.path, e).ok()?;
            let nm = crate::navmesh::decode(&r)?;
            if !in_region(nm.bbox[0], nm.bbox[1]) {
                return None;
            }
            let roads = nm.polys.iter().filter(|p| p.0 & crate::navmesh::ROAD != 0).count();
            let p = dir.join(format!("{:x}.glb", e.off));
            let extras = serde_json::json!({"source": e.id, "roads_only": roads_only, "coordinate_system": "RAGE world space converted to glTF Y-up (x, z, -y)"});
            let file = match nm.glb(&format!("navmesh_{:x}", e.off), roads_only, extras) {
                Some(g) => {
                    crate::atomic::write(&p, g).ok()?;
                    Some(rel(out, &p))
                }
                None => None,
            };
            let line = serde_json::json!({"id": e.id, "file": file, "bbox": nm.bbox, "area_id": nm.area_id,
                "vertices": nm.vertices.len(), "polygons": nm.polys.len(), "road_polygons": roads, "by_flags": nm.flag_counts()});
            Some((e.id.clone(), serde_json::to_string(&line).ok()?, roads))
        })
        .collect();
    lines.sort();
    let roads = lines.iter().filter(|x| x.2 > 0).count();
    let mut s = String::new();
    for (_, l, _) in &lines {
        s.push_str(l);
        s.push('\n');
    }
    crate::atomic::write(dir.join("index.jsonl"), s)?;
    Ok((lines.len(), roads))
}

/// Per-file scan shared by `sixng lights` and `sixng interiors`.
pub struct MetaScan {
    pub id: String,
    pub sets: Vec<crate::lights::LightSet>,
    /// (archetype, position, rotation_world, scale_xy, scale_z) per entity.
    pub ents: Vec<(u32, [f32; 3], [f32; 4], f32, f32)>,
    pub mlos: Vec<crate::meta7a::Mlo>,
    pub instances: Vec<crate::meta7a::MloInstance>,
    /// Union of all MLO entity indices: entities in interior space.
    pub interior: std::collections::HashSet<usize>,
    /// The file is a named entity group (`35abc248`, prefab-like): its
    /// entities are in group-local space and nothing in the map data
    /// places the group.
    pub group: bool,
    /// Timecycle modifier boxes and LOD / distant lights (lights scan only).
    pub map_lights: Option<crate::lights::MapLightData>,
}

pub fn scan_meta(a: &ArchiveInfo, entries: &[&Entry], lights: bool, progress: Progress) -> Vec<MetaScan> {
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let mut v: Vec<MetaScan> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let r = Resource::load_sys(&a.path, e).ok()?;
            let m = crate::meta7a::Meta::parse(&r)?;
            let sets = if lights { crate::lights::light_sets(&r) } else { vec![] };
            let ents: Vec<_> = m
                .objects(crate::meta7a::ENTITY)
                .into_iter()
                .map(|o| {
                    let q = [r.f32(o + 0x10), r.f32(o + 0x14), r.f32(o + 0x18), r.f32(o + 0x1C)];
                    (r.u32(o + 0x44), [r.f32(o + 0x38), r.f32(o + 0x3C), r.f32(o + 0x40)], [-q[0], -q[1], -q[2], q[3]], r.f32(o + 0x54), r.f32(o + 0x58))
                })
                .collect();
            let mlos = crate::meta7a::mlos(&m);
            let instances = crate::meta7a::mlo_instances(&m);
            let map_lights = if lights { crate::lights::map_light_data(&m) } else { None };
            if sets.is_empty() && ents.is_empty() && mlos.is_empty() && instances.is_empty() && map_lights.is_none() {
                return None;
            }
            let interior = mlos.iter().flat_map(|x| x.entities.iter().chain(&x.set_entities).copied()).collect();
            let group = !m.objects(0x35ab_c248).is_empty();
            Some(MetaScan { id: e.id.clone(), sets, ents, mlos, instances, interior, group, map_lights })
        })
        .collect();
    v.sort_by(|x, y| x.id.cmp(&y.id));
    v
}

/// Interior placements (`sixng interiors`): every interior instance with
/// its world transform, the interior archetype file and the indices of its
/// entities in that file's placement list. Writes
/// `<out>/placements/<archive>/interiors.jsonl`. Returns (instances,
/// resolved, interior archetypes).
pub fn export_interiors(a: &ArchiveInfo, entries: &[&Entry], all: &[Entry], out: &Path, progress: Progress) -> Result<(usize, usize, usize)> {
    use std::io::Write;
    let scans = scan_meta(a, entries, false, progress);
    let mut by_name = std::collections::HashMap::new();
    for s in &scans {
        for m in &s.mlos {
            by_name.entry(m.name).or_insert((s.id.as_str(), m));
        }
    }
    // Interior collision: bounds files (from `sixng collision`) whose bbox
    // matches the interior archetype bbox (bounds are unnamed, so the bbox
    // is the only link found).
    let mut coll: Vec<(String, [[f32; 3]; 2])> = Vec::new();
    if let Ok(t) = fs::read_to_string(out.join("collision").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")) {
        for l in t.lines() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
                if let (Some(id), Ok(bb)) = (v["id"].as_str(), serde_json::from_value::<[[f32; 3]; 2]>(v["bbox"].clone())) {
                    coll.push((id.to_string(), bb));
                }
            }
        }
    }
    let close = |a: &[[f32; 3]; 2], b: &[[f32; 3]; 2]| (0..2).all(|i| (0..3).all(|k| (a[i][k] - b[i][k]).abs() < 0.25));
    let linked = link_interior_collision(&by_name, &coll, close);
    let scan_by_id: std::collections::HashMap<&str, &MetaScan> = scans.iter().map(|s| (s.id.as_str(), s)).collect();
    let second = interior_second_pass(a, all, &by_name, &scan_by_id, &coll, &linked);
    let dir = out.join("placements").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let tc_names = match (a.path.parent(), crate::names::work_dir()) {
        (Some(game), Some(work)) => tc_modifier_names(&Workspace { game: game.to_path_buf(), work }),
        _ => Default::default(),
    };
    let xform_pt = |inst: &crate::meta7a::MloInstance, p: [f32; 3]| -> [f32; 3] {
        let v = crate::lights::rotate(inst.rotation_world, p);
        [inst.position[0] + v[0], inst.position[1] + v[1], inst.position[2] + v[2]]
    };
    let xform_bbox = |inst: &crate::meta7a::MloInstance, bb: [[f32; 3]; 2]| -> [[f32; 3]; 2] {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for ix in 0..2 {
            for iy in 0..2 {
                for iz in 0..2 {
                    let p = xform_pt(inst, [bb[ix][0], bb[iy][1], bb[iz][2]]);
                    for k in 0..3 {
                        lo[k] = lo[k].min(p[k]);
                        hi[k] = hi[k].max(p[k]);
                    }
                }
            }
        }
        [lo, hi]
    };
    let mul_q = |b: [f32; 4], a: [f32; 4]| -> [f32; 4] {
        [
            b[3] * a[0] + b[0] * a[3] + b[1] * a[2] - b[2] * a[1],
            b[3] * a[1] - b[0] * a[2] + b[1] * a[3] + b[2] * a[0],
            b[3] * a[2] + b[0] * a[1] - b[1] * a[0] + b[2] * a[3],
            b[3] * a[3] - b[0] * a[0] - b[1] * a[1] - b[2] * a[2],
        ]
    };
    let mut w = crate::atomic::AtomicFile::create(dir.join("interiors.jsonl"))?;
    let (mut n, mut ok) = (0, 0);
    for s in &scans {
        for (i, inst) in s.instances.iter().enumerate() {
            n += 1;
            let mut v = serde_json::to_value(inst)?;
            v["archetype"] = serde_json::json!(format!("{:08x}", inst.archetype));
            v["map"] = serde_json::json!(s.id);
            v["instance"] = serde_json::json!(i);
            if let Some((fid, m)) = by_name.get(&inst.archetype) {
                ok += 1;
                v["interior_file"] = serde_json::json!(fid);
                v["mlo_flags"] = serde_json::json!(m.mlo_flags);
                v["entities"] = serde_json::json!(m.entities);
                v["entity_set_entities"] = serde_json::json!(m.set_entities);
                v["bbox"] = serde_json::json!(m.bbox);
                v["bbox_world"] = serde_json::json!(xform_bbox(inst, m.bbox));
                v["rooms"] = serde_json::json!(m.room_defs.iter().enumerate().map(|(ri, rm)| {
                    let mut rj = serde_json::json!({
                        "index": ri,
                        "name_hash": format!("{:08x}", rm.name),
                        "name": crate::names::lookup(rm.name, crate::names::Ctx::Field),
                        "bbox": rm.bbox,
                        "bbox_world": xform_bbox(inst, rm.bbox),
                        "blend": rm.blend,
                        "flags": rm.flags,
                        "portal_count": rm.portal_count,
                        "floor_id": rm.floor_id,
                        "exterior_visibility_depth": rm.exterior_visibility_depth,
                        "entities": rm.entities,
                        "reflection_probes": rm.reflection_probes.iter().map(|pr| serde_json::json!({
                            "guid": format!("{:016x}", pr.guid),
                            "priority": pr.priority,
                            "center_offset": pr.center_offset,
                            "min_extents": pr.min_extents,
                            "max_extents": pr.max_extents,
                            "bbox_world": xform_bbox(inst, [pr.min_extents, pr.max_extents]),
                            "rotation": pr.rotation,
                            "rotation_world": mul_q(inst.rotation_world, pr.rotation),
                            "influence_extents": pr.influence_extents,
                        })).collect::<Vec<_>>(),
                    });
                    if rm.timecycle != 0 {
                        rj["timecycle_hash"] = serde_json::json!(format!("{:08x}", rm.timecycle));
                        if let Some(tn) = tc_names.get(&rm.timecycle) {
                            rj["timecycle"] = serde_json::json!(tn);
                        }
                    }
                    if rm.secondary_timecycle != 0 {
                        rj["secondary_timecycle_hash"] = serde_json::json!(format!("{:08x}", rm.secondary_timecycle));
                        if let Some(tn) = tc_names.get(&rm.secondary_timecycle) {
                            rj["secondary_timecycle"] = serde_json::json!(tn);
                        }
                    }
                    rj
                }).collect::<Vec<_>>());
                v["portals"] = serde_json::json!(m.portals.iter().enumerate().map(|(pi, pt)| {
                    let mut pj = serde_json::json!({
                        "index": pi,
                        "id": format!("{:016x}", pt.id),
                        "room_from": pt.room_from,
                        "room_to": pt.room_to,
                        "flags": pt.flags,
                        "mirror_priority": pt.mirror_priority,
                        "opacity": pt.opacity,
                        "corners": pt.corners,
                        "corners_world": pt.corners.iter().map(|&c| xform_pt(inst, c)).collect::<Vec<_>>(),
                        "entities": pt.entities,
                    });
                    if pt.audio_occlusion != 0 {
                        pj["audio_occlusion"] = serde_json::json!(format!("{:08x}", pt.audio_occlusion));
                    }
                    pj
                }).collect::<Vec<_>>());
                v["entity_sets"] = serde_json::json!(m.entity_sets.iter().map(|es| serde_json::json!({
                    "name_hash": format!("{:08x}", es.name),
                    "name": crate::names::lookup(es.name, crate::names::Ctx::Field),
                    "entities": es.entities,
                    "locations": es.locations,
                })).collect::<Vec<_>>());
                let c: Vec<&str> = coll.iter().filter(|(_, bb)| close(bb, &m.bbox)).map(|(id, _)| id.as_str()).collect();
                let vol = |b: &[[f32; 3]; 2]| (0..3).map(|k| (b[1][k] - b[0][k]).max(1e-3)).product::<f32>();
                let loose: Vec<&str> = coll
                    .iter()
                    .filter(|(_, bb)| (0..3).all(|k| bb[0][k] >= m.bbox[0][k] - 1.0 && bb[1][k] <= m.bbox[1][k] + 1.0) && vol(bb) > 0.5 * vol(&m.bbox) && !close(bb, &m.bbox))
                    .map(|(id, _)| id.as_str())
                    .collect();
                v["collision"] = serde_json::json!(c);
                v["collision_candidates"] = serde_json::json!(loose);
                if let Some((id, method, score)) = linked.get(&inst.archetype) {
                    let conf = if *method == "exact" { "high" } else { "medium" };
                    v["collision_linked"] = serde_json::json!({"id": id, "method": method, "score": score, "confidence": conf});
                } else if let Some(x) = second.get(&inst.archetype) {
                    v["collision_linked"] = x.clone();
                }
            }
            writeln!(w, "{}", serde_json::to_string(&v)?)?;
        }
    }
    w.commit()?;
    Ok((n, ok, by_name.len()))
}

/// Second-pass interior collision links for archetypes the first pass
/// left open. Interiors with >= 3 entities: floor fit of
/// up to 150 entity positions (evenly spaced) against the 8 interior-space
/// bounds files with the best bbox IoU (>= 0.2); score = fit + 0.3 IoU.
/// Others: best bbox IoU (>= 0.3). Confidence: high (fit, margin >= 0.2),
/// medium (fit margin >= 0.05, or IoU >= 0.7 with margin > 0.1), low.
fn interior_second_pass(
    a: &ArchiveInfo,
    all: &[Entry],
    by_name: &std::collections::HashMap<u32, (&str, &crate::meta7a::Mlo)>,
    scans: &std::collections::HashMap<&str, &MetaScan>,
    coll: &[(String, [[f32; 3]; 2])],
    linked: &std::collections::HashMap<u32, (String, &'static str, f32)>,
) -> std::collections::HashMap<u32, serde_json::Value> {
    use crate::surface::{floor_fit, iou, is_local_xyz, spread, triangles};
    let by_id: std::collections::HashMap<&str, &Entry> = all.iter().map(|e| (e.id.as_str(), e)).collect();
    let local: Vec<usize> = (0..coll.len()).filter(|&i| is_local_xyz(&coll[i].1)).collect();
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let todo: Vec<(&u32, &(&str, &crate::meta7a::Mlo))> = by_name.iter().filter(|(k, _)| !linked.contains_key(*k)).collect();
    todo.par_iter()
        .filter_map(|(name, (fid, m))| {
            let mut ious: Vec<(f64, usize)> = local.iter().map(|&i| (iou(&coll[i].1, &m.bbox), i)).collect();
            ious.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap().then(x.1.cmp(&y.1)));
            let ents = scans.get(fid).map(|s| &s.ents);
            let pts: Vec<[f32; 3]> = ents.map(|e| m.entities.iter().filter_map(|&i| e.get(i).map(|x| x.1)).collect()).unwrap_or_default();
            if pts.len() >= 3 {
                let pts = spread(&pts, 150);
                let mut r: Vec<(f64, f64, f64, usize)> = Vec::new();
                for &(io, i) in ious.iter().take(8) {
                    if io < 0.2 {
                        break;
                    }
                    let tris = by_id.get(coll[i].0.as_str()).and_then(|e| crate::surface::decode_bounds(&a.path, e)).map(|c| triangles(&c, true)).unwrap_or_default();
                    let f = floor_fit(&pts, &tris);
                    r.push((f + 0.3 * io, f, io, i));
                }
                r.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap().then(y.1.partial_cmp(&x.1).unwrap()));
                if r.is_empty() || r[0].1 == 0.0 {
                    return None;
                }
                let m_ = r[0].0 - r.get(1).map_or(0.0, |x| x.0);
                let conf = if m_ >= 0.2 { "high" } else if m_ >= 0.05 { "medium" } else { "low" };
                Some((**name, serde_json::json!({"id": coll[r[0].3].0, "method": "floor_fit", "score": r3(r[0].0), "fit": r3(r[0].1), "iou": r3(r[0].2), "margin": r3(m_), "confidence": conf})))
            } else {
                let (b0, i0) = *ious.first()?;
                let b1 = ious.get(1).map_or(0.0, |x| x.0);
                if b0 < 0.3 {
                    return None;
                }
                let m_ = b0 - b1;
                let conf = if b0 >= 0.7 && m_ > 0.1 { "medium" } else { "low" };
                Some((**name, serde_json::json!({"id": coll[i0].0, "method": "bbox", "score": r3(b0), "iou": r3(b0), "margin": r3(m_), "confidence": conf})))
            }
        })
        .collect()
}

fn entry_off(id: &str) -> u64 {
    id.split('#').next().unwrap_or(id).rsplit('@').next().and_then(|x| u64::from_str_radix(x, 16).ok()).unwrap_or(0)
}

/// One collision file per interior archetype. Bounds are unnamed, but the
/// archive stores interiors and their bounds in the same order (94 % of the
/// unique exact-bbox pairs are monotonic). Anchors = unique exact bbox
/// matches on the longest monotonic chain; any other interior takes the
/// bounds file between its neighbouring anchors' bounds that lies inside its
/// bbox (±2 m) with the best bbox IoU (> 0.3). Hold-out on the anchors: 91 %
/// of predictions are right. Returns archetype → (bounds id, method, score).
fn link_interior_collision(
    by_name: &std::collections::HashMap<u32, (&str, &crate::meta7a::Mlo)>,
    coll: &[(String, [[f32; 3]; 2])],
    close: impl Fn(&[[f32; 3]; 2], &[[f32; 3]; 2]) -> bool,
) -> std::collections::HashMap<u32, (String, &'static str, f32)> {
    let vol = |b: &[[f32; 3]; 2]| (0..3).map(|k| (b[1][k] - b[0][k]).max(0.0)).product::<f32>();
    let iou = |a: &[[f32; 3]; 2], b: &[[f32; 3]; 2]| {
        let i = [std::array::from_fn::<f32, 3, _>(|k| a[0][k].max(b[0][k])), std::array::from_fn(|k| a[1][k].min(b[1][k]))];
        let x = vol(&i);
        let u = vol(a) + vol(b) - x;
        if u > 0.0 { x / u } else { 0.0 }
    };
    let mut bounds: Vec<(u64, usize)> = coll.iter().enumerate().map(|(i, c)| (entry_off(&c.0), i)).collect();
    bounds.sort();
    let mut out = std::collections::HashMap::new();
    // Anchors: (interior file offset, bounds offset, archetype).
    let mut pairs: Vec<(u64, u64, u32, usize)> = Vec::new();
    for (&name, (fid, m)) in by_name {
        let ex: Vec<usize> = (0..coll.len()).filter(|&i| close(&coll[i].1, &m.bbox)).collect();
        if ex.len() == 1 {
            pairs.push((entry_off(fid), entry_off(&coll[ex[0]].0), name, ex[0]));
        }
    }
    pairs.sort();
    // Longest increasing subsequence on the bounds offset.
    let (mut tails, mut tail_idx, mut prev) = (Vec::<u64>::new(), Vec::<usize>::new(), vec![usize::MAX; pairs.len()]);
    for (j, p) in pairs.iter().enumerate() {
        let k = tails.partition_point(|&t| t < p.1);
        if k == tails.len() {
            tails.push(p.1);
            tail_idx.push(j);
        } else {
            tails[k] = p.1;
            tail_idx[k] = j;
        }
        prev[j] = if k > 0 { tail_idx[k - 1] } else { usize::MAX };
    }
    let mut chain = Vec::new();
    let mut j = tail_idx.last().copied().unwrap_or(usize::MAX);
    while j != usize::MAX {
        chain.push(pairs[j]);
        j = prev[j];
    }
    chain.reverse();
    for p in &chain {
        out.insert(p.2, (coll[p.3].0.clone(), "exact", 1.0));
    }
    for (&name, (fid, m)) in by_name {
        if out.contains_key(&name) {
            continue;
        }
        let io = entry_off(fid);
        let k = chain.partition_point(|p| p.0 < io);
        let lo = if k > 0 { chain[k - 1].1 } else { 0 };
        let hi = if k < chain.len() { chain[k].1 + u64::from(chain[k].0 == io) } else { u64::MAX };
        let s = bounds.partition_point(|b| b.0 < lo);
        let e = bounds.partition_point(|b| b.0 <= hi);
        let best = bounds[s..e]
            .iter()
            .map(|&(_, i)| (i, &coll[i].1))
            .filter(|(_, bb)| (0..3).all(|k| bb[0][k] >= m.bbox[0][k] - 2.0 && bb[1][k] <= m.bbox[1][k] + 2.0))
            .map(|(i, bb)| (i, iou(bb, &m.bbox)))
            .filter(|x| x.1 > 0.3)
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, sc)) = best {
            out.insert(name, (coll[i].0.clone(), "ordered", (sc * 100.0).round() / 100.0));
        }
    }
    out
}

/// Light emitters (`sixng lights`): every light extension on archetypes and
/// entities in the meta resources, then every placed light in world space.
/// Writes `<out>/lights/<archive>/sets.jsonl` (one line per light set, with
/// local positions and all fields) and `world.jsonl` (one line per placed
/// light: world position and direction, archetype, map file, entity index,
/// light index, and every field of the light record).
/// Also writes the modifier boxes and distant / LOD lights
/// ([`export_map_lights`]). Returns (light sets, lights in sets, placed
/// lights, (modifier boxes and rooms, distant lights, unpaired LOD lights)).
pub fn export_lights(ws: &Workspace, a: &ArchiveInfo, entries: &[&Entry], out: &Path, progress: Progress) -> Result<(usize, usize, usize, (usize, usize, usize))> {
    use crate::lights::{rotate, LightSet};
    use std::io::Write;
    let names = model_names(ws);
    let dir = out.join("lights").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let scans = scan_meta(a, entries, true, progress);
    type Ent = (u32, [f32; 3], [f32; 4], f32, f32);
    let mut by_arch: std::collections::HashMap<u32, &LightSet> = std::collections::HashMap::new();
    let mut by_mlo = std::collections::HashMap::new();
    let mut sets_out = crate::atomic::AtomicFile::create(dir.join("sets.jsonl"))?;
    let (mut n_sets, mut n_lights) = (0, 0);
    for sc in &scans {
        for m in &sc.mlos {
            by_mlo.entry(m.name).or_insert((sc, m));
        }
        for s in &sc.sets {
            n_sets += 1;
            n_lights += s.lights.len();
            let mut v = serde_json::to_value(s)?;
            v["id"] = serde_json::json!(sc.id);
            v["archetype"] = serde_json::json!(format!("{:08x}", s.archetype));
            v["ext_name"] = serde_json::json!(format!("{:08x}", s.ext_name));
            if let Some(n) = names.get(&s.archetype) {
                v["name"] = serde_json::json!(n.0);
                v["model_id"] = serde_json::json!(n.1);
            }
            writeln!(sets_out, "{}", serde_json::to_string(&v)?)?;
            if s.owner == "archetype" {
                by_arch.entry(s.archetype).or_insert(s);
            }
        }
    }
    sets_out.commit()?;
    let mut w = crate::atomic::AtomicFile::create(dir.join("world.jsonl"))?;
    let mut placed = 0;
    // Entity-space point -> world, optionally through an interior instance.
    let place = |en: &Ent, inst: Option<&crate::meta7a::MloInstance>, l: [f32; 3]| -> [f32; 3] {
        let (_, p, q, sxy, sz) = *en;
        let v = rotate(q, [l[0] * sxy, l[1] * sxy, l[2] * sz]);
        let e = [p[0] + v[0], p[1] + v[1], p[2] + v[2]];
        match inst {
            None => e,
            Some(i) => {
                let v = rotate(i.rotation_world, e);
                [i.position[0] + v[0], i.position[1] + v[1], i.position[2] + v[2]]
            }
        }
    };
    // Combined rotation entity (then interior instance), for directions.
    let q_of = |en: &Ent, inst: Option<&crate::meta7a::MloInstance>| -> [f32; 4] {
        let a = en.2;
        match inst {
            None => a,
            Some(i) => {
                let b = i.rotation_world;
                // b * a
                [
                    b[3] * a[0] + b[0] * a[3] + b[1] * a[2] - b[2] * a[1],
                    b[3] * a[1] - b[0] * a[2] + b[1] * a[3] + b[2] * a[0],
                    b[3] * a[2] + b[0] * a[1] - b[1] * a[0] + b[2] * a[3],
                    b[3] * a[3] - b[0] * a[0] - b[1] * a[1] - b[2] * a[2],
                ]
            }
        }
    };
    let mut emit = |w: &mut crate::atomic::AtomicFile, map: &str, ei: usize, en: &Ent, s: &LightSet, inst: Option<(&str, usize, &crate::meta7a::MloInstance)>, group: bool| -> Result<()> {
        for (li, l) in s.lights.iter().enumerate() {
            let wp = place(en, inst.map(|x| x.2), l.position);
            if !in_region(wp, wp) {
                continue;
            }
            let q = q_of(en, inst.map(|x| x.2));
            let (dir, tangent) = (rotate(q, l.direction), rotate(q, l.tangent));
            let mut v = serde_json::json!({"p": wp, "dir": dir, "tangent": tangent, "archetype": format!("{:08x}", en.0), "light": li, "colour": l.colour,
                "colour2": l.colour2, "colour3": l.colour3, "type": l.light_type, "intensity": l.intensity, "range": l.range,
                "falloff_exponent": l.falloff_exponent, "cone": [l.cone_inner, l.cone_outer], "corona_size": l.corona_size,
                "corona_intensity": l.corona_intensity, "vol_intensity": l.vol_intensity, "flashiness": l.flashiness,
                "light_fade_distance": l.light_fade_distance, "shadow_fade_distance": l.shadow_fade_distance, "time_flags": l.time_flags,
                "night_only": l.night_only, "ext_name": format!("{:08x}", s.ext_name), "local": l.position, "v0": l.v0, "extents": l.extents, "fields": l.fields,
                "map": map, "entity": ei, "owner": s.owner});
            if let Some((im, ii, _)) = inst {
                v["interior_map"] = serde_json::json!(im);
                v["interior_instance"] = serde_json::json!(ii);
            }
            v["space"] = serde_json::json!(if group { "group_local" } else { "world" });
            if let Some(g) = l.fields.get(&crate::meta7a::field_name(0x5812_2c00)).and_then(|x| x.as_u64()).filter(|&g| g != 0) {
                v["light_group"] = serde_json::json!(format!("{g:08x}"));
            }
            v["distant_intensity"] = serde_json::json!(crate::lights::distant_intensity(l));
            writeln!(w, "{v}")?;
            placed += 1;
        }
        Ok(())
    };
    for sc in &scans {
        // Exterior entities.
        for (ei, en) in sc.ents.iter().enumerate().filter(|(i, _)| !sc.interior.contains(i)) {
            if let Some(s) = by_arch.get(&en.0) {
                emit(&mut w, &sc.id, ei, en, s, None, sc.group)?;
            }
        }
        for s in sc.sets.iter().filter(|s| s.owner == "entity" && !s.entity_index.is_some_and(|i| sc.interior.contains(&i))) {
            if let Some(en) = s.entity_index.and_then(|i| sc.ents.get(i)) {
                emit(&mut w, &sc.id, s.entity_index.unwrap(), en, s, None, sc.group)?;
            }
        }
        // Interior instances: the interior's entities through the instance transform.
        for (ii, inst) in sc.instances.iter().enumerate() {
            let Some((isc, mlo)) = by_mlo.get(&inst.archetype) else { continue };
            for &ei in mlo.entities.iter().chain(&mlo.set_entities) {
                let Some(en) = isc.ents.get(ei) else { continue };
                if let Some(s) = by_arch.get(&en.0) {
                    emit(&mut w, &isc.id, ei, en, s, Some((&sc.id, ii, inst)), false)?;
                }
                for s in isc.sets.iter().filter(|s| s.owner == "entity" && s.entity_index == Some(ei)) {
                    emit(&mut w, &isc.id, ei, en, s, Some((&sc.id, ii, inst)), false)?;
                }
            }
        }
    }
    w.commit()?;
    let extra = export_map_lights(ws, &scans, &dir)?;
    Ok((n_sets, n_lights, placed, extra))
}

/// Joaat of each timecycle modifier name in `common.rpf` (empty when that
/// archive or its index is missing).
fn tc_modifier_names(ws: &Workspace) -> std::collections::HashMap<u32, String> {
    let Ok(a) = ws.resolve("common") else { return Default::default() };
    let Ok(ix) = ws.load_index(&a) else { return Default::default() };
    let entries: Vec<&Entry> = ix.entries.iter().collect();
    let Ok(d) = crate::timecycle::decode(&a.path, &entries) else { return Default::default() };
    d.modifiers.iter().filter_map(|m| m["name"].as_str()).map(|n| (crate::meta7a::joaat(n), n.to_string())).collect()
}

/// The map files' timecycle modifier boxes and LOD / distant lights:
/// `tc_modifiers.jsonl` (one line per modifier box and per interior room
/// with a modifier), `distant.jsonl` (one line per
/// distant light, joined with the LOD light of the same index in the LOD
/// light file whose parent is the distant file), `distant_groups.jsonl`
/// (per distant file: name, flags and the members that are not one value
/// per light, such as the light groups' boxes and index lists) and
/// `lod.jsonl` (LOD lights whose file pairs with no distant file).
/// Returns (modifier boxes, distant lights, unpaired LOD lights).
pub fn export_map_lights(ws: &Workspace, scans: &[MetaScan], dir: &Path) -> Result<(usize, usize, usize)> {
    use crate::lights::{soa_len, soa_rows};
    use crate::meta7a::field_name;
    use std::io::Write;
    let tc_names = tc_modifier_names(ws);
    let file = |n: &str| -> Result<crate::atomic::AtomicFile> { Ok(crate::atomic::AtomicFile::create(dir.join(n))?) };
    let (mut tcw, mut dw, mut lw, mut gw) = (file("tc_modifiers.jsonl")?, file("distant.jsonl")?, file("lod.jsonl")?, file("distant_groups.jsonl")?);
    let (mut n_tc, mut n_d, mut n_l) = (0, 0, 0);
    let lod_of: std::collections::HashMap<u32, (&str, &serde_json::Value)> =
        scans.iter().filter_map(|sc| sc.map_lights.as_ref().and_then(|m| Some((m.parent, (sc.id.as_str(), m.lod.as_ref()?))))).filter(|x| x.0 != 0).collect();
    let distant_names: std::collections::HashSet<u32> = scans.iter().filter_map(|sc| sc.map_lights.as_ref().filter(|m| m.distant.is_some()).map(|m| m.name)).collect();
    let vec3 = |v: &serde_json::Value| -> Option<[f32; 3]> { serde_json::from_value::<Vec<f32>>(v.clone()).ok().filter(|a| a.len() >= 3).map(|a| [a[0], a[1], a[2]]) };
    for sc in scans {
        let Some(ml) = &sc.map_lights else { continue };
        for (i, t) in ml.tc_modifiers.iter().enumerate() {
            let mut v = t.clone();
            let (lo, hi) = (v.get(field_name(0x672d_4771)).and_then(vec3), v.get(field_name(0x9847_4238)).and_then(vec3));
            if let (Some(lo), Some(hi)) = (lo, hi) {
                if !in_region(lo, hi) {
                    continue;
                }
            }
            if let Some(h) = v.get(field_name(0xe6e1_7f14)).and_then(|x| x.as_u64()) {
                v["name_hash"] = serde_json::json!(format!("{h:08x}"));
                if let Some(n) = tc_names.get(&(h as u32)) {
                    v["modifier"] = serde_json::json!(n);
                }
            }
            let f3 = |h: u32| v.get(field_name(h)).and_then(vec3);
            let q = v.get(field_name(0x77dd_4010)).and_then(|x| serde_json::from_value::<[f32; 4]>(x.clone()).ok());
            if let (Some(c), Some(sc3), Some(q)) = (f3(0x9a64_11e7), f3(0x5003_2cdc), q) {
                let shape = v.get(field_name(0xfe27_ffde)).and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                let (name, half) = crate::lights::tc_shape(shape, sc3);
                v["shape"] = serde_json::json!(name);
                v["half_extents"] = serde_json::json!(half);
                let b = crate::lights::tc_bounds(c, q, half);
                v["bounds"] = serde_json::json!(b);
                if !in_region(b[0], b[1]) {
                    continue;
                }
            }
            if let Some(g) = v.get(field_name(0x854d_b4c2)).and_then(|x| x.as_u64()).filter(|&g| g != 0) {
                v["light_group"] = serde_json::json!(format!("{g:08x}"));
            }
            v["map"] = serde_json::json!(sc.id);
            v["index"] = serde_json::json!(i);
            v["kind"] = serde_json::json!("box");
            writeln!(tcw, "{v}")?;
            n_tc += 1;
        }
        // Interior rooms: the room's modifier and secondary modifier.
        for (i, room) in ml.rooms.iter().enumerate() {
            let mut v = room.clone();
            let mut any = false;
            for (f, k) in [(0xa261_e0a9u32, "modifier"), (0xc208_509c, "secondary_modifier")] {
                if let Some(h) = v.get(field_name(f)).and_then(|x| x.as_u64()).filter(|&h| h != 0) {
                    any = true;
                    v[format!("{k}_hash")] = serde_json::json!(format!("{h:08x}"));
                    if let Some(n) = tc_names.get(&(h as u32)) {
                        v[k] = serde_json::json!(n);
                    }
                }
            }
            if !any {
                continue;
            }
            if let Some(rn) = v.get(field_name(0xe6e1_7f14)).and_then(|x| x.as_u64()) {
                if let Some(mlo) = sc.mlos.iter().find(|m| m.rooms.iter().any(|r| u64::from(r.0) == rn)) {
                    v["interior"] = serde_json::json!(format!("{:08x}", mlo.name));
                }
            }
            v["map"] = serde_json::json!(sc.id);
            v["index"] = serde_json::json!(i);
            v["kind"] = serde_json::json!("room");
            writeln!(tcw, "{v}")?;
            n_tc += 1;
        }
        let Some(d) = &ml.distant else { continue };
        // The LOD light file whose parent is this file: same light count,
        // joined by index.
        let lod = lod_of.get(&ml.name).copied().filter(|_| ml.name != 0);
        let n = soa_len(d, 0x0116_6164);
        let (rows, rest) = soa_rows(d, n);
        let lod_rows = lod.and_then(|(_, l)| {
            let ln = soa_len(l, 0x34df_9828);
            (ln == n).then(|| soa_rows(l, ln))
        });
        for (i, r) in rows.iter().enumerate() {
            let p = r.get(&field_name(0x0116_6164)).and_then(vec3).unwrap_or_default();
            if !in_region(p, p) {
                continue;
            }
            let mut v = crate::lights::distant_row(r, lod_rows.as_ref().map(|x| &x.0[i]));
            v["map"] = serde_json::json!(sc.id);
            v["index"] = serde_json::json!(i);
            if let Some((id, _)) = lod {
                v["lod_map"] = serde_json::json!(id);
            }
            writeln!(dw, "{v}")?;
            n_d += 1;
        }
        let mut group = serde_json::json!({"map": sc.id, "name": format!("{:08x}", ml.name), "flags": ml.flags, "lights": n, "rest": rest});
        if let Some((id, _)) = lod {
            group["lod_map"] = serde_json::json!(id);
            group["lod_paired"] = serde_json::json!(lod_rows.is_some());
            if let Some((_, lr)) = &lod_rows {
                group["lod_rest"] = serde_json::Value::Object(lr.clone());
            }
        }
        writeln!(gw, "{group}")?;
    }
    // LOD light files with no distant light file to pair with.
    for sc in scans {
        let Some(ml) = &sc.map_lights else { continue };
        let Some(l) = &ml.lod else { continue };
        if distant_names.contains(&ml.parent) {
            continue;
        }
        let (rows, _) = soa_rows(l, soa_len(l, 0x34df_9828));
        for (i, mut r) in rows.into_iter().enumerate() {
            r.insert("map".into(), serde_json::json!(sc.id));
            r.insert("parent".into(), serde_json::json!(format!("{:08x}", ml.parent)));
            r.insert("index".into(), serde_json::json!(i));
            writeln!(lw, "{}", serde_json::Value::Object(r))?;
            n_l += 1;
        }
    }
    for w in [tcw, dw, lw, gw] {
        w.commit()?;
    }
    Ok((n_tc, n_d, n_l))
}

/// Road / path-node graph (`sixng paths`): finds the node (`0c69a100`) and
/// link (`0f2da4c2`) meta resources and writes `<out>/paths/<archive>/graph.json`
/// (nodes with position, speed limit, street hash; links with length and
/// lane counts). Returns (nodes, links, unresolved links).
pub fn export_paths(a: &ArchiveInfo, entries: &[&Entry], out: &Path, progress: Progress) -> Result<(usize, usize, usize)> {
    let total = entries.len() as u64;
    let done = AtomicU64::new(0);
    let jfile: std::sync::Mutex<Vec<&Entry>> = Default::default();
    let cfile: std::sync::Mutex<Vec<&Entry>> = Default::default();
    let rnet_file: std::sync::Mutex<Vec<&Entry>> = Default::default();
    let rsta_file: std::sync::Mutex<Vec<&Entry>> = Default::default();
    let reg_files: std::sync::Mutex<Vec<crate::paths::PathRegion>> = Default::default();
    let found: Vec<(String, Vec<crate::paths::Node>, Vec<Vec<u8>>)> = entries
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(&e.id, d, total);
            let r = Resource::load_sys(&a.path, e).ok()?;
            let m = crate::meta7a::Meta::parse(&r)?;
            let has_n = m.structs.contains_key(&crate::paths::NODE);
            let has_l = m.structs.contains_key(&crate::paths::LINK) && !m.objects(crate::paths::LINK).is_empty();
            if m.structs.contains_key(&crate::paths::REGION) {
                if let Some(reg) = crate::paths::path_region(&r, e.id.clone()) {
                    if let Ok(mut x) = reg_files.lock() {
                        x.push(reg);
                    }
                }
            }
            if !m.objects(crate::paths::JUNCTION).is_empty() {
                if let Ok(mut x) = jfile.lock() {
                    x.push(*e);
                }
            }
            if !m.objects(crate::paths::CORRIDOR).is_empty() {
                if let Ok(mut x) = cfile.lock() {
                    x.push(*e);
                }
            }
            if m.structs.contains_key(&crate::paths::RAIL_NETWORK) && !m.objects(crate::paths::RAIL_TRACK).is_empty() {
                if let Ok(mut x) = rnet_file.lock() {
                    x.push(*e);
                }
            }
            if m.structs.contains_key(&crate::paths::RAIL_STATION_LIST) && !m.objects(crate::paths::RAIL_STATION).is_empty() {
                if let Ok(mut x) = rsta_file.lock() {
                    x.push(*e);
                }
            }
            if !has_n && !has_l {
                return None;
            }
            Some((e.id.clone(), if has_n { crate::paths::nodes(&r) } else { vec![] }, if has_l { crate::paths::link_records(&r) } else { vec![] }))
        })
        .collect();
    let (nf, nodes) = found.iter().filter(|x| !x.1.is_empty()).max_by_key(|x| x.1.len()).map(|x| (x.0.clone(), x.1.clone())).ok_or_else(|| anyhow!("no path-node resource found"))?;
    let (lf, recs) = found.iter().filter(|x| !x.2.is_empty()).max_by_key(|x| x.2.len()).map(|x| (x.0.clone(), x.2.clone())).ok_or_else(|| anyhow!("no path-link resource found"))?;
    let (links, bad) = crate::paths::links(&nodes, &recs);
    let jf = jfile.into_inner().unwrap_or_default();
    let (jid, junctions) = match jf.iter().max_by_key(|x| x.usize) {
        Some(e) => (
            Some(e.id.clone()),
            // Its system page spans both streams (the phase light records sit
            // in the second one), so read the whole entry as sys.
            crate::scan::read_entry(&a.path, e).map(|sys| crate::paths::junctions(&Resource { sys, gfx: vec![], gfx_base: 0 }, &nodes)).unwrap_or_default(),
        ),
        None => (None, vec![]),
    };
    let cf = cfile.into_inner().unwrap_or_default();
    let (cid, corridors) = match cf.iter().max_by_key(|x| x.usize) {
        Some(e) => (Some(e.id.clone()), Resource::load_sys(&a.path, e).map(|r| crate::paths::corridors(&r)).unwrap_or_default()),
        None => (None, vec![]),
    };
    let rnf = rnet_file.into_inner().unwrap_or_default();
    let rsf = rsta_file.into_inner().unwrap_or_default();
    let rsta_res = rsf.iter().max_by_key(|x| x.usize).and_then(|e| Resource::load_sys(&a.path, e).ok().map(|r| (e.id.clone(), r)));
    let (rid, rsid, rail) = match rnf.iter().max_by_key(|x| x.usize) {
        Some(e) => (
            Some(e.id.clone()),
            rsta_res.as_ref().map(|(id, _)| id.clone()),
            Resource::load_sys(&a.path, e)
                .map(|r| crate::paths::rail_network(&r, rsta_res.as_ref().map(|(_, sr)| sr), &nodes, &links))
                .unwrap_or_default(),
        ),
        None => (None, None, crate::paths::RailNetwork::default()),
    };
    let mut regions = reg_files.into_inner().unwrap_or_default();
    regions.sort_by(|a, b| a.region_id.cmp(&b.region_id).then_with(|| a.file.cmp(&b.file)));
    let tunnels = crate::paths::extract_tunnels(&regions);
    let drawbridges = crate::paths::extract_drawbridges(&regions, 140.0);
    let regions_summary = serde_json::json!({
        "regions": regions.len(),
        "nodes": regions.iter().map(|r| r.nodes.len()).sum::<usize>(),
        "links": regions.iter().map(|r| r.links.len()).sum::<usize>(),
        "boundaries": regions.iter().map(|r| r.boundaries.len()).sum::<usize>(),
        "virtual_junctions": regions.iter().map(|r| r.virtual_junctions.len()).sum::<usize>(),
        "spawn_links": regions.iter().map(|r| r.spawn_links.len()).sum::<usize>(),
        "tunnel_regions": regions.iter().filter(|r| r.has_tunnel).count(),
        "train_track_regions": regions.iter().filter(|r| r.has_train_track).count(),
        "tunnels": tunnels.len(),
        "drawbridges": drawbridges.len(),
    });
    let dir = out.join("paths").join(a.id.trim_end_matches(".rpf"));
    fs::create_dir_all(&dir)?;
    let regions_file = if !regions.is_empty() {
        let rdoc = serde_json::json!({
            "coordinate_system": "RAGE world space, Z-up, metres",
            "note": "Per-region full-resolution path files (CPathRegion 0fc36cb7): full CPathNode graph (bit 8 marks the subset promoted to global graph.json), CPathNodeLink (32 B, with LaneWidth, CentralReservationWidth, Tilt), road boundaries (36f1da61, BF_ flags), CPathVirtualJunction height-sample grids (97996dff, MinX/MinY in 1/32 m, MinZ/MaxZ in 1/16 m, u8 HeightSamples), and CSpawnLink entries (ba3e78e9).",
            "summary": regions_summary,
            "regions": regions,
        });
        crate::atomic::write(dir.join("regions.json"), serde_json::to_vec(&rdoc)?)?;
        Some("regions.json")
    } else {
        None
    };
    let doc = serde_json::json!({
        "node_file": nf, "link_file": lf,
        "coordinate_system": "RAGE world space, Z-up, metres",
        "note": "GTA V nodes*.ynd equivalent (global GPS/LOD graph; full per-region road graph is in regions.json). speed: m/s from a half float (10/30/40/50 mph values). lanes_to/lanes_from per link direction; almost every link has its reverse. street: joaat of a lower-case location key (`sixng annotate` adds street_key, street_label and street_text). Nodes at z = 0.3 are boat paths.",
        "junction_file": jid,
        "junction_note": "junctions: node = junction node index; entrances with their node and turn paths (start/end points, length, target node); phases = traffic-light phases (duration s, lights as u64 hash + boxId). A junction with phases is signalised.",
        "corridor_file": cid,
        "corridor_note": "corridors (527ce554): directed road chains between junction endpoints with total distance (m), mean lanes_to, mean speed limit (m/s), and mean traffic density (0..15).",
        "rail_file": rid,
        "rail_stations_file": rsid,
        "rail_note": "rail (79c42c7c + companion a9dd583f): tracks (0bd917c5, walked along RC_TrainTrack class-11 road nodes), junctions (a5db1937, with switch turn rules 4d68fbe6), and stops (f07e2f7d paired 1-to-1 with 27be6fdc platform descriptors).",
        "regions_file": regions_file,
        "regions_summary": regions_summary,
        "tunnels": tunnels,
        "drawbridges": drawbridges,
        "flags_note": "Node flag_names come from the PNF_ enum value hashes (41 of 51 recovered; bit 8 marks region nodes promoted to the global graph); unnamed bits are bitN. Link flag_names: GpsCanGoBothWays, ShortCut, LeadsToDeadEnd, LeadsFromDeadEnd, SingleTrack are the game's PNLF_ names; [no ambient traffic?] (bit 6) and [two-way road] (bit 10) are inferred. Node kind_name comes from enum 0fe27c12 (8 of 8 grip classes), road_class_name from RC_ enum hashes (13 of 14 recovered), and boundary flag_names from BF_ (5 of 5).",
        "nodes": nodes, "links": links, "junctions": junctions, "corridors": corridors, "rail": rail,
    });
    crate::atomic::write(dir.join("graph.json"), serde_json::to_vec(&doc)?)?;
    Ok((nodes.len(), links.len(), bad))
}

/// Archetype definition (GTA V `CBaseArchetypeDef` equivalent, struct
/// `82d6fc83`, 184 B; base struct rage__fwArchetypeDef `6cf9ab52`, 176 B):
/// +0x40 bbox min, +0x4C bbox max, +0x74 the archetype's name hash as
/// entities reference it (field `66d9cb52`, unnamed), +0x78 `name`,
/// +0x7C `clipDictionary` (0 for most), +0x80 `physicsDictionary`,
/// +0x84 `assetType` (rage__fwArchetypeDef__eAssetType: UNINITIALIZED,
/// FRAGMENT, DRAWABLE, DRAWABLEDICTIONARY, ASSETLESS), +0x88 `assetName`
/// (joaat hashes, mostly the same value), +0xB0 the MapEntityType enum
/// (`079525da`: UNINITIALIZED, BUILDING, ANIMATED_BUILDING, DUMMY_OBJECT,
/// COMPOSITE_ENTITY, INTERIOR_INSTANCE, GRASS_BATCH, PROP_BATCH = 0-7).
/// Field names and offsets are from the executable's parser table
/// (`examples/exeschema.rs`), which matches the meta files' own schema.
pub const ARCHETYPE_DEF: u32 = 0x82d6_fc83;

fn links_path(ws: &Workspace) -> PathBuf {
    ws.index_dir().join("archetype_links.json")
}

/// Named drawables plus the archetype links from `sixng link-archetypes`
/// (cached in `<work>/index/archetype_links.json`) for archetypes whose
/// drawable has no recovered name.
pub fn model_names_linked(ws: &Workspace) -> std::collections::HashMap<u32, (String, String)> {
    let mut m = model_names_base(ws);
    if let Some(v) = fs::read(links_path(ws)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
        if let Some(o) = v["links"].as_object() {
            for (k, x) in o {
                let (Ok(h), Some(id)) = (u32::from_str_radix(k, 16), x["model_id"].as_str()) else { continue };
                let name = x["name"].as_str().map(|s| s.to_string()).unwrap_or_else(|| format!("arch_{k}"));
                m.entry(h).or_insert((name, id.to_string()));
            }
        }
    }
    m
}

/// Link archetypes that have no named drawable to unnamed drawables by
/// their bounding box (archetype bbox = drawable bounds), and guess their
/// names from sibling names (joaat of name stems + common suffixes).
/// Writes `<work>/index/archetype_links.json`.
pub fn link_archetypes(ws: &Workspace, a: &ArchiveInfo, metas: &[&Entry], candidates: &[&Entry], progress: Progress) -> Result<serde_json::Value> {
    use std::collections::{HashMap, HashSet};
    let names = model_names_base(ws);
    // 1. archetype definitions
    let total = (metas.len() + candidates.len()) as u64;
    let done = AtomicU64::new(0);
    type Def = (u32, [[f32; 3]; 2], u32, String);
    let defs: Vec<Def> = metas
        .par_iter()
        .flat_map_iter(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            if d % 256 == 0 {
                progress(&e.id, d, total);
            }
            let mut out = Vec::new();
            if let Ok(r) = Resource::load_sys(&a.path, e) {
                if let Some(m) = crate::meta7a::Meta::parse(&r) {
                    for o in m.objects(ARCHETYPE_DEF) {
                        let v3 = |x: usize| [r.f32(x), r.f32(x + 4), r.f32(x + 8)];
                        out.push((r.u32(o + 0x74), [v3(o + 0x40), v3(o + 0x4C)], r.u32(o + 0x7C), e.id.clone()));
                    }
                }
            }
            out
        })
        .collect();
    let mut unresolved: HashMap<u32, &Def> = HashMap::new();
    for d in &defs {
        if !names.contains_key(&d.0) {
            unresolved.entry(d.0).or_insert(d);
        }
    }
    let close = |a: &[[f32; 3]; 2], b: &[[f32; 3]; 2]| (0..2).all(|i| (0..3).all(|k| (a[i][k] - b[i][k]).abs() < 0.03));
    let def_box: HashMap<u32, [[f32; 3]; 2]> = defs.iter().map(|d| (d.0, d.1)).collect();
    // 2. candidate drawables (unnamed, or named but not matching their own archetype) and their bounds
    // Each candidate also yields the drawable name stored inside the resource
    // (its name block), which the carving index can miss.
    type Cand = (String, Option<[[f32; 3]; 2]>, Option<String>);
    let cands: Vec<Cand> = candidates
        .par_iter()
        .filter_map(|e| {
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            if d % 256 == 0 {
                progress(&e.id, d, total);
            }
            let r = Resource::load_sys(&a.path, e).ok()?;
            if !e.members.is_empty() || !crate::drawable::dictionary_members(&r).is_empty() || r.sys.len() < 0x4c || crate::drawable::find_shaders(&r).is_empty() {
                return None;
            }
            let emb = if e.name.is_none() { crate::resource::find_resource_name(&r.sys).map(|t| t.0) } else { None };
            // Fragments keep the bbox on their drawable (root +0x18).
            let b = crate::drawable::drawable_bounds(&r).filter(|b| b.iter().flatten().all(|v| v.is_finite() && v.abs() < 1e5) && (0..3).all(|k| b[1][k] >= b[0][k]));
            // A named drawable is a candidate only when its own archetype's bbox differs (name recovered wrongly).
            let b = match (&e.name, b) {
                (Some(n), Some(b)) if def_box.get(&crate::meta7a::joaat(n)).map_or(true, |db| close(db, &b)) => None,
                (_, b) => b,
            };
            (b.is_some() || emb.is_some()).then(|| (e.id.clone(), b, emb))
        })
        .collect();
    let draws: Vec<(String, [[f32; 3]; 2])> = cands.iter().filter_map(|c| c.1.map(|b| (c.0.clone(), b))).collect();
    // embedded name hash -> drawable ids carrying it
    let mut embedded: HashMap<u32, (String, Vec<String>)> = HashMap::new();
    for c in &cands {
        if let Some(n) = &c.2 {
            let e = embedded.entry(crate::meta7a::joaat(n)).or_insert_with(|| (n.clone(), Vec::new()));
            e.1.push(c.0.clone());
        }
    }
    // 3. bbox match (tolerance 0.03 m on all six values), bucketed by min x
    let mut buckets: HashMap<i64, Vec<usize>> = HashMap::new();
    for (i, (_, b)) in draws.iter().enumerate() {
        buckets.entry((b[0][0] * 4.0).floor() as i64).or_default().push(i);
    }
    // 4. name guesses from sibling stems
    let want: HashSet<u32> = unresolved.keys().copied().collect();
    let mut guessed: HashMap<u32, String> = HashMap::new();
    let mut suffixes: Vec<String> = vec![String::new()];
    for c in "abcdefghijkl".chars() {
        suffixes.push(format!("_{c}"));
        suffixes.push(c.to_string()); // utilitypole_01 + d
    }
    for i in 0..=40 {
        suffixes.push(format!("_{i:02}"));
        suffixes.push(format!("_{i}"));
        suffixes.push(format!("{i:02}")); // railing + 17
        suffixes.push(format!("{i}"));
        for c in "abcd".chars() {
            suffixes.push(format!("_{i:02}{c}")); // stem + _01a
        }
    }
    for s in ["_hd", "_lod", "_slod", "_dtl", "_shell", "_main", "_base", "_ground", "_grnd", "_terrain", "_detail", "_decal", "_dec", "_struct", "_structure", "_bld", "_building"] {
        suffixes.push(s.to_string());
    }
    let mut stems: HashSet<String> = HashSet::new();
    for (n, _) in names.values() {
        let mut s = n.as_str();
        for _ in 0..4 {
            stems.insert(s.to_string());
            match s.rfind('_') {
                Some(p) if p > 0 => s = &s[..p],
                _ => break,
            }
        }
    }
    for st in &stems {
        for sf in &suffixes {
            let cand = format!("{st}{sf}");
            let h = crate::meta7a::joaat(&cand);
            if want.contains(&h) {
                guessed.entry(h).or_insert(cand);
            }
        }
    }
    // Locality: the archive is stored in name order, so an unnamed drawable
    // sits between the named entries around its (guessed) name, and near the
    // drawables of the other archetypes defined in the same meta file.
    let off_of = |id: &str| entry_off(id);
    let mut by_name: Vec<(String, u64)> = names.values().map(|(n, id)| (n.to_ascii_lowercase(), off_of(id))).collect();
    by_name.sort();
    let mut meta_span: HashMap<&str, (u64, u64)> = HashMap::new();
    for d in &defs {
        if let Some((_, id)) = names.get(&d.0) {
            let o = off_of(id);
            let e = meta_span.entry(d.3.as_str()).or_insert((o, o));
            e.0 = e.0.min(o);
            e.1 = e.1.max(o);
        }
    }
    // unlinkable-by-bbox drawables in archive order, for the name-order gap rule
    let mut draw_by_off: Vec<(u64, usize)> = draws.iter().enumerate().map(|(i, d)| (off_of(&d.0), i)).collect();
    draw_by_off.sort();
    let named_offs: Vec<u64> = { let mut v: Vec<u64> = by_name.iter().map(|x| x.1).collect(); v.sort(); v };
    // Name-order gap: levels.rpf stores entries in name order, so the drawable of
    // an archetype whose name is known sits between the named entries just
    // before and after that name. When exactly one candidate drawable lies in
    // that gap, it is the one (checked against geometry, 2026-11-20).
    let gap_pick = |g: &str, want_box: &[[f32; 3]; 2]| -> Option<(String, &'static str)> {
        let g = g.to_ascii_lowercase();
        let i = by_name.partition_point(|x| x.0 < g);
        let pred = by_name[..i].last().map(|x| x.1)?;
        let succ = by_name.get(i).map(|x| x.1)?;
        let (lo, hi) = (pred.min(succ), pred.max(succ));
        if lo == hi { return None; }
        // other named entries inside the gap mean the name order does not hold here
        let a = named_offs.partition_point(|&o| o <= lo);
        let b = named_offs.partition_point(|&o| o < hi);
        if b > a {
            return None;
        }
        let inside = gap_candidates(&draw_by_off, lo, hi)?;
        match inside.len() {
            1 => Some((draws[inside[0].1].0.clone(), "name-order gap (single candidate)")),
            2..=6 => {
                // several unnamed entries in the gap: the one whose bounds fit best (within 0.5 m)
                let err = |b: &[[f32; 3]; 2]| (0..2).flat_map(|j| (0..3).map(move |k| (j, k))).map(|(j, k)| (b[j][k] - want_box[j][k]).abs()).fold(0f32, f32::max);
                let mut best: Vec<(f32, usize)> = inside.iter().map(|x| (err(&draws[x.1].1), x.1)).collect();
                best.sort_by(|a, b| a.0.total_cmp(&b.0));
                (best[0].0 < 0.5 && best.get(1).map_or(true, |x| x.0 > best[0].0 * 2.0 + 0.05)).then(|| (draws[best[0].1].0.clone(), "name-order gap + closest bounds"))
            }
            _ => None,
        }
    };
    let mut n_gap = 0;
    let mut n_emb = 0;
    let mut n_local = 0;
    let mut links = serde_json::Map::new();
    let (mut n_bbox, mut n_amb, mut n_dd, mut n_name) = (0, 0, 0, 0);
    let mut keys: Vec<&u32> = unresolved.keys().collect();
    keys.sort();
    for h in keys {
        let d = unresolved[h];
        let mut v = serde_json::json!({"meta": d.3, "bbox": d.1});
        if let Some(n) = guessed.get(h) {
            v["name"] = serde_json::json!(n);
            v["name_source"] = serde_json::json!("joaat of a sibling-name stem + suffix");
            n_name += 1;
        }
        if let Some((n, ids)) = embedded.get(h) {
            // the drawable names itself: joaat(name) is this archetype's hash
            v["name"] = serde_json::json!(n);
            v["name_source"] = serde_json::json!("name stored in the drawable resource");
            if ids.len() == 1 {
                v["model_id"] = serde_json::json!(ids[0]);
                v["match"] = serde_json::json!("embedded drawable name");
                n_emb += 1;
                links.insert(format!("{h:08x}"), v);
                continue;
            }
            v["embedded_name_candidates"] = serde_json::json!(ids.iter().take(8).collect::<Vec<_>>());
        }
        let k = (d.1[0][0] * 4.0).floor() as i64;
        let mut c: Vec<&str> = (k - 1..=k + 1).flat_map(|k| buckets.get(&k).into_iter().flatten()).filter(|&&i| close(&draws[i].1, &d.1)).map(|&i| draws[i].0.as_str()).collect();
        c.sort();
        c.dedup();
        let vol = (0..3).map(|k| (d.1[1][k] - d.1[0][k]).max(0.0)).product::<f32>();
        if vol < 0.01 {
            v["match"] = serde_json::json!("none (degenerate bbox)");
        } else if c.len() == 1 {
            v["model_id"] = serde_json::json!(c[0]);
            v["match"] = serde_json::json!("bbox (unique)");
            n_bbox += 1;
        } else if c.len() > 1 {
            // Several drawables share this bbox: keep the one between the guessed
            // name's alphabetical neighbours, else the one inside the meta file's
            // sibling span; otherwise leave it unlinked.
            let by_order = guessed.get(h).and_then(|g| {
                let g = g.to_ascii_lowercase();
                let tail = g.rsplit('_').next().unwrap_or("").to_string();
                let i = by_name.partition_point(|x| x.0 < g);
                let pred = by_name[..i].iter().rev().find(|x| x.0.ends_with(&tail)).map(|x| x.1)?;
                let succ = by_name[i..].iter().find(|x| x.0.ends_with(&tail)).map(|x| x.1)?;
                let (lo, hi) = (pred.min(succ), pred.max(succ));
                let inside: Vec<&&str> = c.iter().filter(|id| (lo..=hi).contains(&off_of(id))).collect();
                (inside.len() == 1).then(|| (inside[0].to_string(), "bbox + name order"))
            });
            let by_meta = || {
                let (lo, hi) = *meta_span.get(d.3.as_str())?;
                let inside: Vec<&&str> = c.iter().filter(|id| (lo..=hi).contains(&off_of(id))).collect();
                (inside.len() == 1).then(|| (inside[0].to_string(), "bbox + meta-sibling span"))
            };
            if let Some((id, how)) = by_order.or_else(by_meta) {
                v["model_id"] = serde_json::json!(id);
                v["match"] = serde_json::json!(how);
                n_local += 1;
            } else {
                v["match"] = serde_json::json!("bbox (ambiguous, not linked)");
                n_amb += 1;
            }
            v["candidates"] = serde_json::json!(c.iter().take(8).collect::<Vec<_>>());
        } else if d.2 != 0 && names.contains_key(&d.2) {
            let (dn, id) = &names[&d.2];
            v["model_id"] = serde_json::json!(id);
            v["match"] = serde_json::json!(format!("drawable dictionary {dn}"));
            n_dd += 1;
        }
        if v.get("model_id").is_none() {
            if let Some((id, how)) = guessed.get(h).and_then(|g| gap_pick(g, &d.1)) {
                v["model_id"] = serde_json::json!(id);
                v["match"] = serde_json::json!(how);
                n_gap += 1;
            }
        }
        links.insert(format!("{h:08x}"), v);
    }
    let unique_defs: HashSet<_> = defs.iter().map(|d| d.0).collect();
    let stats = serde_json::json!({"archetype_defs": defs.len(), "unique_archetypes": unique_defs.len(), "unresolved_archetypes": unresolved.len(), "candidate_drawables": draws.len(),
        "named_archetypes": unique_defs.len() - unresolved.len(),
        "named_member_archetypes": unique_defs.iter().filter(|h| names.get(h).is_some_and(|n| n.1.contains('#'))).count(),
        "linked_by_bbox": n_bbox, "linked_by_bbox_and_locality": n_local, "ambiguous": n_amb, "linked_by_drawable_dictionary": n_dd, "linked_by_name_order_gap": n_gap, "linked_by_embedded_name": n_emb, "embedded_names_found": embedded.len(), "names_guessed": n_name});
    let doc = serde_json::json!({"note": "Archetypes (struct 82d6fc83) with no named drawable, linked first by the name stored inside an unindexed drawable (joaat match), else to the one drawable (unnamed, or named but not matching its own archetype) whose bounds equal the archetype bbox (0.03 m; ambiguous and degenerate boxes are not linked); names guessed by joaat of sibling-name stems. Merged into model_id resolution (placements, lights, ...). Regenerate with `sixng link-archetypes` after re-indexing.",
        "stats": stats, "links": links});
    fs::create_dir_all(ws.index_dir())?;
    crate::atomic::write(links_path(ws), serde_json::to_vec_pretty(&doc)?)?;
    Ok(stats)
}

/// Strictly interior candidates; equal or empty archive spans cannot identify a model.
fn gap_candidates(draws: &[(u64, usize)], lo: u64, hi: u64) -> Option<&[(u64, usize)]> {
    if lo >= hi { return None; }
    let s = draws.partition_point(|x| x.0 <= lo);
    let e = draws.partition_point(|x| x.0 < hi);
    if s >= e { return None; }
    Some(&draws[s..e])
}

fn model_cache_ok(dir: &Path, marker: &Path, lod: &LodSelection, want_obj: bool, requested_member: bool) -> bool {
    if !crate::atomic::json_ok(marker) {
        return false;
    }
    let Ok(bytes) = fs::read(marker) else { return false };
    let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return false };
    let objs_ok = |glbs: &[&str]| -> bool {
        if !want_obj {
            return true;
        }
        glbs.iter().all(|g| {
            let p = dir.join(g);
            p.with_extension("obj").exists() && p.with_extension("mtl").exists()
        })
    };
    if lod.is_default() {
        // A prior single-LOD export must not satisfy a default full export.
        if !meta["requested_lods"].is_null() {
            return false;
        }
        // Old exports could leave the primary mesh in model_lodN.glb.
        // Repair those caches, while keeping resources without meshes cached.
        let has_meshes = meta["meshes"].as_array().map(|meshes| !meshes.is_empty()).unwrap_or(false);
        let missing_model = !dir.join("model.glb").exists() && (requested_member || has_meshes);
        if missing_model {
            return false;
        }
        if want_obj && (requested_member || has_meshes) {
            let glbs: Vec<&str> = meta["lod_glbs"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_else(|| vec!["model.glb"]);
            let check = if glbs.is_empty() { vec!["model.glb"] } else { glbs };
            if !objs_ok(&check) {
                return false;
            }
        }
        return true;
    }
    if meta["requested_lods"] != lod.requested_json() {
        return false;
    }
    let Some(glbs) = meta["lod_glbs"].as_array() else { return false };
    if glbs.is_empty() {
        let has_meshes = meta["meshes"].as_array().map(|meshes| !meshes.is_empty()).unwrap_or(false);
        return !requested_member && !has_meshes;
    }
    let glb_names: Vec<&str> = glbs.iter().filter_map(|g| g.as_str()).collect();
    if glb_names.len() != glbs.len() {
        return false;
    }
    glb_names.iter().all(|f| dir.join(f).exists()) && objs_ok(&glb_names)
}

fn lod_exports(groups: &[Vec<crate::gltf::NodeGroup>]) -> Vec<(usize, String)> {
    let mut lods = Vec::new();
    for (lod, gs) in groups.iter().enumerate() {
        if gs.iter().all(|g| g.prims.is_empty()) { continue; }
        let name = if lods.is_empty() { "model.glb".into() } else { format!("model_lod{lod}.glb") };
        lods.push((lod, name));
    }
    lods
}

fn select_lod_exports(groups: &[Vec<crate::gltf::NodeGroup>], sel: &LodSelection) -> (Vec<(usize, String)>, Vec<String>) {
    match sel {
        LodSelection::Default | LodSelection::All => (lod_exports(groups), Vec::new()),
        LodSelection::Only(want) => {
            let avail: Vec<usize> = groups
                .iter()
                .enumerate()
                .filter(|(_, gs)| gs.iter().any(|g| !g.prims.is_empty()))
                .map(|(lod, _)| lod)
                .collect();
            if avail.is_empty() {
                return (Vec::new(), Vec::new());
            }
            let mut lods = Vec::new();
            let mut warns = Vec::new();
            for &req in want {
                let actual = avail.iter().copied().rfind(|&l| l <= req).unwrap_or(avail[0]);
                if actual != req {
                    warns.push(format!("requested LOD {req} not present; exported LOD {actual}"));
                }
                if !lods.iter().any(|(l, _)| *l == actual) {
                    let name = if actual == 0 { "model.glb".into() } else { format!("model_lod{actual}.glb") };
                    lods.push((actual, name));
                }
            }
            (lods, warns)
        }
    }
}

#[cfg(test)]
mod dictionary_tests {
    use super::*;

    #[test]
    fn lit_map_is_colour_times_alpha() {
        // an LED (alpha 255) keeps its colour, the board (alpha 0) goes dark
        let px = [224, 192, 0, 255, 230, 230, 230, 0, 200, 100, 50, 128];
        assert_eq!(lit_map(&px).unwrap(), vec![224, 192, 0, 255, 0, 0, 0, 255, 100, 50, 25, 255]);
        // one alpha all over: no mask to read
        assert!(lit_map(&[10, 20, 30, 255, 40, 50, 60, 255]).is_none());
        assert!(lit_map(&[]).is_none());
    }

    #[test]
    fn lamps_that_light_by_their_colour_map() {
        let st = |base: Option<&str>, emissive: Option<&str>| ShaderTextures { base: base.map(str::to_string), emissive: emissive.map(str::to_string), ..Default::default() };
        // the LED strip, and a lamp with no emissive map or the colour map again
        assert!(lights_by_alpha(LED_STRIP_SHADER, &st(Some("a.png"), None)));
        assert!(lights_by_alpha(VEHICLE_LAMP_SHADER, &st(Some("a.png"), None)));
        assert!(lights_by_alpha(VEHICLE_LAMP_SHADER, &st(Some("a.png"), Some("a.png"))));
        // a lamp with its own emissive map keeps it; other shaders are left alone
        assert!(!lights_by_alpha(VEHICLE_LAMP_SHADER, &st(Some("a.png"), Some("b.png"))));
        assert!(!lights_by_alpha("0badf00d", &st(Some("a.png"), None)));
    }

    #[test]
    fn emissive_materials_light_by_their_own_map() {
        let slot = |h: &str| serde_json::json!({"param_hash": h});
        let st = |emissive: Option<&str>, slots: &[&str]| ShaderTextures { base: Some("a.png".into()), emissive: emissive.map(str::to_string), entries: slots.iter().map(|h| slot(h)).collect(), ..Default::default() };
        // an emissive layer lights by its emissivetex, never by the colour map
        assert_eq!(emissive_source(&st(Some("e.png"), &[DIFFUSE_PARAM, EMISSIVE_PARAM]), true), Some(EmissiveSource::Map));
        assert_eq!(emissive_source(&st(None, &[DIFFUSE_PARAM, EMISSIVE_PARAM]), true), Some(EmissiveSource::Missing));
        // signs_emissive has only its colour map, which is the light
        assert_eq!(emissive_source(&st(None, &[DIFFUSE_PARAM]), true), Some(EmissiveSource::ColourMap));
        assert_eq!(emissive_source(&st(Some("e.png"), &[EMISSIVE_PARAM]), false), None);
        // plain alpha shaders do not light (they were labelled emissive before)
        for h in ["d9ec330c", "5b775918", "e3ba3129"] {
            let c = crate::material::classify(h, &[0, 0, 0, 0, 2, 0, 0, 0]);
            let s = crate::drawable::Shader { index: 0, record_off: 0, name_hash: h.into(), param_hashes: vec![], textures: vec![], flags: vec![], constants: vec![] };
            assert_eq!(c["class"], "alpha", "{h}");
            assert!(!is_lit(&s, &c), "{h}");
            assert!(crate::material::gltf_fields(&c, true)["emissiveFactor"].is_null(), "{h}");
        }
        // a character's glow layer has no light in its colour map
        let sh = |h: &str| crate::drawable::Shader { index: 0, record_off: 0, name_hash: h.into(), param_hashes: vec![], textures: vec![], flags: vec![], constants: vec![] };
        assert!(is_ped_glow_layer(&sh("b8916043")));
        let lit = serde_json::json!({"class": "emissive"});
        assert_eq!(lit_source(&sh("b8916043"), &st(None, &[DIFFUSE_PARAM]), &lit), Some(EmissiveSource::Missing));
        assert!(!is_ped_glow_layer(&sh("db8b21bd")));
        assert_eq!(lit_source(&sh("db8b21bd"), &st(None, &[DIFFUSE_PARAM]), &lit), Some(EmissiveSource::ColourMap));
    }

    #[test]
    fn animated_emissive_and_3lyr_bind_emissive_map() {
        let slot = |h: &str| serde_json::json!({"param_hash": h, "png": format!("textures/ttpf/{h}.png"), "hash64": h});
        // emissiveanimatedtexture only (224 retail materials): must bind as EmissiveSource::Map, not fall back to diffusetex
        let anim_only = ShaderTextures {
            base: Some("a.png".into()),
            emissive_animated: Some("anim.png".into()),
            entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_ANIMATED_PARAM)],
            ..Default::default()
        };
        assert_eq!(emissive_source(&anim_only, true), Some(EmissiveSource::Map));
        assert_eq!(effective_emissive(&anim_only), Some("anim.png"));

        // both emissivetex and emissiveanimatedtexture: prefers emissivetex
        let both = ShaderTextures {
            base: Some("a.png".into()),
            emissive: Some("static.png".into()),
            emissive_animated: Some("anim.png".into()),
            entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_PARAM), slot(EMISSIVE_ANIMATED_PARAM)],
            ..Default::default()
        };
        assert_eq!(effective_emissive(&both), Some("static.png"));

        // 5737dcca (3rd layer) fallback when emissivetex & emissiveanimatedtexture are absent
        let lyr3_only = ShaderTextures {
            base: Some("a.png".into()),
            emissive_layer3: Some("lyr3.png".into()),
            entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_3LYR_PARAM)],
            ..Default::default()
        };
        assert_eq!(emissive_source(&lyr3_only, true), Some(EmissiveSource::Map));
        assert_eq!(effective_emissive(&lyr3_only), Some("lyr3.png"));

        // undecoded emissiveanimatedtexture reports Missing rather than lighting diffusetex
        let missing_anim = ShaderTextures {
            base: Some("a.png".into()),
            entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_ANIMATED_PARAM)],
            ..Default::default()
        };
        assert_eq!(emissive_source(&missing_anim, true), Some(EmissiveSource::Missing));
    }

    #[test]
    fn wave2_shader_metadata_blocks_decode_correctly() {
        let slot = |h: &str| serde_json::json!({"param_hash": h, "png": format!("textures/ttpf/{h}.png"), "hash64": h});
        let s: crate::drawable::Shader = serde_json::from_value(serde_json::json!({
            "index": 0, "record_off": 0, "name_hash": "416806db", "param_hashes": [], "textures": [], "flags": [],
            "constants": [
                {"hash": "605d899e", "desc": "", "offset": 28, "values": [180.0, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "aee83fa0", "desc": "", "offset": 52, "values": [0.0, 1.0, 0.0, 0.0], "buffer": 3, "count": 2},
                {"hash": "b62a61fc", "desc": "", "offset": 72, "values": [4.0, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "5fcb8723", "desc": "", "offset": 80, "values": [1.0, 1.2, 0.8, 0.0], "buffer": 3, "count": 3},
                {"hash": "7fbc292c", "desc": "", "offset": 72, "values": [2.5, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "38757622", "desc": "", "offset": 112, "values": [0.04, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "13ba4503", "desc": "", "offset": 116, "values": [0.5, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "99e1491e", "desc": "", "offset": 156, "values": [0.1, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "115c0c4d", "desc": "", "offset": 160, "values": [2.0, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "3d5582bc", "desc": "", "offset": 164, "values": [0.85, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "295d6036", "desc": "", "offset": 32, "values": [0.6, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
                {"hash": "408e3b3c", "desc": "", "offset": 36, "values": [1.25, 0.0, 0.0, 0.0], "buffer": 3, "count": 1}
            ]
        }))
        .unwrap();
        let mut room = slot(INTERIOR_CUBEMAP_PARAMS[0]);
        room["slices"] = serde_json::json!(["s0.png", "s1.png", "s2.png", "s3.png", "s4.png", "s5.png"]);
        let st = ShaderTextures {
            entries: vec![
                slot(EMISSIVE_ANIMATED_PARAM),
                slot(EMISSIVE_DISTORTION_PARAM),
                slot(EMISSIVE_3LYR_PARAM),
                slot(TINT_MASK),
                room,
                slot(INTERIOR_CUBEMAP_PARAMS[1]),
                slot(INTERIOR_CURTAIN_ATLAS_PARAM),
            ],
            ..Default::default()
        };

        let ea = emissive_animated_json(&s, &st).unwrap();
        assert_eq!(ea["layer3_blend_mode"]["name"], "overlay");
        assert_eq!(ea["night_multiplier"], serde_json::json!(180.0f32));
        assert_eq!(ea["view_falloff_power"], serde_json::json!(2.5f32));
        assert!(!ea["distortion_map"].is_null());

        let ip = interior_parallax_json(&st).unwrap();
        assert_eq!(ip["room_cubemap"]["slices"].as_array().unwrap().len(), 6);
        assert!(!ip["mask_cubemap"].is_null());
        assert!(!ip["curtain_atlas_2x2"].is_null());

        let px = parallax_json(&s, &st).unwrap();
        assert_eq!(px["height_map"]["channel"], "b");
        assert_eq!(px["height_scale"], serde_json::json!(0.04f32));
        assert_eq!(px["fade_range_m"], serde_json::json!([3.0, 18.0]));

        let fc = foliage_cutout_json(&s).unwrap();
        assert_eq!(fc["alpha_power"], serde_json::json!(2.0f32));
        assert_eq!(fc["alpha_min"], serde_json::json!(0.85f32));
        assert_eq!(fc["region_tint_amount"], serde_json::json!(0.6f32));
    }

    #[test]
    fn forward_alpha_glass_keeps_its_constant_alpha() {
        let shader = |h: &str| crate::drawable::Shader { index: 0, record_off: 0, name_hash: h.into(), param_hashes: vec![], textures: vec![], flags: vec![0, 0, 0, 0, 2, 0, 0, 0], constants: vec![] };
        let st = ShaderTextures { base_alpha: Some([64, 64]), ..Default::default() };
        // bulb glass (standard_alpha_inst): alpha 64 is its opacity
        let c = classify_shader(&shader("d9ec330c"), &st);
        assert_eq!((c["class"].as_str(), c["alpha_mode"].as_str()), (Some("alpha"), Some("BLEND")));
        assert!(c["alpha_note"].is_null());
        // a shader in the alpha bucket only by its flags (ped clothing): drawn opaque
        let c = classify_shader(&shader("0badc0de"), &st);
        assert_eq!((c["class"].as_str(), c["alpha_mode"].as_str()), (Some("alpha"), Some("OPAQUE")));
        assert!(c["alpha_note"].is_string());
    }

    #[test]
    fn emissive_tint_colours_the_light() {
        let s: crate::drawable::Shader = serde_json::from_value(serde_json::json!({"index": 0, "record_off": 0, "name_hash": "1f2a3b4c", "param_hashes": [], "textures": [], "flags": [], "constants": [
            {"hash": crate::material::EMISSIVE_MULTIPLIER_PARAM, "desc": "", "offset": 24, "values": [2250.0, 0.0, 0.0, 0.0], "buffer": 3, "count": 1},
            {"hash": crate::material::EMISSIVE_TINT_PARAM, "desc": "", "offset": 32, "values": [0.42, 0.85, 1.0, 0.0], "buffer": 3, "count": 3}]})).unwrap();
        let e = emissive_strength(&s);
        assert_eq!(e.tint, Some([0.42, 0.85, 1.0]));
        let mut g = serde_json::json!({});
        e.apply(&mut g);
        assert_eq!(g["emissiveFactor"], serde_json::json!([0.42f32, 0.85f32, 1.0f32]));
        assert_eq!(g["extensions"]["KHR_materials_emissive_strength"]["emissiveStrength"], serde_json::json!(22.5f32));
    }

    #[test]
    fn emissive_strength_comes_from_the_multiplier_constant() {
        let shader = |name: &str, consts: serde_json::Value| -> crate::drawable::Shader {
            serde_json::from_value(serde_json::json!({"index": 0, "record_off": 0, "name_hash": name, "param_hashes": [], "textures": [], "flags": [], "constants": consts})).unwrap()
        };
        let mult = |v: f32| serde_json::json!([{"hash": crate::material::EMISSIVE_MULTIPLIER_PARAM, "desc": "00400003", "offset": 0, "values": [v, 0.0, 0.0, 0.0], "buffer": 3, "count": 1}]);
        let emissive = serde_json::json!({"class": "emissive", "alpha_mode": "OPAQUE"});
        let slot = |h: &str| serde_json::json!({"param_hash": h});
        let map = ShaderTextures { base: Some("a.png".into()), emissive: Some("e.png".into()), entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_PARAM)], ..Default::default() };
        let missing = ShaderTextures { base: Some("a.png".into()), entries: vec![slot(DIFFUSE_PARAM), slot(EMISSIVE_PARAM)], ..Default::default() };
        // standard_emissive_layer_pxm_inst on an LED sign
        let s = shader("3a09c775", mult(3225.8));
        assert_eq!(emissive_strength(&s).source, "multiplier");
        let j = emissive_strength_json(&s, &map, &emissive);
        assert_eq!(j["multiplier"], serde_json::json!(3225.8f32));
        assert!((j["strength"].as_f64().unwrap() - 32.258).abs() < 1e-3);
        // a map that did not decode does not light, so it has no strength
        assert!(emissive_strength_json(&s, &missing, &emissive).is_null());
        // the traffic-light counter (0) and a shader without the constant
        assert_eq!(emissive_strength(&shader("60643f2e", mult(0.0))).source, "runtime");
        assert_eq!(emissive_strength(&shader("60643f2e", serde_json::json!([]))).source, "default");
        // materials that do not light have none
        let alpha = crate::material::classify("d9ec330c", &[0, 0, 0, 0, 2, 0, 0, 0]);
        assert!(emissive_strength_json(&shader("d9ec330c", mult(5.0)), &map, &alpha).is_null());
    }

    #[test]
    fn every_constant_value_is_kept_with_its_type() {
        let s: crate::drawable::Shader = serde_json::from_value(serde_json::json!({
            "index": 0, "record_off": 0, "name_hash": "e3ba3129", "param_hashes": [], "textures": [], "flags": [],
            "constants": [
                {"hash": "0badf00d", "desc": "", "offset": 0, "values": [0.5, 0.0, 0.0, 0.0], "buffer": 3, "count": 1, "type": "float"},
                {"hash": "0badf00e", "desc": "", "offset": 16, "values": [1.0, 2.0, 3.0, 4.0], "buffer": 3, "count": 4, "type": "float4"},
                {"hash": "0badf00f", "desc": "", "offset": 32, "values": [f32::from_bits(7), 0.0, 0.0, 0.0], "buffer": 3, "count": 1, "type": "int"},
                {"hash": "0badf00d", "desc": "", "offset": 36, "values": [0.25, 0.0, 0.0, 0.0], "buffer": 7, "count": 1, "type": "float"},
                {"hash": "0badf010", "desc": "", "offset": 9999, "values": null, "buffer": 3, "count": 1}
            ]
        }))
        .unwrap();
        let (v, unread) = parameter_values(&s);
        // the names dictionary is not loaded in tests: keyed by hash, a repeat gets a number
        assert_eq!(v["0badf00d"], 0.5);
        assert_eq!(v["0badf00d #2"], 0.25);
        assert_eq!(v["0badf00e"], serde_json::json!([1.0, 2.0, 3.0, 4.0]));
        assert_eq!(v["0badf00f"], 7);
        assert_eq!(unread, vec!["0badf010".to_string()]);
    }

    #[test]
    fn tint_weight_reads_the_mask_and_strength() {
        let shader = |consts: serde_json::Value| -> crate::drawable::Shader {
            serde_json::from_value(serde_json::json!({"index": 0, "record_off": 0, "name_hash": "0badf00d", "param_hashes": [], "textures": [], "constants": consts})).unwrap()
        };
        let both = shader(serde_json::json!([
            {"hash": TINT_STRENGTH, "desc": "00400003", "offset": 0, "values": [1.0, 0.0, 0.0, 0.0]},
            {"hash": TINT_SMOOTH, "desc": "00400003", "offset": 4, "values": [0.0, 0.0, 0.0, 0.0]}
        ]));
        let st = |mask: bool| ShaderTextures {
            tint_palette: Some(vec![[255, 255, 255, 255]]),
            entries: if mask { vec![serde_json::json!({"param_hash": TINT_MASK, "png": "m.png", "hash64": "01"})] } else { vec![] },
            ..Default::default()
        };
        let w = tint_weight_json(&both, &st(true));
        assert_eq!(w["status"], "decoded");
        assert_eq!(w["strength"], 1.0);
        assert_eq!(w["mask"]["png"], "m.png");
        assert_eq!(w["full_palette"], false);
        // no mask (single-layer without speculartex2), or no palette
        assert_ne!(tint_weight_json(&both, &st(false))["status"], "decoded");
        assert!(tint_weight_json(&both, &ShaderTextures::default()).is_null());
    }

    #[test]
    fn tint_weight_decodes_two_layer_shaders() {
        let shader = |strength: f32, l0: f32, l1: f32| -> crate::drawable::Shader {
            serde_json::from_value(serde_json::json!({
                "index": 0, "record_off": 0, "name_hash": "89c8fe07", "param_hashes": [], "textures": [],
                "constants": [
                    {"hash": TINT_STRENGTH, "desc": "00400003", "offset": 0, "values": [strength, 0.0, 0.0, 0.0]},
                    {"hash": LYR0_TINT, "desc": "00400003", "offset": 4, "values": [l0, 0.0, 0.0, 0.0]},
                    {"hash": LYR1_TINT, "desc": "00400003", "offset": 8, "values": [l1, 0.0, 0.0, 0.0]}
                ]
            }))
            .unwrap()
        };
        let st = ShaderTextures {
            tint_palette: Some(vec![[255, 255, 255, 255]]),
            entries: vec![
                serde_json::json!({"param_hash": LYR0_MATB, "png": "l0_mb.png", "hash64": "01"}),
                serde_json::json!({"param_hash": LYR1_MATB, "png": "l1_mb.png", "hash64": "02"}),
            ],
            ..Default::default()
        };
        let w = tint_weight_json(&shader(1.0, 1.0, 0.0), &st);
        assert_eq!(w["status"], "decoded");
        assert_eq!(w["family"], "two_layer");
        assert_eq!(w["strength"], 1.0);
        assert_eq!(w["full_palette"], false);
        assert_eq!(w["layers"][0]["tint"], 1.0);
        assert_eq!(w["layers"][0]["mask"]["png"], "l0_mb.png");
        assert_eq!(w["layers"][1]["tint"], 0.0);
        assert_eq!(w["layers"][1]["mask"]["png"], "l1_mb.png");
        // strength 0 with both layers tinted applies the full palette colour
        assert_eq!(tint_weight_json(&shader(0.0, 1.0, 1.0), &st)["full_palette"], true);
        assert_eq!(tint_weight_json(&shader(0.0, 1.0, 0.0), &st)["full_palette"], false);
        assert!(tint_weight_json(&shader(1.0, 1.0, 0.0), &ShaderTextures::default()).is_null());
    }

    #[test]
    fn material_file_names_what_is_known() {
        let shaders: Vec<crate::drawable::Shader> = serde_json::from_value(serde_json::json!([{
            "index": 0, "record_off": 0, "name_hash": "0badf00d", "param_hashes": [], "textures": [],
            "constants": [
                {"hash": "11111111", "desc": "00400003", "offset": 0, "values": [1.0, 0.5, 0.0, 0.0]},
                {"hash": "22222222", "desc": "01001003", "offset": 16, "values": null}
            ]
        }])).unwrap();
        let mats = serde_json::json!([{"classification": {"class": "opaque"}, "base_color": "a.png", "normal": null,
            "textures": [{"param_hash": "33333333", "param_name": "diffusetex", "png": "a.png", "role_guess": "colour (sRGB)", "hash64": "00", "slices": ["a.png", "a_1.png"]},
                         {"param_hash": "44444444", "param_name": null, "status": "missing"},
                         {"param_hash": "44444444", "param_name": null, "png": "b.png"}]}]);
        let j = readable_materials("m", &shaders, &mats);
        let m = &j["materials"][0];
        assert_eq!(m["shader"], "0badf00d");
        assert_eq!(m["textures"]["diffusetex"]["file"], "a.png");
        assert_eq!(m["textures"]["diffusetex"]["slices"][1], "a_1.png");
        assert_eq!(m["textures"]["44444444"]["status"], "missing");
        assert_eq!(m["textures"]["44444444 #2"]["file"], "b.png");
        assert_eq!(m["parameters"]["11111111"], serde_json::json!([1.0, 0.5, 0.0, 0.0]));
        assert_eq!(m["parameters_not_read"], serde_json::json!(["22222222"]));
    }

    #[test]
    fn name_gap_rejects_same_dictionary_and_empty_spans() {
        let draws = [(10, 0), (20, 1), (30, 2)];
        assert!(gap_candidates(&draws, 20, 20).is_none());
        assert!(gap_candidates(&draws, 10, 20).is_none());
        assert!(gap_candidates(&draws, 21, 29).is_none());
        assert_eq!(gap_candidates(&draws, 10, 30), Some(&draws[1..2]));
    }

    #[test]
    fn lowest_populated_lod_is_primary_without_reordering_other_lods() {
        let group = || crate::gltf::NodeGroup { name: "member".into(), prims: vec![crate::gltf::TriPrim {
            name: "triangle".into(), positions: vec![[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: None, tangents: None, uvs: vec![], colors: None, colors1: None, regions: None, tint: None, indices: vec![0, 1, 2],
            material: None, joints: None, weights: None, joints1: None, weights1: None, morphs: Vec::new(),
        }] };
        let mut groups = vec![vec![], vec![], vec![group()], vec![group()], vec![], vec![group()]];
        assert_eq!(lod_exports(&groups), [(2, "model.glb".into()), (3, "model_lod3.glb".into()), (5, "model_lod5.glb".into())]);
        groups[0].push(group());
        assert_eq!(lod_exports(&groups)[0], (0, "model.glb".into()));
        assert_eq!(lod_exports(&groups)[1], (2, "model_lod2.glb".into()));
    }

    fn entry() -> Entry {
        Entry {
            id: "levels.rpf@10".into(), off: 0x10, csize: 100, usize: 100,
            streams: vec![[0x10, 100, 100]], kind: Kind::RageObj,
            sub: String::new(), ext: "bin".into(), name: Some("alpha_01".into()),
            rtype: Some("dr".into()), members: vec!["alpha_01".into(), "beta_02".into()],
        }
    }

    #[test]
    fn cached_ordinary_drawable_with_meshes_regenerates_missing_primary_glb() {
        use std::io::Write;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let work = std::env::temp_dir().join(format!("sixng-export-cache-test-{stamp}"));
        fs::create_dir_all(&work).unwrap();
        let mut sys = vec![0u8; 0x600];
        let put64 = |data: &mut [u8], at: usize, value: u64| data[at..at + 8].copy_from_slice(&value.to_le_bytes());
        // Ordinary drawable with one triangle, present only at LOD 2.
        for (at, target) in [(0x60, 0x100), (0x100, 0x120), (0x120, 0x180),
            (0x188, 0x200), (0x1a0, 0x220), (0x200, 0x280), (0x288, 0x400),
            (0x2c0, 0x480), (0x480, 0x420)] {
            put64(&mut sys, at, 0x5000_0000 | target);
        }
        for at in [0x108, 0x190] { sys[at..at + 4].copy_from_slice(&[1, 0, 1, 0]); }
        let mut gfx = vec![0u8; 0xb8];
        gfx[..4].copy_from_slice(&0x3063u32.to_le_bytes());
        gfx[4..8].copy_from_slice(&0x4201u32.to_le_bytes()); // positions end at 0x84
        for (i, p) in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]].iter().enumerate() {
            for (k, v) in p.iter().enumerate() { gfx[0x60 + i * 12 + k * 4..0x64 + i * 12 + k * 4].copy_from_slice(&v.to_le_bytes()); }
        }
        // One meshlet with one triangle and three vertex remaps.
        for (at, value) in [(0x90, 1u16), (0x94, 1), (0x98, 3), (0xb2, 1), (0xb4, 2)] {
            gfx[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        gfx[0xac..0xb0].copy_from_slice(&(1u32 << 7 | 2 << 14).to_le_bytes());
        for (at, offset, words) in [(0x400, 0u64, 0x24u32), (0x420, 0x90, 10)] {
            sys[at + 8..at + 12].copy_from_slice(&words.to_le_bytes());
            sys[at + 12..at + 16].copy_from_slice(&[4, 0, 8, 0]);
            put64(&mut sys, at + 0x18, 0x6000_0000 | offset);
        }
        let mut e = entry();
        e.members.clear();
        e.streams.clear();
        let mut archive = Vec::new();
        for data in [&sys, &gfx] {
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(data).unwrap();
            let compressed = encoder.finish().unwrap();
            e.streams.push([archive.len() as u64, compressed.len() as u64, data.len() as u64]);
            archive.extend(compressed);
        }
        let a = ArchiveInfo { id: "levels.rpf".into(), path: work.join("levels.rpf"), size: archive.len() as u64, container: "rpf9".into() };
        crate::atomic::write(&a.path, archive).unwrap();
        let o = ExportOptions { out: work.join("out"), png: false, dds: false, raw: false,
            force: false, skip_embedded_textures: true, lod: LodSelection::Default, obj: false, body_shape: vec![], head_skin: 0, animal_coat: 0, paint: None, tex_remap: Default::default(), ped_tints: Default::default(), part_skins: Default::default(), part_decorations: Default::default(), skin_tone: 0, part_colours: Default::default(), part_presets: Default::default(), part_flat_colours: Default::default(), part_hidden: Default::default(), part_layers: Default::default() };
        let dir = o.out.join("models/levels").join(export_base_name(&e));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("model.json");
        crate::atomic::write(&marker, br#"{"meshes":[{"lod":2}],"glb":null,"lod_glbs":["model_lod2.glb"]}"#).unwrap();
        crate::atomic::write(dir.join("model_lod2.glb"), b"old layout").unwrap();
        let item = export_entry(&a, &e, &o).unwrap();
        assert_eq!(item.status, "ok");
        assert_eq!(&fs::read(dir.join("model.glb")).unwrap()[..4], b"glTF");
        assert!(!dir.join("model_lod2.glb").exists());
        let meta: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(meta["glb"], "model.glb");
        assert_eq!(meta["meshes"][0]["lod"], 2);
        assert_eq!(meta["triangle_count"], 1);
        assert_eq!(export_entry(&a, &e, &o).unwrap().status, "skipped");
        fs::remove_file(dir.join("model.glb")).unwrap();
        // Resources with no meshes must remain cached even without a GLB.
        for metadata in [br#"{"meshes":[]}"#.as_slice(), b"{}"] {
            crate::atomic::write(&marker, metadata).unwrap();
            assert_eq!(export_entry(&a, &e, &o).unwrap().status, "skipped");
            assert_eq!(fs::read(&marker).unwrap(), metadata);
        }
        e.rtype = Some("txd".into());
        let tdir = o.out.join("textures/levels").join(export_base_name(&e));
        fs::create_dir_all(&tdir).unwrap();
        crate::atomic::write(tdir.join("dictionary.json"), b"{}").unwrap();
        assert_eq!(export_entry(&a, &e, &o).unwrap().status, "skipped");
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn indexed_member_names_override_the_first_resource_name() {
        let e: Entry = serde_json::from_slice(&serde_json::to_vec(&entry()).unwrap()).unwrap();
        let mut names = std::collections::HashMap::new();
        register_model_names(&mut names, &e);
        for name in &e.members {
            assert_eq!(names[&crate::meta7a::joaat(name)], (name.clone(), format!("{}#{name}", e.id)));
        }
        let selected = member_entry(&e, "alpha_01").unwrap();
        assert_eq!(selected.streams, e.streams);
        assert_eq!(selected.name.as_deref(), Some("alpha_01"));
        assert_eq!(export_base_name(&selected), "alpha_01_10_member");
        assert_eq!(export_base_name(&e), "alpha_01_10");
        assert_eq!(entry_off(&selected.id), e.off);
        assert!(!export_base_name(&selected).contains('#'));
        assert!(member_entry(&e, "../bad").is_err());
    }

    #[test]
    fn workspace_rejects_older_index_versions() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let work = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/index-version-test-{stamp}"));
        let ws = Workspace { game: work.clone(), work: work.clone() };
        let a = ArchiveInfo { id: "levels.rpf".into(), path: work.join("levels.rpf"), size: 100, container: "rpf9".into() };
        let mut ix = ArchiveIndex {
            tool_version: "4".into(), archive: a.id.clone(), path: String::new(), size: 100,
            mtime: 0, header: None, container: "rpf9".into(), entries: vec![entry()], stats: Default::default(), names_done: true,
        };
        fs::create_dir_all(ws.index_dir()).unwrap();
        scan::save_index(&ws.index_dir(), &ix).unwrap();
        assert!(ws.load_index(&a).unwrap_err().to_string().contains("index is from an older version"));
        ix.tool_version = crate::INDEX_VERSION.into();
        scan::save_index(&ws.index_dir(), &ix).unwrap();
        assert!(ws.load_index(&a).is_ok());
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn resolver_rejects_members_on_non_drawables() {
        let mut e = entry();
        e.rtype = Some("txd".into());
        let entries = [e];
        let resolver = ModelResolver::new(&entries);
        assert!(resolver.resolve(&entries, "10#alpha_01").is_err());
        assert!(resolver.resolve(&entries, "levels.rpf@10").is_ok());
        assert!(resolver.resolve(&entries, "LEVELS.RPF@10").is_ok());
        assert!(resolver.resolve(&entries, "0x10").is_ok());
        assert!(resolver.resolve(&entries, "other.rpf@10").is_err());
    }

    #[test]
    fn export_filter_uses_resolved_member_ids() {
        let ix = ArchiveIndex {
            tool_version: crate::INDEX_VERSION.into(), archive: "levels.rpf".into(),
            path: String::new(), size: 100, mtime: 0, header: None, container: "rpf9".into(),
            entries: vec![entry()], stats: Default::default(), names_done: true,
        };
        for id in ["0x10#beta_02", "levels@10#beta_02", "LEVELS.RPF@10#beta_02", " 10#beta_02 "] {
            let f = Filter { ids: vec![id.into()], ..Default::default() };
            let selected = f.select_exports(&ix).unwrap();
            assert_eq!(selected.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["levels.rpf@10#beta_02"], "{id}");
        }
        let f = Filter { ids: vec!["levels.rpf@10".into(), "0x10#beta_02".into(), "levels@10#beta_02".into()], ..Default::default() };
        assert_eq!(f.select_exports(&ix).unwrap().len(), 2);
    }

    #[test]
    fn export_filter_accepts_member_ids_and_preserves_plain_entry_selection() {
        let e = entry();
        let ix = ArchiveIndex {
            tool_version: crate::INDEX_VERSION.into(), archive: "levels.rpf".into(),
            path: String::new(), size: 100, mtime: 0, header: None, container: "rpf9".into(),
            entries: vec![e.clone()], stats: Default::default(), names_done: true,
        };
        let f = Filter { ids: vec![format!("{}#beta_02", e.id)], ..Default::default() };
        let selected = f.select_exports(&ix).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "levels.rpf@10#beta_02");
        assert_eq!(selected[0].name.as_deref(), Some("beta_02"));
        let bare = Filter { ids: vec!["10#beta_02".into()], ..Default::default() };
        assert_eq!(bare.select_exports(&ix).unwrap()[0].id, selected[0].id);
        assert_eq!(Filter::default().select_exports(&ix).unwrap()[0].id, e.id);
        let f = Filter { ids: vec![e.id.clone(), format!("{}#alpha_01", e.id)], ..Default::default() };
        assert_eq!(f.select_exports(&ix).unwrap().len(), 2);
    }

    #[test]
    fn lod_selection_parsing_and_paths() {
        assert_eq!(LodSelection::parse("all").unwrap(), LodSelection::All);
        assert_eq!(LodSelection::parse("ALL").unwrap(), LodSelection::All);
        assert_eq!(LodSelection::parse("0").unwrap(), LodSelection::Only(vec![0]));
        assert_eq!(LodSelection::parse("2, 0, 2, 1").unwrap(), LodSelection::Only(vec![2, 0, 1]));
        assert!(LodSelection::parse("").is_err());
        assert!(LodSelection::parse("8").is_err());
        assert!(LodSelection::parse("high").is_err());
        assert!(LodSelection::parse("1,,2").is_err());

        let base = Path::new("/tmp/ali.glb");
        assert_eq!(LodSelection::glb_path_for_lod(base, 2, false), Path::new("/tmp/ali.glb"));
        assert_eq!(LodSelection::glb_path_for_lod(base, 0, true), Path::new("/tmp/ali.glb"));
        assert_eq!(LodSelection::glb_path_for_lod(base, 2, true), Path::new("/tmp/ali_lod2.glb"));
        assert_eq!(LodSelection::Default.resolve_levels(4), vec![0]);
        assert_eq!(LodSelection::All.resolve_levels(4), vec![0, 1, 2, 3]);
        assert_eq!(LodSelection::Only(vec![1, 3]).resolve_levels(4), vec![1, 3]);
    }

    #[test]
    fn selective_lod_exports_pick_exact_or_nearest_lower() {
        let group = || crate::gltf::NodeGroup { name: "m".into(), prims: vec![crate::gltf::TriPrim {
            name: "tri".into(), positions: vec![[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: None, tangents: None, uvs: vec![], colors: None, colors1: None, regions: None, tint: None, indices: vec![0, 1, 2],
            material: None, joints: None, weights: None, joints1: None, weights1: None, morphs: Vec::new(),
        }] };
        let groups = vec![vec![group()], vec![group()], vec![], vec![group()]];
        // Exact match
        let (lods, warns) = select_lod_exports(&groups, &LodSelection::Only(vec![1]));
        assert_eq!(lods, [(1, "model_lod1.glb".into())]);
        assert!(warns.is_empty());
        // Missing slot 2 falls back to highest populated <= 2 (slot 1) with a warning
        let (lods, warns) = select_lod_exports(&groups, &LodSelection::Only(vec![2]));
        assert_eq!(lods, [(1, "model_lod1.glb".into())]);
        assert_eq!(warns.len(), 1);
        // Requesting 1 and 2 deduplicates to slot 1
        let (lods, warns) = select_lod_exports(&groups, &LodSelection::Only(vec![1, 2]));
        assert_eq!(lods, [(1, "model_lod1.glb".into())]);
        assert_eq!(warns.len(), 1);
        // Requesting 0 and 3 writes both
        let (lods, warns) = select_lod_exports(&groups, &LodSelection::Only(vec![0, 3]));
        assert_eq!(lods, [(0, "model.glb".into()), (3, "model_lod3.glb".into())]);
        assert!(warns.is_empty());
        // Default / All keeps existing primary naming
        let (lods, warns) = select_lod_exports(&groups, &LodSelection::Default);
        assert_eq!(lods, [(0, "model.glb".into()), (1, "model_lod1.glb".into()), (3, "model_lod3.glb".into())]);
        assert!(warns.is_empty());
    }

    #[test]
    fn model_cache_tracks_requested_lods() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("sixng-lod-cache-test-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("model.json");
        // Single-LOD export of LOD 2
        crate::atomic::write(&marker, br#"{"meshes":[{"lod":2}],"glb":"model_lod2.glb","lod_glbs":["model_lod2.glb"],"requested_lods":[2]}"#).unwrap();
        crate::atomic::write(dir.join("model_lod2.glb"), b"glTF").unwrap();
        assert!(model_cache_ok(&dir, &marker, &LodSelection::Only(vec![2]), false, false));
        // Requesting OBJ when only GLB exists invalidates the cache until OBJ + MTL exist
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::Only(vec![2]), true, false));
        crate::atomic::write(dir.join("model_lod2.obj"), b"# obj").unwrap();
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::Only(vec![2]), true, false));
        crate::atomic::write(dir.join("model_lod2.mtl"), b"# mtl").unwrap();
        assert!(model_cache_ok(&dir, &marker, &LodSelection::Only(vec![2]), true, false));
        // Requesting another LOD or default full export invalidates the cache
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::Only(vec![1]), false, false));
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::All, false, false));
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::Default, false, false));
        // Removing the GLB invalidates the cache
        fs::remove_file(dir.join("model_lod2.glb")).unwrap();
        assert!(!model_cache_ok(&dir, &marker, &LodSelection::Only(vec![2]), false, false));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wave3_fur_water_and_breakable_glass_metadata() {
        let mk = |hash: &str| crate::drawable::Shader {
            index: 0,
            record_off: 0,
            name_hash: hash.into(),
            param_hashes: vec![],
            flags: vec![],
            textures: vec![],
            constants: vec![],
        };
        let fur = fur_shell_json(&mk("4fd1f714")).unwrap();
        assert_eq!(fur["shell_offset"], "0.33 - layer");
        assert!(fur_shell_json(&mk("97596162")).is_none());

        let water = water_surface_json(&mk("97596162")).unwrap();
        assert_eq!(water["ior"], 1.333);
        assert_eq!(water["fresnel_f0"], 0.02);
        assert!(water_surface_json(&mk("4fd1f714")).is_none());

        let glass = breakable_glass_json(&mk("6a817597")).unwrap();
        assert_eq!(glass["specular_aa_cap"], 0.18);
        assert!(breakable_glass_json(&mk("97596162")).is_none());
    }

    #[test]
    fn export_decorations_raw_textures_saves_skin_and_garment_slots() {
        let dir = std::env::temp_dir().join(format!("sixng_deco_raw_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = crate::rawtex::RawTexSink::new(&dir);
        let mk_layer = |textures: Vec<u64>, flags: u32| crate::peddeco::Layer {
            textures,
            const_diffuse: 0,
            const_extra: [0; 4],
            colours: [0; 3],
            clip: [[f32::MAX; 4]; 4],
            flags,
            opacity: 1.0,
            saturation: 1.0,
            mode: 0,
            uv: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            p3: [[0.0; 4]; 3],
            zone: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            record_uv: 0,
        };
        // Skin tattoo with diffuse + normal + paired mask layer, plus garment decal
        let skin_deco = crate::peddeco::Decoration {
            name: 0x1234_5678,
            category: 0x1028_0a31, // head
            layers: vec![
                mk_layer(vec![0xdead_0001, 0xdead_0002], 0),
                mk_layer(vec![0xdead_0003], 0x20),
            ],
            projection: 0,
        };
        let garment_deco = crate::peddeco::Decoration {
            name: 0x9999_0001,
            category: 0x1111_2222, // non-skin garment
            layers: vec![mk_layer(vec![0xbeef_0001, 0, 0xbeef_0002], 0)],
            projection: 0,
        };
        let found = vec![&skin_deco, &garment_deco];
        export_decorations_raw_textures(&sink, &found, Some("head_test"), |_| {
            Some(std::sync::Arc::new(crate::peddeco::Image {
                w: 2,
                h: 2,
                rgba: vec![200, 100, 50, 255].repeat(4),
                srgb: true,
            }))
        });
        assert_eq!(sink.file_count(), 5);
        assert!(dir.join("tattoos").join("00000000dead0001.png").is_file());
        assert!(dir.join("tattoos").join("00000000dead0002.png").is_file());
        assert!(dir.join("tattoos").join("00000000dead0003.png").is_file());
        assert!(dir.join("tattoos").join("00000000beef0001.png").is_file());
        assert!(dir.join("tattoos").join("00000000beef0002.png").is_file());
        let manifest = sink.write_manifest().unwrap().unwrap();
        let text = std::fs::read_to_string(&manifest).unwrap();
        assert!(text.contains("\"deco_12345678\""));
        assert!(text.contains("\"garment decal\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_rg_mr_png_repacks_r_metallic_g_roughness_and_drops_bc5_z() {
        let dir = std::env::temp_dir().join(format!("sixng_rg_mr_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tdir = dir.join("textures").join("ttpf");
        std::fs::create_dir_all(&tdir).unwrap();
        // Source pixel 0: full metal (R=250), smooth (G=32), fake BC5 Z (B=255)
        // Source pixel 1: dielectric (R=0), rough (G=210), fake BC5 Z (B=240)
        let src_px = [250u8, 32, 255, 255, 0, 210, 240, 255];
        texture::save_png(&tdir.join("abcd1234.png"), &src_px, 2, 1).unwrap();
        let rel_mr = write_rg_mr_png(&dir, "textures/ttpf/abcd1234.png", false).unwrap();
        assert_eq!(rel_mr, "textures/ttpf/abcd1234_mr.png");
        let out = image::open(dir.join(&rel_mr)).unwrap().to_rgba8();
        assert_eq!(out.dimensions(), (2, 1));
        assert_eq!(out.get_pixel(0, 0).0, [255, 32, 250, 255]);
        assert_eq!(out.get_pixel(1, 0).0, [255, 210, 0, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_three_row_tint_mask_distinguishes_rgb_masks_from_abrasion_maps() {
        // 3-channel tint mask: mostly base region (R=0, G=115, B=0) with R=255 and B=255 patches.
        let tint_mask = [
            0u8, 115, 0, 255,
            0, 115, 0, 255,
            255, 115, 0, 255,
            0, 115, 255, 255,
        ];
        assert!(is_three_row_tint_mask(&tint_mask));
        // Standard ped_standard_muv speculartex: B centered around 128 (Linear Light abrasion).
        let abrasion = [
            0u8, 128, 128, 255,
            10, 124, 132, 255,
            5, 130, 120, 255,
            0, 126, 127, 255,
        ];
        assert!(!is_three_row_tint_mask(&abrasion));
    }

    #[test]
    fn cloth_skin_fallback_reads_head_record_fields() {
        let rec = serde_json::json!({
            "cloth_tint": {"palette": 0x1a5e_6fbfu32, "rows": [57, 6, 0]},
            "cloth_flat_colour": [180, 90, 20],
            "cloth_preset": 0x428d_a243u32,
        });
        let fb = ClothSkinFallback::from_head(Some(&(Vec::new(), rec)));
        assert_eq!(fb.tint, Some((0x1a5e_6fbf, [57, 6, 0])));
        assert_eq!(fb.flat_colour, Some([180, 90, 20]));
        assert_eq!(fb.preset, Some(0x428d_a243));
        assert_eq!(ClothSkinFallback::from_head(None).tint, None);
    }

    #[test]
    fn write_embedded_dds_writes_linear_1d_tint_palette_dx10() {
        let dir = std::env::temp_dir().join(format!("sixng_emb_dds_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // 4x1 RGBA8 (DXGI 28) linear embedded tint palette in resource graphics segment.
        let gfx: Vec<u8> = [
            255, 0, 0, 255,
            0, 255, 0, 255,
            0, 0, 255, 255,
            255, 255, 255, 255,
        ]
        .to_vec();
        let res = Resource { sys: Vec::new(), gfx: gfx.clone(), gfx_base: 0 };
        let ti = texture::TexInfo {
            name: "tint_pal".into(),
            width: 4,
            height: 1,
            depth: 1,
            dimension: 1,
            mips: 1,
            dxgi_format: 28,
            format: texture::dxgi_name(28),
            struct_off: 0,
            data_off: 0,
            size_field: gfx.len() as u32,
            swizzle: "linear".into(),
        };
        let p = dir.join("textures").join("abcd.dds");
        write_embedded_dds(&res, &ti, &p).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[0..4], b"DDS ");
        assert_eq!(&bytes[84..88], b"DX10");
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(bytes[128..132].try_into().unwrap()), 28);
        assert_eq!(&bytes[148..], &gfx[..]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_apply_part_skin_overrides_eye_shader_only() {
        let eye_sh = crate::skinspec::EYE_SHADERS[0];
        let cap_sh = crate::skinspec::EYE_CAP_SHADERS[0];
        // Missing albedo always accepts part_skins
        assert!(should_apply_part_skin("head_mr1_000_full", "some_shader", false));
        // Existing albedo on non-eye parts is preserved
        assert!(!should_apply_part_skin("head_mr1_000_full", eye_sh, true));
        // Existing default iris on `*_eyes*` with eye shader is overridden by wardrobe part_skins
        assert!(should_apply_part_skin("head_mr1_000_eyes_full", eye_sh, true));
        // Cornea / tear-meniscus shader on `*_eyes*` is NOT overridden
        assert!(!should_apply_part_skin("head_mr1_000_eyes_full", cap_sh, true));
    }

    #[test]
    fn readable_materials_preserves_metallic_roughness_and_clothskin_applies_rules() {
        let shaders: Vec<crate::drawable::Shader> = serde_json::from_value(serde_json::json!([{
            "index": 0, "record_off": 0, "name_hash": "d5ed50f4", "param_hashes": [], "textures": [], "constants": []
        }])).unwrap();
        let mats = serde_json::json!([{
            "classification": {"class": "opaque"},
            "base_color": "textures/ttpf/albedo.png",
            "normal": "textures/ttpf/nrm.png",
            "metallic_roughness": "textures/ttpf/spec_muv_mr.png",
            "textures": []
        }]);
        let j = readable_materials("mask", &shaders, &mats);
        assert_eq!(j["materials"][0]["metallic_roughness"], "textures/ttpf/spec_muv_mr.png");

        // All-placeholder MUV always accepts clothskin fallback (painted or preset/tint).
        assert!(clothskin_applies(true, true, false));
        assert!(clothskin_applies(true, true, true));
        // Non-placeholder MUV (binds its own curvature speculartex/bumptex, no albedo)
        // accepts clothskin fallback ONLY for ready-painted sRGB entries (e.g. novelty masks),
        // leaving standard GarmentPreset garments untouched.
        assert!(clothskin_applies(false, true, true));
        assert!(!clothskin_applies(false, true, false));
        assert!(!clothskin_applies(false, false, true));

        // Preset/styled variations on all-placeholder MUV garments still allow
        // linear `part_skins` injection and `cloth_skins` placeholder slot fill,
        // while non-placeholder MUV garments keep their own curvature slots.
        assert!(part_skin_allows_linear_muv(false, false));
        assert!(part_skin_allows_linear_muv(false, true));
        assert!(part_skin_allows_linear_muv(true, true));
        assert!(!part_skin_allows_linear_muv(true, false));
        assert!(clothskin_should_run(true, true, true));
        assert!(clothskin_should_run(false, false, true));
        assert!(!clothskin_should_run(true, false, true));
        assert!(!clothskin_should_run(false, false, false));

        // Raw R=metallic, G=roughness repacking matches glTF G=roughness, B=metallic.
        let packed = pack_rg_to_gltf_mr(&[200, 40, 128, 255, 0, 230, 255, 128]);
        assert_eq!(packed, vec![255, 40, 200, 255, 255, 230, 0, 255]);
    }

    #[test]
    fn bake_res_parse_guard_and_target_sizing_rules() {
        assert_eq!(parse_bake_res("auto").unwrap(), 0);
        assert_eq!(parse_bake_res("0").unwrap(), 0);
        assert_eq!(parse_bake_res("1K").unwrap(), 1024);
        assert_eq!(parse_bake_res("2048").unwrap(), 2048);
        assert_eq!(parse_bake_res("4k").unwrap(), 4096);
        assert_eq!(parse_bake_res("8K").unwrap(), 8192);
        assert!(parse_bake_res("16k").is_err());
        assert_eq!(format_bake_res(0), "Auto");
        assert_eq!(format_bake_res(4096), "4K");
        assert_eq!(format_bake_res(8192), "8K");

        // RAII guard overrides only the calling thread (never races sibling parallel tests) and restores on drop.
        {
            let _g = enter_bake_res(4096);
            assert_eq!(bake_res(), 4096);
            let other = std::thread::spawn(bake_res).join().unwrap();
            assert_eq!(other, 0);
            // Re-entrant high-res guard on the same thread must never deadlock.
            let _outer = high_res_bake_guard(4096, 4096);
            let _inner = high_res_bake_guard(8192, 4096);
        }
        assert_eq!(bake_res(), 0);

        // Standard target sizing: preserve aspect, upscale up to target, never downscale.
        assert_eq!(bake_target_dims(512, 512, 0), (512, 512));
        assert_eq!(bake_target_dims(512, 512, 1024), (1024, 1024));
        assert_eq!(bake_target_dims(512, 1024, 4096), (2048, 4096));
        assert_eq!(bake_target_dims(1024, 512, 8192), (8192, 4096));
        assert_eq!(bake_target_dims(2048, 2048, 1024), (2048, 2048));
        assert_eq!(bake_target_dims(512, 512, 16384), (8192, 8192));

        // 2W x H (Space::BodyUpper / udim_unfold): clamp longer edge so 8K never becomes 16384x8192.
        assert_eq!(bake_wide_target_dims(1024, 1024, 2, 0), (2048, 1024));
        assert_eq!(bake_wide_target_dims(1024, 1024, 2, 4096), (4096, 2048));
        assert_eq!(bake_wide_target_dims(2048, 2048, 2, 8192), (8192, 4096));
        assert_eq!(bake_wide_target_dims(4096, 4096, 2, 4096), (4096, 2048));
        assert_eq!(bake_wide_target_dims(8192, 8192, 2, 8192), (8192, 4096));
        assert_eq!(bake_wide_target_dims(512, 512, 2, 1024), (1024, 512));
    }

    #[test]
    fn bake_res_resize_helpers_preserve_nearest_ids_and_unit_normals() {
        // Nearest resize for `speculartex2` keeps discrete region IDs strictly untouched.
        let src_ids = vec![
            10, 16, 0, 255, 20, 240, 0, 255,
            30, 32, 0, 255, 40, 128, 0, 255,
        ];
        let up_ids = resize_rgba_nearest(&src_ids, 2, 2, 8, 8);
        assert_eq!(up_ids.len(), 8 * 8 * 4);
        for px in up_ids.chunks_exact(4) {
            assert!(matches!(px[1], 16 | 32 | 128 | 240), "unexpected blended spec2.G id: {}", px[1]);
        }

        // Bilinear normal resize renormalizes every interpolated tangent vector to unit length.
        // Left pixel = (-0.707, 0, 0.707), right pixel = (+0.707, 0, 0.707); linear midpoint has
        // Z = 0.707 (< 1.0), which renormalization restores to (0, 0, 1) -> [128, 128, 255].
        let n_left = [(((-0.7071_f32) * 0.5 + 0.5) * 255.0).round() as u8, 128, ((0.7071_f32 * 0.5 + 0.5) * 255.0).round() as u8, 255];
        let n_right = [((0.7071_f32 * 0.5 + 0.5) * 255.0).round() as u8, 128, ((0.7071_f32 * 0.5 + 0.5) * 255.0).round() as u8, 255];
        let mut src_n = Vec::new();
        src_n.extend_from_slice(&n_left);
        src_n.extend_from_slice(&n_right);
        let up_n = resize_normal_rgba(&src_n, 2, 1, 5, 1);
        for px in up_n.chunks_exact(4) {
            let nx = px[0] as f32 / 255.0 * 2.0 - 1.0;
            let ny = px[1] as f32 / 255.0 * 2.0 - 1.0;
            let nz = px[2] as f32 / 255.0 * 2.0 - 1.0;
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            assert!((len - 1.0).abs() < 0.03, "expected unit normal, got {px:?} len={len}");
            assert_eq!(px[3], 255);
        }
        // Center pixel (x = 2 of 0..5) sits halfway between left and right: must point straight +Z.
        let mid = &up_n[2 * 4..2 * 4 + 4];
        assert!((mid[0] as i32 - 128).abs() <= 1 && mid[2] >= 254, "expected +Z center normal, got {mid:?}");
    }

    #[test]
    fn bake_res_deblock_and_mitchell_bicubic_smooth_4x4_seams_preserve_edges_and_unit_normals() {
        // 1. 4x4 BC staircase on smooth skin is smoothed (~3x seam-step reduction),
        //    while crisp edges and block interiors remain untouched and 1:1 is a byte-exact no-op.
        let (w, h) = (16usize, 16usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                if y < 8 {
                    // Smooth 4x4 block staircase: +10 per 4-texel block in X.
                    let v = (110 + (x / 4) * 10) as u8;
                    rgba[o..o + 4].copy_from_slice(&[v, v, v, 255]);
                } else {
                    // Sharp high-contrast edge aligned on x = 8, plus sharp interior 1px feature at x = 6.
                    let v = if x < 8 { if x == 6 { 210 } else { 30 } } else { 210 };
                    rgba[o..o + 4].copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
        // 1:1 native-res must be a byte-for-byte no-op (zero deblocking).
        assert_eq!(resize_rgba_bilinear(&rgba, w as u32, h as u32, w as u32, h as u32), rgba);

        let deb = deblock_4x4_rgba(&rgba, w, h);
        // Smooth staircase seam at (y=2, x=3|4): raw step 10.0 -> ~3.33.
        let seam_p0 = deb[(2 * w + 3) * 4];
        let seam_q0 = deb[(2 * w + 4) * 4];
        assert!(
            (seam_q0 - seam_p0) < 4.0 && seam_p0 > 112.5 && seam_q0 < 117.5,
            "expected smooth 4x4 staircase seam to be reduced ~3x, got p0={seam_p0}, q0={seam_q0}"
        );
        // Block interior texels (y=2, x=1,2) stay untouched.
        assert_eq!(deb[(2 * w + 1) * 4], 110.0);
        assert_eq!(deb[(2 * w + 2) * 4], 110.0);
        // Sharp high-contrast edge at (y=12, x=7|8) and interior feature at (y=12, x=6) stay 100% crisp.
        assert_eq!(deb[(12 * w + 6) * 4], 210.0);
        assert_eq!(deb[(12 * w + 7) * 4], 30.0);
        assert_eq!(deb[(12 * w + 8) * 4], 210.0);

        // True linear ramp has identically zero distortion under 4x4 deblocking.
        let mut ramp = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let v = (40 + x * 4) as u8;
                ramp[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let deb_ramp = deblock_4x4_rgba(&ramp, w, h);
        for (i, (&src, &dst)) in ramp.iter().zip(&deb_ramp).enumerate() {
            assert!((src as f32 - dst).abs() < 1e-4, "linear ramp altered at byte {i}: {src} -> {dst}");
        }

        // 2. Mitchell-Netravali partition of unity & tight overshoot bound on sharp step edge.
        for step in 0..=10 {
            let f = step as f32 * 0.1;
            let sum = mitchell_netravali(1.0 + f)
                + mitchell_netravali(f)
                + mitchell_netravali(1.0 - f)
                + mitchell_netravali(2.0 - f);
            assert!((sum - 1.0).abs() < 1e-5, "Mitchell-Netravali weights must sum to 1, got {sum}");
        }
        let mut edge = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let v = if x < 8 { 40 } else { 200 };
                edge[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let up_edge = resize_rgba_bilinear(&edge, w as u32, h as u32, 64, 64);
        let mut min_v = 255u8;
        let mut max_v = 0u8;
        for px in up_edge.chunks_exact(4) {
            min_v = min_v.min(px[0]);
            max_v = max_v.max(px[0]);
        }
        // Mitchell-Netravali max negative lobe is -32/882 (~3.63%, ~5.8 levels on a 160-level step,
        // less than half of Catmull-Rom's ~8.3% / 13-level overshoot).
        assert!(min_v >= 34 && max_v <= 206, "unexpected bicubic ringing on 40->200 step: [{min_v}, {max_v}]");
        assert_eq!(up_edge[(32 * 64 + 4) * 4], 40);
        assert_eq!(up_edge[(32 * 64 + 60) * 4], 200);

        // 3. Split R/G normal deblocking + Mitchell-Netravali bicubic + unit-Z reconstruction.
        let mut nrm = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let (r, g) = if y < 8 {
                    // Gentle BC5 4x4 block steps on smooth curved surface.
                    ((116 + (x / 4) * 10) as u8, (124 + (y / 4) * 8) as u8)
                } else {
                    // Sharp normal crease aligned on x = 8, plus grazing normal on right.
                    if x < 8 { (32u8, 128u8) } else { (224u8, 128u8) }
                };
                let nx = r as f32 / 255.0 * 2.0 - 1.0;
                let ny = g as f32 / 255.0 * 2.0 - 1.0;
                let nz = (1.0 - nx * nx - ny * ny).max(0.0).sqrt();
                let b = ((nz * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                nrm[o..o + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        // 1:1 normal passthrough is byte-exact.
        assert_eq!(resize_normal_rgba(&nrm, w as u32, h as u32, w as u32, h as u32), nrm);

        let deb_rg = deblock_4x4_normal_rg(&nrm, w, h);
        // Smooth R seam at (y=2, x=3|4) is softened ~3x; sharp crease at (y=12, x=7|8) is untouched.
        let nr_p0 = deb_rg[(2 * w + 3) * 2];
        let nr_q0 = deb_rg[(2 * w + 4) * 2];
        assert!(
            (nr_q0 - nr_p0) < 4.0,
            "expected smooth BC5 normal seam to be deblocked, got p0={nr_p0}, q0={nr_q0}"
        );
        assert_eq!(deb_rg[(12 * w + 7) * 2], 32.0);
        assert_eq!(deb_rg[(12 * w + 8) * 2], 224.0);

        // Upscale 16x16 -> 64x64 and verify unit length + non-negative Z everywhere.
        let up_nrm = resize_normal_rgba(&nrm, w as u32, h as u32, 64, 64);
        assert_eq!(up_nrm.len(), 64 * 64 * 4);
        for px in up_nrm.chunks_exact(4) {
            let nx = px[0] as f32 / 255.0 * 2.0 - 1.0;
            let ny = px[1] as f32 / 255.0 * 2.0 - 1.0;
            let nz = px[2] as f32 / 255.0 * 2.0 - 1.0;
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            assert!((len - 1.0).abs() < 0.02, "expected unit normal after bicubic + Z-reconstruct, got {px:?} len={len}");
            assert!(nz >= -0.01, "expected non-negative tangent Z, got {px:?} nz={nz}");
            assert_eq!(px[3], 255);
        }
    }

    #[test]
    fn bake_res_cache_keys_keep_auto_unchanged_and_separate_explicit_resolutions() {
        assert_eq!(bake_res_suffix(0), "");
        assert_eq!(bake_res_suffix(1024), "_r1024");
        assert_eq!(bake_res_suffix(4096), "_r4096");
        assert_eq!(bake_res_suffix(8192), "_r8192");

        let names = [0x1111_2222u32, 0x3333_4444];
        let legacy = [0u32].iter().chain(&names).fold(
            (0xcbf2_9ce4_8422_2325u64 ^ crate::peddeco::BAKE_RULE as u64).wrapping_mul(0x100_0000_01b3),
            |h, &n| (h ^ n as u64).wrapping_mul(0x100_0000_01b3),
        );
        // Auto (0) must remain byte-for-byte identical to the legacy hash.
        assert_eq!(deco_bake_cache_key(0, &names, 0), legacy);
        let keys: std::collections::HashSet<u64> = BAKE_RES_PRESETS.iter().map(|&r| deco_bake_cache_key(0, &names, r)).collect();
        assert_eq!(keys.len(), BAKE_RES_PRESETS.len());
    }

    #[test]
    fn part_skin_normal_falls_back_to_parent_and_bound_head_triggers_spec2_fill() {
        // Child state overrides albedo (0x1111) with normal = 0; parent state supplies stored normal 0x2222.
        let list = [(0x1111u64, 0u64), (0x9999u64, 0x2222u64)];
        assert_eq!(resolve_part_skin_normal(0x1111, &list, |h| h == 0x2222), 0x2222);
        // Exact child match wins over parent when both are stored.
        let list_exact = [(0x1111u64, 0x3333u64), (0x9999u64, 0x2222u64)];
        assert_eq!(resolve_part_skin_normal(0x1111, &list_exact, |h| matches!(h, 0x2222 | 0x3333)), 0x3333);
        // Unstored child normal falls back to stored parent normal.
        assert_eq!(resolve_part_skin_normal(0x1111, &list_exact, |h| h == 0x2222), 0x2222);

        // Head shader binding diffusetex + bumptex + speculartex but missing speculartex2 must trigger fill.
        let mk_tex = |ph: &str, h: &str| crate::drawable::TexRef { param: 0, param_hash: ph.into(), hash64: h.into(), hash32: String::new() };
        let head_missing_spec2 = crate::drawable::Shader {
            index: 0,
            record_off: 0,
            name_hash: "379efcef".into(),
            flags: vec![0; 8],
            param_hashes: vec![],
            textures: vec![
                mk_tex("c8e8c282", "0000000000000001"),
                mk_tex("1e77bf4c", "0000000000000002"),
                mk_tex("c6f46e79", "0000000000000003"),
            ],
            constants: vec![],
        };
        assert!(head_needs_spec_or_normal_fill(&head_missing_spec2, |_| true));
        // Once speculartex2 is also stored, fill is no longer needed.
        let mut head_complete = head_missing_spec2.clone();
        head_complete.textures.push(mk_tex("739e3d0d", "0000000000000004"));
        assert!(!head_needs_spec_or_normal_fill(&head_complete, |_| true));
        // Non-head shaders never trigger head fill.
        let mut body_shader = head_missing_spec2;
        body_shader.name_hash = "210fbc6a".into();
        assert!(!head_needs_spec_or_normal_fill(&body_shader, |_| true));

        // Scoped viewer preview guard restores cleanly on drop.
        assert!(!is_viewer_preview());
        {
            let _g = enter_viewer_preview();
            assert!(is_viewer_preview());
        }
        assert!(!is_viewer_preview());
    }

    #[test]
    fn enter_rig_mode_scopes_override_and_simplifies_only_ped_skeletons() {
        use crate::outfit::RigMode;
        assert_eq!(rig_mode(), RigMode::Native);
        {
            let _g1 = enter_rig_mode(RigMode::BakedHelpers);
            assert_eq!(rig_mode(), RigMode::BakedHelpers);
            {
                let _g2 = enter_rig_mode(RigMode::Simple);
                assert_eq!(rig_mode(), RigMode::Simple);
            }
            assert_eq!(rig_mode(), RigMode::BakedHelpers);
        }
        assert_eq!(rig_mode(), RigMode::Native);

        // Non-ped skeleton (no SKEL_* joints) returns None untouched.
        let id = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let veh_joints = vec![crate::gltf::Joint {
            name: "chassis".into(),
            parent: None,
            bind: id,
            pose: None,
        }];
        assert!(maybe_simplify_lod_rig(&[], &veh_joints, RigMode::Simple).is_none());
        assert!(maybe_simplify_lod_rig(&[], &veh_joints, RigMode::Clean).is_none());

        // Humanoid ped skeleton prunes zero-weight clutter (PH_*) in Clean/BakedHelpers/Simple.
        let ped_joints = vec![
            crate::gltf::Joint { name: "SKEL_ROOT".into(), parent: None, bind: id, pose: None },
            crate::gltf::Joint { name: "SKEL_Pelvis".into(), parent: Some(0), bind: id, pose: None },
            crate::gltf::Joint { name: "PH_R_Hand".into(), parent: Some(1), bind: id, pose: None },
        ];
        let (_, j_clean, rep_clean) = maybe_simplify_lod_rig(&[], &ped_joints, RigMode::Clean)
            .expect("ped skeleton should simplify in Clean mode");
        assert_eq!(rep_clean.original_joints, 3);
        assert_eq!(j_clean.len(), 2);
        assert!(!j_clean.iter().any(|j| j.name == "PH_R_Hand"));
        assert!(maybe_simplify_lod_rig(&[], &ped_joints, RigMode::Native).is_none());
    }
}
