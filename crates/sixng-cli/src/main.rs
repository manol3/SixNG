//! sixng: command-line front end (machine-readable JSON on stdout,
//! NDJSON progress events on stderr).
use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use sixng_core::classify::Kind;
use sixng_core::export::{self, ExportOptions, Filter, Progress, Workspace};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

mod bench;
mod dialogue_links;
mod scene_dialogue;
mod script_code;

#[derive(Parser)]
#[command(name = "sixng", version, about = "GTA VI (RPF9 / Xbox Series) asset extractor")]
struct Cli {
    /// Game install root (required: this flag, SIXNG_GAME, or the folder saved by sixng-gui).
    #[arg(long, global = true, env = "SIXNG_GAME")]
    game: Option<PathBuf>,
    /// Work dir (indexes live in <work>/index).
    #[arg(long, global = true, env = "SIXNG_WORK", default_value = "work")]
    work: PathBuf,
    /// Suppress progress events on stderr.
    #[arg(long, global = true)]
    quiet: bool,
    /// Pretty-print JSON output.
    #[arg(long, global = true)]
    pretty: bool,
    #[command(flatten)]
    bench: bench::BenchArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Args, Clone, Default)]
struct FilterArgs {
    /// Entry kind(s): resource, rageobj, xml, rbf, pso, gfx, dds, png, text, bin
    #[arg(long, value_delimiter = ',')]
    kind: Vec<String>,
    /// Resource type(s) from names: dr (drawable), ft (fragment), dd (drawable dict), txd, ...
    #[arg(long, value_delimiter = ',')]
    rtype: Vec<String>,
    /// Regex on recovered name (or id).
    #[arg(long)]
    name: Option<String>,
    /// Regex on name to exclude.
    #[arg(long)]
    exclude_name: Option<String>,
    /// Exact entry id(s) ("levels.rpf@1a2b3c") or hex offsets.
    #[arg(long, value_delimiter = ',')]
    id: Vec<String>,
    /// File with entry ids, one per line (blank lines and # comments ignored); combined with --id.
    #[arg(long)]
    id_file: Option<std::path::PathBuf>,
    /// Minimum decompressed size in bytes.
    #[arg(long, default_value_t = 0)]
    min_size: u64,
    #[arg(long)]
    limit: Option<usize>,
    /// World region "minx,miny,maxx,maxy" (RAGE metres) for collision, navmesh, placements and lights.
    #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
    bbox: Vec<f32>,
}

impl FilterArgs {
    fn to_filter(&self) -> Result<Filter> {
        if self.bbox.len() == 4 {
            export::set_region([self.bbox[0], self.bbox[1], self.bbox[2], self.bbox[3]]);
        } else if !self.bbox.is_empty() {
            return Err(anyhow!("--bbox needs minx,miny,maxx,maxy"));
        }
        let mut kinds = Vec::new();
        for k in &self.kind {
            let k = Kind::all().iter().find(|x| x.name() == k.to_lowercase()).ok_or_else(|| anyhow!("unknown kind {k}"))?;
            kinds.push(*k);
        }
        Ok(Filter {
            kinds,
            rtypes: self.rtype.clone(),
            name: self.name.clone(),
            exclude_name: self.exclude_name.clone(),
            ids: {
                let mut ids = self.id.clone();
                if let Some(f) = &self.id_file {
                    let t = std::fs::read_to_string(f).map_err(|e| anyhow!("--id-file {}: {e}", f.display()))?;
                    ids.extend(t.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from));
                }
                ids
            },
            min_size: self.min_size,
            limit: self.limit,
        })
    }
}

fn parse_bake_res_cli(s: &str) -> std::result::Result<u32, String> {
    export::parse_bake_res(s).map_err(|e| e.to_string())
}

fn parse_rig_mode_cli(s: &str) -> std::result::Result<sixng_core::outfit::RigMode, String> {
    sixng_core::outfit::RigMode::parse(s).map_err(|e| e.to_string())
}

#[derive(clap::Args, Clone)]
struct OutArgs {
    /// Output directory.
    #[arg(long, short)]
    out: PathBuf,
    /// Texture output: png, dds, or both.
    #[arg(long, default_value = "png")]
    tex: String,
    /// Also dump decompressed resource bytes.
    #[arg(long)]
    raw: bool,
    /// Re-export items whose outputs already exist, shared textures included.
    #[arg(long)]
    force: bool,
    /// Don't export textures embedded in models.
    #[arg(long)]
    no_embedded_textures: bool,
    /// Only print the selection and size estimate.
    #[arg(long)]
    dry_run: bool,
    /// Body shape for ped clothing, e.g. "gcweightbelly=0.5,gcmusclechest=1"
    /// (gcweight* -1..1, gcmuscle* 0..1, gcbutt, gcbreasts; allweight=v and
    /// allmuscle=v set a whole group). Poses the shared ped skeleton with the
    /// game's body-shape rig; needs packs.rpf and anim.rpf indexed.
    #[arg(long)]
    body_shape: Option<String>,
    /// Face variant for ped heads (0 = first). Heads get the face the game
    /// links to them, or one of the faces of the same sex, body type and
    /// ethnicity; model.json `head_skin.count` says how many there are.
    #[arg(long, default_value_t = 0)]
    head_skin: usize,
    /// Animal coat variation (`partskin`: 0 = default, 1+ cycles through
    /// material preset coat variations; wraps around).
    #[arg(long = "coat", default_value_t = 0)]
    animal_coat: usize,
    /// Body colour of car-paint materials as sRGB hex (RRGGBB, or AARRGGBB
    /// as `sixng vehicles` lists it; alpha ignored). Without it paint is a
    /// neutral grey.
    #[arg(long)]
    paint: Option<String>,
    /// LOD level(s) to export: a number (0 = highest detail, 1, 2, 3),
    /// comma-separated list (e.g. "1,2"), or "all". Without it, extract
    /// writes every populated internal LOD of each selected entry.
    #[arg(long)]
    lod: Option<String>,
    /// Also write Wavefront .obj + .mtl beside each exported .glb (mesh and
    /// materials only; OBJ has no skeleton, skin weights, or animation).
    #[arg(long)]
    obj: bool,
    /// Also save original unbaked mip-0 source textures (base maps, decals,
    /// overlays, under-layers, and fabric sources) into a `raw_textures/`
    /// subfolder with `manifest.json`.
    #[arg(long)]
    raw_textures: bool,
    /// Minimum target resolution for baked diffuse, normal, MR, stitch, decal,
    /// skin-overlay, and hair-underlayer textures: `auto` (default), `1k`,
    /// `2k`, `4k`, or `8k` (also accepts `1024`/`2048`/`4096`/`8192`). Leaves
    /// raw unbaked textures and lossless `.dds` exports untouched.
    #[arg(long, default_value = "auto", value_parser = parse_bake_res_cli)]
    bake_res: u32,
    /// Skeleton rig mode for standalone ped drawables (clothing, heads, body parts):
    /// `native` (default: full retail skeleton), `clean` (prunes zero-weight clutter
    /// bones), `helpers` (bakes active body-shape offsets into rest pose while keeping
    /// deformation helper bones), or `simple` (~68 core `SKEL_*` humanoid bones).
    /// Non-ped models without humanoid `SKEL_*` joints are left untouched.
    #[arg(long, default_value = "native", value_parser = parse_rig_mode_cli)]
    rig: sixng_core::outfit::RigMode,
    /// 1-based ped wardrobe variation index for standalone clothing/accessory
    /// drawables (`--variant 1` = first variation in Model Viewer's Variation
    /// picker, applying its skins, garment preset/colours, flat colour, tint,
    /// decals, and texture remaps; `0` or omitted = default unstyled drawable).
    #[arg(long)]
    variant: Option<usize>,
    /// Also write companion colored strand fur (`<model>.hair.glb`) for
    /// standalone clothing-with-fur drawables (animal costumes, novelty
    /// masks/gloves/shoes/tails, fuzzy sliders), tinted from the exported
    /// garment's baked/variant albedo or stored hair colour set.
    #[arg(long)]
    hair: bool,
    /// With `--hair` (or alone): also write a companion Unreal Engine 5 /
    /// MetaHuman Groom v1.5 Alembic Ogawa file (`<model>.hair.abc`).
    #[arg(long)]
    hair_abc: bool,
    /// With `--hair-abc`: output coordinate space (`ue` default, or `rage`).
    #[arg(long, default_value = "ue")]
    abc_space: String,
    /// With `--hair-abc`: generic origin alignment (`none`, `bottom-center`, `center`, `bounds-min`).
    #[arg(long, default_value = "none")]
    abc_origin: String,
    /// With `--hair-abc`: translation offset `X,Y,Z` in centimetres.
    #[arg(long, allow_hyphen_values = true)]
    abc_offset: Option<String>,
    /// With `--hair` (or alone): export garment fur as a skinned triangle-ribbon
    /// mesh (optional half-width in mm; `0` = automatic density-aware width).
    #[arg(long, num_args = 0..=1, default_missing_value = "0")]
    hair_ribbons: Option<f32>,
    /// With `--hair` (or alone): polygon cross-section style for skinned `.hair.glb`
    /// meshes (`ribbons`, `crossed`, `tubes`, or `tubes3`..`tubes8`). Combine with
    /// `--hair-ribbons <MM>` to set an explicit half-width / tube radius in mm.
    #[arg(long, value_parser = sixng_core::hairexport::HairMeshStyle::parse, value_name = "STYLE")]
    hair_mesh: Option<sixng_core::hairexport::HairMeshStyle>,
    /// With `--hair` / `--hair-abc`: share of stored strands to write (0 to 1).
    #[arg(long, default_value_t = 1.0)]
    hair_density: f32,
    /// With `--hair`: maximum strands per piece (0 = no cap).
    #[arg(long, default_value_t = 0)]
    hair_max: usize,
    /// With `--hair`: resampled points per strand (0 = as stored).
    #[arg(long, default_value_t = 0)]
    hair_points: usize,
    /// With `--hair`: omit guide strands.
    #[arg(long)]
    hair_no_guides: bool,
    /// With `--hair`: keep guides as stored without settling.
    #[arg(long)]
    hair_no_settle: bool,
}

impl OutArgs {
    fn opts(&self) -> ExportOptions {
        export::set_bake_res(self.bake_res);
        let tex = self.tex.trim().to_ascii_lowercase();
        ExportOptions {
            out: self.out.clone(),
            png: tex == "png" || tex == "both",
            dds: tex == "dds" || tex == "both",
            raw: self.raw,
            force: self.force,
            skip_embedded_textures: self.no_embedded_textures,
            lod: match self.lod.as_deref().map(export::LodSelection::parse) {
                None => export::LodSelection::Default,
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            },
            obj: self.obj,
            body_shape: match self.body_shape.as_deref().map(sixng_core::bodyshape::parse_spec) {
                None => Vec::new(),
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            },
            head_skin: self.head_skin,
            animal_coat: self.animal_coat,
            paint: self.paint.as_deref().map(|p| match sixng_core::material::parse_paint(p) {
                Some(c) => c,
                None => {
                    eprintln!("--paint wants RRGGBB or AARRGGBB hex, got {p:?}");
                    std::process::exit(2);
                }
            }),
            tex_remap: Default::default(), ped_tints: Default::default(), part_skins: Default::default(), part_decorations: Default::default(), skin_tone: 0, part_colours: Default::default(), part_presets: Default::default(), part_flat_colours: Default::default(), part_hidden: Default::default(), part_layers: Default::default(),
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Show archives in the install, their headers and index status.
    Info,
    /// Build (resumable) carving indexes + name recovery.
    Index {
        /// Archive ids (e.g. levels, data/ttdb/vehicles/ttdb_vehicles.ttpf). Empty = all RPF9 archives.
        archives: Vec<String>,
        #[arg(long)]
        force: bool,
        /// Skip the name-recovery pass.
        #[arg(long)]
        no_names: bool,
    },
    /// Read an archive's table of contents: columns, file and resource entries; archives stored inside it are followed. Windows x64 only; needs the game executable in the game folder. No index needed.
    Toc {
        archive: String,
        /// List every file entry (offset, sizes, flags, key id).
        #[arg(long)]
        files: bool,
    },
    /// Extract the files the carving index cannot read (a few hundred metadata files), using the table of contents: <out>/toc_files/<archive>[@offset]/<offset>.<ext> + index.jsonl. Each file is checked against its zlib checksums and the size in the table. Same requirements as `toc`. Without archives, all of them.
    TocExtract {
        archives: Vec<String>,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Compiled scripts (story000_script.rpf, script.rpf): <out>/script_code/index.jsonl lists every script (functions, instructions, calls into the game executable, modules). `--script` also disassembles those scripts to <id>.txt, `--find` searches the constants in the code. Same requirements as `toc`.
    ScriptCode {
        /// Archives to read (default: the two script archives).
        archives: Vec<String>,
        /// Script id(s) to disassemble, in hex.
        #[arg(long, value_delimiter = ',')]
        script: Vec<String>,
        /// Disassemble every script (more than a gigabyte of text).
        #[arg(long)]
        all: bool,
        /// Constant(s) to look for, in hex: <out>/script_code/find.jsonl.
        #[arg(long, value_delimiter = ',')]
        find: Vec<String>,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// List entries of an indexed archive.
    List {
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output NDJSON (one entry per line) instead of a JSON array.
        #[arg(long)]
        ndjson: bool,
        /// Include stream lists.
        #[arg(long)]
        streams: bool,
    },
    /// Search names/ids across all indexed archives (regex).
    Search {
        query: String,
        #[arg(long)]
        archive: Option<String>,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Extract entries matching a filter from one archive.
    Extract {
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Extract a built-in category: textures, map, vehicles, meta.
    ExtractCategory {
        category: String,
        /// Extra regex on names (e.g. '^phoenix' for one vehicle).
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Describe one entry (header, recovered metadata, textures) without writing files.
    Inspect { id: String },
    /// Decode a linear BC/RGBA dump to PNG (debugging aid).
    #[command(hide = true)]
    RawDecode { input: PathBuf, dxgi: u32, width: u32, height: u32, output: PathBuf },
    /// Decode map placements (entity lists) to JSON: <out>/placements/<archive>/.
    Placements {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
        /// Also write instanced batches (props, grass) to batches.jsonl (large: combine with --bbox for a region).
        #[arg(long)]
        batches: bool,
        /// Write only batches.jsonl (skip the per-map-file entity JSON).
        #[arg(long)]
        batches_only: bool,
    },
    /// Decode physics bounds (collision meshes with surface ids) to GLB: <out>/collision/<archive>/.
    Collision {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Decode navmesh tiles (walkable surface, road polygons flagged) to GLB: <out>/navmesh/<archive>/.
    Navmesh {
        /// Archive (default navmeshes).
        #[arg(default_value = "navmeshes")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Only write road polygons (flag 0x2000) to the GLBs (much smaller).
        #[arg(long)]
        roads_only: bool,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// World AI tactical cover point tiles (`2283b2cb`, 9,602 128 m tiles) and
    /// `CCoverSwapManifest` (`b6dbe11b`) from navmeshes.rpf. Prints tile/point/
    /// usage/height/COVFLAG_* census; with -o writes <out>/coverpoints/
    /// {tiles.jsonl,swaps.json} (and points.jsonl with --points).
    #[command(name = "coverpoints")]
    CoverPoints {
        /// Archive (default navmeshes).
        #[arg(default_value = "navmeshes")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Filter points written to points.jsonl by COVFLAG_* substring (e.g. ROOF, WINDOW).
        #[arg(long)]
        flag: Option<String>,
        /// Also write every matching cover point to points.jsonl.
        #[arg(long)]
        points: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Strand hair grooms (hair, beards, brows, fur: unnamed packs.rpf resources) as GLB line strips or ribbons in model space: <out>/grooms/<archive>/<offset>.glb and index.jsonl (strands, points, bones, region, LOD chain). Pick them by region and bones, or an animal's fur with --animal.
    Grooms {
        /// Archive (default packs).
        #[arg(default_value = "packs")]
        archive: String,
        /// Also write the scalp triangles between strand roots.
        #[arg(long)]
        roots: bool,
        /// Write crossed ribbon meshes of this half-width (mm) instead of lines (render in any viewer).
        #[arg(long)]
        ribbons: Option<f32>,
        /// Write the full strand set instead of the guide strands alone:
        /// the strands the groom stores per root triangle, grown between
        /// its three guides (the game's own clumping, curl and noise are
        /// not decoded). Also writes <offset>.growth.json with the root
        /// triangles, their strand counts, the strand width and its taper,
        /// to rebuild the hair elsewhere. Grooms that store no counts
        /// keep their guides.
        #[arg(long)]
        full: bool,
        /// With --full: share of the stored strands to write, 0 to 1.
        #[arg(long, default_value_t = 1.0)]
        density: f32,
        /// Also write each exported groom as an Unreal Engine 5 / MetaHuman
        /// Groom v1.5 Alembic Ogawa file (<offset>.abc, groom_width,
        /// groom_root_uv, groom_group_id, groom_group_name, groom_guide,
        /// groom_id) beside <offset>.glb.
        #[arg(long)]
        abc: bool,
        /// With --abc: output coordinate space: `ue` (default, UE5 / MetaHuman
        /// Z-up cm: imports upright in UE 5.8 with default Rotation=(0,0,0),
        /// Scale=(1,1,1)) or `maya` (right-handed Y-up cm for Maya/Houdini/
        /// Blender or UE Maya preset Rotation=(90,0,0), Scale=(1,-1,1)).
        #[arg(long, default_value = "ue")]
        abc_space: String,
        /// With --abc: translation offset `X,Y,Z` in centimetres applied in
        /// the output `--abc-space` (falls back to `SIXNG_ABC_OFFSET_CM` env).
        #[arg(long, allow_hyphen_values = true)]
        abc_offset: Option<String>,
        /// Export the fur of this animal (its root name, e.g.
        /// crm_cat_feral_m_00): the grooms of its default body and head
        /// fur, in the animal's model space, so they sit on the model that
        /// `outfit <root>` exports. The link is read from the game (the
        /// variants' placeholder name ids, the piece table, the file ids of
        /// the table of contents), or inferred from archive order, piece
        /// counts and distance to the skin where the table of contents
        /// cannot be read; it is written to <root>.fur.json.
        #[arg(long)]
        animal: Option<String>,
        /// Only these groom offsets (hex, comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// With --full: the model GLB the grooms sit on (`outfit` writes
        /// one; or a head drawable exported on its own). Each grown groom's
        /// mesh then names the head UV set (TEXCOORD_n) its root UVs are in
        /// (head_uv_set), for scripts/blender_hair_curves.py --model.
        #[arg(long)]
        head: Option<PathBuf>,
        /// Only list the grooms (catalog with LOD chains and region) to <out>/grooms/<archive>/catalog.json.
        #[arg(long)]
        list: bool,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Verlet cloth and soft bodies (particles + constraint edges, drawn as lines): <out>/cloth/<archive>/<offset>.glb + index.jsonl.
    Cloth {
        /// Archive (default packs).
        #[arg(default_value = "packs")]
        archive: String,
        /// Only these resource offsets (hex, comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Text tables (localised UI text, subtitles, item names, phone and ambient speech; one table per language): <out>/text/<archive>/<offset>.json (label hash -> string) + index.jsonl. Labels are joaat(lowercase label); a subtitle's label is its voice-line name plus a 2-digit variation (AG_SUR_GEAR_FIRST1_01). With --label, prints those labels' strings from every table instead
    Text {
        /// Archive (default data; the minigame text is in pack/shared_minigame000).
        #[arg(default_value = "data")]
        archive: String,
        /// Only these resource offsets (hex, comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Look up these labels (names or 0x-hashes, comma-separated) and print their strings.
        #[arg(long, value_delimiter = ',')]
        label: Vec<String>,
        /// Search the strings with a regex (case-insensitive, matched on the text without its inline markup) and print the hits: label hash, text, and how many tables hold it.
        #[arg(long)]
        find: Option<String>,
        /// Most hits --find prints.
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Strip the inline markup (~sl:…~, ~b~, ~n~ …) from printed strings.
        #[arg(long)]
        plain: bool,
        /// Output directory (needed unless --label or --find is given).
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Head identity deltas (per-head vertex offsets from the class's base head): matches each to its head drawable, recovers the vertex order and with --build writes the heads that have no drawable as GLBs (<out>/models/<archive>/head_<class>_delta_<offset>/model.glb). Index: <out>/head_deltas/<archive>/index.jsonl.
    HeadDeltas {
        /// Archive (default packs).
        #[arg(default_value = "packs")]
        archive: String,
        /// Build GLBs of the LOD0 heads that exist only as deltas.
        #[arg(long)]
        build: bool,
        /// With --build: only these delta offsets (hex, comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Road/path-node graph (nodes with speed limits, links with lane counts): <out>/paths/<archive>/graph.json.
    Paths {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Interior (MLO) instances with world transforms and their entity lists: <out>/placements/<archive>/interiors.jsonl.
    Interiors {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Assemble and export a complete MLO building interior (shell + all placed
    /// room props in place) as a single instanced GLB (plus optional OBJ/MTL and
    /// scene.json): <out>/interiors/<slug>/. Use `--list` (with optional
    /// `--filter <name>`) to browse all MLO interiors and find a file id or name.
    InteriorExport {
        /// Interior query: exact `levels.rpf@<hex>` id, hex offset, archetype
        /// hash, or unique substring match on interior/room/shell/prop name.
        /// Omit (or pass `--list`) to list discoverable interiors.
        query: Option<String>,
        /// Archive to scan for MLO interiors (default levels).
        #[arg(long, default_value = "levels")]
        archive: String,
        /// List discoverable MLO interiors instead of exporting one.
        #[arg(long)]
        list: bool,
        /// Substring filter for `--list` (matches file id, archetype/shell/room/entity-set/prop names).
        #[arg(long)]
        filter: Option<String>,
        /// Include only matching room(s) (repeatable; substring match on room name, hash, or index).
        #[arg(long)]
        room: Vec<String>,
        /// Include matching optional entity set(s) (repeatable; default excludes optional entity sets).
        #[arg(long)]
        entity_set: Vec<String>,
        /// Include all optional entity sets (placed under separate `EntitySet_*` scene nodes).
        #[arg(long)]
        all_entity_sets: bool,
        /// Also include `render: false` proxy/placeholder shells (filtered out by default).
        #[arg(long)]
        include_proxies: bool,
        /// Place the interior in RAGE world space using its `CMloInstanceDef` transform.
        #[arg(long)]
        world: bool,
        /// World instance index when `--world` is set (default 0).
        #[arg(long, default_value_t = 0)]
        instance: usize,
        /// Also write merged Wavefront `.obj` + `.mtl` alongside the `.glb`.
        #[arg(long)]
        obj: bool,
        /// Skip decoding/writing PNG textures (geometry-only fast export).
        #[arg(long)]
        no_textures: bool,
        /// Omit MLO punctual lights (`KHR_lights_punctual`) from the GLB.
        #[arg(long)]
        no_lights: bool,
        /// Include translucent MLO portal quads under a `Portals` scene node.
        #[arg(long)]
        portals: bool,
        /// Include linked interior physics collision mesh under a `Collision` scene node.
        #[arg(long)]
        collision: bool,
        /// Explicit bounds entry id (e.g. `levels.rpf@<hex>`) to embed as the `Collision` layer.
        #[arg(long)]
        collision_id: Option<String>,
        /// Include translucent room reflection-probe boxes (`7bef699e`) under `ReflectionProbes`.
        #[arg(long)]
        probes: bool,
        /// Drawable LOD level to export (e.g. `0`, `1`; omit for highest-detail LOD).
        #[arg(long)]
        lod: Option<String>,
        /// Output directory (required when exporting; optional with `--list` to also write catalog.json).
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Run world-data steps with default selections (same as the GUI buttons): placements, batches, collision, navmesh, paths, lights, interiors, surfaces, or "all" in that order.
    World {
        /// Step id or "all".
        step: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Names in the world exports, from common.rpf's XML: collision surface ids -> physics material names (`surface_names.json`, `names_by_surface_id` in surfaces.json, `name` in surface_categories.json) and road-node street hashes -> location key, street label and text (`street_key`, `street_label`, `street_text` on the nodes of graph.json). Run after `collision`, `surfaces` and `paths`; needs common (and data for the street text) indexed.
    Annotate {
        /// Archive the exports came from (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Output directory (the same one the other exports wrote to).
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Inferred collision surface categories (needs `collision`; uses `paths`, `placements --batches` and the navmeshes archive when present): <out>/collision/<archive>/surface_categories.json.
    Surfaces {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Navmesh archive for the road-overlap cue ("none" to skip).
        #[arg(long, default_value = "navmeshes")]
        navmeshes: String,
        /// Output directory (the same one the other exports wrote to).
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Research: find u32 values (hex, one per line in a file) inside meta (0x7a) struct instances; reports struct/offset hits.
    FindU32 {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// File with one hex u32 per line.
        #[arg(long)]
        values: PathBuf,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Light emitters from archetype/entity light extensions, placed in world space, plus the map files' distant / LOD lights and timecycle modifier regions: <out>/lights/<archive>/.
    Lights {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Scan self-describing meta resources (0x7a): schema index, optional full JSON dumps.
    Meta {
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Also write each resource decoded to <out>/meta/<archive>/<off>.json.
        #[arg(long)]
        dump: bool,
        /// With the dump, also write every struct instance by struct hash
        /// ("instances"); for resources whose records the root does not reach.
        #[arg(long)]
        instances: bool,
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Shader census: per shader hash, usage, params, bound texture formats, flags (JSON).
    Shaders {
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Which materials use each texture: every material of every model (drawables, fragments, dictionary members) with its texture slots, so a base colour texture leads to the same material's normal map, packed roughness/metal map and so on. Writes <work>/index/texture_users.jsonl.gz, which the GUI's Textures tab reads ("Used by"). With --texture, prints the materials of one texture instead.
    TextureUsers {
        /// Archives to scan (default: every indexed archive with models).
        archives: Vec<String>,
        /// Print the materials (and their other slots) that use this texture hash (16 hex digits), from the existing index.
        #[arg(long)]
        texture: Option<String>,
    },
    /// BCPack texture gaps: every material whose textures are flat (no clean mip) or low-mip, with slot roles, class, terrain-layer surface guesses and usage weight. Writes <out>/texture_gaps.json.
    TextureGaps {
        /// Archives with drawables (default levels).
        #[arg(default_values_t = vec!["levels".to_string()])]
        archives: Vec<String>,
        /// Placement dirs (`*.json` from `placements`, `batches.jsonl`) or batches.jsonl files. Default: <out>/placements/<archive>.
        #[arg(long)]
        placements: Vec<PathBuf>,
        /// Output dir: also where `collision`/`surfaces` wrote (terrain-layer cue) and cached texture stats live.
        #[arg(long, short)]
        out: PathBuf,
        /// Output file (default <out>/texture_gaps.json).
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Link archetypes whose drawable has no recovered name to unnamed drawables (bbox match) and guess their names: <work>/index/archetype_links.json, used by placements/lights from then on.
    LinkArchetypes {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
    },
    /// Archetype LOD distances and resolved LOD parents of every placement (batch instance or LOD entity): <work>/index/archetype_lod.jsonl and lod_parents.jsonl, merged into placements from then on.
    LodLinks {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
    },
    /// Decode PSO files (self-describing meta in plain files) to JSON: <out>/pso/<archive>/<offset>.json (root and objects by struct; field names resolve where known).
    Pso {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Decode RBF binary XML files (RBF0: UI layouts, subtitles, GPS and gamepad configs) to XML text: <out>/rbf/<archive>/<offset>.xml plus index.jsonl (per file its stats, or why it did not decode). Tag and attribute names are stored as text in the files, so all of them are real names; value elements are written as <name value="..."/>.
    Rbf {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Structured UI flow blocks (`rage__fwuiFlowBlock`), screens (`UIScreen`), Scaleform views (`UIMovieView`), audio feedback contexts (`uiFeedbackContext`), and timed Bink 2 movie subtitle containers (`CMovieSubtitleContainer`) decoded from `data.rpf` RBF0 files into <out>/ui_flow/ui_flow.json (plus optional `.srt` subtitle files with `--srt`).
    UiFlow {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
        /// Write SubRip `.srt` files for decoded `CMovieSubtitleContainer` entries to <out>/ui_flow/subtitles/.
        #[arg(long)]
        srt: bool,
    },
    /// Procedural dispatch & pursuit commentary speech grammars (`0x32fe61ed` PSOs in `data.rpf`): decodes dynamic variable slots, grammar rules, keyed substitution tables, and compositional sentence templates into <out>/dispatch/dispatch.json.
    Dispatch {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Story mission layout PSOs (`0xf4fc446b` in `pack/story000/story000_script.rpf`): decodes per-stage ped/outfit, vehicle, object/prop, waypoint, trigger volume, and sphere placements into <out>/story_layouts/summary.json and layouts.jsonl.
    StoryLayouts {
        /// Archive (default pack/story000/story000_script.rpf).
        #[arg(default_value = "pack/story000/story000_script.rpf")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// RAGE `MoVE` v19 animation state-machine networks (`bin:45566f4d` in `anim.rpf` and `pack/story000/story000.rpf`): decodes multi-network containers, requests/flags/parameters, StateMachine & InlineStateMachine hierarchies, MotionTree transitions/conditions/signal blocks, blend/filter/IK/clip node graphs, and resolved static clip dictionary names into <out>/move_networks/summary.json and networks.jsonl.
    MoveNetworks {
        /// Archive (default anim).
        #[arg(default_value = "anim")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Auxiliary `0x045a88ea` audio metadata schemas (`Curves` 25, `Categories` 41, `ModularSynth` 20, `DynamicMixer` 61, and `AudioConfig` 26) across `audio.rpf` and content pack archives: writes <out>/audio_systems/summary.json plus per-system JSON files.
    AudioSystems {
        /// Archive (default audio).
        #[arg(default_value = "audio")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Complete retail `Schema 18` (`Speech`) audio metadata decoder (standard & extended open-world voice tables, numbered bank refs, context-to-voice reverse indexes, speech variation sets, exchange/redirect rules, and offset tables) plus the plaintext `WaveSlotsList` manifest (`AMB_STREAM_*`) into <out>/speech_meta/.
    SpeechMeta {
        /// Archive (default audio).
        #[arg(default_value = "audio")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Waypoint recordings (`0xc90d1c34`) and story driving corridor / chase splines (`0x25a62b77`) from `data.rpf` or `pack/story000/story000.rpf`: exports structured JSONL plus a GeoJSON FeatureCollection (`recordings.geojson`) with 3D waypoint LineStrings, corridor racing-line LineStrings, left/right curb road-ribbon Polygons, and event Point markers into <out>/recordings/.
    Recordings {
        /// Archive (default pack/story000/story000.rpf).
        #[arg(default_value = "pack/story000/story000.rpf")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// RAGE BMFont / SDF bitmap font metrics (`0x8731ec16` PSO and `0x7a` resources in `data.rpf`): decodes line height, baseline, atlas dimensions, Unicode glyph UV rects/bearings/advances (`0xd7e9c53b`), and kerning pairs (`0xac393bcc`), exporting `summary.json`, `fonts.jsonl`, and standard AngelCode BMFont `.fnt` files into <out>/font_metrics/.
    FontMetrics {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// RAGE `SPS1` compiled shader preset table (`common.rpf`): decodes all `.sps` material preset paths, base shader effect names, `joaat` hashes, and render draw buckets (`0..7`) into <out>/shader_presets/.
    ShaderPresets {
        /// Archive (default common).
        #[arg(default_value = "common")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Gameplay & story animation scene dictionaries (`0x233fa41b`), standalone animation scenes (`0x1ebddb5b`), and cutscene streaming prefetch manifests (`0xa6a75949`) from `anim.rpf` or `pack/story000/story000.rpf`: exports structured JSONL plus a 3D camera trajectory GeoJSON (`prefetch_cameras.geojson`) into <out>/anim_scenes/.
    AnimScenes {
        /// Archive (default anim.rpf).
        #[arg(default_value = "anim")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Layered-material libraries (data.rpf PSO files with root struct 8419ab01): the base materials and layered presets behind the clothing and weapon shaders, which bind no colour texture. A wardrobe item's GarmentPreset and a weapon component record name a preset; a preset gives each of its 8 sub-materials a colour. Builds <work>/index/material_presets.json (per preset the four colour entries of each sub-material as rrggbbaa sRGB, entry 0 = base colour; weapon component and variant name hashes -> preset, from the weapon family files of packs.rpf when indexed), which `ped-variations` reads. With --preset, prints those presets in full (every parameter of the preset and of its base materials; parameter names are hashes). With -o, also writes each library as <out>/materials/<archive>/<offset>.json.
    Materials {
        /// Archive with the libraries (default data).
        #[arg(default_value = "data")]
        archive: String,
        /// Presets to print in full (name hash, hex).
        #[arg(long)]
        preset: Vec<String>,
        /// Weapon models (regex on the drawable name, e.g. ^w_ar_adb_01) to list with their presets and sub-material colours.
        #[arg(long)]
        weapon: Vec<String>,
        /// Output directory for the full libraries.
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Vehicle handling records from the PSO files (mass, drag, transmission, engine, suspension, steering, damage …), named by model where the name is known: <out>/pso/handling.json.
    Handling {
        /// Archive (default data).
        #[arg(default_value = "data")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Vehicle data from the game-data meta resource: model info (wheel scale, wheel type, handling id, …), configurations (body colour ARGB, rim, tyre, parts), paint palettes and weighted part groups: <out>/vehicles/vehicles.json.
    /// A whole vehicle as ONE GLB: its model with the parts of one of its
    /// configurations fitted (truck bed or box, bumpers, light bars, the
    /// stock alternatives the fitted parts choose), in the configuration's
    /// part colours and paint colour, with rims and tyres on the wheel
    /// bones. Skinned to the vehicle's skeleton. Needs levels, packs and
    /// data indexed. With --list, prints the vehicle's configurations
    /// instead.
    Vehicle {
        /// Vehicle model name (benson, comet7).
        name: String,
        /// Output .glb path (textures go beside it).
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Which configuration: 0-based index, display name, or preset name (see --list).
        #[arg(long, default_value = "0")]
        config: String,
        /// Leave the wheels out.
        #[arg(long)]
        no_wheels: bool,
        /// Print the vehicle's configurations (colour, part count) and stop.
        #[arg(long)]
        list: bool,
        /// Print the vehicle's parts that have models (part name, slot,
        /// models, how many configurations name it) and stop.
        #[arg(long)]
        list_parts: bool,
        /// Parts to fit on top of the configuration's, by part name (8 hex
        /// digits from --list-parts, comma separated). A part replaces the
        /// configuration's part in the same slot.
        #[arg(long, value_delimiter = ',')]
        with: Vec<String>,
        /// Parts of the configuration to leave off (8 hex digits, comma
        /// separated).
        #[arg(long, value_delimiter = ',')]
        without: Vec<String>,
        /// A vehicles.json from `sixng vehicles` (default: built now, into
        /// the output folder).
        #[arg(long)]
        data: Option<PathBuf>,
        /// Put a livery on it: a livery file saved by the viewer's Liveries
        /// panel. Without a file name, the one the viewer keeps for this
        /// vehicle (<work>/liveries/<vehicle>.json). Each sticker becomes a
        /// decal mesh with its picture beside the GLB.
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        livery: Option<PathBuf>,
        /// Archive with the vehicle models.
        #[arg(long, default_value = "levels")]
        archive: String,
        /// Texture output: png, dds, or both.
        #[arg(long, default_value = "png")]
        tex: String,
        /// LOD level(s) to export: 0 (highest detail / `_hi`, default), 1
        /// (`_mid` LOD 0), 2 (`_mid` LOD 1), 3 (base/low), a comma-separated
        /// list (e.g. "0,2"), or "all". When multiple levels or "all" are
        /// given, one GLB is written per level (`<name>_lod<N>.glb`).
        #[arg(long)]
        lod: Option<String>,
        /// Also write Wavefront .obj + .mtl beside the exported .glb (or pass
        /// `-o <file.obj>` to write OBJ + MTL only).
        #[arg(long)]
        obj: bool,
        /// Override primary body paint colour (sRGB hex RRGGBB or AARRGGBB;
        /// default: the configuration's colour).
        #[arg(long)]
        paint: Option<String>,
        /// Override wheel rim model name (with or without `_hi` / `_mid`).
        #[arg(long)]
        rim: Option<String>,
        /// Override wheel tyre model name (with or without `_hi` / `_mid`).
        #[arg(long)]
        tyre: Option<String>,
        /// License plate design (hex id, preset id, label substring, "leonida",
        /// "default", or "none" to leave placeholder unbound; default: "leonida").
        #[arg(long)]
        plate: Option<String>,
        /// Custom license plate text (up to 8 alphanumeric characters; default:
        /// deterministic authentic text matching the plate's format mask).
        #[arg(long)]
        plate_text: Option<String>,
        /// Retail window tint (0=Stock/Clear, 1=Light Smoke, 2=Dark Smoke,
        /// 3=Limo, 4=Pure Black, or label/hex id).
        #[arg(long)]
        window_tint: Option<String>,
        /// Vehicle body paint finish preset: metallic, matte, chrome, gloss,
        /// stored (default), chameleon (emits KHR_materials_iridescence), or satin.
        #[arg(long)]
        finish: Option<String>,
        /// Secondary paint colour override (sRGB hex RRGGBB or AARRGGBB).
        #[arg(long)]
        paint2: Option<String>,
        /// Pearlescent sheen tint colour (sRGB hex RRGGBB or AARRGGBB).
        #[arg(long)]
        pearl: Option<String>,
        /// Pearlescent sheen amount (0.0 to 1.0).
        #[arg(long)]
        pearl_amount: Option<f32>,
        /// Visual surface wear / weathering amount (0.0 to 1.0; visual PBR only).
        #[arg(long)]
        wear: Option<f32>,
        /// Vehicle lamps to export lit with KHR_materials_emissive_strength
        /// (comma-separated: head,high,day,fog,tail,brake,reverse,left,right,hazard,interior,nav,siren,all).
        #[arg(long)]
        lamps: Option<String>,
        /// Also save original unbaked mip-0 source textures (base maps & livery
        /// decals) into a `raw_textures/` subfolder beside the exported GLB.
        #[arg(long)]
        raw_textures: bool,
        /// Minimum target resolution for baked diffuse, normal, and MR
        /// textures: `auto` (default), `1k`, `2k`, `4k`, or `8k` (also accepts
        /// `1024`/`2048`/`4096`/`8192`).
        #[arg(long, default_value = "auto", value_parser = parse_bake_res_cli)]
        bake_res: u32,
    },
    /// Assemble and export a complete modular weapon as ONE GLB (and optional
    /// OBJ+MTL): base weapon skeleton with all fitted parts (receiver, barrel,
    /// stock, magazine, grips, sights, optics, suppressors, flashlights),
    /// retail `8d690ccf` presets, and baked `matlib` finishes. With `--list`,
    /// prints all weapons (if no name is given) or one weapon's parts,
    /// finishes, and retail presets.
    Weapon {
        /// Weapon model name (e.g. `w_ar_adb_01`, `w_pi_duke_01`), hash, or
        /// unique substring. Omit with `--list` to list all weapons.
        name: Option<String>,
        /// Output `.glb` (or `.obj`) path (textures go beside it).
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Print all weapons (without a name) or this weapon's parts,
        /// attachments, finishes, and retail `8d690ccf` presets, then stop.
        #[arg(long)]
        list: bool,
        /// Retail `8d690ccf` preset build (0-based index from `--list`, 8-hex
        /// hash, or unique prefix).
        #[arg(long)]
        preset: Option<String>,
        /// Parts or attachments to fit or swap in (part name, stem, hex hash,
        /// or unique substring, e.g. `barrel_02,w_at_optic_holo_01,w_at_supp_01`).
        /// A part in an already-occupied slot replaces that slot's part.
        #[arg(long, value_delimiter = ',')]
        with: Vec<String>,
        /// Parts or slot names to omit (comma separated, e.g. `stock,sight_r`).
        #[arg(long, value_delimiter = ',')]
        without: Vec<String>,
        /// Per-slot layered-material finish overrides (`<slot>=<preset_hex>`,
        /// repeatable or comma separated; slot may be a slot hex, part type
        /// name like `frame`/`receiver`/`barrel`, or `all`).
        #[arg(long, value_delimiter = ',')]
        finish: Vec<String>,
        /// Archive with the weapon models (default: `data`).
        #[arg(long, default_value = "data")]
        archive: String,
        /// Texture output: png, dds, or both.
        #[arg(long, default_value = "png")]
        tex: String,
        /// LOD level(s) to export: 0 (highest detail / `_hi`, default), 1
        /// (`_mid` LOD 0), 2 (`_mid` LOD 1), 3 (base), a comma-separated list,
        /// or "all".
        #[arg(long)]
        lod: Option<String>,
        /// Also write Wavefront `.obj` + `.mtl` beside the exported `.glb` (or
        /// pass `-o <file.obj>` to write OBJ + MTL only).
        #[arg(long)]
        obj: bool,
        /// Also save original unbaked mip-0 source textures into a
        /// `raw_textures/` subfolder beside the exported GLB.
        #[arg(long)]
        raw_textures: bool,
        /// Minimum target resolution for baked diffuse, normal, and MR
        /// textures: `auto` (default), `1k`, `2k`, `4k`, or `8k` (also accepts
        /// `1024`/`2048`/`4096`/`8192`).
        #[arg(long, default_value = "auto", value_parser = parse_bake_res_cli)]
        bake_res: u32,
    },
    /// Retail license plate designs (95 plates) and window tints (5 tints):
    /// writes <out>/vehicles/plates.json, and with --plate or --all composites
    /// plate albedo & embossed normal PNGs.
    Plates {
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
        /// Composite one plate by hex id, preset id, label substring, "leonida", or "default".
        #[arg(long)]
        plate: Option<String>,
        /// Custom text to stamp onto composited plate(s) (up to 8 chars).
        #[arg(long)]
        text: Option<String>,
        /// Composite every retail plate to <out>/vehicles/plates/.
        #[arg(long)]
        all: bool,
    },
    Vehicles {
        /// Archive (default packs).
        #[arg(default_value = "packs")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Vehicle sticker records (the logos and lettering liveries are made
    /// of): <out>/vehicles/stickers.json, and with --textures every sticker
    /// texture as <out>/vehicles/stickers/<64-bit id>.png. With --id, only
    /// that texture is written (to <out>/vehicles/stickers).
    Stickers {
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
        /// Also decode the sticker textures to PNG.
        #[arg(long)]
        textures: bool,
        /// Only stickers whose name, name hash or texture id matches (regex).
        #[arg(long)]
        name: Option<String>,
        /// One texture by its 64-bit id (hex); nothing else is written.
        #[arg(long)]
        id: Option<String>,
    },
    /// Particle effect dictionaries (unnamed resources with keyframe
    /// textures; data.rpf has 147): per dictionary its name (scr_arc_tl),
    /// effect/emitter rule names and keyframe-texture count, as JSON. With
    /// -o, also <out>/ptfx/<archive>/index.json and per dictionary
    /// <offset>.json with the keyframe curves (16 RGBA samples x 4 rows per
    /// keyframe texture) and the rules: each effect's events (emitter rule +
    /// particle rule), keyframe properties (name, keys over time), behaviour
    /// classes, each particle rule's keyframe texture and its sprite
    /// textures (`particles[].sprites`: texture-store hash, store, size and
    /// format; the sprites live in data/ttdb/vfx/ttdb_vfx.ttpf). With
    /// --sprites, also writes each sprite to <out>/ptfx/<archive>/sprites/<hash>.png
    /// and adds a flipbook grid guess (`grid_guess`) for animated particles
    /// (`particles[].frames`).
    Ptfx {
        #[arg(default_value = "data")]
        archive: String,
        /// Regex on the dictionary name or any rule name.
        #[arg(long)]
        name: Option<String>,
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// With -o: decode the referenced sprite textures to PNG.
        #[arg(long)]
        sprites: bool,
    },
    /// Timecycle, weather and cloud data (the plain XML files of common.rpf):
    /// every timecycle modifier (name, attributes, submodifiers, each
    /// variable's two numbers and the keyframes of animated ones), every
    /// weather cycle (per region, one number per time sample), the time
    /// samples, the weather types and the custom cloud groups. The archive
    /// has no file names; modifier files are named from the game's own file
    /// list by packing order and content (`fit`). Prints the summary and the
    /// modifiers matching --name (default: the arcade minigame set, i.e.
    /// TC_mods_Arcade_Games and every arcade modifier, with the
    /// submodifiers they use). With -o writes <out>/timecycle/: modifiers,
    /// cycles, time_samples, weather, custom_clouds, variables, files and
    /// selected (.json).
    /// Time of day and weather lighting from the timecycle (common.rpf):
    /// per weather type and hour, the resolved timecycle values the viewer
    /// uses (directional colour and multiplier, ambient intensity and tint,
    /// exposure) and the light derived from them. Uses the cached table
    /// (<work>/cache/daylight.json) or decodes common.rpf; --rebuild
    /// decodes again.
    Daylight {
        /// Weather ids (sunny, clear, clouds, overcast, overcastdark, misty,
        /// fog, drizzle, shower, rain, thunderstorm, hurricane); default all.
        #[arg(long, value_delimiter = ',')]
        weather: Vec<String>,
        /// Hours (0-24), default the 13 time samples.
        #[arg(long, value_delimiter = ',')]
        hour: Vec<f32>,
        /// Also print these timecycle variables.
        #[arg(long, value_delimiter = ',')]
        var: Vec<String>,
        #[arg(long)]
        rebuild: bool,
    },
    Timecycle {
        /// Archive (default common).
        #[arg(default_value = "common")]
        archive: String,
        /// Regex on modifier name or file name (case-insensitive).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Whole-world terrain height map: MHIU blobs of common.rpf (2048 x 2048
    /// single-surface u8 heights), or with `--hmap` the dual-plane `PAMH`
    /// (`HMAP`) min/max envelope height maps (`common` = 144 x 164 global
    /// 128 m overview; `levels` = 1,476 tiled 512 m blocks stitched into a
    /// 2,304 x 2,624 8 m/cell dual-plane world mosaic with both max rooftops/
    /// canopy and min ground/seabed down to -302 m). With -o writes 16-bit
    /// PNGs + JSON metadata and, with --preview, hillshade previews.
    Heightmap {
        /// Archive (default common; pass `levels --hmap` for the 8 m tiled mosaic).
        #[arg(default_value = "common")]
        archive: String,
        /// Decode PAMH (HMAP) dual-plane min/max height maps instead of MHIU.
        #[arg(long)]
        hmap: bool,
        /// Which MHIU copy to write (0 or 1, in archive order).
        #[arg(long)]
        map: Option<usize>,
        /// Also write a hill-shaded RGB preview.
        #[arg(long)]
        preview: bool,
        /// Map bake folder (<work>/map) to compare against.
        #[arg(long)]
        check: Option<PathBuf>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Unified world spatial volumes (`GameShape__*` PSOs in levels.rpf),
    /// volumetric fog profiles (`FogVolumeProfileList`), timecycle modifier
    /// volumes (`cfa02b8a`), and map regions/locations (`b9a10baf` +
    /// `GameShape__Data__LocationNameLoopkup`). Decodes all 8 shape primitives
    /// (OBB, AABB, Sphere, Ellipsoid, Capsule, Cylinder, Poly, Compound),
    /// recovers layer filenames from `GameShape__LayerDef`, resolves placed
    /// volumetric fog volumes (`GameShape__Data__Fog`) and timecycle modifiers.
    /// With -o writes <out>/gameshapes/{fog_profiles.json,layers.jsonl,
    /// fog_volumes.jsonl,tc_volumes.jsonl,locations.jsonl} (and nodes.jsonl with --all).
    #[command(name = "gameshapes")]
    GameShapes {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Filter nodes written to nodes.jsonl by component name or 8-hex struct hash.
        #[arg(long)]
        component: Option<String>,
        /// Also write every matching GameShape__Node to nodes.jsonl.
        #[arg(long)]
        all: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Pedestrian pavement / sidewalk & walkway network (`CPavementRegion`
    /// PSOs in levels.rpf). Decodes every 512 m x 512 m tile (`CPavementNode`
    /// positions, CCW headings, flags; `CPavementNodeLink` left/right widths,
    /// ped density, direction & link flag bitsets with `LENM` hashes) and
    /// stitches cross-tile boundary links across the whole world. With -o
    /// writes <out>/pavement/{summary.json,regions.jsonl} (plus nodes.jsonl,
    /// links.jsonl and 3D LineString pavement.geojson when --graph or --bbox
    /// is passed).
    Pavement {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Keep only links with ped_density >= this value.
        #[arg(long)]
        min_density: Option<u8>,
        /// Keep only links with this flag bit (0..31) set.
        #[arg(long)]
        flag_bit: Option<u32>,
        /// Keep only links that cross between two 512 m pavement regions.
        #[arg(long)]
        cross_region: bool,
        /// Also write nodes.jsonl, links.jsonl and pavement.geojson (enabled automatically with --bbox).
        #[arg(long)]
        graph: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World NPC daily schedules & living-world routine packs
    /// (`CPedSchedulePack` PSOs `8cee47f4` and `RBF0` XML files in levels.rpf).
    /// Decodes schedule definitions (`CPedScheduleInfo`), spatial activity &
    /// pen volumes (`CVolumeInfo`: Box/Sphere/Cylinder), commute/patrol routes
    /// (`CRouteInfo`), 24-hour time-of-day blocks (`CTimeOfDayScheduleInfo`),
    /// and polymorphic task groups (`CTaskScheduleUseScenarioInfo`,
    /// `CTaskScheduleTravelInfo`: `ScenarioName`, `RouteName`, `PedRole`,
    /// `Priority`, `SetPedDrunk`, conditions). With -o writes
    /// <out>/schedules/{summary.json,packs.jsonl,schedules.geojson}.
    Schedules {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Case-insensitive substring filter on pack, schedule, or scenario name.
        #[arg(long)]
        name: Option<String>,
        /// Case-insensitive substring filter on PedRole (e.g. Guard, GangMember, Staff, Doctor).
        #[arg(long)]
        role: Option<String>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World visibility occlusion geometry (`CMapData.boxOccluders` OBBs
    /// `3a282e1d` and `CMapData.occludeModels` triangle meshes `a36c4ead` in
    /// levels.rpf). Decodes exact rotated OBBs (`rage__spdOBB`) and world-space
    /// occluder triangle meshes. With -o writes
    /// <out>/occluders/{summary.json,boxes.jsonl,models.jsonl,occluders.geojson}
    /// plus a ready-to-view 3D `occluders.glb` when `--glb` or `--bbox` is set.
    Occluders {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Include only BoxOccluder OBBs.
        #[arg(long)]
        boxes_only: bool,
        /// Include only OccludeModel triangle meshes.
        #[arg(long)]
        models_only: bool,
        /// Also write 3D occluders.glb (enabled automatically with --bbox).
        #[arg(long)]
        glb: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World ambient scenario points (`12b53255`), scenario chaining graphs
    /// (`1fced0e2` / `9a19b3ae`), and scenario clusters (`cddaba88`) across
    /// `levels.rpf` `CMapData` resources. Decodes world XYZ + heading (rad),
    /// 256-bit `CScenarioPoint` flags (`29be262a`, 41 named GTA VI flags),
    /// `PedRole` & time-of-day override extensions (`5aebfd29`), cluster links
    /// (`a01d410f`), and GUID-stitched chain edges. With -o writes
    /// <out>/scenarios/{summary.json,chains.jsonl,clusters.jsonl} plus
    /// points.jsonl and scenarios.geojson when `--points` or a filter is set.
    Scenarios {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Case-insensitive substring filter on named CScenarioPoint flag (e.g. SeatedChair, InWater, AllowDrunk).
        #[arg(long)]
        flag: Option<String>,
        /// Case-insensitive substring filter on PedRole (e.g. Guard, GangMember, Staff).
        #[arg(long)]
        role: Option<String>,
        /// Case-insensitive substring filter on scenario_type name or 8-hex hash.
        #[arg(long)]
        scenario: Option<String>,
        /// Also write points.jsonl and scenarios.geojson (enabled automatically with any filter).
        #[arg(long)]
        points: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World environment, atmosphere, rendering, transit, and ground-cover
    /// configs from `common.rpf`: volumetric fog profiles & placed fog volumes
    /// (`FogVolumeProfileList` + `CScatteringTransmittance__FogVolumeListData`),
    /// regional volumetric clouds (`CustomClouds`), `visualsettings.dat`
    /// rendering/GI/water/rain/lighting parameters, rail/train consists
    /// (`CTrainConfigs`), procedural ground-cover tags (`CProceduralInfo`),
    /// biome region tint grid (`RegionTintMap`), scenic view volumes
    /// (`CScenicViewManager`), parking splines (`CParkingSplines`), sprinklers
    /// (`Sprinklers__RootData`), and optical diffraction/glint profiles. With -o
    /// writes `<out>/world_env/{summary.json,fog.json,clouds.json,visualsettings.json,
    /// trains.json,procedural.json,region_tint.json,scenic_views.json,
    /// parking_splines.json,sprinklers.json,optical_profiles.json,world_env.geojson}`.
    WorldEnv {
        /// Archive (default common).
        #[arg(default_value = "common")]
        archive: String,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World reflection probes (`7bef699e`, 96 B): exterior `CMapData.4d4a0635`
    /// probes plus interior `CMloRoomDef.4b496f93` probes transformed into world
    /// space through placed `CMloInstanceDef` instances. With -o writes
    /// `<out>/probes/{summary.json,probes.jsonl,probes.geojson}` plus a 2-material
    /// 3D `probes.glb` when `--glb` or `--bbox` is set.
    Probes {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Include only exterior `CMapData` reflection probes.
        #[arg(long)]
        exterior_only: bool,
        /// Include only interior MLO room reflection probes.
        #[arg(long)]
        interior_only: bool,
        /// Minimum probe priority (`0..=255`).
        #[arg(long)]
        min_priority: Option<u8>,
        /// Also write 2-material 3D `probes.glb` (enabled automatically with `--bbox`).
        #[arg(long)]
        glb: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Water system export: the water fog atlas (scattering and extinction,
    /// textures.rpf), the water height map and the shoreline wave grid
    /// (levels.rpf), each placed on its 32 x 66 grid of 512 m cells; the
    /// grid definitions, ocean and shore-wave settings of common.rpf as
    /// JSON; and every water_* timecycle key. Tiles are placed by aligning
    /// their stored order with the decimal-string order of the cell numbers
    /// against each grid's fallback texture, then checked by edge
    /// continuity. Prints the counts and checks. With -o writes
    /// <out>/water/: grids.json, timecycle_water.json, settings/*.json,
    /// fog/ (scattering.f32, extinction.f32, cells.json with the terms per
    /// cell, previews), height/ (height.png, cells.json) and shore/
    /// (tiles/<cell>.png, mosaic.png, cells.json). Needs the common,
    /// textures and levels indexes.
    Water {
        /// Fog mosaic texels per cell (tiles have 128).
        #[arg(long, default_value_t = 32)]
        fog_px: usize,
        /// Height mosaic texels per cell (tiles have 512, 1 m each).
        #[arg(long, default_value_t = 128)]
        height_px: usize,
        /// Shore mosaic texels per cell (tiles have 256).
        #[arg(long, default_value_t = 32)]
        shore_px: usize,
        /// Also write each height tile at full resolution (height/tiles/).
        #[arg(long)]
        height_tiles: bool,
        /// Also export the inland water surfaces (rivers, canals, creeks,
        /// reservoirs, ponds) placed in world space: inland/inland.json and
        /// inland/inland.glb. Scans every map file of levels.rpf.
        #[arg(long)]
        inland: bool,
        /// Also export pools, hot tubs, fountains, waterfalls, standing water
        /// and other small water bodies placed in world space: pools/pools.json
        /// and pools/pools.glb. Scans every map file of levels.rpf.
        #[arg(long)]
        pools: bool,
        /// Also export the water textures the game binds at run time (bump,
        /// foam, caustics, shore wave profiles, ocean control maps):
        /// detail/*.png, detail/*.dds and detail/detail.json.
        #[arg(long)]
        detail: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World `WaterData` (`0xd61c731e`, 2,629 water quads / 1,003.7 km^2) from
    /// levels.rpf plus structured ocean/shoreline wave simulation configs
    /// (`OceanSimPresets`, `OceanWaveCalmingCurves`, `PatchConstants`,
    /// `ShoreWavePlacementData` 434 patches / 7,839 control points,
    /// `EnvironmentalWaterDisturbManager`) from common.rpf. With -o writes
    /// `<out>/water_quads/{summary.json,water_quads.json,water_quads.geojson,ocean_sim.json,shore_waves.json,shore_waves.geojson}`
    /// plus `water_quads.glb` when `--glb` or `--bbox` is set.
    WaterQuads {
        /// Archive holding `WaterData` PSOs (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Archive holding ocean/shore wave XML configs (default common).
        #[arg(long, default_value = "common")]
        common: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Include only ocean / sea-level water quads.
        #[arg(long)]
        sea_only: bool,
        /// Include only inland / non-sea-level water quads.
        #[arg(long)]
        inland_only: bool,
        /// Also write 3D world-space `water_quads.glb` (automatically enabled with `--bbox`).
        #[arg(long)]
        glb: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World population schedules (`CPopScheduleList` `0x3ae4b192`), zone
    /// model-set schedules (`0x84ad3cfd`), `CScenarioPointManifest`
    /// (`0x54fa14df`), and `GameShapes` layer manifests (`0xb00ffafc` x 64)
    /// from levels.rpf PSOs. With -o writes `<out>/popzones/
    /// {summary.json,pop_schedules.json,zone_modelsets.json,scenario_manifest.json,gameshapes_manifests.json}`.
    Popzones {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World car parks & parked-vehicle generators (`CCarParkManager`
    /// `0x447b8fe0` PSO in levels.rpf: 1,492 lots, 9,434 linear grid bay
    /// strips + 187 curved arc strips / 40,429 bays, 1,632 entrances, 349
    /// 2-hour density profiles). With -o writes `<out>/carparks/
    /// {summary.json,carparks.json,density_profiles.json,carparks.geojson}`
    /// plus `carparks.glb` when `--glb` or `--bbox` is set.
    Carparks {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Only include car parks with at least this many total spaces.
        #[arg(long)]
        min_spaces: Option<usize>,
        /// Also write 3D world-space `carparks.glb` (automatically enabled with `--bbox`).
        #[arg(long)]
        glb: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World elevator / lift system (`0xa41c7ed3` PSO in levels.rpf: 20 car
    /// configs, 473 shafts, 1,941 world-positioned floor stops). With -o writes
    /// `<out>/elevators/{summary.json,elevators.json,elevators.geojson}` plus
    /// `elevators.glb` when `--glb` or `--bbox` is set.
    Elevators {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Optional world region "minx,miny,maxx,maxy" (RAGE metres).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Only include shafts with at least this many floor stops.
        #[arg(long)]
        min_stops: Option<usize>,
        /// Also write 3D world-space `elevators.glb` (automatically enabled with `--bbox`).
        #[arg(long)]
        glb: bool,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// World sector grids (the PSO files of levels.rpf with struct
    /// 9c834886). levels.rpf holds eight, in three cell sizes (1024, 512
    /// and 60 m, measured; cell = floor(world / size)). Each size has a
    /// cell list and a map-group list (map group id = the map files'
    /// 65876a4d -> the cells its entities reach). The world grid is the
    /// 60 m cell list, 26,212 cells; it is used unless --entry picks
    /// another. Records also carry a bundle key and the index in the
    /// bundle. Prints a summary of each grid (kind, cell size, counts, cell
    /// range, world box). With -o writes <out>/sector_grid/:
    /// sector_grid.csv (one line per record with its world box),
    /// sector_grid.json (summary and records) and sector_grid.png (mask,
    /// one pixel per cell, north up).
    SectorGrid {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
        /// Entry id of the grid to write (default: the one with most records).
        #[arg(long)]
        entry: Option<String>,
        /// Cell size in metres for the written grid (default: the measured
        /// size of that file).
        #[arg(long)]
        cell_m: Option<f32>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Fonts of the UI movies (Scaleform font libraries in data.rpf:
    /// DefineFont3 outlines, code table, layout). Lists them as JSON; with
    /// -o writes <out>/fonts/<name>.ttf (TrueType, for CSS @font-face) and
    /// <name>.typeface.json (three.js FontLoader) per font. A font found in
    /// several movies is written once, from the copy with the most glyphs.
    /// The fonts are the owners'; for local use.
    Fonts {
        #[arg(default_value = "data")]
        archive: String,
        /// Regex on the font name.
        #[arg(long)]
        name: Option<String>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Scaleform UI movies (.gfx, data.rpf): list each movie's ActionScript 3
    /// classes, packages, SymbolClass entries, and ExportAssets. With -o,
    /// writes <out>/scaleform/movies.json.
    Scaleform {
        #[arg(default_value = "data")]
        archive: String,
        /// Regex on movie root class, class name, package, or symbol name.
        #[arg(long)]
        name: Option<String>,
        /// Summary counts only (omit per-movie class and symbol lists).
        #[arg(long)]
        summary: bool,
        /// Optional output directory (writes <out>/scaleform/movies.json).
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Bink videos in movies.rpf (or story000.rpf): lists every video with size, resolution, frame rate, duration, audio tracks, and recovered path/category (matched from RPF9 TOC file ids and BINK_FILE XMLs) in <out>/movies/movies.json. With --extract, writes the .bk2 files as they are (playable in any Bink 2 player); --only or --name picks a subset.
    Movies {
        /// Archive (default movies).
        #[arg(default_value = "movies")]
        archive: String,
        /// Output directory.
        #[arg(long, short)]
        out: PathBuf,
        /// Write the .bk2 files (all, or those matching --only / --name).
        #[arg(long)]
        extract: bool,
        /// Comma-separated hex offsets (from movies.json) to extract.
        #[arg(long)]
        only: Option<String>,
        /// Case-insensitive regex on recovered movie path/name (or hex offset) to extract.
        #[arg(long)]
        name: Option<String>,
    },
    /// Interior membership of every placement: per map file its space (world, interior-local, group-local) and per entity its interior, room and entity set: <work>/index/interior_entities.jsonl. Placements carry the same fields.
    InteriorEntities {
        /// Archive (default levels).
        #[arg(default_value = "levels")]
        archive: String,
    },
    /// Ped wardrobe variations (packs.rpf meta resources with struct f795e8ba, one per ped model): per variation its parts (slot, name, drawable), as JSON. Drawables are found through the item's textures, so run `texture-users` first. A variation is a clothing set or a head set (head, eyes, teeth); a full look is one of each. `parts`, `tex_remap` and `tints` per variation are ready for `outfit <name> --parts … --tex-remap … --tint …` (the remap carries the item textures that differ from the drawable's own; `tints` the clothing colour each part's item stores: tint palette and rows, also per item as `tint`; parts whose items store none are left out). `listed` is the model's variation list entry (model hash, outfit type, body scale): the clothing sets the game picks from; head sets are not listed and pair with any of them. `dirt` holds the variation's dirt or blood preset from common.rpf (colour, dirt-mask channels, cloth and skin strengths), which the game applies at run time and the export does not.
    PedVariations {
        /// Resource offsets (hex) or entry ids, e.g. 2b21010
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long, default_value = "packs")]
        archive: String,
    },
    /// Script data documents (script.rpf): the binary XML documents in its PSO files to XML text, `<out>/script_docs/<archive>/<offset>.xml` plus index.jsonl. Tags, attribute names and string values are named from the name dictionary (`sixng names`); the rest stay hashes.
    ScriptDocs {
        #[arg(default_value = "script")]
        archive: String,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Audio metadata files (the sound, game-object, curve, speech, music and mixer definitions beside a pack's banks: plain files with 0x045a88ea at +8): per file its schema id, every object's name hash, offset, size and class id (first byte), as <out>/audio_meta/<archive>/<offset>.json + index.jsonl. Sound files (schema 166) also get each simple sound's wave (container hash, stream id and, when the archive's audio index exists, its bank), the child sounds of randomized, sequential, wrapper and twenty other sound classes, and every sound's reachable (bank, stream) pairs. Speech files (schema 18) give each voice's contexts and the container of the bank holding their takes (<work>/index/audio_voices_<archive>.json, read by `dialogue-links`). Names are hashes; other class fields are not decoded.
    AudioMeta {
        archive: String,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Radio stations, tracklists, song/artist metadata keys and playable audio stream links from the Music (schema 86) and Sounds (schema 166) metadata in audio.rpf: writes <out>/radio/radio.json.
    Radio {
        /// Archive (default audio).
        #[arg(default_value = "audio")]
        archive: String,
        /// Output directory.
        #[arg(short, long)]
        out: PathBuf,
        /// Case-insensitive regex on station display name, pack name or hex hash.
        #[arg(long)]
        station: Option<String>,
        /// Keep only music tracks that carry song title/artist metadata (cls=12).
        #[arg(long)]
        music_only: bool,
    },
    /// Audio banks (ADAT) in an archive: scan once (index in <work>/index/audio_<archive>.json), then list banks and streams. Stream ids are hashes. A bank shows its container (the bank name hash, from the sound files or the bank list; run `audio-meta` once to record them) and the container's name where the name dictionary has one (`sixng names`); a stream shows its index in the bank and, where it has a name, the name, where it came from (`stored`: the bank's own name tag; `search`: the name search) and its full joaat (`hash`).
    Audio {
        /// Archive (default audio).
        #[arg(default_value = "audio")]
        archive: String,
        /// Scan again even if an index exists.
        #[arg(long)]
        rescan: bool,
        /// Only list streams at least this long (seconds).
        #[arg(long, default_value_t = 0.0)]
        min_seconds: f64,
        /// How many banks to list (0 = all).
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Export audio: Ogg Opus (lossless remux), WAV (decoded) or the raw bank (.awc). PCM streams always export as WAV and XMA2 streams as .xma (RIFF XMA2, lossless remux). Needs `sixng audio` first.
    AudioExport {
        /// Archive (default audio).
        #[arg(long, default_value = "audio")]
        archive: String,
        /// Bank offset in hex (from `sixng audio`).
        #[arg(long)]
        bank: Option<String>,
        /// Stream id in hex (default: every stream of the bank).
        #[arg(long)]
        stream: Option<String>,
        /// opus | wav | both | awc (raw bank). Applies to Opus streams; PCM gives .wav and XMA2 .xma whatever the choice (except awc).
        #[arg(long, default_value = "opus")]
        format: String,
        /// Output folder.
        #[arg(long, short)]
        out: PathBuf,
        /// Skip streams shorter than this (seconds).
        #[arg(long, default_value_t = 0.0)]
        min_seconds: f64,
        /// Export every bank (with --bank omitted).
        #[arg(long)]
        all: bool,
    },
    /// What each compiled shader program and each effect (a material's
    /// shader) of shaders.rpf declares: resources (textures, samplers,
    /// constant buffers and others) with their register index, and the
    /// members of the constant buffers with their byte offsets, by name
    /// hash (names where the dictionary has them). Prints a summary and the
    /// material texture parameters that have no name; with an effect regex,
    /// the textures (slot in the material's texture list, parameter and
    /// shader-variable name), constants and programs of each matching
    /// effect, and its techniques with the programs of each pass. Reads the
    /// game's own reflection tables; no shader code is
    /// decoded. With --cache, the pipeline cache says which declared
    /// resources each compiled program really reads.
    ShaderBindings {
        /// Regex on effect names (a material's shader name, e.g. `^standard$`).
        effect: Option<String>,
        /// Also list every program of the matching effects with its resources and constant buffers.
        #[arg(long)]
        programs: bool,
        /// Also read the pipeline cache (the archive's compressed entry; shaders.rpf must be indexed) and join it to the programs: how many pipelines use each program, and which of its declared resources the compiled code reads (`used`).
        #[arg(long)]
        cache: bool,
    },
    /// Name dictionary for shader, parameter and meta field hashes (joaat of
    /// the lower-case name). Without --lookup: build `<work>/names/names.json`
    /// from the install (common.rpf text/XML, shaders.rpf strings, audio.rpf's
    /// config and metadata names, and the virtual file-system mount paths
    /// such as `platform:/levels/…/x.rpf`). Audio bank names
    /// (`core.resident/gun_pistol`) are added when `audio-meta` has recorded
    /// the banks' container hashes (it adds them itself when run later).
    Names {
        /// Hashes (hex) to look up instead of building.
        #[arg(long, value_delimiter = ',')]
        lookup: Vec<String>,
        /// Import a gta6-namehash dictionary.json (public GTA V names) into
        /// `<work>/names/namehash.json` instead of building. Its names are
        /// used only for hashes no other source names.
        #[arg(long)]
        namehash: Option<PathBuf>,
    },
    /// Export a character or an animal as ONE rigged GLB: its outfit parts
    /// (head, hair, top, bottom, shoes …; the default look, or --parts), or
    /// an animal's parts (`crb_eagle_bald_m_00`: body, feathers, eyes …),
    /// skinned to one shared skeleton, optionally with an animation clip as
    /// a glTF animation. Imports into Blender as a single armature. Needs
    /// packs (and for --clip, anim) indexed.
    Outfit {
        /// Character prefix (player_story000_00, cs_ali, sc_slow_demon) or
        /// animal root (crb_eagle_bald_m_00, crm_deer_agh_f_00). Any other
        /// name with --parts makes an ad-hoc character from generic items
        /// (world peds such as hikers have no named parts).
        character: String,
        /// Output .glb file. Textures go to a textures/ folder next to it.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Archive holding the parts.
        #[arg(long, default_value = "packs")]
        archive: String,
        /// Parts to use instead of the default look: regexes, each picks the
        /// first part (in name order) whose name matches; when none of the
        /// character's parts match, the first drawable in the archive that
        /// does (generic clothing, accessories such as schornsdemon_mr1_000).
        #[arg(long, value_delimiter = ',')]
        parts: Vec<String>,
        /// Parts to add to the default look (regexes, as for --parts).
        #[arg(long, value_delimiter = ',')]
        add: Vec<String>,
        /// List the character's parts (group, name, default) and stop.
        #[arg(long)]
        list: bool,
        /// Animation clip: <dictionary>/<clip>, the dictionary by name or
        /// entry id (anim.rpf@…), e.g.
        /// gameplay@locomotion@female_character@kat@normal@standing@walk@stance_neutral/move.
        /// Repeat (or separate with commas) for several clips: each becomes
        /// one glTF animation named <dictionary>/<clip>. `sixng clips` lists
        /// dictionaries and clips.
        #[arg(long, value_delimiter = ',')]
        clip: Vec<String>,
        /// Write only the skeleton and the --clip animations (no meshes, no
        /// textures): small clip files for the full model, whose joints
        /// have the same names.
        #[arg(long)]
        anim_only: bool,
        /// Leave the clip's own movement over the ground (its mover
        /// tracks) out of the animation, so it plays in place.
        #[arg(long)]
        in_place: bool,
        /// Texture output: png, dds, or both.
        #[arg(long, default_value = "png")]
        tex: String,
        /// LOD level(s) to export: 0 (highest detail, default), 1, 2, 3, a
        /// comma-separated list (e.g. "0,2"), or "all". Character and animal
        /// parts in packs.rpf store up to four LODs across their archive
        /// copies (LOD 0 = high, LOD 1-2 = mid, LOD 3 = low); when multiple
        /// levels or "all" are given, one GLB is written per level
        /// (`<name>_lod<N>.glb`).
        #[arg(long)]
        lod: Option<String>,
        /// Also write Wavefront .obj + .mtl beside the exported .glb (or pass
        /// `-o <file.obj>` to write OBJ + MTL only; OBJ has no skeleton or
        /// animation).
        #[arg(long)]
        obj: bool,
        /// Body shape, as for extract (e.g. "gcweightbelly=0.5"). Without it a
        /// --look outfit is posed in its own body-shape preset (from
        /// common.rpf's body-type XML; "gcweightback=0" for neutral). When
        /// combined with --body-shape-preset, overrides controls on top of the
        /// chosen preset.
        #[arg(long)]
        body_shape: Option<String>,
        /// Named retail body-shape preset from common.rpf's body-type XML
        /// (`CPedVariationBodyTypeManager`, case-insensitive; pass `list` to
        /// print all available presets from your install).
        #[arg(long)]
        body_shape_preset: Option<String>,
        /// Manual skeleton pose: a preset (`rest`, `arms down`, `walk`, `sit`,
        /// `wave`) or comma-separated bone angles matching the viewer's Pose
        /// panel (e.g. `arm_l=-52/-12,elbow_l=8,head=0/15/0`). Composed on top
        /// of `--clip` when both are given.
        #[arg(long)]
        pose: Option<String>,
        /// Facial expression morph-target weights (`name=val,...`, e.g.
        /// `face_039=1,face_012=0.5`): written as default glTF `mesh.weights`
        /// (non-destructive) and baked into `--obj` exports.
        #[arg(long)]
        expr: Option<String>,
        /// Face variant for the head, as for extract.
        #[arg(long, default_value_t = 0)]
        head_skin: usize,
        /// Animal coat variation (`partskin`: 0 = default, 1+ cycles through
        /// material preset coat variations; wraps around).
        #[arg(long, default_value_t = 0)]
        coat: usize,
        /// Texture replacements, `old=new` 64-bit store hashes (hex), comma
        /// separated: a ped variation's skin / dirt / blood overrides, as
        /// `ped-variations` lists them (`tex_remap`).
        #[arg(long, value_delimiter = ',')]
        tex_remap: Vec<String>,
        /// Clothing colours, `<drawable>=<palette hex>:<row0>.<row1>.<row2>`,
        /// comma separated, as `ped-variations` lists them (`tints`): the
        /// part's shade map is coloured through that tint palette row
        /// (tint 0). Parts without one are shaded grey.
        #[arg(long, value_delimiter = ',')]
        tint: Vec<String>,
        /// Use outfit N (0 = the first) of the game's outfit list for this
        /// model instead of its own parts: clothes, skin meshes, head, eyes
        /// and teeth (`ped-look` lists the outfits). The head gets the face
        /// its outfit item names. Clothing is coloured as the viewer colours
        /// it: the item's stored flat colour, else its garment preset (with
        /// the preset's fabric: tiles, prints and trims), else its tint.
        /// Colour tags, the body skin tone and strand hair are viewer
        /// features and are not in the export (see --hair).
        /// A model with no parts of its own (`cs_mandy`) uses outfit 0 when
        /// neither this nor --parts is given.
        #[arg(long)]
        look: Option<usize>,
        /// Also write the character's strand hair to <out>.hair.glb, in the
        /// same space as the model: per piece (hair, brows, lashes, beard
        /// of the outfit --look picks, or the first) the full strand set
        /// the game grows from the guide strands, as line strips with the
        /// root UV (TEXCOORD_0), width (_WIDTH, metres), clump (_CLUMP, 0 =
        /// none) and colour variant (_VARIANT) on every point, and the
        /// guides as <piece>_guides. The root UVs are coordinates in one of
        /// the head mesh's UV sets; each piece's extras name it
        /// (head_uv_set, matched against the exported head). scripts/blender_hair_curves.py makes
        /// Blender hair curves of it.
        #[arg(long)]
        hair: bool,
        /// Also write the character's strand hair to <out>.hair.abc as an
        /// Unreal Engine 5 / MetaHuman Groom v1.5 Alembic Ogawa archive
        /// (AbcGeom_Curve_v2 with groom_width, groom_root_uv, groom_group_id,
        /// groom_group_name, groom_guide, groom_color, groom_id,
        /// groom_clumpid) for hair, brows, lashes, beard, and fur.
        /// Can be used alone or alongside --hair.
        #[arg(long)]
        hair_abc: bool,
        /// With --hair-abc: output coordinate space: `ue` (default, UE5 /
        /// MetaHuman Z-up cm: imports upright in UE 5.8 with default
        /// Rotation=(0,0,0), Scale=(1,1,1)) or `maya` (right-handed Y-up cm
        /// for Maya/Houdini/Blender or UE Maya preset Rotation=(90,0,0),
        /// Scale=(1,-1,1)).
        #[arg(long, default_value = "ue")]
        abc_space: String,
        /// With --hair-abc: generic origin alignment computed from the
        /// exported model: `model` (default, character model space matching
        /// the GLB), `floor` (shifts the model's lowest vertex to 0 cm so
        /// feet sit on the ground plane), or `head` (centers `SKEL_Head` at
        /// `(0,0,0)`). Combined with `--abc-offset` when both are given.
        #[arg(long, default_value = "model")]
        abc_origin: String,
        /// With --hair-abc: translation offset `X,Y,Z` in centimetres applied
        /// in the output `--abc-space` on top of `--abc-origin` (falls back
        /// to `SIXNG_ABC_OFFSET_CM` env when omitted).
        #[arg(long, allow_hyphen_values = true)]
        abc_offset: Option<String>,
        /// With --hair: export hair/fur as a game-ready skinned triangle ribbon
        /// (hair-card) mesh GLB instead of LINE_STRIP curves. Optional half-width
        /// in mm (omit or `0` for automatic density-aware width scaling).
        #[arg(long, num_args = 0..=1, default_missing_value = "0.0", value_name = "MM")]
        hair_ribbons: Option<f32>,
        /// With --hair (or alone): polygon cross-section style for skinned
        /// `.hair.glb` meshes (`ribbons`, `crossed`, `tubes`, or `tubes3`..`tubes8`).
        /// Combine with `--hair-ribbons <MM>` to set an explicit half-width / tube
        /// radius in mm.
        #[arg(long, value_parser = sixng_core::hairexport::HairMeshStyle::parse, value_name = "STYLE")]
        hair_mesh: Option<sixng_core::hairexport::HairMeshStyle>,
        /// With --hair / --hair-abc: share of the stored strands to write, 0 to 1.
        #[arg(long, default_value_t = 1.0)]
        hair_density: f32,
        /// With --hair: at most this many strands per piece (0 = no cap).
        #[arg(long, default_value_t = 0)]
        hair_max: usize,
        /// With --hair: points per strand, resampled along its length (0 =
        /// as stored; fewer points make a smaller file).
        #[arg(long, default_value_t = 0)]
        hair_points: usize,
        /// With --hair: the outfit's strand slots to write (hair, brows,
        /// lashes, beard, and the body-hair slots such as chesthairfull).
        /// `all` for every one.
        #[arg(long, value_delimiter = ',', default_value = "hair,brows,lashes,beard")]
        hair_slots: Vec<String>,
        /// With --hair: also the grooms placed under hair placeholders
        /// matching this regex (another hair style or beard of the
        /// character, e.g. `cs_jason_beardstubble_.*_l04`).
        #[arg(long)]
        hair_style: Vec<String>,
        /// With --hair: leave out the guide strands.
        #[arg(long)]
        hair_no_guides: bool,
        /// With --hair: keep the guides as stored (by default they are
        /// settled as the viewer settles them: gravity, rest lengths, out of
        /// the body's colliders)
        #[arg(long)]
        hair_no_settle: bool,
        /// Skip baking painted scalp/brow/beard hair under-layers onto the
        /// head diffuse texture (same effect as `SIXNG_NO_UNDER=1`).
        #[arg(long)]
        no_hair_under: bool,
        /// Target skeleton mode: `native` (full RAGE skeleton), `clean`
        /// (native deform/morph skeleton with zero-weight gameplay, camera,
        /// holster, and IK clutter pruned without baking `BM_*`/`GM_*`),
        /// `helpers` (bakes active body-shape / `BM_*` / `GM_*` into rest-pose
        /// geometry with unit-scale binds while preserving `SKEL_*`, `MH_*`,
        /// `RB_*`, `FB_*`, actively skinned bend-joint `GM_*` volume helpers,
        /// and up to 8 weights), or `simple` (clean ~68-bone `SKEL_*` humanoid
        /// rig with helper weights merged onto their nearest `SKEL_*` parent —
        /// ideal for Blender Rigify, Mixamo, Unity Humanoid, and Unreal).
        #[arg(long, default_value = "native")]
        rig: String,
        /// Also export worn garments' retail `phVerletCloth` soft-body meshes
        /// (pin weights, stretch/shear/bend Verlet constraints, aligned to active
        /// body-shape & pose) plus bone-attached `char_bipedbounds_*` & body
        /// collision capsules as `<out>.cloth.glb`.
        #[arg(long)]
        cloth: bool,
        /// Also save original unbaked mip-0 source textures (base maps,
        /// tattoos/decals, scalp/body hair under-layers, skin overlays, and
        /// fabric sources) into a `raw_textures/` subfolder beside the exported GLB.
        #[arg(long)]
        raw_textures: bool,
        /// Minimum target resolution for baked diffuse, normal, MR, stitch,
        /// decal, skin-overlay, and hair-underlayer textures: `auto` (default),
        /// `1k`, `2k`, `4k`, or `8k` (also accepts `1024`/`2048`/`4096`/`8192`).
        #[arg(long, default_value = "auto", value_parser = parse_bake_res_cli)]
        bake_res: u32,
        /// OBSCURA fork, with `--rig helpers`: keep the `SEC_*` secondary
        /// (breast jiggle) joints with unit-scale binds, and move pruned
        /// breast garment helpers' weights (`GM_Bra_*_Breast*`) onto the
        /// nearest same-side `SEC_*` joint so tops follow the breast. Clip
        /// channels on `SEC_*` joints are dropped (their keys are local to
        /// the pruned native parent).
        #[arg(long)]
        keep_secondary: bool,
        /// OBSCURA fork, with `--anim-only`: keep the meshes whose morph
        /// targets the clips animate (the head), without textures, so the
        /// facial morph-weight curves are written with their target names.
        #[arg(long)]
        anim_morphs: bool,
        /// OBSCURA fork: run the game's run-time rigs (body, garment and
        /// legacy rig programs) on every clip frame and write the helper
        /// joints' motion as clip channels, each helper hung from its
        /// nearest `SKEL_` joint. Native rig only; `SKEL_` channels stay
        /// the clip's.
        #[arg(long)]
        bake_rigs: bool,
        /// OBSCURA fork, with `--bake-rigs`: leave the `canonical@legacy`
        /// rigs out (for comparisons).
        #[arg(long)]
        bake_no_legacy: bool,
        /// OBSCURA fork, with `--bake-rigs`: which stages run (`broad`,
        /// `surface-rest`, `surface-pose`, each with optional `+shapes`,
        /// `+context`, `+accessory`, `+heels`, `+cull`, `+other`, `+ties`;
        /// see BAKE.md).
        #[arg(long, default_value = "broad")]
        bake_variant: String,
    },
    /// The outfits of a character model, from the game's outfit list and the
    /// model's wardrobe resource (needs the `texture-users` index): per
    /// outfit its parts (slot, drawable, tint, hair asset), the body-shape
    /// preset and what did not resolve. The first outfit is the default look
    /// of the viewer.
    PedLook {
        /// Model name (`cs_ali`, `player_story000_00`), or a regex starting
        /// with `^` for one summary row per matching character or outfit-list model (outfit
        /// count, and whether the default outfit has a head, a body, clothes,
        /// shoes and hair).
        model: String,
        /// Archive holding the parts.
        #[arg(long, default_value = "packs")]
        archive: String,
    },
    /// Every part a character uses: each drawable of all its outfits and of
    /// the other variations of its wardrobe, grouped as body, hair,
    /// clothing and accessory, with each texture / colour variant (wardrobe
    /// item) and the outfits that wear it. Writes `<out>/<model>/parts.json`
    /// with --out; prints the set (or, for a regex, one summary row per
    /// character) as JSON.
    PedParts {
        /// Model name (`cs_mandy`), or a regex starting with `^` for every
        /// matching character: those with parts of their own and the named
        /// models of the outfit list.
        model: String,
        /// Folder for `<model>/parts.json`.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Archive holding the parts.
        #[arg(long, default_value = "packs")]
        archive: String,
    },
    /// Reverse lookup: list every ped model (named characters and unnamed
    /// `ped_0x<hash>` models) whose wardrobe uses a given clothing/head
    /// drawable, `.ttpf` 64-bit texture hash, or strand hair groom offset.
    PedUsers {
        /// Clothing, accessory, head, or hair-placeholder drawable name.
        #[arg(long)]
        drawable: Option<String>,
        /// 64-bit `.ttpf` texture hash (16 hex digits, optional `0x` prefix).
        #[arg(long)]
        texture: Option<String>,
        /// Strand hair groom offset in `packs.rpf` (hex, optional `0x` or `packs.rpf@` prefix).
        #[arg(long)]
        groom: Option<String>,
    },
    /// Clothing, Barbershop (hair/beards/brows/makeup) & Tattoo store catalogs.
    ///
    /// Builds and caches `<work>/index/shops_v1.json` from Tier A universal
    /// catalogs (`packs.rpf` master wardrobe PSO + `data.rpf` decorations) and,
    /// when table-of-contents access is available, Tier B per-store inventories,
    /// menu categories, and prices (`story000.rpf`).
    Shops {
        /// Force rebuild of `<work>/index/shops_v1.json`.
        #[arg(long)]
        build: bool,
        /// Filter by catalog mode: `clothing`, `barbershop` (or `hair`), or `tattoo`.
        #[arg(long)]
        kind: Option<String>,
        /// Filter by shop type name, substring, or hex hash (Tier B).
        #[arg(long)]
        shop_type: Option<String>,
        /// Filter by individual store name, substring, or hex hash (Tier B).
        #[arg(long)]
        store: Option<String>,
        /// Filter by slot or category (e.g. `Tops`, `Bottoms`, `Shoes`, `Hair`, `Upper`).
        #[arg(long)]
        slot: Option<String>,
        /// Filter by body fit: `female` (`f`), `male` (`m`), or `unisex` (`u`).
        #[arg(long)]
        fit: Option<String>,
        /// Case-insensitive substring search across item label, id, drawable, slot, or colour.
        #[arg(long)]
        search: Option<String>,
        /// Show store provenance (`sold_in`) and catalog variants for one clothing/hair drawable.
        #[arg(long)]
        drawable: Option<String>,
        /// Maximum number of matched items to include in stdout JSON (default: 50; 0 = all).
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Optional output path to write the full JSON result.
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Characters and animals that `outfit` can assemble: named characters
    /// (outfit prefixes such as cs_ali, sc_slow_demon) and animal roots
    /// (crb_eagle_bald_m_00), with their part counts. JSON to stdout.
    Characters {
        /// Regex on the name.
        #[arg(long)]
        name: Option<String>,
        /// "character", "animal" or "model" (only the game's ped model list).
        #[arg(long)]
        kind: Option<String>,
        /// Archive holding the parts.
        #[arg(long, default_value = "packs")]
        archive: String,
    },
    /// Animation clips in anim.rpf: list the clip dictionaries (filter with
    /// --name), or the clips of one dictionary (by name or entry id). The
    /// first listing reads every resource of the anim.rpf index once (about
    /// a minute) and caches the names in <work>/index/anim.clipdicts.json.
    Clips {
        /// Clip dictionary name or entry id (anim.rpf@…).
        dict: Option<String>,
        /// Regex on dictionary names (listing) or clip names (one dictionary).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 200)]
        limit: usize,
    },
    /// Mission and arc names and story order for the story scenes, from the
    /// story pack's protected rule files (RBF flow tags) and story flow graph
    /// (PSO). Each tag that a mission id shortens (letters left out) names
    /// that mission; the directed story flow graph gives each mission's
    /// chapter and chronological progression order. Cached in
    /// <work>/index/story_flow_tags.json and story_flow_order.json. Needs the
    /// cutscene catalog and, the first time, the game executable (Windows x64)
    /// for the table of contents.
    StoryNames {
        /// Print the flow tags as well.
        #[arg(long)]
        tags: bool,
    },
    /// Cutscenes of the story pack: per scene its cast (scene handles with
    /// the ped model each one is, and whether `outfit` can assemble it),
    /// props, cameras, the clip names of each object and the set-dressing
    /// models its scene file spawns. Read from the scene clip dictionaries
    /// (`cin@<scene>`) and the scene files (meta resources naming the
    /// scene); the first run reads the whole archive (several minutes) and
    /// caches the result in <work>/index/<archive>.cutscenes.json. Models
    /// resolve against the names of every indexed archive. A scene's clips
    /// play on a character with `outfit <character> --clip cin@<scene>`.
    /// With the archive's audio index (`sixng audio`), each scene also gets
    /// its audio bank: the one bank holding two or more of the streams
    /// `joaat("<name>.<channel>") & 0x1FFFFFFF` (channels c, l, r, ad, ls,
    /// rs, music.l, music.r) for the scene name, the name without its `_pN`
    /// / `_tNN` / `_xN` suffixes, an audio name in its scene files, or the
    /// bank of the master timelines placing it. Scenes
    /// placed in a master timeline list the master, the start time, the
    /// section and the master's own audio bank. Each scene lists its
    /// subtitle lines (label, speaker, start and end in their section, and
    /// the time on a master's bank clock for each slot that plays the
    /// line's section), with text
    /// and speaker names from the dialogue links (`dialogue-links`) when
    /// they exist.
    Cutscenes {
        /// One scene in full (name, `cin@` optional).
        scene: Option<String>,
        /// Regex on scene names.
        #[arg(long)]
        name: Option<String>,
        /// Only scenes with this model or handle in the cast (regex on both).
        #[arg(long)]
        cast: Option<String>,
        /// Archive with the cutscenes.
        #[arg(long, default_value = sixng_core::cutscene::STORY_ARCHIVE)]
        archive: String,
        /// Scan the archive again instead of using the cached catalog.
        #[arg(long)]
        rescan: bool,
        /// Only the totals.
        #[arg(long)]
        summary: bool,
        /// At most this many scenes (0 = all).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// List the master timelines instead of the scenes: each master's
        /// slots (start, end, scene, section), its state machine (each
        /// state's start times and transitions, with the target's start,
        /// the kinds of condition and the string tests: variable and
        /// value, by name where known), its start transitions (which pick
        /// the state it starts in) and its audio bank.
        #[arg(long)]
        masters: bool,
    },
    /// Decode cutscene timeline events (camera cuts, audio triggers, music cues, 3-mode screen overrides, animated lights, anim/facial/camera clips, fades, hide-entity, weapon-fire, subtitles) across catalogued scene files in <out>/cutscene_events/events.json.
    CutsceneEvents {
        /// Archive with the cutscenes.
        #[arg(long, default_value = sixng_core::cutscene::STORY_ARCHIVE)]
        archive: String,
        /// Output directory.
        #[arg(short, long)]
        out: PathBuf,
        /// Case-insensitive regex on scene name or scene file id.
        #[arg(long)]
        scene: Option<String>,
    },
    /// Build the Scenes dialogue index from verified local occurrences and GXT tables.
    SceneDialogue {
        /// Local JSON with verified occurrence records.
        #[arg(long)]
        input: PathBuf,
        /// A JSON table from `sixng text --out`. Repeat for tables in one locale.
        #[arg(long, required = true)]
        text_table: Vec<PathBuf>,
        /// Output file (default <work>/scene_dialogue.json).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Link subtitles to their speaker and audio stream: <work>/dialogue_links.json, read by `text --label`/`--find`, the Audio page and Scenes. With --conversations, from the game's conversation files (PSO: per line its subtitle label, audio cue and take and speaker slot, and the conversation's characters; subtitle key = joaat(label), wave = <cue>_<take>, looked up in the archive's audio index and then in the other indexed archives; a wave in several banks plays from the speaker's voice bank: the bank the speaker's speech voice names for the wave's context, else the one the speaker's single-bank lines point to, from the voices and bank containers `audio-meta` records); a table row for a subtitle these already link is compared with them and only fills a stream they give none. Reads a local address table (TSV with a header: subtitle_key as `<table>/<hex key>`, character_id, speaker_hash_hex, speaker_status, archive, bank_offset, stream_index, stream_id_hex, clip_name, data_offset, data_size, channel_id_hex, pcm_start_frame, pcm_end_frame_exclusive, confirmed). Each audio address is rebuilt from the archive's audio index (`sixng audio <archive>` first): a stream id or byte range that does not match the index is rejected, and a wave name is kept only when its joaat gives the stream id. Reports linked and rejected rows, confirmed and unconfirmed apart
    DialogueLinks {
        /// The local address table (TSV).
        #[arg(long)]
        addresses: Option<PathBuf>,
        /// Archives whose conversation files to derive links from (e.g. pack/shared_minigame000/shared_minigame000); needs its audio index; waves it lacks are looked up in the other archives with an audio index (story lines also play from audio.rpf). Repeat for several.
        #[arg(long)]
        conversations: Vec<String>,
        /// A JSON table from `sixng text --out`, for the subtitle text. Repeat for tables in one locale.
        #[arg(long)]
        text_table: Vec<PathBuf>,
        /// Output file (default <work>/dialogue_links.json).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Inspect a ttpf texture store: list its textures, or decode some to PNG / lossless DX10 DDS.
    Ttpf {
        /// Store id or substring (e.g. vehicles/ttdb_vehicles.ttpf).
        store: String,
        /// Texture hashes (hex) to decode; repeat the flag or separate with commas; empty = list.
        #[arg(long, value_delimiter = ',')]
        hash: Vec<String>,
        /// Decode the first N textures.
        #[arg(long)]
        first: Option<usize>,
        /// Mip level to decode (PNG/float: single mip; DDS: starting mip of the exported chain).
        #[arg(long, default_value_t = 0)]
        mip: u32,
        /// Texture output format: png, dds, or both (default: png). DDS writes the lossless native DX10 mip chain (`<hash>.dds`) without re-encoding.
        #[arg(long, default_value = "png")]
        tex: String,
        /// Decode every slice of array textures and cube maps (<hash>_m<mip>_s<slice>.png); default is slice 0 only. DDS always includes all slices.
        #[arg(long)]
        all_slices: bool,
        /// For float-format textures (lookup tables), also write the unclamped values as <hash>_m<mip>.f32: little-endian 32-bit floats, every slice of the mip in order, rows top to bottom, channels interleaved. The PNG clamps to 0..1 and keeps 8 bits. The result gives width, height, slices and channels.
        #[arg(long)]
        float: bool,
        /// Decode every texture in the store (in parallel) and write <out>/index.json; prints a summary instead of every result.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

struct Out {
    pretty: bool,
}
impl Out {
    fn print(&self, v: &serde_json::Value) {
        let s = if self.pretty { serde_json::to_string_pretty(v) } else { serde_json::to_string(v) }.unwrap();
        println!("{s}");
    }
}

fn progress(quiet: bool) -> Progress {
    if quiet {
        return export::no_progress();
    }
    let last = Arc::new(std::sync::Mutex::new(Instant::now()));
    Arc::new(move |stage: &str, done: u64, total: u64| {
        let mut l = last.lock().unwrap();
        if done == total || l.elapsed().as_millis() >= 1000 {
            *l = Instant::now();
            let e = json!({"event":"progress","stage":stage,"done":done,"total":total,
                "pct": if total>0 {(done as f64*1000.0/total as f64).round()/10.0} else {100.0}});
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{e}");
        }
    })
}

fn entry_json(e: &sixng_core::scan::Entry, streams: bool) -> serde_json::Value {
    let mut v = json!({
        "id": e.id, "offset": e.off, "csize": e.csize, "usize": e.usize,
        "kind": e.kind.name(), "sub": e.sub, "ext": e.ext, "name": e.name, "rtype": e.rtype,
        "nstreams": e.streams.len(),
    });
    if streams {
        v["streams"] = json!(e.streams);
    }
    v
}

fn main() {
    let cli = Cli::parse();
    let out = Out { pretty: cli.pretty };
    if let Err(e) = run(&cli, &out) {
        out.print(&json!({"ok": false, "error": format!("{e:#}")}));
        std::process::exit(1);
    }
}

/// The game folder: --game / SIXNG_GAME, else the one saved by sixng-gui
/// (`sixng-settings.json` next to the exe, else the per-user settings folder).
/// There is no built-in default.
fn game_root(cli: &Cli) -> Result<PathBuf> {
    if let Some(g) = &cli.game {
        return Ok(g.clone());
    }
    let local = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("sixng-settings.json")));
    let roaming = sixng_core::user_settings_dir().map(|d| d.join("settings.json"));
    let saved = [local, roaming]
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .find_map(|v| v["game"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from));
    saved.ok_or_else(|| anyhow!(r"no game folder set: pass --game <folder with the GTA VI install>, set the SIXNG_GAME environment variable, or pick the folder once in sixng-gui (it is saved to sixng-settings.json next to the exe, or settings.json in %APPDATA%\SixNG, ~/Library/Application Support/SixNG or ~/.config/SixNG)"))
}

fn run(cli: &Cli, out: &Out) -> Result<()> {
    // Standalone commands that operate solely on local files do not require a game directory.
    if !cli.bench.bench {
        if let Some(Cmd::RawDecode { input, dxgi, width, height, output }) = &cli.cmd {
            let d = std::fs::read(input)?;
            let f = sixng_core::texture::Fmt::from_dxgi(*dxgi);
            let rgba = sixng_core::texture::to_rgba(f, &d, *width, *height)?;
            sixng_core::texture::save_png(output, &rgba, *width, *height)?;
            out.print(&json!({"ok": true}));
            return Ok(());
        }
    }
    let game = game_root(cli)?;
    let ws = Workspace::new(&game, &cli.work);
    let pr = progress(cli.quiet);
    if cli.bench.bench {
        out.print(&bench::run(&ws, &cli.bench)?);
        return Ok(());
    }
    let Some(cmd) = &cli.cmd else { bail!("no command given: see `sixng --help`") };
    match cmd {
        Cmd::Info => {
            let mut v = Vec::new();
            for a in ws.archives() {
                let header = sixng_core::rpf9::read_header(&a.path).ok();
                let ix = ws.load_index(&a).ok();
                v.push(json!({
                    "id": a.id, "path": a.path, "size": a.size, "container": a.container,
                    "header": header, "indexed": ix.is_some(),
                    "names": ix.as_ref().map(|i| i.names_done),
                    "stats": ix.as_ref().map(|i| &i.stats),
                }));
            }
            out.print(&json!({"ok": true, "game": ws.game, "work": ws.work, "archives": v}));
        }
        Cmd::Index { archives, force, no_names } => {
            let list = if archives.is_empty() {
                ws.archives().into_iter().filter(|a| a.container == "rpf9").collect::<Vec<_>>()
            } else {
                archives.iter().map(|q| ws.resolve(q)).collect::<Result<Vec<_>>>()?
            };
            let mut res = Vec::new();
            for a in list {
                let t = Instant::now();
                let p2 = pr.clone();
                let id = a.id.clone();
                let pa: Progress = Arc::new(move |s, d, tot| p2(&format!("{id}:{s}"), d, tot));
                let (ix, how) = ws.ensure_index_report(&a, *force, !*no_names, pa)?;
                let named = ix.entries.iter().filter(|e| e.name.is_some()).count();
                if !cli.quiet {
                    eprintln!("{}: {}", a.id, how.summary());
                }
                res.push(json!({"archive": a.id, "status": how.status, "summary": how.summary(), "outcome": how,
                    "seconds": t.elapsed().as_secs_f64(), "stats": ix.stats, "named_entries": named}));
            }
            out.print(&json!({"ok": true, "indexed": res}));
        }
        Cmd::Toc { archive, files } => {
            let a = ws.resolve(archive)?;
            let mut cipher = sixng_core::gamecipher::open(&game)?;
            let mut f = std::fs::File::open(&a.path)?;
            let mut list = Vec::new();
            toc_walk(cipher.as_mut(), &mut f, 0, &mut |_, _, base, toc, entries| {
                let enc: Vec<_> = entries.iter().filter(|e| e.crypto.is_some()).collect();
                let mut v = json!({
                    "base": base, "rows": toc.rows, "index_width": toc.index_width, "selector": toc.selector,
                    "columns": toc.columns, "known_entry_column": toc.has_entries(),
                    "files": entries.len(), "resources": entries.iter().filter(|e| e.resource.is_some()).count(), "protected": enc.len(),
                    "protected_stored_bytes": enc.iter().map(|e| e.stored).sum::<u64>(),
                });
                if *files {
                    v["entries"] = entries.iter().map(|e| json!({
                        "row": e.row, "offset": e.offset, "stored": e.stored, "unpacked": e.unpacked, "flags": e.flags,
                        "resource_type": e.resource.map(|r| r.1),
                        "key_id": e.crypto.as_ref().map(|c| format!("{:08x}", c.key_id)),
                        "pattern": e.crypto.as_ref().map(|c| c.pattern),
                    })).collect();
                }
                list.push(v);
                Ok(())
            })?;
            out.print(&json!({"ok": true, "archive": a.id, "tables": list}));
        }
        Cmd::TocExtract { archives, out: po } => {
            let list = if archives.is_empty() {
                ws.archives().into_iter().filter(|a| a.container == "rpf9").collect::<Vec<_>>()
            } else {
                archives.iter().map(|q| ws.resolve(q)).collect::<Result<Vec<_>>>()?
            };
            let mut cipher = sixng_core::gamecipher::open(&game)?;
            let t = Instant::now();
            let mut res = Vec::new();
            let (mut total, mut failed) = (0usize, 0usize);
            for (n, a) in list.iter().enumerate() {
                pr(&format!("toc-extract:{}", a.id), n as u64, list.len() as u64);
                let mut f = std::fs::File::open(&a.path)?;
                let stem = sixng_core::game::index_stem(&a.id);
                toc_walk(cipher.as_mut(), &mut f, 0, &mut |cipher, f, base, _, entries| {
                    let enc: Vec<_> = entries.iter().filter(|e| e.crypto.is_some()).collect();
                    if enc.is_empty() {
                        return Ok(());
                    }
                    let name = if base == 0 { stem.clone() } else { format!("{stem}@{base:x}") };
                    let dir = po.join("toc_files").join(&name);
                    std::fs::create_dir_all(&dir)?;
                    let mut index = sixng_core::atomic::AtomicFile::create(dir.join("index.jsonl"))?;
                    let mut errors = Vec::new();
                    let mut bytes = 0u64;
                    for e in &enc {
                        let c = e.crypto.as_ref().unwrap();
                        let mut rec = json!({"row": e.row, "offset": e.offset, "stored": e.stored, "unpacked": e.unpacked,
                            "flags": e.flags, "resource_type": e.resource.map(|r| r.1), "key_id": format!("{:08x}", c.key_id)});
                        match sixng_core::rpf9toc::read_file(cipher, f, base, e) {
                            Ok((data, check)) => {
                                let ext = if e.resource.is_some() { "rsc" } else { sixng_core::rpf9toc::sniff_ext(&data) };
                                let file = format!("{:09x}.{ext}", e.offset);
                                sixng_core::atomic::write(dir.join(&file), &data)?;
                                bytes += data.len() as u64;
                                rec["file"] = json!(file);
                                rec["check"] = json!(check);
                            }
                            Err(err) => {
                                rec["error"] = json!(format!("{err:#}"));
                                errors.push(json!({"offset": e.offset, "error": format!("{err:#}")}));
                            }
                        }
                        writeln!(index, "{rec}")?;
                    }
                    index.commit()?;
                    total += enc.len();
                    failed += errors.len();
                    res.push(json!({"archive": a.id, "base": base, "dir": dir, "files": enc.len() - errors.len(), "bytes": bytes, "errors": errors}));
                    Ok(())
                })?;
            }
            pr("toc-extract", list.len() as u64, list.len() as u64);
            out.print(&json!({"ok": failed == 0, "files": total - failed, "failed": failed, "seconds": t.elapsed().as_secs_f64(), "archives": res}));
        }
        Cmd::ScriptCode { archives, script, all, find, out: po } => {
            let hex = |v: &[String]| -> Result<std::collections::HashSet<u32>> {
                v.iter().map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).map_err(|_| anyhow!("not a hex number: {x}"))).collect()
            };
            let (want, find) = (hex(script)?, hex(find)?);
            let encoding = sixng_core::scriptcode::Encoding::from_game(&game)?;
            let names = if archives.is_empty() { vec!["pack/story000/story000_script.rpf".to_string(), "script.rpf".to_string()] } else { archives.clone() };
            let list = names.iter().map(|q| ws.resolve(q)).collect::<Result<Vec<_>>>()?;
            let mut cipher = sixng_core::gamecipher::open(&game)?;
            let t = Instant::now();
            let mut errors = Vec::new();
            let mut scripts = Vec::new();
            for a in &list {
                let mut f = std::fs::File::open(&a.path)?;
                toc_walk(cipher.as_mut(), &mut f, 0, &mut |cipher, f, base, _, entries| {
                    for e in entries.iter().filter(|e| e.resource.is_some_and(|r| r.1 == sixng_core::scriptcode::RESOURCE_TYPE)) {
                        let src = if base == 0 { format!("{}@{:x}", a.id, e.offset) } else { format!("{}@{base:x}@{:x}", a.id, e.offset) };
                        match sixng_core::rpf9toc::read_file(cipher, f, base, e).and_then(|(d, _)| sixng_core::scriptcode::Script::parse(&d, &encoding)) {
                            Ok(s) => scripts.push((src, s)),
                            Err(err) => errors.push(json!({"file": src, "error": format!("{err:#}")})),
                        }
                    }
                    Ok(())
                })?;
            }
            let missing: Vec<_> = want.iter().filter(|&&i| !scripts.iter().any(|(_, s)| s.id == i)).map(|i| format!("{i:08x}")).collect();
            if !missing.is_empty() {
                bail!("no such script: {}", missing.join(", "));
            }
            let dir = po.join("script_code");
            std::fs::create_dir_all(&dir)?;
            let r = script_code::write(&scripts, &dir, |id| *all || want.contains(&id), &find)?;
            out.print(&json!({"ok": errors.is_empty() && r.undecoded == 0 && r.bad_switch_targets == 0, "scripts": scripts.len(), "functions": r.functions, "instructions": r.instructions,
                "undecoded": r.undecoded, "switches": r.switches, "switch_targets": r.switch_targets, "bad_switch_targets": r.bad_switch_targets,
                "disassembled": r.written, "found": r.found, "errors": errors, "out": dir, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::List { archive, filter, ndjson, streams } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let sel = filter.to_filter()?.select(&ix)?;
            if *ndjson {
                let mut so = std::io::stdout().lock();
                for e in sel {
                    writeln!(so, "{}", entry_json(e, *streams))?;
                }
            } else {
                let v: Vec<_> = sel.iter().map(|e| entry_json(e, *streams)).collect();
                out.print(&json!({"ok": true, "archive": a.id, "count": v.len(), "entries": v}));
            }
        }
        Cmd::Search { query, archive, filter } => {
            let mut f = filter.to_filter()?;
            f.name = Some(query.clone());
            let lim = f.limit.unwrap_or(200);
            f.limit = None;
            let mut hits = Vec::new();
            for a in ws.archives() {
                if let Some(q) = archive {
                    if !a.id.contains(q.as_str()) {
                        continue;
                    }
                }
                let Ok(ix) = ws.load_index(&a) else { continue };
                for e in f.select(&ix)? {
                    if hits.len() >= lim {
                        break;
                    }
                    hits.push(entry_json(e, false));
                }
            }
            out.print(&json!({"ok": true, "query": query, "count": hits.len(), "hits": hits}));
        }
        Cmd::Extract { archive, filter, out: oa } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let selected = filter.to_filter()?.select_exports(&ix)?;
            let sel: Vec<_> = selected.iter().collect();
            do_export(&ws, &a, &ix, &sel, oa, pr, out)?;
        }
        Cmd::ExtractCategory { category, name, limit, out: oa } => {
            let parts = export::category(category)?;
            let mut all = Vec::new();
            for (aq, mut f) in parts {
                let Ok(a) = ws.resolve(&aq) else { continue };
                let Ok(ix) = ws.load_index(&a) else {
                    out.print(&json!({"ok": false, "error": format!("{} not indexed; run `sixng index {}`", a.id, a.id)}));
                    continue;
                };
                if name.is_some() {
                    f.name = name.clone();
                }
                f.limit = *limit;
                let sel = f.select(&ix)?;
                all.push(do_export_collect(&ws, &a, &ix, &sel, oa, pr.clone())?);
            }
            out.print(&json!({"ok": true, "category": category, "results": all}));
        }
        Cmd::ShaderBindings { effect, programs, cache } => {
            use sixng_core::names::{lookup, Ctx};
            use sixng_core::shaderfx::{self, Table, Var};
            let t = Instant::now();
            let bytes = std::fs::read(ws.game.join("shaders.rpf"))?;
            let sh = shaderfx::read(&bytes)?;
            // the pipeline cache: the archive's entry that starts with its magic
            let joined = if *cache {
                let a = ws.resolve("shaders")?;
                let ix = ws.load_index(&a)?;
                let e = ix.entries.iter().find(|e| e.sub == "09005350").ok_or_else(|| anyhow::anyhow!("no pipeline cache entry in the shaders.rpf index"))?;
                let c = shaderfx::read_cache(&sixng_core::scan::read_entry(&a.path, e)?)?;
                let j = sh.compiled(&c, &bytes);
                Some((c, j))
            } else {
                None
            };
            drop(bytes);
            let cache_summary = joined.as_ref().map(|(c, j)| {
                let used: Vec<_> = j.iter().flatten().collect();
                json!({"version": c.version, "graphics_pipelines": c.graphics, "compute_pipelines": c.compute, "metadata_blobs": c.metadata_blobs, "code_blobs": c.code_blobs, "stage_blobs": c.stages.len(),
                    "programs_in_a_pipeline": used.len(), "programs_in_no_pipeline": j.len() - used.len(),
                    "read_records_matched": used.iter().map(|u| u.read.iter().filter(|x| **x).count()).sum::<usize>(), "read_records_unmatched": used.iter().map(|u| u.unmatched_reads).sum::<usize>(),
                    "declared_resources_never_read": used.iter().map(|u| u.read.iter().filter(|x| !**x).count()).sum::<usize>(), "write_records": used.iter().map(|u| u.writes.len()).sum::<usize>(),
                    "note": "counted per program over the stage blob of its first pipeline; read_records_matched counts declared resources (samplers included in declared_resources_never_read: the cache has no sampler records)"})
            });
            let named = |h: u32| json!({"hash": format!("{h:08x}"), "name": lookup(h, Ctx::Param)});
            let member = |m: &Var| json!({"hash": format!("{:08x}", m.name), "name": lookup(m.name, Ctx::Param), "parameter": (m.alias != m.name && m.alias != 0).then(|| named(m.alias)), "type": m.member_type(), "offset": m.a});
            let resource = |t: &Table, i: usize, r: &Var| {
                let mut v = json!({"hash": format!("{:08x}", r.name), "name": t.sampler_name(i).map(str::to_string).or_else(|| lookup(r.name, Ctx::Param)), "kind": r.resource_kind(), "dimension": r.dim, "index": r.index, "flags": format!("{:02x}", r.flags())});
                if r.is_cbuffer() {
                    v["size"] = json!(r.c & 0xffff);
                    v["members"] = t.members_of(i).iter().map(member).collect();
                }
                v
            };
            // material texture parameters over all effects: parameter hash -> (variable hash, array) -> effects
            use std::collections::BTreeMap;
            let mut tex: BTreeMap<u32, BTreeMap<(u32, bool), Vec<&str>>> = BTreeMap::new();
            for e in &sh.effects {
                for r in e.table.iter().flat_map(|t| &t.resources) {
                    if let Some((_, array)) = r.material_texture() {
                        tex.entry(r.alias).or_default().entry((r.name, array)).or_default().push(&e.name);
                    }
                }
            }
            let unnamed: Vec<_> = tex
                .iter()
                .filter(|(h, _)| lookup(**h, Ctx::Param).is_none())
                .map(|(h, v)| json!({"parameter": format!("{h:08x}"), "effects": v.values().map(Vec::len).sum::<usize>(), "example_effects": v.values().flatten().take(3).collect::<Vec<_>>(),
                    "variables": v.iter().map(|((n, array), es)| json!({"hash": format!("{n:08x}"), "name": lookup(*n, Ctx::Param), "array": array, "effects": es.len()})).collect::<Vec<_>>()}))
                .collect();
            let re = effect.as_deref().map(regex::Regex::new).transpose()?;
            let stages = ["vertex_or_mesh", "pixel", "geometry", "section_3", "section_4", "compute"];
            let effects: Vec<_> = sh
                .effects
                .iter()
                .filter(|e| re.as_ref().is_some_and(|r| r.is_match(&e.name)))
                .map(|e| {
                    let progs = |full: bool| -> serde_json::Value {
                        stages
                            .iter()
                            .enumerate()
                            .filter(|(k, _)| !e.programs[*k].is_empty())
                            .map(|(k, st)| {
                                let list: Vec<_> = e.programs[k]
                                    .iter()
                                    .filter_map(|&n| sh.program(e, k, n))
                                    .map(|(pi, p)| {
                                        if !full {
                                            return json!(p.name);
                                        }
                                        let comp = joined.as_ref().and_then(|(_, j)| j.get(pi)).and_then(Option::as_ref);
                                        let res: Vec<_> = p.table.resources.iter().enumerate().map(|(i, r)| {
                                            let mut v = resource(&p.table, i, r);
                                            if let Some(c) = comp.filter(|_| r.kind != 0x23) {
                                                v["used"] = json!(c.read[i]);
                                            }
                                            v
                                        }).collect();
                                        let mut v = json!({"name": p.name, "id": format!("{:016x}", p.id), "resources": res});
                                        if joined.is_some() {
                                            v["compiled"] = match comp {
                                                Some(c) => json!({"pipelines": c.pipelines, "unmatched_reads": c.unmatched_reads, "writes": c.writes}),
                                                None => json!(null),
                                            };
                                        }
                                        v
                                    })
                                    .collect();
                                (st.to_string(), json!(list))
                            })
                            .collect::<serde_json::Map<_, _>>()
                            .into()
                    };
                    let mut v = json!({"effect": e.name, "programs": progs(*programs)});
                    // techniques -> passes -> the program of each stage, by name
                    v["techniques"] = e
                        .techniques
                        .iter()
                        .map(|t| {
                            let passes: Vec<_> = t
                                .passes
                                .iter()
                                .map(|ps| {
                                    let mut o = serde_json::Map::new();
                                    o.insert("pass".into(), json!(ps.name));
                                    for (k, st) in stages.iter().enumerate() {
                                        if let Some(p) = ps.programs[k].and_then(|i| e.programs[k].get(i as usize)).and_then(|&n| sh.program(e, k, n)).map(|x| x.1) {
                                            o.insert(st.to_string(), json!(p.name));
                                        }
                                    }
                                    o.insert("flags".into(), json!(ps.flags.iter().map(|b| format!("{b:02x}")).collect::<String>()));
                                    // the state table items the pass sets, as indices into the effect's `states`
                                    for (key, v) in [("rasterizer", ps.rasterizer()), ("depth_stencil", ps.depth_stencil()), ("blend", ps.blend()), ("stencil_ref", ps.stencil_ref())] {
                                        if let Some(v) = v {
                                            o.insert(key.into(), json!(v));
                                        }
                                    }
                                    // what the pass binds, by name hash
                                    if let Some(b) = &ps.bindings {
                                        let l = |x: &[u32]| x.iter().map(|&h| named(h)).collect::<Vec<_>>();
                                        o.insert("bindings".into(), json!({"read": l(&b.read), "written": l(&b.written), "third": l(&b.third), "constant_buffers": l(&b.cbuffers), "word": b.word.map(|w| format!("{w:08x}"))}));
                                    }
                                    o.insert("blocks".into(), json!(ps.blocks()));
                                    o.insert("tail".into(), json!(ps.tail.iter().map(|b| format!("{b:02x}")).collect::<String>()));
                                    serde_json::Value::Object(o)
                                })
                                .collect();
                            json!({"technique": t.name, "passes": passes})
                        })
                        .collect();
                    let hex = |items: &[Vec<u8>]| items.iter().map(|x| x.iter().map(|b| format!("{b:02x}")).collect::<String>()).collect::<Vec<_>>();
                    v["database"] = json!(e.database);
                    v["states"] = json!({"rasterizer": hex(&e.states.rasterizer), "depth_stencil": hex(&e.states.depth_stencil), "blend": hex(&e.states.blend), "samplers": hex(&e.states.samplers)});
                    // the state items read as Direct3D 11 state descriptions (one byte per field)
                    v["states_read"] = json!({
                        "rasterizer": e.states.rasterizer.iter().map(|x| shaderfx::rasterizer_state(x).map(|(fill, cull)| json!({"fill": fill, "cull": *["?", "none", "front", "back"].get(cull as usize).unwrap_or(&"?")}))).collect::<Vec<_>>(),
                        "depth_stencil": e.states.depth_stencil.iter().map(|x| shaderfx::depth_stencil_state(x).map(|d| {
                            let face = |f: [u8; 4]| json!({"fail": shaderfx::stencil_op(f[0]), "depth_fail": shaderfx::stencil_op(f[1]), "pass": shaderfx::stencil_op(f[2]), "func": shaderfx::comparison(f[3])});
                            json!({"depth": d.depth, "depth_write": d.depth_write, "depth_func": shaderfx::comparison(d.depth_func), "stencil": d.stencil, "stencil_read_mask": d.stencil_read_mask, "stencil_write_mask": d.stencil_write_mask, "front": face(d.faces[0]), "back": face(d.faces[1])})
                        })).collect::<Vec<_>>(),
                        "blend": e.states.blend.iter().map(|x| shaderfx::blend_state(x).map(|(a2c, independent, t)| {
                            // without independent blend only the first target applies
                            let targets: Vec<_> = t.iter().take(if independent { 8 } else { 1 }).map(|t| json!({"enable": t.enable, "src": shaderfx::blend_factor(t.src), "dst": shaderfx::blend_factor(t.dst), "op": shaderfx::blend_op(t.op),
                                "src_alpha": shaderfx::blend_factor(t.src_alpha), "dst_alpha": shaderfx::blend_factor(t.dst_alpha), "op_alpha": shaderfx::blend_op(t.op_alpha), "mask": t.mask})).collect();
                            json!({"alpha_to_coverage": a2c, "independent": independent, "targets": targets})
                        })).collect::<Vec<_>>(),
                        "samplers": e.states.samplers.iter().map(|x| shaderfx::sampler_state(x).map(|s| json!({"address": s.address, "lod_bias": s.lod_bias, "anisotropy": s.anisotropy, "comparison": shaderfx::comparison(s.comparison), "filter": format!("{:02x}", s.filter), "border": s.border, "min_lod": s.min_lod, "max_lod": s.max_lod}))).collect::<Vec<_>>(),
                    });
                    let layout = |l: Option<&shaderfx::Layout>| l.map(|l| json!({"id": format!("{:016x}", l.id), "header": l.header.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                        "entries": l.entries.iter().map(|x| json!({"hash": format!("{:08x}", x.name), "name": lookup(x.name, Ctx::Param), "kind": format!("{:02x}{:02x}", x.kind[0], x.kind[1]), "slot": x.slot})).collect::<Vec<_>>()}));
                    let db = &sh.databases[e.database];
                    v["blocks"] = e.blocks.iter().zip(&e.layouts).map(|(b, l)| match b {
                        shaderfx::Block::Inline(_, len) => json!({"bytes": len, "read": layout(l.as_ref())}),
                        shaderfx::Block::Shared(key) => json!({"shared": format!("{key:08x}"), "bytes": db.shared_block(*key).map(|i| db.shared_blocks[i].1), "read": layout(db.shared_block(*key).and_then(|i| db.shared_layouts[i].as_ref()))}),
                    }).collect();
                    v["second_table"] = json!(e.second.as_ref().map(|t| t.resources.iter().map(|r| named(r.name)).collect::<Vec<_>>()));
                    if let Some(t) = &e.table {
                        let mut textures: Vec<_> = t.resources.iter().filter_map(|r| Some((r.material_texture()?, r))).collect();
                        textures.sort_by_key(|x| x.0 .0);
                        v["textures"] = textures.iter().map(|((slot, array), r)| json!({"slot": slot, "array": array, "dimension": r.dim, "parameter": named(r.alias), "variable": named(r.name)})).collect();
                        v["constants"] = t.resources.iter().enumerate().filter(|(_, r)| r.is_cbuffer() && r.flags() & 0x80 != 0).map(|(i, r)| json!({"buffer": named(r.name), "size": r.c & 0xffff, "members": t.members_of(i).iter().map(member).collect::<Vec<_>>()})).collect();
                        v["samplers"] = (0..t.resources.len()).filter_map(|i| t.sampler_name(i)).collect();
                        v["other_resources"] = t.resources.iter().enumerate().filter(|(_, r)| r.material_texture().is_none() && r.kind != 0x23 && !(r.is_cbuffer() && r.flags() & 0x80 != 0)).map(|(i, r)| resource(t, i, r)).collect();
                    }
                    v
                })
                .collect();
            out.print(&json!({"ok": true,
                "databases": sh.databases.iter().map(|d| json!({"offset": d.offset, "id": format!("{:016x}", d.id), "programs": d.sections.iter().map(|s| s.1).sum::<usize>(), "vertex_or_mesh": d.sections[0].1, "pixel": d.sections[1].1, "geometry": d.sections[2].1, "compute": d.sections[5].1,
                    "effects_stated": d.effects_stated, "effects_read": d.effects.1, "shared_blocks": d.shared_blocks.len(), "shared_table_resources": d.table.as_ref().map(|t| t.resources.len()), "shared_table_members": d.table.as_ref().map(|t| t.members.len())})).collect::<Vec<_>>(),
                "programs": {"total": sh.programs.len(), "vertex_or_mesh": sh.section_total(0), "pixel": sh.section_total(1), "geometry": sh.section_total(2), "compute": sh.section_total(5),
                    "resources": sh.programs.iter().map(|p| p.table.resources.len()).sum::<usize>(), "constant_buffer_members": sh.programs.iter().map(|p| p.table.members.len()).sum::<usize>()},
                "effects": {"stated": sh.effects_stated(), "read": sh.effects.len(), "loaded_size_matches": sh.effects.iter().filter(|e| e.loaded_size == e.loaded_size_computed).count(),
                    "state_items": {"rasterizer": sh.effects.iter().map(|e| e.states.rasterizer.len()).sum::<usize>(), "depth_stencil": sh.effects.iter().map(|e| e.states.depth_stencil.len()).sum::<usize>(), "blend": sh.effects.iter().map(|e| e.states.blend.len()).sum::<usize>(), "samplers": sh.effects.iter().map(|e| e.states.samplers.len()).sum::<usize>()},
                    "pass_state_index_out_of_range": sh.effects.iter().map(|e| e.techniques.iter().flat_map(|t| &t.passes).filter(|ps| ps.rasterizer().is_some_and(|i| i as usize >= e.states.rasterizer.len()) || ps.depth_stencil().is_some_and(|i| i as usize >= e.states.depth_stencil.len()) || ps.blend().is_some_and(|i| i as usize >= e.states.blend.len())).count()).sum::<usize>(),
                    "passes_with_bindings": sh.effects.iter().flat_map(|e| &e.techniques).flat_map(|t| &t.passes).filter(|ps| ps.bindings.is_some()).count(),
                    "passes_with_binding_word": sh.effects.iter().flat_map(|e| &e.techniques).flat_map(|t| &t.passes).filter(|ps| ps.bindings.as_ref().is_some_and(|b| b.word.is_some())).count(),
                    "pass_block_index_out_of_range": sh.effects.iter().map(|e| e.techniques.iter().flat_map(|t| &t.passes).filter(|ps| ps.blocks().iter().flatten().any(|&i| i as usize >= e.blocks.len())).count()).sum::<usize>(),
                    "second_table_one_buffer": sh.effects.iter().filter(|e| e.second.as_ref().is_some_and(|t| t.resources.len() == 1 && t.members.is_empty())).count(),
                    "blocks_inline_read": sh.effects.iter().flat_map(|e| &e.layouts).flatten().count(),
                    "members_with_default": sh.effects.iter().filter_map(|e| e.table.as_ref()).chain(sh.databases.iter().filter_map(|d| d.table.as_ref())).chain(sh.programs.iter().map(|p| &p.table)).map(|t| (0..t.members.len()).filter(|&i| t.member_default(i).is_some()).count()).sum::<usize>(),
                    "resources_with_entry": sh.effects.iter().filter_map(|e| e.table.as_ref()).chain(sh.databases.iter().filter_map(|d| d.table.as_ref())).chain(sh.programs.iter().map(|p| &p.table)).map(|t| (0..t.resources.len()).filter(|&i| t.resource_entry(i).is_some()).count()).sum::<usize>(),
                    "blocks_inline": sh.effects.iter().flat_map(|e| &e.blocks).filter(|b| matches!(b, shaderfx::Block::Inline(..))).count(),
                    "blocks_shared": sh.effects.iter().flat_map(|e| &e.blocks).filter(|b| matches!(b, shaderfx::Block::Shared(_))).count(),
                    "blocks_shared_unresolved": sh.effects.iter().map(|e| e.blocks.iter().filter(|b| matches!(b, shaderfx::Block::Shared(k) if sh.databases[e.database].shared_block(*k).is_none())).count()).sum::<usize>(), "with_table": sh.effects.iter().filter(|e| e.table.is_some()).count(),
                    "with_programs": sh.effects.iter().filter(|e| e.programs.iter().any(|l| !l.is_empty())).count(), "with_techniques": sh.effects.iter().filter(|e| !e.techniques.is_empty()).count(),
                    "techniques": sh.effects.iter().map(|e| e.techniques.len()).sum::<usize>(), "passes": sh.effects.iter().flat_map(|e| &e.techniques).map(|t| t.passes.len()).sum::<usize>(),
                    "programs_not_in_any_pass": sh.effects.iter().map(|e| (0..6).map(|k| (0..e.programs[k].len()).filter(|&i| !e.techniques.iter().flat_map(|t| &t.passes).any(|ps| ps.programs[k] == Some(i as u8))).count()).sum::<usize>()).sum::<usize>()},
                "material_texture_parameters": {"total": tex.len(), "unnamed": unnamed.len(), "unnamed_list": unnamed},
                "pipeline_cache": cache_summary, "matched_effects": effects, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::Names { lookup, namehash } => {
            if let Some(p) = namehash {
                let mut r = sixng_core::names::import_namehash(&p, &ws.work)?;
                r["ok"] = json!(true);
                out.print(&r);
            } else if lookup.is_empty() {
                let t = Instant::now();
                let mut r = sixng_core::names::build(&ws.game, &ws.index_dir(), &ws.work)?;
                r["seconds"] = json!(t.elapsed().as_secs_f64());
                r["ok"] = json!(true);
                out.print(&r);
            } else {
                let v: Vec<_> = lookup
                    .iter()
                    .filter_map(|h| u32::from_str_radix(h.trim().trim_start_matches("0x"), 16).ok())
                    .map(|h| json!({"hash": format!("{h:08x}"), "names": sixng_core::names::all(h).into_iter().map(|(n, s)| json!({"name": n, "source": s})).collect::<Vec<_>>()}))
                    .collect();
                out.print(&json!({"ok": true, "results": v}));
            }
        }
        Cmd::Outfit { character, out: glb, archive, parts, add, list, clip, anim_only, in_place, tex, lod, obj, body_shape, body_shape_preset, pose, expr, head_skin, coat, tex_remap, tint, look, hair, hair_abc, abc_space, abc_origin, abc_offset, hair_ribbons, hair_mesh, hair_density, hair_max, hair_points, hair_slots, hair_style, hair_no_guides, hair_no_settle, no_hair_under, rig, cloth, raw_textures, bake_res, keep_secondary, anim_morphs, bake_rigs, bake_no_legacy, bake_variant } => {
            export::set_bake_res(*bake_res);
            export::set_rig_mode(sixng_core::outfit::RigMode::Native);
            // OBSCURA fork switches (OBSCURA-PATCHES.md); both off unless given.
            if *keep_secondary && sixng_core::outfit::RigMode::parse(rig)? != sixng_core::outfit::RigMode::BakedHelpers {
                anyhow::bail!("--keep-secondary needs --rig helpers");
            }
            if *anim_morphs && !*anim_only {
                anyhow::bail!("--anim-morphs needs --anim-only");
            }
            if *anim_morphs && glb.as_deref().and_then(|p| p.extension()).and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("obj")) {
                anyhow::bail!("--anim-morphs writes a GLB; -o *.obj cannot hold animation");
            }
            // scoped to this command's thread; dropped when the arm returns
            let _obscura = sixng_core::obscura::enter(sixng_core::obscura::Switches { keep_secondary: *keep_secondary, anim_morphs: *anim_morphs });
            // OBSCURA patch C
            if *bake_no_legacy && !*bake_rigs {
                anyhow::bail!("--bake-no-legacy needs --bake-rigs");
            }
            if *bake_rigs && sixng_core::outfit::RigMode::parse(rig)? != sixng_core::outfit::RigMode::Native {
                anyhow::bail!("--bake-rigs writes its own rig; use it with --rig native");
            }
            if bake_variant != "broad" && !*bake_rigs {
                anyhow::bail!("--bake-variant needs --bake-rigs");
            }
            let variant = sixng_core::obscura_bake::parse_variant(bake_variant).map_err(|e| anyhow::anyhow!(e))?;
            let _bake = sixng_core::obscura_bake::enter_with(sixng_core::obscura_bake::BakeSwitches { bake: *bake_rigs, legacy: !*bake_no_legacy }, variant);
            if body_shape_preset.as_deref().is_some_and(|p| p.trim().eq_ignore_ascii_case("list")) {
                let presets = sixng_core::bodyshape::list_presets(&ws.game).map_err(|e| anyhow::anyhow!("{e}"))?;
                let items: Vec<_> = presets
                    .iter()
                    .map(|(k, c)| {
                        json!({
                            "name": k,
                            "label": sixng_core::bodyshape::preset_display_name(k),
                            "controls": c.iter().filter(|(_, v)| *v != 0.0).map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                out.print(&json!({"ok": true, "presets": items}));
                return Ok(());
            }
            let rig_mode = sixng_core::outfit::RigMode::parse(rig)?;
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let prefix = character.to_ascii_lowercase();
            let animal = sixng_core::outfit::is_animal(&prefix);
            let opts = if animal { sixng_core::outfit::animal_options(&ix, &prefix) } else { sixng_core::outfit::outfit_options(&ix, &prefix) };
            // a name with no parts of its own is an ad-hoc character made of
            // --parts (generic world peds: head, hand, feet, clothing items)
            // --look: the parts of one outfit of the game's outfit list
            // A model with no parts of its own (`cs_mandy`, made of shared
            // items) exports its first outfit, as if --look 0 were given.
            let auto = look.is_none() && !animal && opts.is_empty() && parts.is_empty();
            let look: &Option<usize> = &look.or(auto.then_some(0));
            // all parts of the --look outfit (strands and unresolved items too):
            // the hide masks below are worked out over them
            let mut look_outfit: Vec<sixng_core::pedlook::LookPart> = Vec::new();
            let mut look_strand_colours: Vec<(String, String)> = Vec::new();
            let mut look_strand_families: Vec<(String, String)> = Vec::new();
            // the outfit's body-shape preset (its tag), used unless --body-shape is given
            let mut look_preset: Option<(Option<String>, Vec<String>)> = None;
            let mut look_parts: Vec<(u64, sixng_core::pedlook::LookPart)> = match look {
                Some(k) => match sixng_core::pedlook::look(&ws.game, &a, &ix, &prefix) {
                    // not a listed model either: the error below names the part rule
                    Err(_) if auto => Vec::new(),
                    Err(e) => bail!(e),
                    Ok(l) => match l.outfits.get(*k) {
                        None if auto => Vec::new(),
                        None => bail!("{prefix} has {} outfits (--look 0..{})", l.outfits.len(), l.outfits.len().saturating_sub(1)),
                        Some(o) => {
                            look_outfit = o.parts.clone();
                            look_strand_colours = o.strand_colours.clone();
                            look_strand_families = o.strand_colour_families.clone();
                            look_preset = Some((o.body_shape.clone(), o.body_preset_items.clone()));
                            let ps = &o.parts;
                            let mut by_name = sixng_core::outfit::dedupe_lod0(&a, ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| {
                                let n = e.name.as_ref()?.to_ascii_lowercase();
                                ps.iter().any(|p| !p.strands && p.drawable == n).then_some((n, e))
                            }));
                            // the parts in a content pack (the anatomical inserts, `packparts`)
                            let packs = sixng_core::packparts::get(&ws.game);
                            for p in ps.iter().filter(|p| !p.strands) {
                                if let (false, Some(e)) = (by_name.contains_key(&p.drawable), packs.by_name(&p.drawable)) {
                                    by_name.insert(p.drawable.clone(), e);
                                }
                            }
                            ps.iter().filter(|p| !p.strands).filter_map(|p| Some((by_name.get(&p.drawable)?.off, p.clone()))).collect()
                        }
                    },
                },
                None => Vec::new(),
            };
            if opts.is_empty() && parts.is_empty() && look_parts.is_empty() {
                bail!("no parts named {prefix}_<item>_<fit>_… (characters) or {prefix}_<part>_NN (animals) in {} (`sixng search '^{prefix}_'` to check the name), and no --parts for an ad-hoc character", a.id);
            }
            if *list {
                let v: Vec<_> = opts.iter().map(|o| json!({"group": o.group, "name": o.name, "id": o.id, "default": o.default})).collect();
                out.print(&json!({"ok": true, "character": prefix, "count": v.len(), "parts": v}));
                return Ok(());
            }
            let pick = |pats: &[String]| -> Result<Vec<u64>> {
                let mut v = Vec::new();
                for p in pats {
                    let re = regex::RegexBuilder::new(p).case_insensitive(true).build()?;
                    // the character's own parts first, then any drawable in the
                    // archive (generic clothing, `sc*demon` horns …), LOD0 copy
                    let off = match opts.iter().find(|o| re.is_match(&o.name)) {
                        Some(o) => o.off,
                        None => {
                            let any = sixng_core::outfit::dedupe_lod0(&a, ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| {
                                let n = e.name.as_ref()?.to_ascii_lowercase();
                                re.is_match(&n).then_some((n, e))
                            }));
                            // then the content packs' ped drawables (`packparts`)
                            let pack = || sixng_core::packparts::get(&ws.game).entries.iter().find(|e| e.name.as_deref().is_some_and(|n| re.is_match(&n.to_ascii_lowercase())));
                            any.values().next().copied().or_else(pack).map(|e| e.off).ok_or_else(|| anyhow!("no part of {prefix} and no drawable in {} or the content packs matches {p:?} (see --list)", a.id))?
                        }
                    };
                    v.push(off);
                }
                Ok(v)
            };
            let mut offs: Vec<u64> = if !parts.is_empty() {
                pick(parts)?
            } else if !look_parts.is_empty() {
                look_parts.iter().map(|p| p.0).collect()
            } else {
                opts.iter().filter(|o| o.default).map(|o| o.off).collect()
            };
            for o in pick(add)? {
                if !offs.contains(&o) {
                    offs.push(o);
                }
            }
            // Hide masks over the exported parts, by drawable name. A part's item
            // is its --look outfit part, else the same drawable in the
            // character's wardrobe (the first outfit or variation that wears
            // it): --parts, --add and the default parts. A garment another
            // part hides regions of is drawn as its `_cull_00` twin.
            let mut hide_parts: Vec<sixng_core::pedlook::LookPart> = Vec::new();
            let mut hide_twins: std::collections::HashMap<String, String> = Default::default();
            let mut layers: std::collections::HashMap<String, sixng_core::export::PartLayer> = Default::default();
            if !animal {
                let name_of = |off: u64| {
                    let e = match sixng_core::packparts::is_pack_key(off) {
                        true => sixng_core::packparts::loaded().and_then(|t| t.entries.iter().find(|e| e.off == off)),
                        false => ix.entries.iter().find(|e| e.off == off),
                    };
                    e.and_then(|e| e.name.as_ref()).map(|n| n.to_ascii_lowercase())
                };
                let selected_names: Vec<String> = offs.iter().filter_map(|&o| name_of(o)).collect();
                let same_or_cull_twin = |sel_name: &str, look_drawable: &str| -> bool {
                    sel_name == look_drawable
                        || sel_name
                            .strip_suffix("_cull_00")
                            .is_some_and(|s| look_drawable.strip_suffix("_full") == Some(s))
                };
                // When `--parts` explicitly selects a subset/replacement (e.g. from the
                // GUI Parts panel after removing clothes), only apply hide masks from
                // the parts actually being exported — never from garments the user
                // removed from `--look`!
                let mut all: Vec<sixng_core::pedlook::LookPart> = if !parts.is_empty() {
                    look_parts
                        .iter()
                        .filter_map(|(off, p)| {
                            if offs.contains(off) {
                                Some(p.clone())
                            } else {
                                selected_names.iter().find(|n| same_or_cull_twin(n, &p.drawable)).map(|n| {
                                    let mut q = p.clone();
                                    q.drawable = n.clone();
                                    q
                                })
                            }
                        })
                        .collect()
                } else {
                    look_outfit.clone()
                };
                let extra: Vec<u64> = offs
                    .iter()
                    .copied()
                    .filter(|o| {
                        !look_parts.iter().any(|(lo, lp)| {
                            lo == o || name_of(*o).is_some_and(|n| same_or_cull_twin(&n, &lp.drawable))
                        })
                    })
                    .collect();
                if !extra.is_empty() {
                    if let Ok(l) = sixng_core::pedlook::look(&ws.game, &a, &ix, &prefix) {
                        let worn: Vec<&sixng_core::pedlook::LookPart> = l.outfits.iter().chain(&l.other_variations).flat_map(|o| &o.parts).filter(|p| !p.strands).collect();
                        for n in extra.iter().filter_map(|&o| name_of(o)) {
                            if let Some(p) = worn.iter().find(|p| same_or_cull_twin(&n, &p.drawable)) {
                                let mut q = (*p).clone();
                                q.drawable = n;
                                // Keep cross-layer hides and preset/tint from the character's
                                // wardrobe, but drop `SELF_HIDE_LAYER` (`0x275822c4`) on
                                // manually added parts outside `--look`: otherwise the first
                                // outfit's variant toggle (e.g. hiding one chain of a dual
                                // necklace) silently culls geometry the viewer showed whole.
                                q.hides.retain(|h| h.0 != sixng_core::pedlook::SELF_HIDE_LAYER);
                                q.hides_sub.retain(|h| h.0 != sixng_core::pedlook::SELF_HIDE_LAYER);
                                all.push(q);
                            }
                        }
                    }
                }
                let names: std::collections::HashSet<String> = ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| e.name.as_ref().map(|n| n.to_ascii_lowercase())).collect();
                let twins = sixng_core::pedlook::cull_twins(&all, |n| names.contains(n));
                for p in &all {
                    if let Some(layer) = &p.layer {
                        let insert = sixng_core::pedlook::is_skin_insert(&p.slot);
                        let garment = !insert && !matches!(p.slot.as_str(), "body upper" | "body lower" | "head" | "eyes" | "teeth");
                        let hides = p.hides.iter().filter(|h| h.0 != sixng_core::pedlook::SELF_HIDE_LAYER).map(|h| h.0.clone()).collect();
                        layers.insert(twins.get(&p.drawable).unwrap_or(&p.drawable).clone(), sixng_core::export::PartLayer { layer: layer.clone(), insert, garment, hides, feet_masks: Vec::new(), ..Default::default() });
                    }
                }
                hide_parts = all;
                hide_twins = twins.clone();
                let twin_of = sixng_core::outfit::dedupe_lod0(&a, ix.entries.iter().filter(|e| e.rtype.as_deref() == Some("dr")).filter_map(|e| {
                    let n = e.name.as_ref()?.to_ascii_lowercase();
                    twins.values().any(|t| *t == n).then_some((n, e))
                }));
                for off in offs.iter_mut() {
                    let Some(t) = name_of(*off).and_then(|n| twins.get(&n)) else { continue };
                    let Some(e) = twin_of.get(t) else { continue };
                    for lp in look_parts.iter_mut().filter(|lp| lp.0 == *off) {
                        lp.0 = e.off;
                        lp.1.drawable = t.clone();
                    }
                    *off = e.off;
                }
            }
            let sel: Vec<&sixng_core::scan::Entry> = offs
                .iter()
                .filter_map(|o| match sixng_core::packparts::is_pack_key(*o) {
                    true => sixng_core::packparts::loaded().and_then(|t| t.entries.iter().find(|e| e.off == *o)),
                    false => ix.entries.iter().find(|e| e.off == *o),
                })
                .collect();
            let glb = glb.clone().unwrap_or_else(|| PathBuf::from(format!("{prefix}.glb")));
            // without --body-shape / --body-shape-preset a --look outfit is posed in its own preset
            let body_shape = match (body_shape_preset, body_shape, &look_preset) {
                (Some(preset), over, _) => {
                    let base = sixng_core::bodyshape::preset_controls(&ws.game, preset).map_err(|e| {
                        let avail = sixng_core::bodyshape::list_presets(&ws.game)
                            .map(|ps| ps.into_iter().map(|(k, _)| k).collect::<Vec<_>>().join(", "))
                            .unwrap_or_default();
                        if avail.is_empty() {
                            anyhow::anyhow!("{e}")
                        } else {
                            anyhow::anyhow!("{e} (available presets: {avail})")
                        }
                    })?;
                    let merged = match over {
                        Some(s) => {
                            let ov = sixng_core::bodyshape::parse_spec(s).map_err(|e| anyhow::anyhow!("{e}"))?;
                            sixng_core::bodyshape::merge_controls(base, &ov)
                        }
                        None => base,
                    };
                    Some(merged.iter().filter(|(_, v)| *v != 0.0).map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join(",")).filter(|s| !s.is_empty())
                }
                (None, Some(s), _) => Some(s.clone()),
                (None, None, Some((tag, items))) => match sixng_core::bodyshape::outfit_preset(&ws.game, tag.as_deref(), items) {
                    None => None,
                    Some(Ok(c)) => Some(c.iter().filter(|(_, v)| *v != 0.0).map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join(",")).filter(|s| !s.is_empty()),
                    Some(Err(e)) => {
                        eprintln!("body-shape preset {}: {e} (exported neutral)", tag.as_deref().unwrap_or("of the outfit"));
                        None
                    }
                },
                (None, None, None) => None,
            };
            let out_dir = glb
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            let oa = OutArgs { out: out_dir.clone(), tex: tex.clone(), raw: false, force: true, no_embedded_textures: false, dry_run: false, body_shape, head_skin: *head_skin, animal_coat: *coat, paint: None, lod: lod.clone(), obj: *obj, raw_textures: *raw_textures, bake_res: *bake_res, rig: sixng_core::outfit::RigMode::Native, variant: None, hair: false, hair_abc: false, abc_space: "ue".into(), abc_origin: "none".into(), abc_offset: None, hair_ribbons: None, hair_mesh: None, hair_density: 1.0, hair_max: 0, hair_points: 0, hair_no_guides: false, hair_no_settle: false };
            let raw_guard = raw_textures.then(|| sixng_core::rawtex::enter(out_dir.join("raw_textures")));
            if *anim_only && clip.is_empty() {
                bail!("--anim-only needs at least one --clip");
            }
            let mut dicts: Vec<sixng_core::anim::ClipDictionary> = Vec::new();
            let mut picks: Vec<(usize, usize)> = Vec::new();
            // cutscene clips: `cin@<scene>` = this character's own clips in
            // that scene; `cin@<scene>/<clip>` = one clip of the scene. Their
            // dictionaries are loaded with the scene's sections joined in.
            let mut wanted: Vec<(String, String)> = Vec::new();
            let mut cat: Option<sixng_core::cutscene::Catalog> = None;
            let scene_dict = |dicts: &mut Vec<sixng_core::anim::ClipDictionary>, c: &sixng_core::cutscene::Catalog, sd: &sixng_core::cutscene::SceneDict| -> Result<()> {
                if !dicts.iter().any(|x| x.name == sd.name) {
                    dicts.push(sixng_core::cutscene::load_dictionary(&ws, c, sd)?);
                }
                Ok(())
            };
            for c in clip {
                let is_scene = c.starts_with("cin@") || c.starts_with("cine@");
                if !is_scene {
                    let (dq, cq) = c.rsplit_once('/').ok_or_else(|| anyhow!("--clip wants <dictionary>/<clip>"))?;
                    wanted.push((dq.to_string(), cq.to_string()));
                    continue;
                }
                if cat.is_none() {
                    cat = Some(sixng_core::cutscene::catalog(&ws, sixng_core::cutscene::STORY_ARCHIVE, false, pr.clone())?);
                }
                let c_ = cat.as_ref().unwrap();
                match c.split_once('/') {
                    Some((dq, cq)) => {
                        let sd = c_.dicts.iter().find(|d| d.name.eq_ignore_ascii_case(dq)).ok_or_else(|| anyhow!("no cutscene dictionary {dq:?}"))?;
                        scene_dict(&mut dicts, c_, sd)?;
                        wanted.push((sd.name.clone(), cq.to_string()));
                    }
                    None => {
                        for (d, cl) in sixng_core::cutscene::model_clips(c_, c, &prefix)? {
                            eprintln!("--clip {c}: {}/{cl}", d.name);
                            scene_dict(&mut dicts, c_, d)?;
                            wanted.push((d.name.clone(), cl));
                        }
                    }
                }
            }
            for (dq, cq) in &wanted {
                let (dq, cq) = (dq.as_str(), cq.as_str());
                // scene dictionaries are loaded above, by name
                let di = match dicts.iter().position(|x| x.name == dq) {
                    Some(i) => i,
                    None => {
                        let (_, d) = sixng_core::anim::load_dictionary(&game, &ws.work, dq)?;
                        match dicts.iter().position(|x| x.name == d.name) {
                            Some(i) => i,
                            None => {
                                dicts.push(d);
                                dicts.len() - 1
                            }
                        }
                    }
                };
                let d = &dicts[di];
                let ci = d.clip(cq).and_then(|want| d.clips.iter().position(|x| std::ptr::eq(x, want)));
                let Some(ci) = ci else {
                    let names: Vec<&str> = d.clips.iter().map(|c| c.short_name()).collect();
                    bail!("no clip {cq:?} in {}; it has: {}", d.name, names.join(", "));
                };
                picks.push((di, ci));
            }
            let clip_refs: Vec<(&sixng_core::anim::ClipDictionary, &sixng_core::anim::Clip)> = picks.iter().map(|&(di, ci)| (&dicts[di], &dicts[di].clips[ci])).collect();
            let t = Instant::now();
            let mut eo = oa.opts();
            for kv in tex_remap {
                let (k, v) = kv.split_once('=').ok_or_else(|| anyhow!("--tex-remap wants old=new, got {kv:?}"))?;
                let hex = |s: &str| u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).map_err(|_| anyhow!("--tex-remap: bad hash {s:?}"));
                eo.tex_remap.insert(hex(k)?, hex(v)?);
            }
            for p in look_parts.iter().map(|(_, p)| p).chain(&hide_parts) {
                let key = hide_twins.get(&p.drawable).unwrap_or(&p.drawable);
                // outfit texture remaps (e.g. costume tint-mask swaps and normal remaps);
                // explicit `--tex-remap` overrides added above keep precedence via `or_insert`.
                for (from, to) in &p.tex_remap {
                    if let (Ok(k), Ok(v)) = (u64::from_str_radix(from, 16), u64::from_str_radix(to, 16)) {
                        eo.tex_remap.entry(k).or_insert(v);
                    }
                }
                // a head's face, a body item's painted skin, a non-preset MUV
                // accessory's wardrobe Asset textures, or a preset garment's
                // own ready-painted sRGB `skins[0]` albedo (e.g. novelty mascot heads)
                let skin_part = matches!(p.slot.as_str(), "head" | "body upper" | "body lower") || sixng_core::pedlook::is_skin_insert(&p.slot);
                if !p.skins.is_empty() {
                    let src: &[(String, String)] = if skin_part || p.preset.is_none() { &p.skins } else { &p.skins[..1] };
                    let pairs: Vec<(u64, u64)> = src
                        .iter()
                        .filter_map(|(a, n)| Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(n, 16).unwrap_or(0))))
                        .filter(|&(a, _)| {
                            if skin_part {
                                true
                            } else if matches!(a, 0x2e67_9672_2388_9f9d | 0xd228_8f45_8ac8_c7e2) {
                                false
                            } else if p.preset.is_some() {
                                sixng_core::ttpf::global(&ws.game)
                                    .get(a)
                                    .is_some_and(|(_, t)| sixng_core::clothskin::is_srgb_format(t.dxgi_format) && t.width > 8 && t.height > 8)
                            } else {
                                true
                            }
                        })
                        .collect();
                    if !pairs.is_empty() {
                        eo.part_skins.entry(key.clone()).or_insert(pairs);
                    }
                }
                // tattoos, makeup and body marks the outfit bakes into the skin
                if !p.decorations.is_empty() {
                    eo.part_decorations.entry(key.to_ascii_lowercase()).or_insert_with(|| p.decorations.iter().filter_map(|n| u32::from_str_radix(n, 16).ok()).collect());
                }
                if (!p.decorations.is_empty() || !p.skin_overlays.is_empty()) && eo.skin_tone == 0 {
                    if let Some(t) = p.skin_tone.as_deref().and_then(|t| u32::from_str_radix(t, 16).ok()) {
                        eo.skin_tone = t;
                    }
                }
                // as the viewer colours a part: its garment preset (with the
                // preset's fabric) wins over the stored swatch/average flat
                // colour (`46d26d93`), else flat colour, else its tint palette
                if p.preset_colours.iter().any(|c| c.is_some()) {
                    eo.part_colours.entry(key.clone()).or_insert_with(|| p.preset_colours.clone());
                    if let Some(h) = p.preset.as_deref().and_then(|h| u32::from_str_radix(h, 16).ok()) {
                        eo.part_presets.entry(key.clone()).or_insert(h);
                    }
                } else if let Some(c) = p.colour {
                    eo.part_flat_colours.entry(key.clone()).or_insert([c[1], c[2], c[3]]);
                }
                if let Some((pal, t)) = p.tint.as_ref().and_then(|t| Some((u32::from_str_radix(&t.palette, 16).ok()?, t))) {
                    eo.ped_tints.entry(key.clone()).or_insert((pal, t.rows));
                }
            }
            if !animal {
                let slot_names: Vec<(String, &str)> = sel
                    .iter()
                    .filter_map(|e| e.name.as_deref())
                    .map(|n| (sixng_core::pedlook::slot_of(&n.to_ascii_lowercase()), n))
                    .collect();
                let slot_pairs: Vec<(&str, &str)> = slot_names.iter().map(|(s, n)| (s.as_str(), *n)).collect();
                let (rig_upper, rig_lower) = sixng_core::bodyshape::outfit_layer_rig_sources(&slot_pairs);
                if rig_upper.is_some() || rig_lower.is_some() {
                    for &(_, dname) in &slot_pairs {
                        let entry = layers.entry(dname.to_ascii_lowercase()).or_default();
                        entry.rig_source_upper = rig_upper.clone();
                        entry.rig_source_lower = rig_lower.clone();
                    }
                }
            }
            eo.part_layers = layers;
            if !animal && !hide_parts.is_empty() {
                let dnames: Vec<&str> = sel.iter().filter_map(|e| e.name.as_deref()).collect();
                let state_presets: Vec<u32> = hide_parts.iter().flat_map(|p| p.rig_presets.iter()).filter_map(|s| u32::from_str_radix(s, 16).ok()).collect();
                let state_guids: Vec<u64> = hide_parts.iter().flat_map(|p| p.rig_asset_guids.iter()).filter_map(|s| u64::from_str_radix(s, 16).ok()).collect();
                for (k, v) in sixng_core::bodyshape::outfit_accessory_controls(&ws.game, &dnames, &state_presets, &state_guids) {
                    if !eo.body_shape.iter().any(|(ek, _)| ek == &k) {
                        eo.body_shape.push((k, v));
                    }
                }
            }
            for t in tint {
                let (name, pal, rows) = sixng_core::pedtint::parse_spec(t).map_err(|e| anyhow!(e))?;
                eo.ped_tints.insert(name, (pal, rows));
            }
            let parsed_pose = match pose.as_deref() {
                Some(s) => Some(sixng_core::pedpose::PedPose::parse_spec(s).map_err(|e| anyhow!("--pose: {e}"))?),
                None => None,
            };
            let parsed_expr = match expr.as_deref() {
                Some(s) => sixng_core::pedpose::parse_expr_spec(s).map_err(|e| anyhow!(e))?,
                None => Vec::new(),
            };
            let lod_sel = eo.lod.clone();
            let target_lods = match &lod_sel {
                export::LodSelection::All => {
                    let avail = sixng_core::outfit::outfit_available_lods(&a, &ix, &sel);
                    lod_sel.resolve_levels(avail)
                }
                _ => lod_sel.resolve_levels(1),
            };
            // Painted hair under-layers (head scalp/brows/beard + body/genital
            // hair) and retail skin overlays (areolae/nipples, genital tinting,
            // freckles, moles). Falls back to outfit 0 when `--look` is omitted.
            let (fallback_parts, fallback_colours, fallback_families) = if !animal && !*anim_only && look_outfit.is_empty() {
                sixng_core::pedlook::look(&ws.game, &a, &ix, &prefix)
                    .ok()
                    .and_then(|l| l.outfits.into_iter().next().map(|o| (o.parts, o.strand_colours, o.strand_colour_families)))
                    .unwrap_or_default()
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
            let (src_parts, src_strand_colours, src_strand_families) = if look_outfit.is_empty() {
                (&fallback_parts, &fallback_colours, &fallback_families)
            } else {
                (&look_outfit, &look_strand_colours, &look_strand_families)
            };
            if eo.skin_tone == 0 {
                if let Some(t) = src_parts.iter().find_map(|p| p.skin_tone.as_deref().and_then(|s| u32::from_str_radix(s, 16).ok())) {
                    eo.skin_tone = t;
                }
            }
            let under_paints: Vec<sixng_core::hairtone::UnderPaint> = if !animal && !*anim_only && !*no_hair_under && std::env::var("SIXNG_NO_UNDER").is_err() && src_parts.iter().any(|p| p.strands) {
                let strand_data = sixng_core::hairtables::load_or_build(&ws, &a).ok().map(|v| sixng_core::hairtone::StrandData::from_json(&v));
                sixng_core::hairtone::Table::load_or_build(&ws)
                    .ok()
                    .map(|t| sixng_core::hairtone::under_paints_for_outfit(src_parts, src_strand_colours, src_strand_families, &t, strand_data.as_ref()))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let skin_overlay_layers: Vec<(u8, sixng_core::skinoverlay::OverlayLayer)> = if !animal && !*anim_only && std::env::var("SIXNG_NO_SKIN_OVERLAYS").is_err() && src_parts.iter().any(|p| !p.skin_overlays.is_empty()) {
                if let Ok(ov_tab) = sixng_core::skinoverlay::Table::load_or_build(&ws) {
                    let mut seen = std::collections::HashSet::new();
                    let mut layers_out = Vec::new();
                    for (s, op) in src_parts.iter().flat_map(|p| &p.skin_overlays) {
                        if *op <= 0.0 {
                            continue;
                        }
                        let Ok(h) = u32::from_str_radix(s, 16) else { continue };
                        if seen.insert(h) {
                            for (z, mut l) in ov_tab.resolve(h) {
                                l.opacity *= *op;
                                layers_out.push((z, l));
                            }
                        }
                    }
                    layers_out
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let multi_lod = target_lods.len() > 1;
            let mut results = Vec::with_capacity(target_lods.len());
            let mut first_glb = glb.clone();
            let mut baked_skin_by_hash_rage = std::collections::HashMap::new();
            for (li, &lod_level) in target_lods.iter().enumerate() {
                let mut hidden_lod: std::collections::HashMap<String, (Vec<String>, Vec<String>)> = Default::default();
                for pl in eo.part_layers.values_mut() {
                    pl.feet_masks.clear();
                }
                for (i, p) in hide_parts.iter().enumerate() {
                    let (mut own, feet_m, self_m) = sixng_core::pedlook::hidden_masks_for_lod_split(&hide_parts, i, lod_level);
                    let key = hide_twins.get(&p.drawable).unwrap_or(&p.drawable).clone();
                    let is_garment = eo.part_layers.get(&key).is_some_and(|pl| pl.garment);
                    if is_garment && !feet_m.is_empty() {
                        if let Some(pl) = eo.part_layers.get_mut(&key) {
                            pl.feet_masks = feet_m;
                        }
                    } else {
                        own.extend(feet_m);
                    }
                    if !own.is_empty() || !self_m.is_empty() {
                        hidden_lod.insert(key, (own, self_m));
                    }
                }
                eo.part_hidden = hidden_lod;
                let target_path = export::LodSelection::glb_path_for_lod(&glb, lod_level, multi_lod);
                if li == 0 {
                    first_glb = target_path.clone();
                }
                let cloth_path = (*cloth && !*anim_only && li == 0).then(|| target_path.with_extension("cloth.glb"));
                let r = sixng_core::outfit::export_outfit_lod_complete_with_baked_skins(
                    &a,
                    Some(&ix),
                    &sel,
                    lod_level,
                    &prefix,
                    &target_path,
                    &eo,
                    &clip_refs,
                    *anim_only,
                    *in_place,
                    parsed_pose.as_ref(),
                    &parsed_expr,
                    &under_paints,
                    rig_mode,
                    cloth_path.as_deref().map(|p| (ws.work.as_path(), p)),
                    &skin_overlay_layers,
                    (li == 0 && (*hair || *hair_abc)).then_some(&mut baked_skin_by_hash_rage),
                )?;
                results.push(r);
            }
            let hair_mesh_req: Option<(sixng_core::hairexport::HairMeshStyle, f32)> = match (*hair_mesh, *hair_ribbons) {
                (Some(style), Some(mm)) => Some((style, mm)),
                (Some(style), None) => Some((style, 0.0)),
                (None, Some(mm)) => Some((sixng_core::hairexport::HairMeshStyle::Ribbons, mm)),
                (None, None) => None,
            };
            let mut hair_report = serde_json::Value::Null;
            if (*hair || *hair_abc || hair_mesh_req.is_some()) && !*anim_only {
                // the strand pieces of the outfit (human hair or animal fur), then any extra styles
                let slots: Vec<String> = if hair_slots.iter().any(|s| s == "all") { Vec::new() } else { hair_slots.clone() };
                let ped = if animal { Err(String::new()) } else { sixng_core::pedlook::look(&ws.game, &a, &ix, &prefix) };
                let mut pieces = if animal {
                    let mut skin_entries: Vec<&sixng_core::scan::Entry> = sel
                        .iter()
                        .copied()
                        .filter(|e| e.name.as_deref().is_some_and(|n| !n.to_ascii_lowercase().contains("_fur_")))
                        .collect();
                    if skin_entries.is_empty() {
                        let pfx = format!("{}_", prefix.to_ascii_lowercase());
                        skin_entries = ix
                            .entries
                            .iter()
                            .filter(|e| e.name.as_deref().is_some_and(|n| { let nl = n.to_ascii_lowercase(); nl.starts_with(&pfx) && !nl.contains("_fur_") }))
                            .collect();
                    }
                    sixng_core::hairexport::animal_grooms(&ws.work, &a, &ix.entries, &prefix, &skin_entries, &slots).map_err(|e| anyhow!(e))?
                } else {
                    let base = match &ped {
                        Ok(l) => sixng_core::hairexport::character_grooms(&ws.work, &a, &ix.entries, l, look.unwrap_or(0), &slots).map_err(|e| anyhow!(e))?,
                        Err(_) if !hair_style.is_empty() || !parts.is_empty() => Vec::new(),
                        Err(e) => bail!("--hair: no outfit list for {prefix}: {e}"),
                    };
                    if !parts.is_empty() {
                        let sel_names: Vec<String> = sel.iter().filter_map(|e| e.name.clone()).collect();
                        let part_ov = sixng_core::hairexport::parts_grooms(&ws.work, &a, &ix.entries, &sel_names, &slots).map_err(|e| anyhow!(e))?;
                        sixng_core::hairexport::merge_slot_overrides(base, part_ov)
                    } else {
                        base
                    }
                };
                // the colours the viewer gives each slot: the game's strand tables, else the items' presets
                let outfit_of = ped.as_ref().ok().and_then(|l| l.outfits.get(look.unwrap_or(0)));
                let raw_tables = sixng_core::hairtables::load_or_build(&ws, &a).map_err(|e| eprintln!("--hair: strand tables not read: {e:#}")).ok();
                let tables = raw_tables.as_ref().map(sixng_core::hairtone::StrandData::from_json);
                let presets = if animal { None } else { sixng_core::hairtone::Table::load_or_build(&ws).ok() };
                // the strand parameter sets the hair / fur assets name (widths along the strands)
                let asset_sets = sixng_core::hairsets::get(&ws.work, &a, &ix.entries);
                let mut style_ov = Vec::new();
                for st in hair_style {
                    let re = regex::RegexBuilder::new(st).case_insensitive(true).build()?;
                    style_ov.extend(sixng_core::hairexport::placeholder_grooms(&ws.work, &a, &ix.entries, &re).map_err(|e| anyhow!(e))?);
                }
                pieces = sixng_core::hairexport::merge_slot_overrides(pieces, style_ov);
                if animal && pieces.is_empty() {
                    hair_report = json!({"file": serde_json::Value::Null, "bytes": 0, "pieces": [], "note": format!("no fur grooms found for {prefix}")});
                } else {
                    let cat = sixng_core::groom::catalog_cached(&ws.work, &a, &ix.entries)?;
                    let o = sixng_core::hairexport::Options { density: *hair_density, max_strands: *hair_max, points: *hair_points, guides: !*hair_no_guides, settle: !*hair_no_settle };
                    let (mut prims, mut ribbon_prims, mut rows) = (Vec::new(), Vec::new(), Vec::new());
                    // the head as written, to find which of its UV sets the root UVs are in
                    let model = std::fs::read(&first_glb).ok();
                    let ribbon_skeleton = if hair_mesh_req.is_some() {
                        model.as_deref().map(sixng_core::hairexport::glb_skeleton).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let ribbon_skel_has_pose = ribbon_skeleton.iter().any(|j| j.pose.is_some());
                    let mut head = model.as_deref().and_then(sixng_core::hairexport::head_from_glb);
                    let baked_head_rage: Option<[f32; 16]> = results
                        .first()
                        .and_then(|r| r["rig"]["baked_head_skin_rage"].as_array())
                        .filter(|a| a.len() == 16)
                        .map(|a| std::array::from_fn(|i| a[i].as_f64().unwrap_or(0.0) as f32));
                    let baked_head_gltf: Option<[f32; 16]> = results
                        .first()
                        .and_then(|r| r["rig"]["baked_head_skin_gltf"].as_array())
                        .filter(|a| a.len() == 16)
                        .map(|a| std::array::from_fn(|i| a[i].as_f64().unwrap_or(0.0) as f32));
                    if let (Some(h), Some(bg)) = (head.as_mut(), baked_head_gltf.as_ref()) {
                        sixng_core::outfit::unshape_head_uvs_for_hair(h, bg);
                    }
                    // body-shape / pose skinning transforms of the model's bones, placed on each hair node
                    let joint_skins = model.as_deref().map(sixng_core::hairexport::glb_joint_skins).unwrap_or_default();
                    let glb_dir = first_glb.parent();
                    // animal fur blends strand colour tables with the animal's baked skin colours
                    let skin_tint = if animal {
                        model.as_deref().and_then(|b| sixng_core::hairexport::SkinTint::from_glb_in(b, glb_dir, None))
                    } else {
                        None
                    };
                    // per-garment baked/tinted albedo sampler for clothing-with-fur drawables
                    let mut garment_tints: std::collections::HashMap<String, Option<sixng_core::hairexport::SkinTint>> =
                        std::collections::HashMap::new();
                    // per-garment neutral -> shaped triangle surface deformer cache (used for
                    // `--rig simple` / `helpers` where body shape is baked into garment vertices)
                    let mut garment_deforms: std::collections::HashMap<String, Option<sixng_core::hairexport::SurfaceDeform>> =
                        std::collections::HashMap::new();
                    // a hat of the outfit: the scalp hair is pressed under it, as in the viewer
                    let hats: Vec<String> = outfit_of.map(|of| of.parts.iter().filter(|p| p.slot == "hat").map(|p| p.drawable.to_ascii_lowercase()).collect()).unwrap_or_default();
                    let hat = model.as_deref().and_then(|b| sixng_core::hairexport::hat_shell(b, &hats));
                    // the body's colliders (human body/garment bounds or animal root fragment bounds)
                    let colliders = model.as_deref().filter(|_| o.settle).and_then(|b| sixng_core::hairexport::character_colliders(&a, &ix.entries, b, &hats));
                    // Base-head -> sculpted-head deformer cache keyed by the groom's authored rig
                    // class (supports cross-class combinations like fr1 lashes on fb1/fo1 heads).
                    let head_entry: Option<(&sixng_core::scan::Entry, String)> = if animal {
                        None
                    } else {
                        sel.iter()
                            .copied()
                            .find(|e| e.name.as_deref().is_some_and(sixng_core::headskin::is_head))
                            .and_then(|e| Some((e, e.name.clone()?)))
                    };
                    let mut head_conforms: std::collections::HashMap<String, Option<sixng_core::hairexport::HeadConform>> =
                        std::collections::HashMap::new();
                    let mut mat_maps: std::collections::HashMap<u64, Option<sixng_core::groom::MatMap>> =
                        std::collections::HashMap::new();
                    for (slot, placeholder, grooms, confidence) in &pieces {
                        let wardrobe_mm = if animal {
                            None
                        } else {
                            outfit_of.and_then(|of| sixng_core::hairexport::slot_mat_map(of, slot, raw_tables.as_ref()))
                        };
                        for off in grooms {
                            let mut g = sixng_core::groom::load(&a, &ix.entries, *off)?;
                            let conformed = head_entry
                                .as_ref()
                                .and_then(|(he, hn)| {
                                    let gcls = sixng_core::hairexport::shared_groom_rig_class(placeholder, hn, &prefix)?;
                                    let hc = head_conforms.entry(gcls.clone()).or_insert_with(|| {
                                        sixng_core::hairexport::HeadConform::from_archive_for_class(&a, &ix.entries, he, &gcls)
                                    });
                                    hc.as_ref()
                                })
                                .is_some_and(|hc| hc.conform_groom(&mut g));
                            let mut bones = cat.iter().find(|c| c.off == *off).map(|c| c.bones.clone()).unwrap_or_default();
                            let is_strand_part = !animal
                                && outfit_of.is_some_and(|of| {
                                    of.parts.iter().any(|p| p.strands && p.slot == *slot)
                                });
                            let is_head_hair = matches!(slot.to_ascii_lowercase().as_str(), "hair" | "brows" | "lashes" | "beard")
                                || (bones.len() == 1 && bones[0].to_ascii_lowercase().ends_with("_head"));
                            if matches!(rig_mode, sixng_core::outfit::RigMode::Simple | sixng_core::outfit::RigMode::BakedHelpers) && is_head_hair {
                                // Simple / BakedHelpers strip BM_Head (baking head-scale delta) and keep SKEL_Head;
                                // attach head/facial hair to SKEL_Head so Blender and glTF viewers track head posing.
                                bones = vec!["SKEL_Head".to_string()];
                            }
                            let name = format!("{}_{off:x}", slot.replace(' ', "_"));
                            let mut ex = json!({"slot": slot, "placeholder": placeholder, "groom": format!("{off:x}"), "bones": bones});
                            if conformed {
                                ex["head_conformed"] = json!(true);
                            }
                            let uv_set = sixng_core::hairexport::tag_uv_set(&g, head.as_ref(), &mut ex);
                            let (colour, pset, params, garment_surface_tint) = if animal {
                                let (c, ps, pr) = sixng_core::hairexport::animal_fur_sets(asset_sets, placeholder, tables.as_ref());
                                (c, ps, pr, false)
                            } else if is_strand_part {
                                let colour = outfit_of.and_then(|of| {
                                    sixng_core::hairexport::slot_colour_with_assets(of, slot, asset_sets, tables.as_ref(), presets.as_ref())
                                });
                                let guid = outfit_of.and_then(|of| of.parts.iter().find(|p| p.strands && p.slot == *slot)).and_then(|p| p.guid.as_deref());
                                let pset = sixng_core::hairexport::slot_param_set(asset_sets, guid, slot);
                                let params = pset.and_then(|n| tables.as_ref()?.param_set(n));
                                (colour, pset, params, false)
                            } else {
                                let guid = outfit_of
                                    .and_then(|of| {
                                        of.parts
                                            .iter()
                                            .find(|p| p.drawable.eq_ignore_ascii_case(placeholder) || p.slot == *slot)
                                    })
                                    .and_then(|p| p.guid.as_deref());
                                sixng_core::hairexport::garment_fur_sets(asset_sets, guid, placeholder, tables.as_ref())
                            };
                            let active_skin_tint: Option<&sixng_core::hairexport::SkinTint> = if animal {
                                skin_tint.as_ref()
                            } else if garment_surface_tint {
                                garment_tints
                                    .entry(placeholder.to_ascii_lowercase())
                                    .or_insert_with(|| {
                                        model.as_deref().and_then(|b| {
                                            sixng_core::hairexport::SkinTint::from_glb_in(b, glb_dir, Some(placeholder))
                                                .or_else(|| sixng_core::hairexport::SkinTint::from_glb_in(b, glb_dir, None))
                                        })
                                    })
                                    .as_ref()
                            } else {
                                None
                            };
                            if hat.is_some() && slot == "hair" {
                                ex["under_hat"] = json!(hats);
                            }
                            if let Some((c, set)) = &colour {
                                ex["colour_set"] = json!(format!("{set:08x}"));
                                ex["colour_source"] = json!(match (c, active_skin_tint.is_some()) {
                                    (sixng_core::hairexport::HairColour::Set(_), true) if animal => "strand tables + skin tint",
                                    (sixng_core::hairexport::HairColour::Set(_), true) => "strand tables + garment albedo",
                                    (sixng_core::hairexport::HairColour::Set(_), false) => "strand tables",
                                    (sixng_core::hairexport::HairColour::Presets(_), _) => "item presets",
                                });
                            } else if active_skin_tint.is_some() {
                                ex["colour_source"] = json!(if animal { "animal skin" } else { "garment albedo" });
                            }
                            if animal || active_skin_tint.is_some() {
                                ex["tint_weight"] = json!(g.tint_weight);
                            }
                            if let (Some(n), Some(_)) = (pset, params) {
                                ex["param_set"] = json!(format!("{n:08x}"));
                            }
                            let (mm_hash, mm_src, mm_tex) = if let Some((tex, h)) = wardrobe_mm.as_ref() {
                                if mat_maps.entry(*h).or_insert_with(|| sixng_core::groom::MatMap::load(&ws.game, *h)).is_some() {
                                    (*h, Some("wardrobe"), Some(tex.as_str()))
                                } else if g.mat_map != 0 {
                                    mat_maps.entry(g.mat_map).or_insert_with(|| sixng_core::groom::MatMap::load(&ws.game, g.mat_map));
                                    (g.mat_map, Some("groom"), None)
                                } else {
                                    (0, None, None)
                                }
                            } else if g.mat_map != 0 {
                                mat_maps.entry(g.mat_map).or_insert_with(|| sixng_core::groom::MatMap::load(&ws.game, g.mat_map));
                                (g.mat_map, Some("groom"), None)
                            } else {
                                (0, None, None)
                            };
                            let mat_map = (mm_hash != 0).then(|| mat_maps.get(&mm_hash).and_then(|o| o.as_ref())).flatten();
                            if mat_map.is_some() {
                                ex["mat_map"] = json!(format!("{mm_hash:016x}"));
                                if let Some(src) = mm_src {
                                    ex["mat_map_source"] = json!(src);
                                }
                                if let Some(tex) = mm_tex {
                                    ex["mat_map_texture"] = json!(tex);
                                }
                            }
                            let is_garment_fur = !animal && !is_strand_part;
                            if is_garment_fur {
                                ex["garment_fur"] = json!(true);
                                ex["surface_mesh"] = json!(placeholder);
                            }
                            let mut body_shape_deformed = false;
                            let baked_rig = matches!(rig_mode, sixng_core::outfit::RigMode::Simple | sixng_core::outfit::RigMode::BakedHelpers);
                            if is_garment_fur && baked_rig {
                                // `Simple` / `BakedHelpers` baked body-shape (including `GM_*` garment-surface
                                // bones) into `first_glb` vertices: deform garment fur from the garment's exact
                                // neutral -> shaped triangles BEFORE SkinTint/colliders, falling back to bone
                                // skinning if surface matching is unavailable.
                                let ph_lo = placeholder.to_ascii_lowercase();
                                let ph_stem = ph_lo.trim_end_matches("_full");
                                let sd = garment_deforms
                                    .entry(ph_lo.clone())
                                    .or_insert_with(|| {
                                        let mbytes = model.as_deref()?;
                                        let entry = sel.iter().copied().find(|e| {
                                            e.name.as_deref().is_some_and(|n| {
                                                let nl = n.to_ascii_lowercase();
                                                nl == ph_lo || nl.trim_end_matches("_full") == ph_stem
                                            })
                                        })?;
                                        sixng_core::hairexport::SurfaceDeform::from_drawable_and_glb(&a, entry, mbytes, placeholder)
                                    })
                                    .as_ref();
                                if let Some(sd) = sd {
                                    body_shape_deformed = sd.deform_groom(&mut g);
                                }
                                if !body_shape_deformed && !baked_skin_by_hash_rage.is_empty() {
                                    body_shape_deformed = sixng_core::hairexport::deform_groom_by_skin(&mut g, &baked_skin_by_hash_rage);
                                }
                            }
                            // For `--rig native`, garment mesh vertices remain in unposed rest space while
                            // the armature carries the body-shape pose: keep garment-fur curves in matching
                            // rest space (`rigid_xform = None`, `post_skin_rage = None`) so Blender's
                            // `Deform Curves on Surface` binds every root flush to the rest clothing mesh
                            // and deforms live with the armature with zero double-transform.
                            let rigid_xform = if is_garment_fur {
                                None
                            } else {
                                sixng_core::hairexport::piece_skin_transform(slot, &bones, &joint_skins)
                            };
                            if body_shape_deformed {
                                ex["body_shape_deformed"] = json!(true);
                            }
                            let ribbon_fallback: Vec<String> = if is_head_hair {
                                if ribbon_skel_has_pose {
                                    let mut v = vec!["BM_Head".to_string(), "SKEL_Head".to_string()];
                                    v.extend(bones.iter().cloned());
                                    v
                                } else {
                                    let mut v = vec!["SKEL_Head".to_string()];
                                    v.extend(bones.iter().cloned());
                                    v
                                }
                            } else {
                                bones.clone()
                            };
                            let ribbon_opts = hair_mesh_req.map(|(style, mm)| sixng_core::hairexport::RibbonOptions {
                                half_width_m: (mm > 0.0).then_some(mm * 0.001),
                                style,
                                max_triangles: 0,
                                skeleton: &ribbon_skeleton,
                                fallback_bones: &ribbon_fallback,
                                skeleton_has_pose: ribbon_skel_has_pose,
                            });
                            let (mut p, mut rp, mut sum) = sixng_core::hairexport::piece_with_ribbons(
                                &g,
                                &name,
                                &o,
                                colour.as_ref().map(|c| &c.0),
                                active_skin_tint,
                                params,
                                colliders.as_ref().map(|c| &c.0),
                                hat.as_ref().filter(|_| slot == "hair"),
                                mat_map,
                                None,
                                ribbon_opts.as_ref(),
                                ex,
                            );
                            if let (true, Some(br)) = (is_head_hair, baked_head_rage.as_ref()) {
                                sixng_core::outfit::bake_head_skin_into_strands(&mut p, br);
                                if let Some(ref mut rprim) = rp {
                                    sixng_core::hairexport::transform_ribbon_prim_rage(rprim, br);
                                }
                            }
                            if let Some(xform) = rigid_xform {
                                for sp in &mut p {
                                    sp.transform = Some(xform);
                                }
                                if let Some(ref mut rprim) = rp {
                                    if ribbon_skeleton.is_empty() || !ribbon_skel_has_pose {
                                        sixng_core::hairexport::transform_ribbon_prim_yup(rprim, &xform);
                                    }
                                }
                            }
                            sum["head_uv_set"] = json!(uv_set);
                            sum["colour_set"] = json!(colour.as_ref().map(|c| format!("{:08x}", c.1)));
                            if mat_map.is_some() {
                                sum["mat_map"] = json!(format!("{mm_hash:016x}"));
                            }
                            sum["slot"] = json!(slot);
                            sum["placeholder"] = json!(placeholder);
                            sum["confidence"] = json!(confidence);
                            if conformed {
                                sum["head_conformed"] = json!(true);
                            }
                            rows.push(sum);
                            prims.extend(p);
                            if let Some(rprim) = rp {
                                ribbon_prims.push(rprim);
                            }
                        }
                    }
                    let mut rep = json!({"pieces": rows, "colliders": colliders.as_ref().map(|c| c.1.clone())});
                    if let Some((style, mm)) = hair_mesh_req {
                        let file = glb.with_extension("hair.glb");
                        let total_verts: usize = ribbon_prims.iter().map(|p| p.positions.len()).sum();
                        let total_tris: usize = ribbon_prims.iter().map(|p| p.indices.len() / 3).sum();
                        let bytes = sixng_core::hairexport::ribbons_glb_with_style(
                            &format!("{prefix}_hair"),
                            ribbon_prims,
                            &ribbon_skeleton,
                            style,
                            json!({
                                "character": prefix,
                                "format": style.as_str(),
                                "ribbon_width_mm": mm,
                                "skinned": !ribbon_skeleton.is_empty(),
                                "coordinate_system": "model space (Z-up metres) converted to glTF Y-up (x, z, -y), as the model"
                            }),
                        );
                        let size = bytes.len();
                        sixng_core::atomic::write(&file, bytes)?;
                        rep["file"] = json!(file);
                        rep["bytes"] = json!(size);
                        rep["format"] = json!(style.as_str());
                        rep["mesh_style"] = json!(style.as_str());
                        rep["mesh_sides"] = json!(style.sides());
                        rep["ribbon_width_mm"] = json!(mm);
                        rep["vertices"] = json!(total_verts);
                        rep["triangles"] = json!(total_tris);
                        rep["skinned"] = json!(!ribbon_skeleton.is_empty());
                    } else if *hair {
                        let file = glb.with_extension("hair.glb");
                        let bytes = sixng_core::gltf::strands_glb(&format!("{prefix}_hair"), &prims, json!({"character": prefix, "coordinate_system": "model space (Z-up metres) converted to glTF Y-up (x, z, -y), as the model"}));
                        let size = bytes.len();
                        sixng_core::atomic::write(&file, bytes)?;
                        rep["file"] = json!(file);
                        rep["bytes"] = json!(size);
                        rep["format"] = json!("curves");
                    }
                    if *hair_abc {
                        let space = sixng_core::alembic::AbcSpace::parse(abc_space).map_err(|e| anyhow!(e))?;
                        let origin_off = model
                            .as_deref()
                            .map(|b| sixng_core::hairexport::glb_origin_offset_cm(b, abc_origin, space))
                            .transpose()
                            .map_err(|e| anyhow!(e))?
                            .unwrap_or([0.0; 3]);
                        let user_off = match abc_offset.as_deref() {
                            Some(s) => sixng_core::alembic::parse_offset_cm(s).map_err(|e| anyhow!(e))?,
                            None => sixng_core::alembic::env_offset_cm().map_err(|e| anyhow!(e))?.unwrap_or([0.0; 3]),
                        };
                        let offset_cm = [
                            origin_off[0] + user_off[0],
                            origin_off[1] + user_off[1],
                            origin_off[2] + user_off[2],
                        ];
                        let abc_opts = sixng_core::alembic::AbcOptions { space, offset_cm };
                        let abc_file = glb.with_extension("hair.abc");
                        let abc_bytes = sixng_core::alembic::strands_abc_with(&format!("{prefix}_hair"), &prims, abc_opts);
                        let abc_size = abc_bytes.len();
                        sixng_core::atomic::write(&abc_file, abc_bytes)?;
                        rep["abc_file"] = json!(abc_file);
                        rep["abc_bytes"] = json!(abc_size);
                        rep["abc_space"] = json!(space.as_str());
                        rep["abc_origin"] = json!(abc_origin);
                        rep["abc_offset_cm"] = json!(offset_cm);
                        if !*hair && hair_ribbons.is_none() {
                            rep["file"] = json!(abc_file);
                            rep["bytes"] = json!(abc_size);
                        }
                    }
                    hair_report = rep;
                }
            }
            let raw_report = match raw_guard {
                Some(g) => g.finish()?,
                None => None,
            };
            if results.len() == 1 {
                let mut r = results.pop().unwrap();
                if !hair_report.is_null() {
                    r["hair"] = hair_report;
                }
                if let Some(rr) = raw_report {
                    r["raw_textures"] = rr;
                }
                r["seconds"] = t.elapsed().as_secs_f64().into();
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let mut resp = json!({"ok": true, "results": results, "seconds": t.elapsed().as_secs_f64()});
                if !hair_report.is_null() {
                    resp["hair"] = hair_report;
                }
                if let Some(rr) = raw_report {
                    resp["raw_textures"] = rr;
                }
                out.print(&resp);
            }
        }
        Cmd::PedLook { model, archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            // a regex (starts with ^): one summary line per matching character
            if model.starts_with('^') {
                let re = regex::RegexBuilder::new(model).case_insensitive(true).build()?;
                let mut rows = Vec::new();
                // the characters with parts of their own, then the outfit list's other models
                let mut names: Vec<String> = sixng_core::outfit::characters(&ix).into_iter().filter(|c| c.kind == "character").map(|c| c.name).collect();
                let own: std::collections::HashSet<String> = names.iter().cloned().collect();
                names.extend(sixng_core::pedlook::listed_models(&ws.game).unwrap_or_default().into_iter().map(|m| m.name).filter(|n| !own.contains(n) && !sixng_core::outfit::is_animal(n)));
                for name in names.into_iter().filter(|n| re.is_match(n)) {
                    let own_parts = own.contains(&name);
                    rows.push(match sixng_core::pedlook::look(&ws.game, &a, &ix, &name) {
                        Ok(l) => {
                            let o = &l.outfits[0];
                            let has = |s: &str| o.parts.iter().any(|p| p.slot == s);
                            json!({"model": name, "own_parts": own_parts, "outfits": l.outfits.len(), "fit": l.fit, "default": o.label, "parts": o.parts.len(), "head": has("head"), "eyes": has("eyes"), "body": has("body upper") && has("body lower"),
                                "clothed": has("full") || (has("top") || has("outer")) && has("bottom"), "shoes": has("feet"), "hair": o.parts.iter().filter(|p| p.slot == "hair").map(|p| p.guid.clone().unwrap_or_default()).next(), "unresolved": o.unresolved.len()})
                        }
                        Err(e) => json!({"model": name, "own_parts": own_parts, "error": e}),
                    });
                }
                out.print(&json!({"ok": true, "count": rows.len(), "characters": rows}));
                return Ok(());
            }
            let l = sixng_core::pedlook::look(&ws.game, &a, &ix, model).map_err(|e| anyhow!(e))?;
            out.print(&json!({"ok": true, "look": l}));
        }
        Cmd::PedParts { model, out: dir, archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let write = |set: &sixng_core::pedset::PartSet| -> Result<Option<String>> {
                let Some(d) = dir else { return Ok(None) };
                let p = d.join(&set.model).join("parts.json");
                std::fs::create_dir_all(p.parent().unwrap())?;
                std::fs::write(&p, serde_json::to_vec_pretty(set)?)?;
                Ok(Some(p.display().to_string()))
            };
            if model.starts_with('^') {
                let re = regex::RegexBuilder::new(model).case_insensitive(true).build()?;
                let mut rows = Vec::new();
                let (mut ok, mut complete) = (0, 0);
                // the characters with parts of their own, then the named
                // models of the outfit list (`cs_mandy` has no drawable of
                // its own: all of its parts are shared items)
                let mut names: Vec<String> = sixng_core::outfit::characters(&ix).into_iter().filter(|c| c.kind == "character").map(|c| c.name).collect();
                let own = names.len();
                let mut seen: std::collections::HashSet<String> = names.iter().cloned().collect();
                for m in sixng_core::pedlook::listed_models(&ws.game).unwrap_or_default().into_iter().filter(|m| m.named && !m.uncertain) {
                    if seen.insert(m.name.clone()) {
                        names.push(m.name);
                    }
                }
                for (i, name) in names.iter().enumerate().filter(|(_, n)| re.is_match(n)) {
                    let own_parts = i < own;
                    rows.push(match sixng_core::pedset::of(&ws.game, &a, &ix, name) {
                        Ok(set) => {
                            ok += 1;
                            complete += set.complete as usize;
                            let variants: usize = set.parts.iter().map(|p| p.variants.len()).sum();
                            json!({"model": set.model, "display": set.display, "own_parts": own_parts, "outfits": set.outfits.iter().filter(|o| o.listed).count(), "other_variations": set.outfits.iter().filter(|o| !o.listed).count(), "parts": set.parts.len(), "variants": variants, "complete": set.complete, "unresolved": set.unresolved, "file": write(&set)?})
                        }
                        Err(e) => json!({"model": name, "own_parts": own_parts, "error": e}),
                    });
                }
                out.print(&json!({"ok": true, "count": rows.len(), "with_set": ok, "complete": complete, "characters": rows}));
                return Ok(());
            }
            let set = sixng_core::pedset::of(&ws.game, &a, &ix, model).map_err(|e| anyhow!(e))?;
            let file = write(&set)?;
            out.print(&json!({"ok": true, "file": file, "set": set}));
        }
        Cmd::PedUsers { drawable, texture, groom } => {
            let modes = drawable.is_some() as u8 + texture.is_some() as u8 + groom.is_some() as u8;
            if modes != 1 {
                bail!("pass exactly one of --drawable <name>, --texture <hex64>, or --groom <hex_off>");
            }
            let (kind, query, peds) = if let Some(dr) = drawable {
                let v = sixng_core::pedlook::peds_using_drawable(&ws.game, dr).map_err(|e| anyhow!(e))?;
                ("drawable", dr.clone(), v)
            } else if let Some(tx) = texture {
                let raw = tx.trim().trim_start_matches("0x").trim_start_matches("0X");
                let h = u64::from_str_radix(raw, 16).map_err(|_| anyhow!("invalid 64-bit hex texture hash {tx:?}"))?;
                let v = sixng_core::pedlook::peds_using_texture(&ws.game, h).map_err(|e| anyhow!(e))?;
                ("texture", format!("{h:016x}"), v)
            } else {
                let gr = groom.as_deref().unwrap();
                let raw = gr.trim().rsplit_once('@').map_or(gr.trim(), |(_, off)| off);
                let raw = raw.trim_start_matches("0x").trim_start_matches("0X");
                let off = u64::from_str_radix(raw, 16).map_err(|_| anyhow!("invalid hex groom offset {gr:?}"))?;
                let v = sixng_core::pedlook::peds_using_groom(&ws.game, off).map_err(|e| anyhow!(e))?;
                ("groom", format!("{off:x}"), v)
            };
            let named_count = peds.iter().filter(|p| p.named).count();
            let unnamed_count = peds.len() - named_count;
            out.print(&json!({
                "ok": true,
                "kind": kind,
                "query": query,
                "count": peds.len(),
                "named_count": named_count,
                "unnamed_count": unnamed_count,
                "peds": peds,
            }));
        }
        Cmd::Shops { build, kind, shop_type, store, slot, fit, search, drawable, limit, out: out_file } => {
            use sixng_core::shops::{CatalogKind, ShopCatalog, ShopQuery};
            let cat = if *build {
                ShopCatalog::build(&ws.game, &ws.work)?
            } else {
                ShopCatalog::load_or_build(&ws.game, &ws.work)?
            };
            let payload = if let Some(dr) = drawable.as_deref() {
                let matched = cat.items_for_drawable(dr);
                let sold_in = cat.sold_in_drawable(dr);
                let styled_count = matched
                    .iter()
                    .filter(|it| it.styling.as_ref().is_some_and(|s| s.has_visual_override()))
                    .count();
                let mut total_variants: Option<usize> = None;
                if let Ok(a) = ws.resolve("packs") {
                    if let Ok(ix) = ws.load_index(&a) {
                        if let Ok(vset) = sixng_core::pedlook::drawable_variants(&ws.game, &a, &ix, dr) {
                            total_variants = Some(vset.variants.len());
                        }
                    }
                }
                let shown: Vec<_> = if *limit == 0 {
                    matched.iter().copied().collect()
                } else {
                    matched.iter().take(*limit).copied().collect()
                };
                json!({
                    "ok": true,
                    "cache": ShopCatalog::path(&ws.work),
                    "has_stores": cat.has_stores,
                    "stores_note": cat.stores_note,
                    "drawable": dr,
                    "catalog_items": matched.len(),
                    "styled_catalog_items": styled_count,
                    "drawable_variants": total_variants,
                    "sold_in_count": sold_in.len(),
                    "sold_in": sold_in,
                    "items": shown,
                })
            } else {
                let parsed_kind = match kind.as_deref() {
                    Some(k) => Some(
                        CatalogKind::parse(k)
                            .ok_or_else(|| anyhow!("unknown --kind {k:?}; expected clothing, barbershop/hair, or tattoo"))?,
                    ),
                    None => None,
                };
                let matched = cat.filter(&ShopQuery {
                    kind: parsed_kind,
                    shop_type: shop_type.as_deref(),
                    store: store.as_deref(),
                    slot: slot.as_deref(),
                    fit: fit.as_deref(),
                    search: search.as_deref(),
                });
                let clothing_n = cat.items.iter().filter(|i| i.kind == CatalogKind::Clothing).count();
                let barber_n = cat.items.iter().filter(|i| i.kind == CatalogKind::Barbershop).count();
                let tattoo_n = cat.items.iter().filter(|i| i.kind == CatalogKind::Tattoo).count();
                let shown: Vec<_> = if *limit == 0 {
                    matched.iter().copied().collect()
                } else {
                    matched.iter().take(*limit).copied().collect()
                };
                json!({
                    "ok": true,
                    "cache": ShopCatalog::path(&ws.work),
                    "has_stores": cat.has_stores,
                    "stores_note": cat.stores_note,
                    "counts": {
                        "total": cat.items.len(),
                        "clothing": clothing_n,
                        "barbershop": barber_n,
                        "tattoo": tattoo_n,
                        "shop_types": cat.shop_types.len(),
                        "stores": cat.stores.len(),
                    },
                    "matched": matched.len(),
                    "returned": shown.len(),
                    "shop_types": cat.shop_types,
                    "stores_count": cat.stores.len(),
                    "items": shown,
                })
            };
            if let Some(p) = out_file {
                if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir)?;
                }
                let bytes = if out.pretty {
                    serde_json::to_vec_pretty(&payload)?
                } else {
                    serde_json::to_vec(&payload)?
                };
                sixng_core::atomic::write(p, bytes)?;
                out.print(&json!({"ok": true, "file": p, "has_stores": cat.has_stores}));
            } else {
                out.print(&payload);
            }
        }
        Cmd::Characters { name, kind, archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            let all = sixng_core::outfit::characters(&ix);
            let listed: std::collections::HashSet<String> = all.iter().map(|c| c.name.clone()).collect();
            let v: Vec<_> = all.into_iter().filter(|c| re.as_ref().is_none_or(|r| r.is_match(&c.name)) && kind.as_deref().is_none_or(|k| k == c.kind)).collect();
            // every model of the game's outfit list, named where a name is known
            let (models, models_note) = match sixng_core::pedlook::listed_models(&ws.game) {
                Ok(m) => (
                    m.into_iter()
                        .filter(|m| re.as_ref().is_none_or(|r| r.is_match(&m.name)) && kind.as_deref().is_none_or(|k| k == "model"))
                        .map(|m| json!({"name": m.name, "hash": m.hash, "named": m.named, "display": m.display, "uncertain": m.uncertain, "outfits": m.outfits, "listed_as_character": listed.contains(&m.name)}))
                        .collect::<Vec<_>>(),
                    None,
                ),
                Err(e) => (Vec::new(), Some(e)),
            };
            out.print(&json!({"ok": true, "archive": a.id, "count": v.len(), "characters": v, "models_count": models.len(), "models_named": models.iter().filter(|m| m["named"] == true).count(), "models": models, "models_note": models_note}));
        }
        Cmd::Clips { dict, name, limit } => {
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            match dict {
                None => {
                    let all = sixng_core::anim::dictionaries(&game, &ws.work)?;
                    let hits: Vec<_> = all.iter().filter(|d| re.as_ref().is_none_or(|r| r.is_match(&d.name))).collect();
                    out.print(&json!({"ok": true, "dictionaries": all.len(), "count": hits.len(), "matches": hits.iter().take(*limit).map(|d| json!({"name": d.name, "id": d.id})).collect::<Vec<_>>()}));
                }
                Some(q) => {
                    // scene clip dictionaries by name, from the cutscene catalog
                    let (de, d) = if q.starts_with("cin@") || q.starts_with("cine@") {
                        let c = sixng_core::cutscene::catalog(&ws, sixng_core::cutscene::STORY_ARCHIVE, false, pr.clone())?;
                        let sd = c.dicts.iter().find(|d| d.name.eq_ignore_ascii_case(q)).ok_or_else(|| anyhow!("no cutscene dictionary {q:?} (`sixng cutscenes --name <regex>` lists them)"))?;
                        (sixng_core::anim::DictEntry { name: sd.name.clone(), id: sd.id.clone() }, sixng_core::cutscene::load_dictionary(&ws, &c, sd)?)
                    } else {
                        sixng_core::anim::load_dictionary(&game, &ws.work, q)?
                    };
                    let clips: Vec<_> = d
                        .clips
                        .iter()
                        .filter(|c| re.as_ref().is_none_or(|r| r.is_match(&c.name)))
                        .take(*limit)
                        .map(|c| {
                            let tr = sixng_core::anim::all_tracks(&d, c);
                            json!({"name": c.short_name(), "hash": format!("{:08x}", c.hash), "type": c.kind, "duration": c.duration, "bindings": c.bindings.len(), "sections": c.sections, "missing_windows": c.pending.len(),
                                "tracks": tr.len(), "bones": tr.iter().filter(|t| t.0 != 0).map(|t| t.0).collect::<std::collections::BTreeSet<_>>().len(),
                                // facial clips: the face controls they animate, by name (hex when unknown)
                                "facial_controls": tr.iter().filter(|t| t.1 == sixng_core::facecontrols::FACIAL_TRANSLATION).map(|t| sixng_core::facecontrols::label(t.0)).collect::<Vec<_>>()})
                        })
                        .collect();
                    out.print(&json!({"ok": true, "dictionary": de.name, "id": de.id, "clip_count": d.clips.len(), "animations": d.animations.len(), "clips": clips}));
                }
            }
        }
        Cmd::StoryNames { tags } => {
            use sixng_core::cutscene;
            let c = cutscene::catalog(&ws, cutscene::STORY_ARCHIVE, false, pr.clone())?;
            let ids = cutscene::mission_ids(c.dicts.iter().filter_map(|d| cutscene::parse_dict_name(&d.name)).map(|(s, _)| s));
            let t = sixng_core::storyflow::tags(&ws)?;
            let n = sixng_core::storyflow::match_names(&t, &ids);
            let ord = sixng_core::storyflow::order(&ws, &ids)?;
            let story_order: Vec<_> = ord
                .sequence
                .iter()
                .filter_map(|id| {
                    let m = ord.mission(id)?;
                    Some(json!({
                        "rank": m.rank,
                        "main_rank": m.main_rank,
                        "chapter": m.chapter,
                        "chapter_label": sixng_core::storyflow::chapter_label(m.chapter),
                        "mission": m.mission,
                        "is_main": m.is_main,
                        "label": n.label(id),
                        "step": m.step,
                        "depth": m.depth,
                        "sub_depth": m.sub_depth,
                    }))
                })
                .collect();
            let mut v = json!({
                "ok": true,
                "missions_in_scenes": ids.len(),
                "named_missions": n.missions.len(),
                "named_arcs": n.arcs.len(),
                "ordered_missions": ord.sequence.len(),
                "main_missions": ord.main_count,
                "side_missions": ord.side_count,
                "arcs": n.arcs,
                "missions": n.missions,
                "story_order": story_order,
            });
            if *tags {
                v["tags"] = json!(t);
            }
            out.print(&v);
        }
        Cmd::Cutscenes { scene, name, cast, archive, rescan, summary, limit, masters: list_masters } => {
            use sixng_core::cutscene;
            let t = Instant::now();
            let c = cutscene::catalog(&ws, archive, *rescan, pr.clone())?;
            let models = cutscene::Models::of_workspace(&ws);
            let mut all = cutscene::scenes(&c, &models);
            // audio banks from the archive's audio index, when it has one
            let aix = sixng_core::audio::index_path(&ws.work, &c.archive).is_file().then(|| sixng_core::audio::load_index(&ws.work, &c.archive)).transpose()?;
            if let Some(ix) = &aix {
                cutscene::attach_audio(&mut all, &c, &cutscene::AudioBanks::new(ix));
            }
            // subtitle text and speaker names from the dialogue links, when they exist
            let links = sixng_core::dialogue::load(&ws.work)?;
            if let Some(l) = &links {
                cutscene::attach_dialogue(&mut all, l);
            }
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            let cre = cast.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            let sel: Vec<&cutscene::Scene> = match scene {
                Some(q) => vec![cutscene::find_scene(&all, q)?],
                None => all
                    .iter()
                    .filter(|s| re.as_ref().is_none_or(|r| r.is_match(&s.name)))
                    .filter(|s| cre.as_ref().is_none_or(|r| s.cast.iter().any(|o| r.is_match(&o.handle) || o.model.as_deref().is_some_and(|m| r.is_match(m)))))
                    .collect(),
            };
            let objs = || sel.iter().flat_map(|s| s.cast.iter().chain(&s.props).chain(&s.other));
            let subs = || sel.iter().flat_map(|s| &s.subtitles);
            let count = |k: &str| objs().filter(|o| o.kind == k).count();
            let clips: usize = sel.iter().map(|s| s.cast.iter().chain(&s.props).chain(&s.other).map(|o| o.clips.len() + o.face_clips.len()).sum::<usize>()).sum();
            let totals = json!({
                "scenes": sel.len(),
                "variants": sel.iter().filter(|s| s.variant_of.is_some()).count(),
                "with_scene_file": sel.iter().filter(|s| !s.scene_files.is_empty()).count(),
                "section_dictionaries": sel.iter().map(|s| s.sections).sum::<usize>(),
                "section_dictionaries_adopted": c.dicts.iter().filter(|d| sel.iter().any(|s| s.dictionary_id == d.id)).map(|d| d.adopted_sections).sum::<usize>(),
                "clips": clips + sel.iter().map(|s| s.cameras.len()).sum::<usize>(),
                "cast": {"characters": count("character"), "peds_with_model": objs().filter(|o| o.kind == "ped" && o.model.is_some()).count(),
                    "peds_model_unresolved": objs().filter(|o| o.kind == "ped" && o.model.is_none() && o.model_id.is_some()).count(),
                    "peds_without_record": objs().filter(|o| o.kind == "ped" && o.model_id.is_none()).count(),
                    "model_from_other_scenes": objs().filter(|o| o.model_source == Some("other scenes")).count()},
                "props": count("prop"),
                "cameras": sel.iter().map(|s| s.cameras.len()).sum::<usize>(),
                "unknown": count("unknown"),
                "streamed_objects": objs().filter(|o| o.streamed).count(),
                "streamed_windows": sel.iter().map(|s| s.windows_streamed).sum::<usize>(),
                "streamed_windows_missing": sel.iter().map(|s| s.windows_missing).sum::<usize>(),
                "scenes_with_missing_windows": sel.iter().filter(|s| s.windows_missing > 0).count(),
                "set_models": sel.iter().map(|s| s.set_models.len()).sum::<usize>(),
                "set_models_unresolved": sel.iter().map(|s| s.set_models_unresolved.len()).sum::<usize>(),
                "audio_index": aix.is_some(),
                "with_audio_bank": sel.iter().filter(|s| s.audio.is_some()).count(),
                "audio_bank_by": {"scene_name": sel.iter().filter(|s| s.audio.as_ref().is_some_and(|a| a.source == "scene name")).count(), "audio_name": sel.iter().filter(|s| s.audio.as_ref().is_some_and(|a| a.source == "audio name")).count(), "master_timeline": sel.iter().filter(|s| s.audio.as_ref().is_some_and(|a| a.source == "master timeline")).count()},
                "placed_in_master": sel.iter().filter(|s| !s.placements.is_empty()).count(),
                "placements": sel.iter().map(|s| s.placements.len()).sum::<usize>(),
                "subtitles": {
                    "lines": subs().count(),
                    "scenes": sel.iter().filter(|s| !s.subtitles.is_empty()).count(),
                    "dialogue_links": links.is_some(),
                    "with_text": subs().filter(|x| x.text.is_some()).count(),
                    "speaker_named": subs().filter(|x| u32::from_str_radix(&x.speaker, 16).is_err() || x.speaker.len() != 8).count(),
                    "speaker_agrees": subs().filter(|x| x.speaker_agrees == Some(true)).count(),
                    "speaker_differs": subs().filter(|x| x.speaker_agrees == Some(false)).count(),
                    "on_bank_clock": subs().filter(|x| !x.bank_times.is_empty()).count(),
                    "bank_times": subs().map(|x| x.bank_times.len()).sum::<usize>(),
                },
            });
            // master timelines of the archive: slots, those on a catalogued scene, and masters with an audio bank
            let hashes: std::collections::HashSet<u32> = all.iter().map(|s| sixng_core::meta7a::joaat(&s.name)).collect();
            let masters: Vec<&cutscene::SceneFile> = c.files.iter().filter(|f| !f.timeline.is_empty()).collect();
            let banks = aix.as_ref().map(cutscene::AudioBanks::new);
            let masters_json = json!({
                "masters": masters.len(),
                "slots": masters.iter().map(|f| f.timeline.len()).sum::<usize>(),
                "slots_on_catalogued_scenes": masters.iter().flat_map(|f| &f.timeline).filter(|sl| hashes.contains(&sl.scene)).count(),
                "with_audio_name": masters.iter().filter(|f| !f.audio.is_empty()).count(),
                "with_audio_bank": banks.as_ref().map(|b| masters.iter().filter(|f| f.audio.iter().any(|n| b.find_audio_name(n).is_some())).count()),
                "state_machines": cutscene::fsm_totals(&c),
            });
            let mut o = json!({"ok": true, "archive": c.archive, "dictionaries": c.dicts.len(), "scene_files": c.files.len(), "totals": totals, "master_timelines": masters_json, "seconds": t.elapsed().as_secs_f64()});
            if *list_masters {
                let ms = cutscene::masters(&c, &all, banks.as_ref());
                let take = if *limit == 0 { ms.len() } else { *limit };
                o["masters"] = json!(ms.iter().take(take).collect::<Vec<_>>());
            } else if !*summary {
                let take = if *limit == 0 { sel.len() } else { *limit };
                o["scenes"] = json!(sel.iter().take(take).collect::<Vec<_>>());
            }
            out.print(&o);
        }
        Cmd::CutsceneEvents { archive, out: po, scene } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let re = scene.as_deref().map(|pat| regex::RegexBuilder::new(pat).case_insensitive(true).build()).transpose()?;
            let (scenes_out, totals, event_types) = sixng_core::cutscene_events::extract_archive_events(&ws.work, &a, re.as_ref())?;
            let dir = po.join("cutscene_events");
            std::fs::create_dir_all(&dir)?;
            let file = dir.join("events.json");
            sixng_core::atomic::write(
                &file,
                serde_json::to_vec_pretty(&json!({
                    "archive": a.id,
                    "totals": totals,
                    "event_types": event_types,
                    "scenes": scenes_out,
                }))?,
            )?;
            let mut top: Vec<(&String, &usize)> = event_types.iter().collect();
            top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let top_types: Vec<_> = top.into_iter().take(15).map(|(k, &v)| json!({"type": k, "count": v})).collect();
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "totals": totals,
                "top_event_types": top_types,
                "file": file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::SceneDialogue { input, text_table, out: path } => {
            let default = ws.work.join("scene_dialogue.json");
            out.print(&scene_dialogue::generate(&ws, input, text_table, path.as_deref().unwrap_or(&default))?);
        }
        Cmd::DialogueLinks { addresses, conversations, text_table, out: path } => {
            let default = sixng_core::dialogue::links_path(&ws.work);
            out.print(&dialogue_links::generate(&ws, addresses.as_deref(), conversations, text_table, path.as_deref().unwrap_or(&default))?);
        }
        Cmd::Ttpf { store, hash, first, mip, tex, all_slices, float, all, out: tout } => {
            let tex_lc = tex.trim().to_ascii_lowercase();
            let want_png = tex_lc == "png" || tex_lc == "both";
            let want_dds = tex_lc == "dds" || tex_lc == "both";
            if !want_png && !want_dds {
                bail!("--tex wants png, dds, or both (got {tex:?})");
            }
            let a = ws.resolve(store)?;
            let st = sixng_core::ttpf::Ttpf::open(&a.path)?;
            let mut sel: Vec<&sixng_core::ttpf::TtpfTex> = Vec::new();
            for h in hash {
                let x = u64::from_str_radix(h.trim_start_matches("0x"), 16)?;
                sel.push(st.get(x).ok_or_else(|| anyhow!("hash {h} not in store"))?);
            }
            if let Some(n) = first {
                sel.extend(st.textures.iter().take(*n));
            }
            if *all {
                sel = st.textures.iter().collect();
            }
            if sel.is_empty() {
                out.print(&json!({"store": a.id, "virt_size": st.virt_size, "textures": st.textures}));
            } else {
                let dir = tout.clone().unwrap_or_else(|| PathBuf::from("work/ttpf"));
                std::fs::create_dir_all(&dir)?;
                use rayon::prelude::*;
                let one = |t: &sixng_core::ttpf::TtpfTex| -> Vec<serde_json::Value> {
                    let mut res = Vec::new();
                    let (data, skipped) = match st.data_ex(t) {
                        Ok(x) => x,
                        Err(e) => return vec![json!({"hash": format!("{:016x}", t.hash), "slices": t.slices(), "error": e.to_string()})],
                    };
                    // Data entirely in BCPack chunks that do not decode: output
                    // would be blank, so --all writes nothing for it.
                    if *all && skipped >= t.size as u64 {
                        return vec![json!({"hash": format!("{:016x}", t.hash), "w": t.width, "h": t.height, "format": sixng_core::texture::dxgi_name(t.dxgi_format), "error": "all data in BCPack chunks (not decodable yet)", "bcpack_only": true})];
                    }
                    if *float && sixng_core::texture::Fmt::from_dxgi(t.dxgi_format).is_float() {
                        let p = dir.join(format!("{:016x}_m{mip}.f32", t.hash));
                        let r = (0..t.slices()).try_fold((Vec::new(), 0, 0, 0), |mut acc, sl| {
                            let (v, ch, w, h) = sixng_core::ttpf::decode_float_slice(t, &data, *mip, sl)?;
                            acc.0.extend(v.iter().flat_map(|x| x.to_le_bytes()));
                            anyhow::Ok((acc.0, ch, w, h))
                        });
                        match r.and_then(|(bytes, ch, w, h)| sixng_core::atomic::write(&p, bytes).map(|_| (ch, w, h)).map_err(Into::into)) {
                            Ok((ch, w, h)) => res.push(json!({"hash": format!("{:016x}", t.hash), "f32": p, "w": w, "h": h, "slices": t.slices(), "channels": ch, "format": sixng_core::texture::dxgi_name(t.dxgi_format), "layout": "little-endian f32; slices in order, rows top to bottom, channels interleaved", "undecoded_bytes": skipped, "partial": skipped > 0})),
                            Err(e) => res.push(json!({"hash": format!("{:016x}", t.hash), "slices": t.slices(), "error": format!("float export: {e}")})),
                        }
                    }
                    if want_dds {
                        let p = if *mip > 0 {
                            dir.join(format!("{:016x}_m{mip}.dds", t.hash))
                        } else {
                            dir.join(format!("{:016x}.dds", t.hash))
                        };
                        match sixng_core::ttpf::write_dds_data(&p, t, &data, *mip as usize) {
                            Ok(()) => res.push(json!({
                                "hash": format!("{:016x}", t.hash),
                                "slices": t.slices(),
                                "dds": p,
                                "w": (t.width >> *mip).max(1),
                                "h": (t.height >> *mip).max(1),
                                "mips": t.mips().saturating_sub(*mip).max(1),
                                "format": sixng_core::texture::dxgi_name(t.dxgi_format),
                                "undecoded_bytes": skipped,
                                "partial": skipped > 0
                            })),
                            Err(e) => res.push(json!({"hash": format!("{:016x}", t.hash), "slices": t.slices(), "error": format!("dds export: {e}")})),
                        }
                    }
                    if want_png {
                        let n = if *all_slices { t.slices() } else { 1 };
                        for sl in 0..n {
                            let p = if *all_slices && t.slices() > 1 { dir.join(format!("{:016x}_m{mip}_s{sl}.png", t.hash)) } else { dir.join(format!("{:016x}_m{mip}.png", t.hash)) };
                            let r = sixng_core::ttpf::decode_rgba_slice(t, &data, *mip, sl).and_then(|(rgba, w, h)| sixng_core::texture::save_png(&p, &rgba, w, h).map(|_| (w, h)));
                            match r {
                                Ok((w, h)) => res.push(json!({"hash": format!("{:016x}", t.hash), "slice": sl, "slices": t.slices(), "png": p, "w": w, "h": h, "format": sixng_core::texture::dxgi_name(t.dxgi_format), "undecoded_bytes": skipped, "partial": skipped > 0})),
                                Err(e) => {
                                    res.push(json!({"hash": format!("{:016x}", t.hash), "slices": t.slices(), "error": e.to_string()}));
                                    break;
                                }
                            }
                        }
                    }
                    res
                };
                let res: Vec<serde_json::Value> = if *all { sel.par_iter().flat_map(|t| one(t)).collect() } else { sel.iter().flat_map(|t| one(t)).collect() };
                if *all {
                    let ok = res.iter().filter(|r| r.get("png").is_some() || r.get("dds").is_some()).count();
                    let partial = res.iter().filter(|r| r["partial"] == true).count();
                    let bcpack = res.iter().filter(|r| r["bcpack_only"] == true).count();
                    let failed = res.len().saturating_sub(ok + bcpack);
                    let idx = dir.join("index.json");
                    let note = "PNG (<hash>_m<mip>.png) and/or lossless DX10 DDS (<hash>.dds). partial = some of the data is in BCPack chunks that did not decode, so part of the image is blank or noise; bcpack_only = nothing decodable yet, nothing written. Names are not recovered (64-bit hashes).";
                    sixng_core::atomic::write(&idx, serde_json::to_vec_pretty(&json!({"note": note, "store": a.id, "textures": st.textures.len(), "written": ok, "complete": ok - partial, "partial": partial, "bcpack_only": bcpack, "failed": failed, "results": res}))?)?;
                    out.print(&json!({"ok": true, "store": a.id, "textures": st.textures.len(), "written": ok, "complete": ok - partial, "partial": partial, "bcpack_only": bcpack, "failed": failed, "index": idx}));
                } else {
                    out.print(&json!(res));
                }
            }
        }
        Cmd::Placements { archive, filter, out: po, batches, batches_only } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let t = Instant::now();
            let bs = if *batches || *batches_only { Some(export::export_batches(&ws, &a, &sel, po, pr.clone())?) } else { None };
            if *batches_only {
                out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "batches": bs, "seconds": t.elapsed().as_secs_f32()}));
                return Ok(());
            }
            let v = export::export_placements(&ws, &a, &sel, po, pr)?;
            let ents: usize = v.iter().map(|x| x.entities).sum();
            let res: usize = v.iter().map(|x| x.resolved).sum();
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "map_files": v.len(), "entities": ents, "resolved": res, "batches": bs,
                "seconds": t.elapsed().as_secs_f64(), "index": po.join("placements").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
        }
        Cmd::Collision { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::RageObj];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.name.is_none()).collect();
            let t = Instant::now();
            let (n, census) = export::export_collision(&a, &sel, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "bounds": n, "surface_ids": census.len(),
                "seconds": t.elapsed().as_secs_f64(), "index": po.join("collision").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
        }
        Cmd::Navmesh { archive, filter, roads_only, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::RageObj];
            }
            let sel: Vec<_> = f.select(&ix)?;
            let t = Instant::now();
            let (n, roads) = export::export_navmesh(&a, &sel, po, *roads_only, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "tiles": n, "tiles_with_roads": roads,
                "seconds": t.elapsed().as_secs_f64(), "index": po.join("navmesh").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
        }
        Cmd::CoverPoints { archive, bbox, flag, points, out: po } => {
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let o = sixng_core::coverpoints::Options {
                archive: archive.clone(),
                bbox: bbox_arr,
                flag: flag.clone(),
                write_points: *points,
            };
            let r = sixng_core::coverpoints::export(&ws, po.as_deref(), &o)?;
            out.print(&json!({"ok": true, "result": r}));
        }
        Cmd::Grooms { archive, roots, ribbons, full, density, abc, abc_space, abc_offset, animal, only, list, head, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            if *list {
                let mut cat = sixng_core::groom::catalog(&a, &ix.entries)?;
                if let Ok(t) = sixng_core::hairlink::get(&ws.work, &a, &ix.entries) {
                    t.relabel(&mut cat);
                }
                let dir = po.join("grooms").join(a.id.trim_end_matches(".rpf"));
                std::fs::create_dir_all(&dir)?;
                sixng_core::atomic::write(dir.join("catalog.json"), serde_json::to_vec_pretty(&cat)?)?;
                let mut by: std::collections::BTreeMap<&str, usize> = Default::default();
                for g in cat.iter().filter(|g| g.lod == 0) {
                    *by.entry(g.category.as_str()).or_default() += 1;
                }
                out.print(&json!({"ok": true, "grooms": cat.len(), "chains": cat.iter().filter(|g| g.lod == 0).count(), "chains_by_region": by, "file": dir.join("catalog.json"), "seconds": t.elapsed().as_secs_f64()}));
            } else {
                let mut only: Vec<u64> = only.iter().filter_map(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok()).collect();
                let mut fur = serde_json::Value::Null;
                if let Some(root) = animal {
                    let root = root.to_ascii_lowercase();
                    // the animal's parts (not its fur placeholders), one entry per name
                    let mut seen = std::collections::HashSet::new();
                    let skin: Vec<(String, Vec<[f32; 3]>)> = ix
                        .entries
                        .iter()
                        .filter(|e| e.rtype.as_deref() == Some("dr"))
                        .filter_map(|e| {
                            let n = e.name.as_ref()?.to_ascii_lowercase();
                            (n.starts_with(&format!("{root}_")) && !n.contains("_fur_") && seen.insert(n.clone())).then_some((n, e))
                        })
                        .filter_map(|(n, e)| Some((n, sixng_core::pedlook::mesh_points(&a, e)?)))
                        .collect();
                    if skin.is_empty() {
                        bail!("no parts named {root}_<part>_NN in {} (`sixng characters --kind animal` lists the roots)", a.id);
                    }
                    let link = sixng_core::furlink::for_animal(&ws.work, &a, &ix.entries, &root, &skin)?;
                    let picked: Vec<&sixng_core::furlink::Variant> = ["body", "head"].iter().filter_map(|s| link.default_variant(s)).collect();
                    if picked.is_empty() {
                        bail!("no fur grooms were placed for {root}: {}", link.note);
                    }
                    only = picked.iter().flat_map(|v| v.grooms.iter().copied()).collect();
                    fur = json!({"animal": root, "variants": picked.iter().map(|v| json!({"name": v.name, "slot": v.slot, "grooms": v.grooms.iter().map(|g| format!("{g:x}")).collect::<Vec<_>>(), "count_known": v.known, "count_exact": v.exact})).collect::<Vec<_>>(),
                        "other_variants": link.variants.iter().filter(|v| !picked.iter().any(|p| p.name == v.name)).map(|v| v.name.clone()).collect::<Vec<_>>(),
                        "agreement": link.agreement, "note": link.note,
                        "link": if link.read { "read from the game: placeholder name id, piece table, file ids of the table of contents" } else { "inferred from archive order, piece counts and distance to the skin (the table of contents could not be read)" }});
                    let dir = po.join("grooms").join(a.id.trim_end_matches(".rpf"));
                    std::fs::create_dir_all(&dir)?;
                    sixng_core::atomic::write(dir.join(format!("{root}.fur.json")), serde_json::to_vec_pretty(&fur)?)?;
                }
                let head = match head {
                    Some(p) => Some(sixng_core::hairexport::head_from_glb(&std::fs::read(p)?).ok_or_else(|| anyhow!("--head: no mesh in {}", p.display()))?),
                    None => None,
                };
                let abc_opts = if *abc {
                    let space = sixng_core::alembic::AbcSpace::parse(abc_space).map_err(|e| anyhow!(e))?;
                    let offset_cm = match abc_offset.as_deref() {
                        Some(s) => sixng_core::alembic::parse_offset_cm(s).map_err(|e| anyhow!(e))?,
                        None => sixng_core::alembic::env_offset_cm().map_err(|e| anyhow!(e))?.unwrap_or([0.0; 3]),
                    };
                    Some(sixng_core::alembic::AbcOptions { space, offset_cm })
                } else {
                    None
                };
                let (n, errors) = sixng_core::groom::export_grooms_with_abc_opts(&a, &ix.entries, &only, po, *roots, ribbons.map(|mm| mm / 1000.0), full.then_some(density.clamp(0.0, 1.0)), head.as_ref(), abc_opts, pr)?;
                out.print(&json!({"ok": true, "archive": a.id, "grooms": n, "errors": errors, "fur": fur,
                    "seconds": t.elapsed().as_secs_f64(), "index": po.join("grooms").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
            }
        }
        Cmd::Cloth { archive, only, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            let only: Vec<u64> = only.iter().filter_map(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok()).collect();
            let (n, errors) = sixng_core::cloth::export_cloth(&a, &ix.entries, &only, po, pr)?;
            let dir = po.join("cloth").join(a.id.trim_end_matches(".rpf"));
            let gc = dir.join("garment_cloth.json");
            let mut rep = json!({"ok": true, "archive": a.id, "cloth": n, "errors": errors,
                "seconds": t.elapsed().as_secs_f64(), "index": dir.join("index.jsonl")});
            if gc.exists() {
                rep["garment_cloth"] = json!(gc);
            }
            out.print(&rep);
        }
        Cmd::Text { archive, only, label, find, limit, plain, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            let only: Vec<u64> = only.iter().filter_map(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok()).collect();
            let (tables, errors) = sixng_core::text::read_all(&a, &ix.entries, &only, pr)?;
            if let Some(q) = find {
                let re = regex::RegexBuilder::new(q).case_insensitive(true).build()?;
                // one copy of a string per language table: group by label and text
                let mut hits: std::collections::BTreeMap<(u32, String), (usize, String)> = Default::default();
                for tb in &tables {
                    for (h, s) in &tb.strings {
                        let p = sixng_core::text::plain(s);
                        if re.is_match(&p) {
                            let e = hits.entry((*h, if *plain { p } else { s.clone() })).or_insert((0, tb.id.clone()));
                            e.0 += 1;
                        }
                    }
                }
                let total = hits.len();
                let links = sixng_core::dialogue::load(&ws.work)?.unwrap_or_default();
                let links = links.by_subtitle();
                let rows: Vec<serde_json::Value> = hits.into_iter().take(*limit).map(|((h, s), (n, first))| {
                    let mut row = json!({"label": format!("{h:08x}"), "text": s, "tables": n, "first_table": first});
                    if let Some(l) = links.get(&h) {
                        row["dialogue"] = l.iter().map(|l| sixng_core::dialogue::summary(l)).collect();
                    }
                    row
                }).collect();
                out.print(&json!({"ok": true, "archive": a.id, "tables": tables.len(), "errors": errors, "matches": total, "shown": rows.len(), "seconds": t.elapsed().as_secs_f64(), "hits": rows}));
            } else if !label.is_empty() {
                let keys: Vec<(String, u32)> = label
                    .iter()
                    .map(|l| {
                        let h = l.strip_prefix("0x").and_then(|x| u32::from_str_radix(x, 16).ok()).unwrap_or_else(|| sixng_core::meta7a::joaat(l));
                        (l.clone(), h)
                    })
                    .collect();
                let links = sixng_core::dialogue::load(&ws.work)?.unwrap_or_default();
                let links = links.by_subtitle();
                let found: Vec<serde_json::Value> = keys
                    .iter()
                    .map(|(l, h)| {
                        let hits: Vec<serde_json::Value> = tables
                            .iter()
                            .filter_map(|t| t.strings.get(h).map(|s| json!({"table": t.id, "text": if *plain { sixng_core::text::plain(s) } else { s.clone() }})))
                            .collect();
                        let mut row = json!({"label": l, "hash": format!("{h:08x}"), "found": hits});
                        if let Some(l) = links.get(h) {
                            row["dialogue"] = l.iter().map(|l| sixng_core::dialogue::summary(l)).collect();
                        }
                        row
                    })
                    .collect();
                out.print(&json!({"ok": true, "archive": a.id, "tables": tables.len(), "labels": found}));
            } else {
                let Some(po) = po else { bail!("--out is needed unless --label or --find is given") };
                let (n, strings) = sixng_core::text::export(&a, &tables, po)?;
                out.print(&json!({"ok": true, "archive": a.id, "tables": n, "strings": strings, "errors": errors,
                    "seconds": t.elapsed().as_secs_f64(), "index": po.join("text").join(sixng_core::game::index_stem(&a.id)).join("index.jsonl")}));
            }
        }
        Cmd::HeadDeltas { archive, build, only, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            let only: Vec<u64> = only.iter().filter_map(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok()).collect();
            let rows = sixng_core::headdelta::run(&a, &ix.entries, po, *build, &only, pr)?;
            let mut by: std::collections::BTreeMap<String, [usize; 4]> = Default::default();
            for r in &rows {
                let c = by.entry(format!("{} lod{}", r.class, r.lod)).or_default();
                c[0] += 1;
                c[1] += r.head.is_some() as usize;
                c[2] += r.head_by_order.is_some() as usize;
                c[3] += r.file.is_some() as usize;
            }
            out.print(&json!({"ok": true, "archive": a.id, "deltas": rows.len(), "by_class_lod_total_matched_named_built": by,
                "seconds": t.elapsed().as_secs_f64(), "index": po.join("head_deltas").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
        }
        Cmd::Paths { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let t = Instant::now();
            let (n, l, bad) = export::export_paths(&a, &sel, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "nodes": n, "links": l, "unresolved_links": bad,
                "seconds": t.elapsed().as_secs_f64(), "file": po.join("paths").join(a.id.trim_end_matches(".rpf")).join("graph.json")}));
        }
        Cmd::Interiors { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let t = Instant::now();
            let (n, ok, mlos) = export::export_interiors(&a, &sel, &ix.entries, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "instances": n, "resolved": ok, "interior_archetypes": mlos,
                "seconds": t.elapsed().as_secs_f64(), "index": po.join("placements").join(a.id.trim_end_matches(".rpf")).join("interiors.jsonl")}));
        }
        Cmd::InteriorExport {
            query,
            archive,
            list,
            filter,
            room,
            entity_set,
            all_entity_sets,
            include_proxies,
            world,
            instance,
            obj,
            no_textures,
            no_lights,
            portals,
            collision,
            collision_id,
            probes,
            lod,
            out: po,
        } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            if *list || query.is_none() {
                let names = export::model_names(&ws);
                let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
                let catalog = sixng_core::interior_export::scan_catalog(&ws, &a, &entries, &names, po.as_deref());
                let effective_filter = filter.as_deref().or(query.as_deref());
                let matched = sixng_core::interior_export::filter_catalog(&catalog, effective_filter);
                if let Some(po) = po {
                    let dir = po.join("interiors");
                    std::fs::create_dir_all(&dir)?;
                    let cpath = dir.join("catalog.json");
                    sixng_core::atomic::write(&cpath, serde_json::to_vec_pretty(&matched)?)?;
                }
                out.print(&json!({
                    "ok": true,
                    "archive": a.id,
                    "total_interiors": catalog.len(),
                    "matched": matched.len(),
                    "seconds": t.elapsed().as_secs_f64(),
                    "interiors": matched,
                }));
            } else {
                let q = query.as_deref().unwrap();
                let po = po.as_ref().ok_or_else(|| anyhow::anyhow!("--out <DIR> is required when exporting an interior (or pass --list to browse)"))?;
                let lod_sel = match lod.as_deref() {
                    Some(s) => export::LodSelection::parse(s).map_err(|e| anyhow::anyhow!(e))?,
                    None => export::LodSelection::Default,
                };
                let opts = sixng_core::interior_export::InteriorExportOptions {
                    out: po.clone(),
                    rooms: room.clone(),
                    entity_sets: entity_set.clone(),
                    all_entity_sets: *all_entity_sets,
                    include_proxies: *include_proxies,
                    world: *world,
                    instance: *instance,
                    obj: *obj,
                    no_textures: *no_textures,
                    include_lights: !*no_lights,
                    include_portals: *portals,
                    include_collision: *collision,
                    collision_id: collision_id.clone(),
                    include_probes: *probes,
                    lod: lod_sel,
                };
                let res = sixng_core::interior_export::export_interior(&ws, &a, &ix, q, &opts)?;
                out.print(&json!({
                    "ok": true,
                    "seconds": t.elapsed().as_secs_f64(),
                    "result": res,
                }));
            }
        }
        Cmd::World { step, out: po } => {
            let steps: Vec<&str> = if step == "all" { sixng_core::world::STEPS.iter().map(|s| s.0).collect() } else { vec![step.as_str()] };
            for s in steps {
                let t = Instant::now();
                let msg = sixng_core::world::run_step(&ws, s, po, pr.clone())?;
                out.print(&json!({"ok": true, "step": s, "result": msg, "seconds": t.elapsed().as_secs_f64()}));
            }
        }
        Cmd::Annotate { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let s = sixng_core::gamenames::annotate(&ws, &a.id, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "result": s, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::Surfaces { archive, navmeshes, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let nav = if navmeshes == "none" { None } else { Some(ws.resolve(navmeshes)?) };
            let nix = match &nav {
                Some(n) => Some(ws.load_index(n)?),
                None => None,
            };
            let nsel: Vec<sixng_core::scan::Entry> = nix.as_ref().map(|x| x.entries.iter().filter(|e| e.kind == Kind::RageObj).cloned().collect()).unwrap_or_default();
            let t = Instant::now();
            let inp = sixng_core::surface::SurfaceInputs { levels: &a, level_entries: &ix.entries, navmeshes: nav.as_ref().map(|n| (n, nsel.as_slice())) };
            let s = sixng_core::surface::surface_categories(&inp, po, &*pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "surface_ids": s.ids, "area_covered": s.area_covered, "area_by_confidence": s.by_confidence,
                "samples": s.samples, "seconds": t.elapsed().as_secs_f64(),
                "file": po.join("collision").join(a.id.trim_end_matches(".rpf")).join("surface_categories.json")}));
        }
        Cmd::Lights { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let t = Instant::now();
            let (sets, lights, placed, (tc, distant, lod)) = export::export_lights(&ws, &a, &sel, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "light_sets": sets, "lights": lights, "placed_lights": placed,
                "distant_lights": distant, "unpaired_lod_lights": lod, "timecycle_modifier_regions": tc,
                "seconds": t.elapsed().as_secs_f64(), "dir": po.join("lights").join(a.id.trim_end_matches(".rpf"))}));
        }
        Cmd::FindU32 { archive, values, filter } => {
            use rayon::prelude::*;
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let want: std::collections::HashSet<u32> =
                std::fs::read_to_string(values)?.lines().filter_map(|l| u32::from_str_radix(l.trim().trim_start_matches("0x"), 16).ok()).collect();
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let hits: Vec<(String, u32, usize, u32)> = sel
                .par_iter()
                .flat_map_iter(|e| {
                    let mut v = Vec::new();
                    if let Ok(r) = sixng_core::resource::Resource::load_sys(&a.path, e) {
                        if let Some(m) = sixng_core::meta7a::Meta::parse(&r) {
                            for &(h, size, o) in m.blocks.iter().filter(|b| b.2 != usize::MAX) {
                                let sz = m.structs.get(&h).map(|x| x.size as usize).unwrap_or(4).max(4);
                                for k in (0..size as usize).step_by(4) {
                                    let x = r.u32(o + k);
                                    if want.contains(&x) {
                                        v.push((e.id.clone(), h, k % sz, x));
                                    }
                                }
                            }
                        }
                    }
                    v
                })
                .collect();
            let mut by: std::collections::BTreeMap<String, (usize, Vec<String>)> = Default::default();
            for (id, h, k, x) in &hits {
                let e = by.entry(format!("{h:08x}+{k:x}")).or_default();
                e.0 += 1;
                if e.1.len() < 5 {
                    e.1.push(format!("{id}:{x:08x}"));
                }
            }
            out.print(&json!({"hits": hits.len(), "distinct_values": hits.iter().map(|x| x.3).collect::<std::collections::HashSet<_>>().len(), "by_struct_offset": by}));
        }
        Cmd::Meta { archive, filter, dump, instances, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Resource];
            }
            let sel: Vec<_> = f.select(&ix)?.into_iter().filter(|e| e.sub == "7a").collect();
            let t = Instant::now();
            let n = export::export_meta(&a, &sel, po, *dump, *instances, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "decoded": n, "seconds": t.elapsed().as_secs_f64(),
                "index": po.join("meta").join(a.id.trim_end_matches(".rpf")).join("index.jsonl")}));
        }
        Cmd::Shaders { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::RageObj];
            }
            if f.rtypes.is_empty() {
                f.rtypes = vec!["dr".into(), "ft".into(), "dd".into()];
            }
            let sel = f.select(&ix)?;
            let t = Instant::now();
            let v = export::shader_census(&a, &sel, pr)?;
            sixng_core::atomic::write(po, serde_json::to_vec_pretty(&v)?)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "shaders": v.as_object().map(|o| o.len()), "seconds": t.elapsed().as_secs_f64(), "out": po}));
        }
        Cmd::TextureUsers { archives, texture } => {
            let t = Instant::now();
            if let Some(h) = texture {
                let h = u64::from_str_radix(h.trim_start_matches("0x"), 16).map_err(|_| anyhow::anyhow!("--texture wants a hex hash"))?;
                let tu = sixng_core::texusers::TexUsers::load(&sixng_core::texusers::path(&ws))?;
                let mats: Vec<serde_json::Value> = tu
                    .users(h)
                    .iter()
                    .map(|&m| {
                        let mat = &tu.materials[m as usize];
                        let users = &tu.material_models[m as usize];
                        json!({"shader": mat.shader, "slots": mat.slots.iter().map(|(n, x)| json!({"param": n, "texture": format!("{x:016x}")})).collect::<Vec<_>>(),
                            "models": users.len(), "examples": users.iter().take(5).map(|&i| json!({"id": tu.models[i as usize].0, "name": tu.models[i as usize].1})).collect::<Vec<_>>()})
                    })
                    .collect();
                out.print(&json!({"ok": true, "texture": format!("{h:016x}"), "materials": mats}));
            } else {
                let sel = sixng_core::texusers::archives(&ws, archives)?;
                let s = sixng_core::texusers::build(&ws, &sel, pr)?;
                out.print(&json!({"ok": true, "archives": sel.iter().map(|a| a.0.id.clone()).collect::<Vec<_>>(), "result": s, "seconds": t.elapsed().as_secs_f64()}));
            }
        }
        Cmd::TextureGaps { archives, placements, out: po, file } => {
            let mut sel_all = Vec::new();
            for an in archives {
                let a = ws.resolve(an)?;
                let ix = ws.load_index(&a)?;
                let sel: Vec<sixng_core::scan::Entry> = ix
                    .entries
                    .iter()
                    .filter(|e| e.kind == Kind::RageObj && matches!(e.rtype.as_deref(), Some("dr") | Some("ft") | Some("dd")))
                    .cloned()
                    .collect();
                sel_all.push((a, sel));
            }
            let pl = if placements.is_empty() {
                sel_all.iter().map(|(a, _)| po.join("placements").join(a.id.trim_end_matches(".rpf"))).collect()
            } else {
                placements.clone()
            };
            let (mut v, models) = sixng_core::gaps::texture_gaps(&sel_all, &sixng_core::gaps::GapInputs { placements: pl, out: po.clone() }, pr)?;
            let f = file.clone().unwrap_or_else(|| po.join("texture_gaps.json"));
            let fm = f.with_file_name(format!("{}_models.jsonl.gz", f.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default()));
            sixng_core::gaps::write_models_gz(&fm, &models)?;
            v["models_file"] = json!(fm.file_name().map(|x| x.to_string_lossy().to_string()));
            v["models_in_file"] = json!(models.len());
            sixng_core::atomic::write(&f, serde_json::to_vec_pretty(&v)?)?;
            out.print(&json!({"ok": true, "out": f, "models_file": fm, "models": models.len(), "summary": {"materials": v["summary"]["materials"], "textures_referenced": v["summary"]["textures_referenced"]}, "seconds": v["seconds"]}));
        }
        Cmd::LinkArchetypes { archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let metas: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Resource && e.sub == "7a").collect();
            let unnamed: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::RageObj && (e.name.is_none() || matches!(e.rtype.as_deref(), Some("dr") | Some("ft")))).collect();
            let t = Instant::now();
            let v = export::link_archetypes(&ws, &a, &metas, &unnamed, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "stats": v, "seconds": t.elapsed().as_secs_f64(), "out": ws.index_dir().join("archetype_links.json")}));
        }
        Cmd::Pso { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Pso];
            }
            let sel = f.select(&ix)?;
            let t = Instant::now();
            let (ok, bad) = sixng_core::pso::export(&a, &sel, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "decoded": ok, "failed": bad, "seconds": t.elapsed().as_secs_f64(), "out": po.join("pso")}));
        }
        Cmd::Rbf { archive, filter, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let mut f = filter.to_filter()?;
            if f.kinds.is_empty() {
                f.kinds = vec![Kind::Rbf];
            }
            let sel = f.select(&ix)?;
            let t = Instant::now();
            let s = sixng_core::rbf::export(&a, &sel, po, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "selected": sel.len(), "decoded": s.decoded, "failed": s.failed, "errors": s.errors, "seconds": t.elapsed().as_secs_f64(), "out": po.join("rbf").join(a.id.trim_end_matches(".rpf"))}));
        }
        Cmd::UiFlow { archive, out: po, srt } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let cat = sixng_core::uiflow::extract_from_archive(&ws.game, &ws.work, &a)?;
            let dir = po.join("ui_flow");
            std::fs::create_dir_all(&dir)?;
            let file = dir.join("ui_flow.json");
            sixng_core::atomic::write(&file, serde_json::to_vec_pretty(&cat)?)?;
            let mut srt_written = 0usize;
            if *srt {
                let sdir = dir.join("subtitles");
                std::fs::create_dir_all(&sdir)?;
                for sub in &cat.movie_subtitles {
                    let safe: String = sub
                        .text_block
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
                        .collect();
                    let name = if safe.is_empty() { sub.entry_id.replace(['/', '@', '.'], "_") } else { safe };
                    sixng_core::atomic::write(sdir.join(format!("{name}.srt")), sub.format_srt())?;
                    srt_written += 1;
                }
            }
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": cat.summary,
                "rbf_root_counts": cat.rbf_root_counts,
                "srt_written": srt_written,
                "file": file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::Dispatch { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let cat = sixng_core::dispatch::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("dispatch");
            std::fs::create_dir_all(&dir)?;
            let file = dir.join("dispatch.json");
            sixng_core::atomic::write(&file, serde_json::to_vec_pretty(&cat)?)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": cat.summary,
                "grammars": cat.grammars.iter().map(|g| json!({
                    "entry_id": g.entry_id,
                    "slots": g.slot_count,
                    "rules": g.rule_count,
                    "event_rules": g.event_rule_count,
                    "lookup_tables": g.lookup_table_count,
                    "root_events": g.root_event_count,
                    "templates": g.template_count,
                    "parts": g.part_count,
                    "lookup_entries": g.lookup_entry_count,
                    "lookup_keys_resolved": g.lookup_keys_resolved,
                })).collect::<Vec<_>>(),
                "file": file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::StoryLayouts { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, layouts) = sixng_core::storylayouts::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("story_layouts");
            std::fs::create_dir_all(&dir)?;
            let rows: Vec<sixng_core::storylayouts::StoryLayoutIndexRow> = layouts
                .iter()
                .map(|l| sixng_core::storylayouts::StoryLayoutIndexRow {
                    entry_id: l.entry_id.clone(),
                    name_hash: l.name_hash.clone(),
                    stages: l.stage_hashes.len(),
                    groups: l.group_hashes.len(),
                    peds: l.peds.len(),
                    vehicles: l.vehicles.len(),
                    objects: l.objects.len(),
                    secondary_entities: l.secondary_entities.len(),
                    waypoints: l.waypoints.len(),
                    volumes: l.volumes.len(),
                    spheres: l.spheres.len(),
                })
                .collect();
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&json!({"summary": summary, "layouts": rows}))?)?;
            let jsonl_file = dir.join("layouts.jsonl");
            let mut buf = Vec::with_capacity(layouts.len() * 1024);
            for l in &layouts {
                serde_json::to_writer(&mut buf, l)?;
                buf.push(b'\n');
            }
            sixng_core::atomic::write(&jsonl_file, &buf)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "jsonl_file": jsonl_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::MoveNetworks { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, entries) = sixng_core::movenet::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("move_networks");
            std::fs::create_dir_all(&dir)?;
            let rows: Vec<sixng_core::movenet::MoveIndexRow> = entries
                .iter()
                .map(|e| {
                    let main = e.file.networks.first();
                    let (mut sm, mut ism, mut mt, mut tr, mut cl, mut tot_nodes, mut reqs, mut flgs, mut pars) =
                        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
                    for net in &e.file.networks {
                        reqs += net.requests.len();
                        flgs += net.flags.len();
                        pars += net.params.len();
                        tot_nodes += net.nodes.len();
                        for n in &net.nodes {
                            match n.type_id {
                                1 => sm += 1,
                                3 => ism += 1,
                                11 => cl += 1,
                                22 => mt += 1,
                                _ => {}
                            }
                            tr += n.transitions.len();
                        }
                    }
                    sixng_core::movenet::MoveIndexRow {
                        entry_id: e.entry_id.clone(),
                        crc: main.map(|m| m.crc.clone()).unwrap_or_default(),
                        byte_len: e.file.byte_len,
                        network_count: e.file.network_count,
                        root_type: main.map(|m| m.root_type).unwrap_or("Unknown"),
                        requests: reqs,
                        flags: flgs,
                        params: pars,
                        total_nodes: tot_nodes,
                        state_machines: sm,
                        inline_state_machines: ism,
                        motion_trees: mt,
                        transitions: tr,
                        clips: cl,
                    }
                })
                .collect();
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&json!({"summary": summary, "files": rows}))?)?;
            let jsonl_file = dir.join("networks.jsonl");
            let mut buf = Vec::with_capacity(entries.len() * 2048);
            for e in &entries {
                serde_json::to_writer(&mut buf, e)?;
                buf.push(b'\n');
            }
            sixng_core::atomic::write(&jsonl_file, &buf)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "jsonl_file": jsonl_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::AudioSystems { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let dump = sixng_core::audiodata::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("audio_systems");
            std::fs::create_dir_all(&dir)?;
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&dump.summary)?)?;
            if !dump.curves.is_empty() {
                sixng_core::atomic::write(dir.join("curves.json"), serde_json::to_vec(&dump.curves)?)?;
            }
            if !dump.categories.is_empty() {
                sixng_core::atomic::write(dir.join("categories.json"), serde_json::to_vec_pretty(&dump.categories)?)?;
            }
            if !dump.synth_presets.is_empty() || !dump.synth_assets.is_empty() {
                sixng_core::atomic::write(
                    dir.join("modular_synth.json"),
                    serde_json::to_vec(&json!({"presets": dump.synth_presets, "assets": dump.synth_assets}))?,
                )?;
            }
            if !dump.mix_patches.is_empty() || !dump.mix_scenes.is_empty() || !dump.mix_groups.is_empty() {
                sixng_core::atomic::write(
                    dir.join("dynamic_mixer.json"),
                    serde_json::to_vec(&json!({"patches": dump.mix_patches, "scenes": dump.mix_scenes, "groups": dump.mix_groups}))?,
                )?;
            }
            if !dump.config_entries.is_empty() {
                sixng_core::atomic::write(dir.join("audio_config.json"), serde_json::to_vec(&dump.config_entries)?)?;
            }
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": dump.summary,
                "summary_file": summary_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::SpeechMeta { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, decoded, wave_manifests) = sixng_core::speechmeta::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("speech_meta");
            std::fs::create_dir_all(&dir)?;
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&summary)?)?;
            let write_jsonl = |name: &str, rows: Vec<Vec<u8>>| -> Result<()> {
                if !rows.is_empty() {
                    let mut buf = Vec::with_capacity(rows.len() * 128);
                    for r in rows {
                        buf.extend_from_slice(&r);
                        buf.push(b'\n');
                    }
                    sixng_core::atomic::write(dir.join(name), &buf)?;
                }
                Ok(())
            };
            let mut voices_b = Vec::new();
            let mut ctx_b = Vec::new();
            let mut var_b = Vec::new();
            let mut exch_b = Vec::new();
            for f in &decoded {
                for v in &f.voices {
                    voices_b.push(serde_json::to_vec(v)?);
                }
                for c in &f.context_lists {
                    ctx_b.push(serde_json::to_vec(c)?);
                }
                for v in &f.variations {
                    var_b.push(serde_json::to_vec(v)?);
                }
                for x in &f.exchanges {
                    exch_b.push(serde_json::to_vec(x)?);
                }
            }
            write_jsonl("voices.jsonl", voices_b)?;
            write_jsonl("context_voice_lists.jsonl", ctx_b)?;
            write_jsonl("variation_sets.jsonl", var_b)?;
            write_jsonl("exchange_rules.jsonl", exch_b)?;
            if !wave_manifests.is_empty() {
                sixng_core::atomic::write(dir.join("wave_slots.json"), serde_json::to_vec_pretty(&wave_manifests)?)?;
            }
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::Recordings { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, waypoints, corridors) = sixng_core::recordings::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("recordings");
            std::fs::create_dir_all(&dir)?;
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&summary)?)?;
            if !waypoints.is_empty() {
                let mut buf = Vec::with_capacity(waypoints.len() * 512);
                for w in &waypoints {
                    serde_json::to_writer(&mut buf, w)?;
                    buf.push(b'\n');
                }
                sixng_core::atomic::write(dir.join("waypoint_recordings.jsonl"), &buf)?;
            }
            if !corridors.is_empty() {
                let mut buf = Vec::with_capacity(corridors.len() * 2048);
                for c in &corridors {
                    serde_json::to_writer(&mut buf, c)?;
                    buf.push(b'\n');
                }
                sixng_core::atomic::write(dir.join("corridor_splines.jsonl"), &buf)?;
            }
            let geojson_file = dir.join("recordings.geojson");
            let gj = sixng_core::recordings::to_geojson(&waypoints, &corridors);
            sixng_core::atomic::write(&geojson_file, serde_json::to_vec(&gj)?)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "geojson_file": geojson_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::FontMetrics { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, fonts) = sixng_core::fontmetrics::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("font_metrics");
            let fnt_dir = dir.join("fnt");
            std::fs::create_dir_all(&fnt_dir)?;
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&summary)?)?;
            if !fonts.is_empty() {
                let mut buf = Vec::with_capacity(fonts.len() * 4096);
                for f in &fonts {
                    serde_json::to_writer(&mut buf, f)?;
                    buf.push(b'\n');
                    sixng_core::atomic::write(
                        fnt_dir.join(format!("font_{}.fnt", f.offset)),
                        sixng_core::fontmetrics::to_bmfont_fnt(f).into_bytes(),
                    )?;
                }
                sixng_core::atomic::write(dir.join("fonts.jsonl"), &buf)?;
            }
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "fnt_dir": fnt_dir,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::ShaderPresets { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let dbs = sixng_core::sps::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("shader_presets");
            std::fs::create_dir_all(&dir)?;
            let total_presets: usize = dbs.iter().map(|d| d.preset_count).sum();
            let out_file = dir.join("shader_presets.json");
            sixng_core::atomic::write(&out_file, serde_json::to_vec_pretty(&dbs)?)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "databases": dbs.len(),
                "total_presets": total_presets,
                "summary": dbs.iter().map(|d| json!({
                    "offset": d.offset,
                    "byte_len": d.byte_len,
                    "preset_count": d.preset_count,
                    "unique_shaders": d.unique_shaders,
                    "bucket_counts": d.bucket_counts,
                    "category_counts": d.category_counts,
                    "top_shaders": d.top_shaders,
                })).collect::<Vec<_>>(),
                "file": out_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::AnimScenes { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let (summary, scenes, prefetches) = sixng_core::animscenes::extract_from_archive(&ws.work, &a)?;
            let dir = po.join("anim_scenes");
            std::fs::create_dir_all(&dir)?;
            let summary_file = dir.join("summary.json");
            sixng_core::atomic::write(&summary_file, serde_json::to_vec_pretty(&summary)?)?;
            if !scenes.is_empty() {
                let mut buf = Vec::with_capacity(scenes.len() * 512);
                for s in &scenes {
                    serde_json::to_writer(&mut buf, s)?;
                    buf.push(b'\n');
                }
                sixng_core::atomic::write(dir.join("anim_scenes.jsonl"), &buf)?;
            }
            let geojson_file = if !prefetches.is_empty() {
                let mut buf = Vec::with_capacity(prefetches.len() * 2048);
                for p in &prefetches {
                    serde_json::to_writer(&mut buf, p)?;
                    buf.push(b'\n');
                }
                sixng_core::atomic::write(dir.join("prefetch_manifests.jsonl"), &buf)?;
                let gj_path = dir.join("prefetch_cameras.geojson");
                let gj = sixng_core::animscenes::prefetch_to_geojson(&prefetches);
                sixng_core::atomic::write(&gj_path, serde_json::to_vec(&gj)?)?;
                Some(gj_path)
            } else {
                None
            };
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "summary": summary,
                "summary_file": summary_file,
                "geojson_file": geojson_file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::Materials { archive, preset, weapon, out: po } => {
            use sixng_core::matlib;
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let t = Instant::now();
            // parameter name where recovered, else the hash
            let pn = |h: u32| sixng_core::names::lookup(h, sixng_core::names::Ctx::Param).unwrap_or_else(|| format!("{h:08x}"));
            let ids = |a: &[u32; 8]| a.iter().map(|b| format!("{b:08x}")).collect::<Vec<_>>();
            let rec = |r: &matlib::Record| {
                json!({
                    "tiles": ids(&r.tiles),
                    "profiles": ids(&r.profiles),
                    "bases": r.bases.iter().map(|b| format!("{b:08x}")).collect::<Vec<_>>(),
                    "floats": r.floats.iter().map(|p| json!([pn(p.0), p.1, p.2, p.3])).collect::<Vec<_>>(),
                    "textures": r.textures.iter().map(|p| json!([pn(p.0), p.1, p.2, format!("{:016x}", p.3)])).collect::<Vec<_>>(),
                    "colours": r.colours.iter().map(|p| json!([pn(p.0), p.1, p.2, format!("{:08x}", p.3)])).collect::<Vec<_>>(),
                    "ints": r.ints.iter().map(|p| json!([pn(p.0), p.1, p.2, p.3])).collect::<Vec<_>>(),
                })
            };
            let want: Vec<u32> = preset.iter().map(|p| u32::from_str_radix(p.trim_start_matches("0x"), 16).map_err(|_| anyhow!("bad preset {p}"))).collect::<Result<_>>()?;
            let (mut index, mut shown) = (matlib::Index::default(), serde_json::Map::new());
            index.version = matlib::VERSION;
            // the parameter-defaults file is reached through the table of contents only
            let defaults_err = match matlib::Defaults::read(&ws) {
                Ok(d) => {
                    index.defaults = d;
                    None
                }
                Err(e) => Some(e),
            };
            for e in ix.entries.iter().filter(|e| e.kind == Kind::Pso) {
                let Ok(b) = sixng_core::scan::read_entry(&a.path, e) else { continue };
                let Some(p) = sixng_core::pso::parse(&b).filter(|p| p.structs.contains_key(&matlib::ROOT)) else { continue };
                let mut lib = matlib::Library::from_meta(&p.meta());
                lib.defaults = index.defaults.clone();
                index.add(&e.id, &lib);
                for &w in &want {
                    if let Some(r) = lib.presets.get(&w) {
                        let bases: serde_json::Map<String, serde_json::Value> = r.bases.iter().filter_map(|b| Some((format!("{b:08x}"), rec(lib.base.get(b)?)))).collect();
                        let colours: Vec<_> = (0..8).map(|s| lib.colour(w, s, 0).map(|c| json!({"srgb": format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2]), "alpha": c[3], "stops_linear": matlib::stops([c[0], c[1], c[2]])}))).collect();
                        let tiles: Vec<_> = (0..8).map(|s| lib.tile(w, s)).collect();
                        let tile_recs: serde_json::Map<String, serde_json::Value> = tiles.iter().flatten().filter_map(|t| Some((t.tile.clone(), rec(lib.tiles.get(&u32::from_str_radix(&t.tile, 16).ok()?)?)))).collect();
                        let layers: Vec<_> = (0..8).map(|s| lib.layers(w, s)).collect();
                        shown.insert(format!("{w:08x}"), json!({"library": e.id, "colours": colours, "tiles": tiles, "tint_mask_layers": layers, "tile_records": tile_recs, "preset": rec(r), "base_materials": bases}));
                    }
                }
                if let Some(po) = po {
                    let dir = po.join("materials").join(sixng_core::game::index_stem(&a.id));
                    std::fs::create_dir_all(&dir)?;
                    let maps = |m: &std::collections::HashMap<u32, matlib::Record>| -> std::collections::BTreeMap<String, serde_json::Value> { m.iter().map(|(k, r)| (format!("{k:08x}"), rec(r))).collect() };
                    sixng_core::atomic::write(dir.join(format!("{:x}.json", e.off)), serde_json::to_vec(&json!({"id": e.id, "base_materials": maps(&lib.base), "presets": maps(&lib.presets)}))?)?;
                }
            }
            // weapon family files of packs.rpf name presets per component
            index.add_weapon_files(&ws);
            if index.libraries.is_empty() {
                anyhow::bail!("no material library (PSO with root struct 8419ab01) in {}", a.id);
            }
            std::fs::create_dir_all(ws.index_dir())?;
            sixng_core::atomic::write(matlib::path(&ws), serde_json::to_vec(&index)?)?;
            let resolved = |m: &std::collections::BTreeMap<String, String>| m.values().filter(|p| index.presets.contains_key(*p)).count();
            // weapon models by name: presets and base colours per sub-material (sRGB rrggbb)
            let res: Vec<regex::Regex> = weapon.iter().map(|w| regex::Regex::new(w)).collect::<std::result::Result<_, _>>()?;
            let mut named = std::collections::BTreeSet::new();
            let mut weapons = serde_json::Map::new();
            for n in ix.entries.iter().filter(|e| e.kind == Kind::RageObj).filter_map(|e| e.name.as_deref()) {
                let ps = index.weapon_presets(n);
                if ps.is_empty() {
                    continue;
                }
                named.insert(format!("{:08x}", sixng_core::meta7a::joaat(["_hi", "_mid"].iter().find_map(|s| n.strip_suffix(s)).unwrap_or(n))));
                if res.iter().any(|r| r.is_match(n)) {
                    let v: Vec<_> = ps.iter().map(|p| json!({"preset": p, "sub_materials": index.colours(p).map(|c| c.iter().map(|c| c.map(|c| format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2]))).collect::<Vec<_>>())})).collect();
                    weapons.insert(n.to_string(), json!(v));
                }
            }
            out.print(&json!({"ok": true, "archive": a.id, "libraries": index.libraries.iter().map(|l| json!({"id": l.0, "base_materials": l.1, "presets": l.2})).collect::<Vec<_>>(), "presets": index.presets.len(),
                "weapon_components": {"count": index.weapon_components.len(), "resolved": resolved(&index.weapon_components)}, "weapon_variants": {"count": index.weapon_variants.len(), "resolved": index.weapon_variants.values().filter(|p| index.presets.contains_key(&p.1)).count()},
                "weapon_models": {"count": index.weapon_models.len(), "named": named.len()},
                "weapon_finishes": {"models": index.model_finishes.len(), "variants": index.model_finishes.values().flatten().flat_map(|s| &s.1).map(|f| &f.0).collect::<std::collections::BTreeSet<_>>().len()}, "weapons": weapons,
                "defaults": {"error": defaults_err, "floats": index.defaults.floats.iter().map(|(k, v)| (pn(u32::from_str_radix(k, 16).unwrap_or(0)), json!(v))).collect::<serde_json::Map<_, _>>(),
                    "colours": index.defaults.colours.iter().map(|(k, v)| (pn(u32::from_str_radix(k, 16).unwrap_or(0)), json!(format!("{v:08x}")))).collect::<serde_json::Map<_, _>>(),
                    "ints": index.defaults.ints.iter().map(|(k, v)| (pn(u32::from_str_radix(k, 16).unwrap_or(0)), json!(v))).collect::<serde_json::Map<_, _>>(),
                    "textures": index.defaults.textures.iter().map(|(k, v)| (pn(u32::from_str_radix(k, 16).unwrap_or(0)), json!(v))).collect::<serde_json::Map<_, _>>()},
                "index": matlib::path(&ws), "shown": shown, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::Handling { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let sel: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Pso).collect();
            let names = model_names(&ws);
            let t = Instant::now();
            let v = sixng_core::pso::export_handling(&a, &sel, &names, po)?;
            out.print(&json!({"ok": true, "archive": a.id, "stats": v, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::Vehicle { name, out: glb, config, no_wheels, list, list_parts, with, without, data, livery, archive, tex, lod, obj, paint, rim, tyre, plate, plate_text, window_tint, finish, paint2, pearl, pearl_amount, wear, lamps, raw_textures, bake_res } => {
            export::set_bake_res(*bake_res);
            export::set_rig_mode(sixng_core::outfit::RigMode::Native);
            let t = Instant::now();
            let dir = glb.as_ref().and_then(|g| g.parent().map(|p| p.to_path_buf())).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| PathBuf::from("."));
            let file = match data {
                Some(d) => d.clone(),
                None => {
                    sixng_core::vehicles::build(&ws, &dir)?;
                    dir.join("vehicles").join("vehicles.json")
                }
            };
            let all: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).map_err(|e| anyhow::anyhow!("read {}: {e}", file.display()))?)?;
            let want = name.to_ascii_lowercase();
            let Some(v) = all["vehicles"].as_array().into_iter().flatten().find(|v| v["model"].as_str().is_some_and(|m| m.eq_ignore_ascii_case(&want))) else {
                bail!("no vehicle named {name} in {}", file.display());
            };
            if *list {
                let cfgs: Vec<serde_json::Value> = v["configurations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(i, c)| {
                        let mut item = json!({
                            "config": i,
                            "colour": c["colour"]["rgb"],
                            "parts": c["parts"].as_array().map_or(0, |p| p.len()),
                            "parts_key": c["parts_key"],
                        });
                        if let Some(dn) = c["display_name"].as_str() {
                            item["display_name"] = json!(dn);
                        }
                        if let Some(n) = c["name"].as_str() {
                            item["name"] = json!(n);
                        }
                        if let Some(r) = c["rim"].as_str() {
                            item["rim"] = json!(r);
                        }
                        if let Some(t) = c["tyre"].as_str() {
                            item["tyre"] = json!(t);
                        }
                        if let Some(n_st) = c["stickers"].as_array().map(|a| a.len()).filter(|n| *n > 0) {
                            item["stickers"] = json!(n_st);
                        }
                        if let Some(n_wr) = c["wraps"].as_array().map(|a| a.len()).filter(|n| *n > 0) {
                            item["wraps"] = json!(n_wr);
                        }
                        item
                    })
                    .collect();
                out.print(&json!({"ok": true, "vehicle": want, "configurations": cfgs}));
                return Ok(());
            }
            let config_idx = sixng_core::vehexport::resolve_config_index(v, config)?;
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            if *list_parts {
                out.print(&json!({"ok": true, "vehicle": want, "parts": sixng_core::vehexport::list_parts(&ix, v)}));
                return Ok(());
            }
            let Some(glb) = glb else { bail!("give the output file with -o <file.glb>") };
            let parts = |l: &[String]| -> Result<Vec<u32>> { l.iter().map(|p| u32::from_str_radix(p.trim(), 16).map_err(|_| anyhow::anyhow!("{p} is not a part name (8 hex digits, see --list-parts)"))).collect() };
            let (with, without) = (parts(with)?, parts(without)?);
            let oa = OutArgs { out: dir.clone(), tex: tex.clone(), raw: false, force: true, no_embedded_textures: false, dry_run: false, body_shape: None, head_skin: 0, animal_coat: 0, paint: paint.clone(), lod: lod.clone(), obj: *obj, raw_textures: *raw_textures, bake_res: *bake_res, rig: sixng_core::outfit::RigMode::Native, variant: None, hair: false, hair_abc: false, abc_space: "ue".into(), abc_origin: "none".into(), abc_offset: None, hair_ribbons: None, hair_mesh: None, hair_density: 1.0, hair_max: 0, hair_points: 0, hair_no_guides: false, hair_no_settle: false };
            let raw_guard = raw_textures.then(|| sixng_core::rawtex::enter(dir.join("raw_textures")));
            let (decals, left, livery_active) = match livery {
                Some(f) if f.to_str().is_some_and(|s| s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off")) => (Vec::new(), Vec::new(), false),
                Some(f) => {
                    let f = if f.as_os_str().is_empty() { sixng_core::vehlivery::saved_file(&ws.work, &want) } else { f.clone() };
                    if !f.is_file() {
                        bail!("no livery file {} (save one in the viewer's Liveries panel, or name a file after --livery)", f.display());
                    }
                    let (d, l) = sixng_core::vehlivery::prepare(&ws.game, &f, &dir)?;
                    (d, l, true)
                }
                None => {
                    let wraps = v["configurations"][config_idx]["wraps"].as_array().map(|a| a.as_slice()).unwrap_or(&[]);
                    let stks = v["configurations"][config_idx]["stickers"].as_array().map(|a| a.as_slice()).unwrap_or(&[]);
                    if !wraps.is_empty() || !stks.is_empty() {
                        let (d, l) = sixng_core::vehlivery::prepare_preset_livery(&ws.game, &want, wraps, stks, &dir)?;
                        let active = !d.is_empty() || !l.is_empty();
                        (d, l, active)
                    } else {
                        (Vec::new(), Vec::new(), false)
                    }
                }
            };
            let mut eo = oa.opts();
            let lod_sel = eo.lod.clone();
            let target_lods = match &lod_sel {
                export::LodSelection::All => {
                    let avail = sixng_core::vehexport::vehicle_available_lods(&ix, &want);
                    lod_sel.resolve_levels(avail)
                }
                _ => lod_sel.resolve_levels(1),
            };
            let plate_cat = sixng_core::vehplates::load_catalog_cached(&ws).ok();
            let (comp_plate, plate_label): (Option<sixng_core::vehplates::CompositedPlate>, Option<String>) =
                if plate.as_deref().is_some_and(|p| p.eq_ignore_ascii_case("none") || p.eq_ignore_ascii_case("off")) {
                    (None, None)
                } else if let Some(cat) = plate_cat.as_ref() {
                    let chosen = match plate.as_deref() {
                        Some(q) => cat.find(q),
                        None => cat.default_plate(),
                    };
                    if let Some(pdef) = chosen {
                        let seed = sixng_core::meta7a::joaat(&want) ^ (config_idx as u32).wrapping_mul(0x9e37_79b9);
                        match sixng_core::vehplates::composite_plate(&ws.game, pdef, plate_text.as_deref(), seed) {
                            Ok(cp) => (Some(cp), Some(pdef.label.clone())),
                            Err(_) => (None, None),
                        }
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
            let resolved_tint = window_tint
                .as_deref()
                .and_then(|q| sixng_core::vehexport::resolve_window_tint(q, plate_cat.as_ref()));
            let parsed_finish = match finish.as_deref() {
                Some(s) => Some(
                    sixng_core::vehexport::PaintFinish::parse(s).ok_or_else(|| {
                        anyhow::anyhow!("unknown --finish '{s}' (expected metallic, matte, chrome, gloss, stored, chameleon, or satin)")
                    })?,
                ),
                None => None,
            };
            let parsed_paint2 = match paint2.as_deref() {
                Some(s) => Some(sixng_core::material::parse_paint(s).ok_or_else(|| anyhow::anyhow!("invalid --paint2 hex '{s}'"))?),
                None => None,
            };
            let parsed_pearl = match pearl.as_deref() {
                Some(s) => Some(sixng_core::material::parse_paint(s).ok_or_else(|| anyhow::anyhow!("invalid --pearl hex '{s}'"))?),
                None => None,
            };
            let multi_lod = target_lods.len() > 1;
            let mut results = Vec::with_capacity(target_lods.len());
            let overrides = sixng_core::vehexport::VehicleExportOverrides {
                rim: rim.as_deref(),
                tyre: tyre.as_deref(),
                plate: comp_plate.as_ref(),
                plate_label: plate_label.as_deref(),
                window_tint: resolved_tint.as_ref().map(|(_, rgba)| *rgba),
                window_tint_label: resolved_tint.as_ref().map(|(lbl, _)| lbl.as_str()),
                finish: parsed_finish,
                paint2: parsed_paint2,
                pearl: parsed_pearl,
                pearl_amount: pearl_amount.map(|v| v.clamp(0.0, 1.0)),
                wear: wear.map(|v| v.clamp(0.0, 1.0)),
                lamps: lamps.as_deref(),
            };
            for &lod_level in &target_lods {
                eo.lod = export::LodSelection::Only(vec![lod_level]);
                let target_path = export::LodSelection::glb_path_for_lod(glb, lod_level, multi_lod);
                let mut r = sixng_core::vehexport::export_vehicle_with(&a, &ix, v, config_idx, &with, &without, !*no_wheels, &decals, &overrides, &target_path, &eo)?;
                if livery_active {
                    r["livery"]["left_out"] = json!(left);
                }
                results.push(r);
            }
            let raw_report = match raw_guard {
                Some(g) => g.finish()?,
                None => None,
            };
            if results.len() == 1 {
                let mut r = results.pop().unwrap();
                if let Some(rr) = raw_report {
                    r["raw_textures"] = rr;
                }
                r["seconds"] = t.elapsed().as_secs_f64().into();
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let mut resp = json!({"ok": true, "results": results, "seconds": t.elapsed().as_secs_f64()});
                if let Some(rr) = raw_report {
                    resp["raw_textures"] = rr;
                }
                out.print(&resp);
            }
        }
        Cmd::Weapon { name, out: glb, list, preset, with, without, finish, archive, tex, lod, obj, raw_textures, bake_res } => {
            export::set_bake_res(*bake_res);
            export::set_rig_mode(sixng_core::outfit::RigMode::Native);
            let t = Instant::now();
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let wcat = sixng_core::weapon::WeaponCatalog::load_or_build(&ws);
            if *list {
                match name.as_deref() {
                    None => {
                        let rep = sixng_core::weaponexport::list_weapons(&ix, wcat.as_ref());
                        out.print(&json!({"ok": true, "archive": a.id, "result": rep, "seconds": t.elapsed().as_secs_f64()}));
                    }
                    Some(q) => {
                        let presets = sixng_core::matlib::Index::load_or_build(&ws).ok();
                        let rep = sixng_core::weaponexport::list_weapon(&ix, q, wcat.as_ref(), presets.as_ref())?;
                        out.print(&json!({"ok": true, "archive": a.id, "result": rep, "seconds": t.elapsed().as_secs_f64()}));
                    }
                }
                return Ok(());
            }
            let Some(query) = name.as_deref() else {
                bail!("give a weapon model name (e.g. `w_ar_adb_01`) or pass `--list`");
            };
            let Some(glb) = glb else {
                bail!("give the output file with -o <file.glb>");
            };
            let finish_pairs: Vec<(String, String)> = finish
                .iter()
                .map(|s| sixng_core::weaponexport::parse_finish_override(s))
                .collect::<Result<Vec<_>>>()?;
            let dir = glb
                .parent()
                .map(|p| p.to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from("."));
            let raw_guard = raw_textures.then(|| sixng_core::rawtex::enter(dir.join("raw_textures")));
            let oa = OutArgs {
                out: dir,
                tex: tex.clone(),
                raw: false,
                force: true,
                no_embedded_textures: false,
                dry_run: false,
                body_shape: None,
                head_skin: 0,
                animal_coat: 0,
                paint: None,
                lod: lod.clone(),
                obj: *obj,
                raw_textures: *raw_textures,
                bake_res: *bake_res,
                rig: sixng_core::outfit::RigMode::Native,
                variant: None,
                hair: false,
                hair_abc: false,
                abc_space: "ue".into(),
                abc_origin: "none".into(),
                abc_offset: None,
                hair_ribbons: None,
                hair_mesh: None,
                hair_density: 1.0,
                hair_max: 0,
                hair_points: 0,
                hair_no_guides: false,
                hair_no_settle: false,
            };
            let presets = sixng_core::matlib::Index::load_or_build(&ws).ok();
            let eo = oa.opts();
            let lod_sel = eo.lod.clone();
            let target_lods = match &lod_sel {
                export::LodSelection::All => lod_sel.resolve_levels(4),
                _ => lod_sel.resolve_levels(1),
            };
            let multi_lod = target_lods.len() > 1;
            let mut results = Vec::with_capacity(target_lods.len());
            for &lod_level in &target_lods {
                let target_path = export::LodSelection::glb_path_for_lod(glb, lod_level, multi_lod);
                let wopts = sixng_core::weaponexport::WeaponExportOptions {
                    preset: preset.as_deref(),
                    with,
                    without,
                    finishes: &finish_pairs,
                    lod: lod_level,
                };
                let r = sixng_core::weaponexport::export_weapon(
                    &a,
                    &ix,
                    query,
                    &target_path,
                    wcat.as_ref(),
                    presets.as_ref(),
                    &wopts,
                    &eo,
                )?;
                results.push(r);
            }
            let raw_report = match raw_guard {
                Some(g) => g.finish()?,
                None => None,
            };
            if results.len() == 1 {
                let mut r = results.pop().unwrap();
                if let Some(rr) = raw_report {
                    r["raw_textures"] = rr;
                }
                r["seconds"] = t.elapsed().as_secs_f64().into();
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let mut resp = json!({"ok": true, "results": results, "seconds": t.elapsed().as_secs_f64()});
                if let Some(rr) = raw_report {
                    resp["raw_textures"] = rr;
                }
                out.print(&resp);
            }
        }
        Cmd::Plates { out: po, plate, text, all } => {
            let t = Instant::now();
            let cat = sixng_core::vehplates::load_catalog_cached(&ws)?;
            let vdir = po.join("vehicles");
            std::fs::create_dir_all(&vdir)?;
            let cat_path = vdir.join("plates.json");
            sixng_core::atomic::write(&cat_path, &serde_json::to_vec_pretty(&cat)?)?;
            let mut rendered = Vec::new();
            if *all {
                let pdir = vdir.join("plates");
                for pdef in &cat.plates {
                    if let Ok(cp) = sixng_core::vehplates::composite_plate(&ws.game, pdef, text.as_deref(), pdef.id) {
                        if let Ok((alb, nrm)) = sixng_core::vehplates::write_plate_pngs(&cp, &pdir, &pdef.id_hex) {
                            rendered.push(json!({"id": pdef.id_hex, "label": pdef.label, "text": cp.text, "albedo": alb, "normal": nrm}));
                        }
                    }
                }
            } else if let Some(q) = plate.as_deref() {
                let pdef = cat.find(q).ok_or_else(|| anyhow::anyhow!("no license plate matching '{q}'"))?;
                let cp = sixng_core::vehplates::composite_plate(&ws.game, pdef, text.as_deref(), pdef.id)?;
                let (alb, nrm) = sixng_core::vehplates::write_plate_pngs(&cp, &vdir.join("plates"), &pdef.id_hex)?;
                rendered.push(json!({"id": pdef.id_hex, "label": pdef.label, "text": cp.text, "albedo": alb, "normal": nrm}));
            }
            out.print(&json!({
                "ok": true,
                "catalog": cat_path,
                "plates": cat.plates.len(),
                "presets": cat.presets.len(),
                "window_tints": cat.window_tints.len(),
                "rendered": rendered,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::Vehicles { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let metas: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Resource && e.sub == "7a").collect();
            let names = model_names(&ws);
            let t = Instant::now();
            let v = sixng_core::vehicles::export(&a, &metas, &names, po)?;
            // liveries: the stickers each brand places (<out>/vehicles/liveries.json),
            // a merged handlingId's (or a record named by its chassis) under its model's name
            let mut names = names;
            for (h, m) in v["merged_by_handling"].as_object().into_iter().flatten().chain(v["named_by_chassis"].as_object().into_iter().flatten()) {
                if let (Ok(h), Some(m)) = (u32::from_str_radix(h, 16), m.as_str()) {
                    names.insert(h, m.to_string());
                }
            }
            let liveries = match sixng_core::vehstickers::build(&ws, &names, po) {
                Ok(s) => s,
                Err(e) => json!({"error": format!("{e:#}")}),
            };
            out.print(&json!({"ok": true, "archive": a.id, "stats": v, "liveries": liveries, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::Stickers { out: po, textures, name, id } => {
            let t = Instant::now();
            if let Some(id) = id {
                let h = sixng_core::vehstickers::parse_texture_id(id).ok_or_else(|| anyhow::anyhow!("--id takes a 64-bit id in hex"))?;
                let (p, size) = sixng_core::vehstickers::sticker_png(&ws.game, h, &po.join("vehicles").join("stickers"))?;
                out.print(&json!({"ok": true, "png": p, "size": size, "seconds": t.elapsed().as_secs_f64()}));
            } else {
                let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
                let stats = sixng_core::vehstickers::export_stickers(&ws, po, *textures, re.as_ref())?;
                out.print(&json!({"ok": true, "stats": stats, "seconds": t.elapsed().as_secs_f64()}));
            }
        }
        Cmd::Ptfx { archive, name, out: po, sprites } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            use rayon::prelude::*;
            let cands: Vec<&sixng_core::scan::Entry> = ix.entries.iter().filter(|e| e.kind == Kind::RageObj && e.rtype.is_none()).collect();
            let mut found: Vec<(sixng_core::ptfx::PtfxDict, Option<serde_json::Value>)> = cands
                .par_iter()
                .filter_map(|e| {
                    let r = sixng_core::resource::Resource::load(&a.path, e).ok()?;
                    let info = sixng_core::drawable::describe(&r);
                    if !sixng_core::ptfx::is_ptfx(&info) {
                        return None;
                    }
                    let d = sixng_core::ptfx::describe(&e.id, e.usize, &info);
                    if let Some(re) = &re {
                        if !d.name.iter().chain(d.rules.iter()).any(|s| re.is_match(s)) {
                            return None;
                        }
                    }
                    let kf = po.as_ref().map(|_| json!({"keyframes": sixng_core::ptfx::keyframes(&r, &info), "rules": sixng_core::ptfx::rules(&r, &info)}));
                    Some((d, kf))
                })
                .collect();
            found.sort_by(|x, y| x.0.id.cmp(&y.0.id));
            if let Some(po) = po {
                let dir = po.join("ptfx").join(a.id.trim_end_matches(".rpf").replace(['/', '\\'], "_"));
                std::fs::create_dir_all(&dir)?;
                let set = sixng_core::ttpf::global(&ws.game);
                // hash -> frame counts of the animated particles that use it
                let mut wanted: std::collections::BTreeMap<u64, std::collections::BTreeSet<u32>> = Default::default();
                let mut docs: Vec<(String, serde_json::Value)> = Vec::new();
                for (d, kf) in &found {
                    let off = d.id.rsplit('@').next().unwrap_or("x").to_string();
                    let mut kf = kf.clone().unwrap_or_default();
                    // Sprite textures: texture_refs are texture-store hashes
                    // (237 of the 242 distinct values in data.rpf are in the vfx store).
                    if let Some(ps) = kf["rules"]["particles"].as_array_mut() {
                        for pt in ps {
                            let frames = pt["frames"].as_u64().map(|n| n as u32);
                            let refs = pt["texture_refs"].as_array().cloned().unwrap_or_default();
                            let sp: Vec<serde_json::Value> = refs
                                .iter()
                                .filter_map(|r| {
                                    let slot = r[0].as_u64()?;
                                    let hs = r[1].as_str()?;
                                    let h = u64::from_str_radix(hs, 16).ok()?;
                                    Some(match set.get(h) {
                                        Some((st, t)) => {
                                            if *sprites {
                                                let e = wanted.entry(h).or_default();
                                                if let Some(n) = frames {
                                                    e.insert(n);
                                                }
                                            }
                                            let store = st.path.strip_prefix(&ws.game).unwrap_or(&st.path).to_string_lossy().replace('\\', "/");
                                            json!({"slot": slot, "hash": hs, "store": store, "w": t.width, "h": t.height, "format": sixng_core::texture::dxgi_name(t.dxgi_format), "png": if *sprites { json!(format!("sprites/{hs}.png")) } else { serde_json::Value::Null }})
                                        }
                                        None => json!({"slot": slot, "hash": hs, "store": null}),
                                    })
                                })
                                .collect();
                            pt["sprites"] = json!(sp);
                        }
                    }
                    docs.push((off, json!({"dictionary": d, "keyframes": kf["keyframes"], "rules": kf["rules"], "rules_note": "effects[].events pair an emitter rule with a particle rule. Keyframe properties: id = joaat of the lower-cased `<class>:m_<member>KFP`, name where it resolved (all effect and emitter properties, about 70 % of behaviour ones; ptxu_Velocity:m_angleKFP is less certain), keys = [time 0..1, value vec4]; min/max pairs are separate properties or x/y of one. Scalars such as sizeScalar look like percentages (medians 70-100; unverified). Particle props are grouped by behaviour, with the behaviour class taken from its property names. particles[].keyframe_texture indexes `keyframes` (probably the particle shader's variables, not colour or size: those are the behaviour properties, colour in the two ptxu_Colour props with a `role`); particles[].sprites resolve particles[].texture_refs (slot offset, 64-bit texture-store hash) to textures in the vfx store: by format the slots hold flipbook atlases and colour sprites (BC7 / BC6H), masks (BC4), normal or lighting maps (BC5) and 4-pixel-high colour ramps (BC6H); the role of each slot is inferred from formats only. particles[].frames is the flipbook frame count (last frame id + 1, from the ptxu_AnimateTexture behaviour). With --sprites, each sprite of an animated particle gets grid_guess {cols, rows, score}: the grid (dividing the image evenly, cols x rows >= frames) under which consecutive frames differ least; score = adjacent / shuffled frame difference, about 0.1-0.25 on smoke and fire sheets, near 1 when the sheet holds random variants rather than an animation. The grid itself is not stored in the data."})));
                }
                let mut grids: std::collections::HashMap<(u64, u32), (u32, u32, f32)> = Default::default();
                if !wanted.is_empty() {
                    let sd = dir.join("sprites");
                    std::fs::create_dir_all(&sd)?;
                    use rayon::prelude::*;
                    let res: Vec<(u64, Result<Vec<(u32, (u32, u32, f32))>>)> = wanted
                        .par_iter()
                        .filter_map(|(&h, ns)| {
                            let (st, t) = set.get(h)?;
                            let p = sd.join(format!("{h:016x}.png"));
                            let r = st.data_ex(t).and_then(|(data, _)| sixng_core::ttpf::decode_rgba_slice(t, &data, 0, 0)).and_then(|(rgba, w, hh)| {
                                sixng_core::texture::save_png(&p, &rgba, w, hh)?;
                                Ok(ns.iter().filter_map(|&n| sixng_core::ptfx::flipbook_grid(&rgba, w, hh, n).map(|g| (n, g))).collect())
                            });
                            Some((h, r))
                        })
                        .collect();
                    let mut fails = Vec::new();
                    for (h, r) in res {
                        match r {
                            Ok(v) => grids.extend(v.into_iter().map(|(n, g)| ((h, n), g))),
                            Err(e) => fails.push(format!("{h:016x}: {e}")),
                        }
                    }
                    if !fails.is_empty() {
                        eprintln!("sprites not decoded: {}", fails.join("; "));
                    }
                }
                for (off, mut doc) in docs {
                    if let Some(ps) = doc["rules"]["particles"].as_array_mut() {
                        for pt in ps {
                            let Some(n) = pt["frames"].as_u64().map(|n| n as u32) else { continue };
                            if let Some(sp) = pt["sprites"].as_array_mut() {
                                for s in sp {
                                    let Some(h) = s["hash"].as_str().and_then(|x| u64::from_str_radix(x, 16).ok()) else { continue };
                                    if let Some(&(c, r, sc)) = grids.get(&(h, n)) {
                                        s["grid_guess"] = json!({"cols": c, "rows": r, "score": (sc * 100.0).round() / 100.0});
                                    }
                                }
                            }
                        }
                    }
                    sixng_core::atomic::write(dir.join(format!("{off}.json")), serde_json::to_vec_pretty(&doc)?)?;
                }
                sixng_core::atomic::write(dir.join("index.json"), serde_json::to_vec_pretty(&found.iter().map(|x| &x.0).collect::<Vec<_>>())?)?;
            }
            out.print(&json!({"ok": true, "archive": a.id, "count": found.len(), "dictionaries": found.iter().map(|x| &x.0).collect::<Vec<_>>()}));
        }
        Cmd::Daylight { weather, hour, var, rebuild } => {
            use sixng_core::daylight as dl;
            if *rebuild {
                let _ = std::fs::remove_file(dl::cache_path(&ws));
            }
            let t = dl::load_or_build(&ws)?;
            let hours = if hour.is_empty() { t.hours.clone() } else { hour.clone() };
            const VARS: [&str; 12] = ["light_dir_mult", "light_dir_col_r", "light_dir_col_g", "light_dir_col_b", "light_dir_sun_mult", "light_dir_moon_mult", "sky_scattering_sun_intensity_multiplier", "ambient_sky_intensity", "ambient_sky_color_mult_r", "ambient_sky_color_mult_g", "ambient_sky_color_mult_b", "postfx_exposure"];
            let mut rows = vec![];
            for w in t.weathers.iter().filter(|w| weather.is_empty() || weather.iter().any(|x| x.eq_ignore_ascii_case(&w.id))) {
                for &h in &hours {
                    let mut vals = serde_json::Map::new();
                    for k in VARS.iter().copied().chain(var.iter().map(String::as_str)) {
                        vals.insert(k.to_string(), json!(t.value(w, k, h)));
                    }
                    rows.push(json!({"weather": w.id, "hour": h, "vars": vals, "light": dl::light(&t, w, h)}));
                }
            }
            let weathers: Vec<_> = t.weathers.iter().map(|w| json!({"id": w.id, "type": w.kind, "cycle": w.cycle, "mods": w.mods, "cloud_cover": w.cloud_cover, "vars": w.vars.len()})).collect();
            out.print(&json!({"ok": true, "hours": t.hours, "ease": t.ease, "weathers": weathers, "rows": rows}));
        }
        Cmd::Timecycle { archive, name, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let d = sixng_core::timecycle::decode(&a.path, &entries)?;
            let pat = name.clone().unwrap_or_else(|| "arcade".to_string());
            let re = regex::RegexBuilder::new(&pat).case_insensitive(true).build()?;
            let sel = sixng_core::timecycle::select(&d.modifiers, &re);
            let re_clouds = regex::RegexBuilder::new(&pat).case_insensitive(true).build()?;
            let clouds: Vec<serde_json::Value> = d.clouds.pointer("/CustomCloudGroupList").and_then(|v| v.as_array()).map(|g| g.iter().filter(|x| re_clouds.is_match(x["Name"].as_str().unwrap_or(""))).cloned().collect()).unwrap_or_default();
            let summary = json!({
                "archive": a.id,
                "modifiers": d.modifiers.len(),
                "cycles": d.cycles.iter().map(|c| c["name"].clone()).collect::<Vec<_>>(),
                "hours": d.time["samples"].as_array().map(|s| s.iter().map(|x| x["hour"].clone()).collect::<Vec<_>>()),
                "files": d.files,
                "listed_missing": d.missing,
            });
            let selected = json!({"pattern": pat, "modifiers": sel, "custom_clouds": clouds});
            if let Some(po) = po {
                let dir = po.join("timecycle");
                std::fs::create_dir_all(&dir)?;
                let w = |f: &str, v: &serde_json::Value| -> Result<()> { Ok(sixng_core::atomic::write(dir.join(f), serde_json::to_vec_pretty(v)?)?) };
                w("modifiers.json", &json!(d.modifiers))?;
                w("cycles.json", &json!({"hours": summary["hours"], "time_samples": d.time, "cycles": d.cycles}))?;
                w("time_samples.json", &d.time)?;
                w("weather.json", &d.weather)?;
                w("custom_clouds.json", &d.clouds)?;
                w("variables.json", &sixng_core::timecycle::variables(&d))?;
                w("files.json", &summary)?;
                w("selected.json", &selected)?;
            }
            out.print(&json!({"ok": true, "summary": summary, "selected": selected}));
        }
        Cmd::Heightmap { archive, hmap, map, preview, check, out: po } => {
            use sixng_core::heightmap as hm;
            let a = ws.resolve(archive)?;
            if *hmap {
                let tiles = hm::load_hmaps(&ws, archive)?;
                if tiles.is_empty() {
                    anyhow::bail!("no PAMH height map in {}", a.id);
                }
                let mosaic = if tiles.len() == 1 {
                    let h = tiles[0].1.clone();
                    hm::HmapMosaic {
                        tile_size: [h.max[0] - h.min[0], h.max[1] - h.min[1]],
                        grid: [1, 1],
                        tiles: 1,
                        map: h,
                    }
                } else {
                    hm::stitch_hmaps(&tiles)?
                };
                let m = &mosaic.map;
                let mut res = json!({
                    "archive": a.id,
                    "format": "PAMH",
                    "tiles": mosaic.tiles,
                    "grid": mosaic.grid,
                    "tile_size_m": mosaic.tile_size,
                    "version": m.version,
                    "width": m.width,
                    "height": m.height,
                    "min": m.min,
                    "max": m.max,
                    "metres_per_pixel": m.cell(),
                    "metres_per_step": m.step(),
                    "stored_samples": m.stored,
                    "planes": ["max (upper envelope: rooftops/canopy/bridges)", "min (lower envelope: ground/seabed)"],
                });
                let (hi, lo) = m.to_height_maps();
                if let Some(dir) = check {
                    res["check_max"] = heightmap_check(&hi, dir)?;
                    res["check_min"] = heightmap_check(&lo, dir)?;
                }
                if let Some(po) = po {
                    let dir = po.join("heightmap");
                    std::fs::create_dir_all(&dir)?;
                    hm::write_png16(&hi, &dir.join("hmap_max.png"))?;
                    hm::write_png16(&lo, &dir.join("hmap_min.png"))?;
                    if *preview {
                        hm::write_hillshade(&hi, &dir.join("hmap_hillshade_max.png"))?;
                        hm::write_hillshade(&lo, &dir.join("hmap_hillshade_min.png"))?;
                    }
                    let mut j = res.clone();
                    j["image_max"] = json!("hmap_max.png");
                    j["image_min"] = json!("hmap_min.png");
                    j["image_rows"] = json!("north to south: pixel (c, r) centre = (min.x + (c + 0.5) * mpp.x, max.y - (r + 0.5) * mpp.y)");
                    j["height_from_png"] = json!(format!("z = {} + png / 65535 * {}", m.min[2], m.max[2] - m.min[2]));
                    j["height_scale_m"] = json!(m.max[2] - m.min[2]);
                    sixng_core::atomic::write(dir.join("hmap.json"), serde_json::to_vec_pretty(&j)?)?;
                    res["out"] = json!(dir);
                }
                out.print(&json!({"ok": true, "result": res}));
            } else {
                let maps = hm::load_all(&ws, archive)?;
                if maps.is_empty() {
                    anyhow::bail!("no MHIU height map in {}", a.id);
                }
                let pick = match map {
                    Some(i) if *i < maps.len() => *i,
                    Some(i) => anyhow::bail!("--map {i}: only {} height maps", maps.len()),
                    None => hm::best(&maps).unwrap(),
                };
                let desc = |id: &str, m: &hm::HeightMap| {
                    json!({
                        "entry": id, "version": m.version, "width": m.width, "height": m.height,
                        "min": m.min, "max": m.max, "metres_per_pixel": m.cell(),
                        "metres_per_step": m.step(), "fill": m.fill, "sea_level_m": m.z(m.fill),
                        "unknown_header_bytes": format!("{:02x}{:02x}{:02x}", m.unknown[0], m.unknown[1], m.unknown[2]),
                        "stored_samples": m.stored,
                    })
                };
                let list: Vec<serde_json::Value> = maps.iter().map(|(id, m)| desc(id, m)).collect();
                let (id, m) = &maps[pick];
                let mut res = json!({"archive": a.id, "maps": list, "selected": pick});
                if let Some(dir) = check {
                    res["check"] = heightmap_check(m, dir)?;
                }
                if let Some(po) = po {
                    let dir = po.join("heightmap");
                    std::fs::create_dir_all(&dir)?;
                    hm::write_png16(m, &dir.join("heightmap.png"))?;
                    if *preview {
                        hm::write_hillshade(m, &dir.join("hillshade.png"))?;
                    }
                    let mut j = desc(id, m);
                    j["image"] = json!("heightmap.png");
                    j["image_rows"] = json!("north to south: pixel (c, r) centre = (min.x + (c + 0.5) * mpp.x, max.y - (r + 0.5) * mpp.y)");
                    j["height_from_png"] = json!(format!("z = {} + png / 65535 * {}", m.min[2], m.max[2] - m.min[2]));
                    j["height_scale_m"] = json!(m.max[2] - m.min[2]);
                    if let Some(c) = res.get("check") {
                        j["check"] = c.clone();
                    }
                    sixng_core::atomic::write(dir.join("heightmap.json"), serde_json::to_vec_pretty(&j)?)?;
                    res["out"] = json!(dir);
                }
                out.print(&json!({"ok": true, "result": res}));
            }
        }
        Cmd::GameShapes { archive, bbox, component, all, out: po } => {
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let o = sixng_core::gameshapes::Options {
                archive: archive.clone(),
                bbox: bbox_arr,
                component: component.clone(),
                write_all_nodes: *all,
            };
            let r = sixng_core::gameshapes::export(&ws, po.as_deref(), &o)?;
            out.print(&json!({"ok": true, "result": r}));
        }
        Cmd::Pavement { archive, bbox, min_density, flag_bit, cross_region, graph, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::pavement::Filter {
                bbox: bbox_arr,
                min_density: *min_density,
                flag_bit: *flag_bit,
                cross_region_only: *cross_region,
            };
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::pavement::scan_archive(&a, &entries);
            if let Some(po) = po {
                let write_graph = *graph || bbox_arr.is_some();
                let r = sixng_core::pavement::export_dataset(&a.id, &ds, &filter, write_graph, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::pavement::summarize(&a.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Schedules { archive, bbox, name, role, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::pedschedules::Filter {
                bbox: bbox_arr,
                name: name.clone(),
                role: role.clone(),
            };
            let names = model_names(&ws);
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::pedschedules::scan_archive(&a, &entries, &names);
            if let Some(po) = po {
                let r = sixng_core::pedschedules::export_dataset(&a.id, &ds, &filter, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::pedschedules::summarize(&a.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Occluders { archive, bbox, boxes_only, models_only, glb, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::occluders::Filter {
                bbox: bbox_arr,
                boxes_only: *boxes_only,
                models_only: *models_only,
            };
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::occluders::scan_archive(&a, &entries);
            if let Some(po) = po {
                let write_glb = *glb || bbox_arr.is_some();
                let r = sixng_core::occluders::export_dataset(&a.id, &ds, &filter, write_glb, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::occluders::summarize(&a.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Scenarios { archive, bbox, flag, role, scenario, points, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::scenarios::Filter {
                bbox: bbox_arr,
                flag: flag.clone(),
                role: role.clone(),
                scenario: scenario.clone(),
            };
            let names = model_names(&ws);
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::scenarios::scan_archive(&a, &entries, &names);
            if let Some(po) = po {
                let write_pts = *points || bbox_arr.is_some() || flag.is_some() || role.is_some() || scenario.is_some();
                let r = sixng_core::scenarios::export_dataset(&a.id, &ds, &filter, write_pts, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::scenarios::summarize(&a.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::WorldEnv { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::world_env::decode_archive(&a.path, &entries)?;
            if let Some(po) = po {
                let r = sixng_core::world_env::export_dataset(&a.id, &ds, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::world_env::summarize(&a.id, &ds);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Probes { archive, bbox, exterior_only, interior_only, min_priority, glb, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse::<f32>()).collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::probes::Filter {
                bbox: bbox_arr,
                exterior_only: *exterior_only,
                interior_only: *interior_only,
                min_priority: *min_priority,
            };
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::probes::scan_archive(&a, &entries);
            if let Some(po) = po {
                let write_glb = *glb || bbox_arr.is_some();
                let r = sixng_core::probes::export_dataset(&a.id, &ds, &filter, write_glb, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::probes::summarize(&a.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Water { fog_px, height_px, shore_px, height_tiles, inland, pools, detail, out: po } => {
            for (n, v, max) in [("--fog-px", *fog_px, 128), ("--height-px", *height_px, 512), ("--shore-px", *shore_px, 256)] {
                if v == 0 || max % v != 0 {
                    anyhow::bail!("{n} {v}: must divide {max}");
                }
            }
            let o = sixng_core::water::Options { fog_px: *fog_px, height_px: *height_px, shore_px: *shore_px, height_tiles: *height_tiles, inland: *inland, pools: *pools, detail: *detail };
            let r = sixng_core::water::export(&ws, po.as_deref(), &o)?;
            out.print(&json!({"ok": true, "result": r}));
        }
        Cmd::WaterQuads { archive, common, bbox, sea_only, inland_only, glb, out: po } => {
            let lv = ws.resolve(archive)?;
            let lix = ws.load_index(&lv)?;
            let lentries: Vec<&sixng_core::scan::Entry> = lix.entries.iter().collect();
            let water_files = sixng_core::waterdata::scan_water_data(&lv, &lentries);
            let sim = match ws.resolve(common) {
                Ok(cm) => {
                    let cix = ws.load_index(&cm)?;
                    let centries: Vec<&sixng_core::scan::Entry> = cix.entries.iter().collect();
                    sixng_core::waterdata::decode_sim_configs(&cm.path, &centries)?
                }
                Err(_) => sixng_core::waterdata::WaterSimConfigs::default(),
            };
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s
                        .split(',')
                        .map(|x| x.trim().parse::<f32>())
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::waterdata::Filter {
                bbox: bbox_arr,
                sea_only: *sea_only,
                inland_only: *inland_only,
            };
            let ds = sixng_core::waterdata::Dataset { water_files, sim };
            if let Some(po) = po {
                let write_glb = *glb || bbox_arr.is_some();
                let r = sixng_core::waterdata::export_dataset(&lv.id, &ds, &filter, write_glb, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::waterdata::summarize(&lv.id, &ds, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Popzones { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let ds = sixng_core::popzones::scan_archive(&a, &entries);
            if let Some(po) = po {
                let r = sixng_core::popzones::export_dataset(&a.id, &ds, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::popzones::summarize(&a.id, &ds);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Carparks { archive, bbox, min_spaces, glb, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let files = sixng_core::carparks::scan_archive(&a, &entries);
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s
                        .split(',')
                        .map(|x| x.trim().parse::<f32>())
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::carparks::Filter { bbox: bbox_arr, min_spaces: *min_spaces };
            if let Some(po) = po {
                let write_glb = *glb || bbox_arr.is_some();
                let r = sixng_core::carparks::export_dataset(&a.id, &files, &filter, write_glb, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::carparks::summarize(&a.id, &files, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::Elevators { archive, bbox, min_stops, glb, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().collect();
            let files = sixng_core::elevators::scan_archive(&a, &entries);
            let bbox_arr = match bbox {
                Some(s) => {
                    let v: Vec<f32> = s
                        .split(',')
                        .map(|x| x.trim().parse::<f32>())
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|_| anyhow::anyhow!("--bbox expects minx,miny,maxx,maxy"))?;
                    if v.len() != 4 {
                        anyhow::bail!("--bbox expects 4 numbers: minx,miny,maxx,maxy");
                    }
                    Some([v[0], v[1], v[2], v[3]])
                }
                None => None,
            };
            let filter = sixng_core::elevators::Filter { bbox: bbox_arr, min_stops: *min_stops };
            if let Some(po) = po {
                let write_glb = *glb || bbox_arr.is_some();
                let r = sixng_core::elevators::export_dataset(&a.id, &files, &filter, write_glb, po)?;
                out.print(&json!({"ok": true, "result": r}));
            } else {
                let sum = sixng_core::elevators::summarize(&a.id, &files, &filter);
                out.print(&json!({"ok": true, "result": sum}));
            }
        }
        Cmd::SectorGrid { archive, entry, cell_m, out: po } => {
            use sixng_core::sectorgrid as sg;
            let mut grids = sg::load_all(&ws, archive)?;
            if grids.is_empty() {
                anyhow::bail!("no sector grid (PSO struct {:08x}) in {archive}", sg::RECORD);
            }
            let pick = match entry {
                Some(id) => grids.iter().position(|(i, _)| i == id || i.ends_with(&format!("@{}", id.trim_start_matches("0x")))).ok_or_else(|| anyhow!("--entry {id}: not a sector grid"))?,
                None => sg::largest(&grids).unwrap(),
            };
            let desc = |id: &str, g: &sg::SectorGrid| {
                json!({
                    "entry": id, "kind": g.kind(), "cell_m": g.cell_m, "records": g.sectors.len(),
                    "cells": g.cells().len(), "bundles": g.groups(), "map_groups": g.map_groups(),
                    "cell_range": g.cell_range().map(|r| json!({"min_x": r[0], "min_y": r[1], "max_x": r[2], "max_y": r[3]})),
                    "world_bounds_m": g.world_bounds().map(|(lo, hi)| json!({"min": lo, "max": hi})),
                    "nonzero_zero_field": g.sectors.iter().filter(|s| s.zero != 0).count(),
                    "nonzero_hash64": g.sectors.iter().filter(|s| s.hash64 != 0).count(),
                })
            };
            if let Some(c) = cell_m {
                grids[pick].1.cell_m = *c;
            }
            let (id, g) = &grids[pick];
            let mut summary = json!({
                "grids": grids.iter().map(|(i, g)| desc(i, g)).collect::<Vec<_>>(), "selected": pick,
                "cell_rule": "cell = floor(world / cell_m); cell (x, y) covers x*cell_m .. (x+1)*cell_m. cell_m is measured, not stored (see sectorgrid.rs)",
            });
            if let Some(po) = po {
                let dir = po.join("sector_grid");
                std::fs::create_dir_all(&dir)?;
                sixng_core::atomic::write(dir.join("sector_grid.csv"), sg::to_csv(g))?;
                sg::write_mask_png(g, &dir.join("sector_grid.png"))?;
                let mut j = desc(id, g);
                j["cell_rule"] = summary["cell_rule"].clone();
                j["image"] = json!("sector_grid.png");
                j["image_rows"] = json!("north to south: pixel (c, r) = cell (min_x + c, max_y - r)");
                j["sectors"] = serde_json::to_value(&g.sectors)?;
                sixng_core::atomic::write(dir.join("sector_grid.json"), serde_json::to_vec(&j)?)?;
                summary["out"] = json!(dir);
            }
            out.print(&json!({"ok": true, "result": summary}));
        }
        Cmd::Fonts { archive, name, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            use rayon::prelude::*;
            let movies: Vec<&sixng_core::scan::Entry> = ix.entries.iter().filter(|e| e.kind == Kind::Gfx).collect();
            let all: Vec<(String, sixng_core::gfxfont::Font)> = movies
                .par_iter()
                .flat_map_iter(|e| {
                    let fs = sixng_core::scan::read_entry(&a.path, e).ok().and_then(|b| sixng_core::gfxfont::fonts(&b).ok()).unwrap_or_default();
                    fs.into_iter().map(move |f| (e.id.clone(), f))
                })
                .collect();
            let mut best: std::collections::BTreeMap<String, (String, sixng_core::gfxfont::Font, usize)> = Default::default();
            for (id, f) in all {
                if f.glyphs.is_empty() || re.as_ref().is_some_and(|r| !r.is_match(&f.name)) {
                    continue;
                }
                let key = format!("{}{}{}", f.name, if f.bold { " bold" } else { "" }, if f.italic { " italic" } else { "" });
                let e = best.entry(key).or_insert((id.clone(), f.clone(), 0));
                e.2 += 1;
                if f.glyphs.len() > e.1.glyphs.len() {
                    e.0 = id;
                    e.1 = f;
                }
            }
            let dir = po.as_ref().map(|p| p.join("fonts"));
            if let Some(d) = &dir {
                std::fs::create_dir_all(d)?;
            }
            let mut list = Vec::new();
            for (key, (id, f, copies)) in &best {
                let file: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
                if let Some(d) = &dir {
                    sixng_core::atomic::write(d.join(format!("{file}.ttf")), sixng_core::gfxfont::to_ttf(f))?;
                    sixng_core::atomic::write(d.join(format!("{file}.typeface.json")), serde_json::to_vec(&sixng_core::gfxfont::to_typeface(f))?)?;
                }
                let sample: String = f.glyphs.iter().filter_map(|g| char::from_u32(g.code as u32)).take(48).collect();
                list.push(json!({"name": f.name, "bold": f.bold, "italic": f.italic, "file": file, "glyphs": f.glyphs.len(), "movie": id, "movies": copies, "chars": sample}));
            }
            if let Some(d) = &dir {
                sixng_core::atomic::write(d.join("fonts.json"), serde_json::to_vec_pretty(&list)?)?;
            }
            out.print(&json!({"ok": true, "archive": a.id, "movies": movies.len(), "count": list.len(), "fonts": list}));
        }
        Cmd::Scaleform { archive, name, summary, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let re = name.as_deref().map(|n| regex::RegexBuilder::new(n).case_insensitive(true).build()).transpose()?;
            use rayon::prelude::*;
            let entries: Vec<&sixng_core::scan::Entry> = ix.entries.iter().filter(|e| e.kind == Kind::Gfx).collect();
            let parsed: Vec<(String, Result<sixng_core::gfx::MovieInfo, String>)> = entries
                .par_iter()
                .map(|e| {
                    let res = sixng_core::scan::read_entry(&a.path, e)
                        .and_then(|b| sixng_core::gfx::parse(&b))
                        .map_err(|err| format!("{err:#}"));
                    (e.id.clone(), res)
                })
                .collect();
            let mut ok_count = 0usize;
            let mut failed = Vec::new();
            let mut all_packages: std::collections::BTreeSet<String> = Default::default();
            let mut unique_classes: std::collections::BTreeSet<String> = Default::default();
            let (mut total_classes, mut total_symbols, mut total_exports) = (0usize, 0usize, 0usize);
            let mut list = Vec::new();
            for (id, res) in parsed {
                match res {
                    Ok(info) => {
                        ok_count += 1;
                        let matched = re.as_ref().is_none_or(|r| {
                            info.root_class.as_deref().is_some_and(|s| r.is_match(s))
                                || info.packages.iter().any(|p| r.is_match(p))
                                || info.classes.iter().any(|c| r.is_match(&c.name))
                                || info.symbols.iter().any(|s| r.is_match(&s.name))
                                || info.exports.iter().any(|s| r.is_match(&s.name))
                        });
                        if !matched {
                            continue;
                        }
                        total_classes += info.classes.len();
                        total_symbols += info.symbols.len();
                        total_exports += info.exports.len();
                        for p in &info.packages {
                            all_packages.insert(p.clone());
                        }
                        for c in &info.classes {
                            unique_classes.insert(c.name.clone());
                        }
                        if *summary {
                            list.push(json!({
                                "id": id,
                                "root_class": info.root_class,
                                "magic": info.magic,
                                "version": info.version,
                                "width": info.width,
                                "height": info.height,
                                "frame_rate": info.frame_rate,
                                "frame_count": info.frame_count,
                                "packages": info.packages.len(),
                                "classes": info.classes.len(),
                                "symbols": info.symbols.len(),
                                "exports": info.exports.len(),
                            }));
                        } else {
                            list.push(json!({
                                "id": id,
                                "root_class": info.root_class,
                                "magic": info.magic,
                                "version": info.version,
                                "width": info.width,
                                "height": info.height,
                                "frame_rate": info.frame_rate,
                                "frame_count": info.frame_count,
                                "tag_count": info.tag_count,
                                "packages": info.packages,
                                "classes": info.classes,
                                "symbols": info.symbols,
                                "exports": info.exports,
                            }));
                        }
                    }
                    Err(e) => failed.push(json!({"id": id, "error": e})),
                }
            }
            let payload = json!({
                "ok": failed.is_empty(),
                "archive": a.id,
                "movies": entries.len(),
                "parsed": ok_count,
                "failed": failed.len(),
                "matched": list.len(),
                "totals": {
                    "classes": total_classes,
                    "unique_classes": unique_classes.len(),
                    "packages": all_packages.len(),
                    "symbols": total_symbols,
                    "exports": total_exports,
                },
                "packages": all_packages,
                "list": list,
                "errors": failed,
            });
            if let Some(p) = po {
                let dir = p.join("scaleform");
                std::fs::create_dir_all(&dir)?;
                sixng_core::atomic::write(dir.join("movies.json"), serde_json::to_vec_pretty(&payload)?)?;
            }
            out.print(&payload);
        }
        Cmd::Movies { archive, out: po, extract, only, name } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let mut movies = sixng_core::bink::scan(&a.path, &pr)?;
            let (with_id, named) = sixng_core::bink::resolve_names(&ws.game, &ws.work, &a.path, &mut movies);
            let dir = po.join("movies");
            std::fs::create_dir_all(&dir)?;
            let pick: Option<Vec<String>> = only.as_ref().map(|s| s.split(',').map(|x| x.trim().trim_start_matches("0x").to_ascii_lowercase()).filter(|x| !x.is_empty()).collect());
            let name_re = name.as_deref().map(|pat| regex::RegexBuilder::new(pat).case_insensitive(true).build()).transpose()?;
            let mut written = Vec::new();
            if *extract {
                for m in &movies {
                    if pick.as_ref().is_some_and(|p| !p.contains(&m.offset_hex)) {
                        continue;
                    }
                    if let Some(re) = &name_re {
                        let hay = m.name.as_deref().unwrap_or(&m.offset_hex);
                        if !re.is_match(hay) && !re.is_match(&m.offset_hex) {
                            continue;
                        }
                    }
                    let dest = match &m.name {
                        Some(rel) => {
                            let mut p = dir.clone();
                            for seg in rel.split('/').filter(|s| !s.is_empty() && *s != "." && *s != "..") {
                                p.push(seg);
                            }
                            if let Some(parent) = p.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            p
                        }
                        None => dir.join(format!("{}_{}x{}.bk2", m.offset_hex, m.width, m.height)),
                    };
                    sixng_core::bink::extract(&a.path, m, &dest)?;
                    written.push(dest);
                }
            }
            let total: u64 = movies.iter().map(|m| m.size).sum();
            let secs: f64 = movies.iter().map(|m| m.seconds).sum();
            let mut categories: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
            for m in &movies {
                if let Some(c) = &m.category {
                    *categories.entry(c.clone()).or_insert(0) += 1;
                }
            }
            let file = dir.join("movies.json");
            sixng_core::atomic::write(&file, serde_json::to_vec_pretty(&json!({
                "note": "Bink videos carved from the archive by their headers (4 KiB aligned). When the RPF9 table of contents and BINK_FILE XMLs are available, each entry's file id, relative path and category are attached. Frames are not decoded; the .bk2 files play in any Bink 2 player.",
                "archive": a.id, "count": movies.len(), "with_file_id": with_id, "named": named, "categories": categories, "bytes": total, "seconds": secs, "movies": movies,
            }))?)?;
            let bad = movies.iter().filter(|m| !m.frame_table_ok).count();
            out.print(&json!({"ok": true, "archive": a.id, "movies": movies.len(), "with_file_id": with_id, "named": named, "categories": categories, "frame_table_not_checked": bad, "bytes": total, "minutes": secs / 60.0, "extracted": written.len(), "file": file, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::InteriorEntities { archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let metas: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Resource && e.sub == "7a").collect();
            let t = Instant::now();
            let v = sixng_core::interiorents::build(&ws, &a, &metas, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "stats": v, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::LodLinks { archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let metas: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Resource && e.sub == "7a").collect();
            let t = Instant::now();
            let v = sixng_core::lodlinks::build(&ws, &a, &metas, pr)?;
            out.print(&json!({"ok": true, "archive": a.id, "stats": v, "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::PedVariations { ids, archive } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let tu = sixng_core::texusers::TexUsers::load(&sixng_core::texusers::path(&ws))?;
            let pre = sixng_core::wardrobe::prefixes(ix.entries.iter().filter(|e| e.kind == Kind::RageObj).filter_map(|e| e.name.as_deref()));
            // per-model variation lists (PSO files holding struct a5ea6310)
            let mut lists = std::collections::HashMap::new();
            for e in ix.entries.iter().filter(|e| e.kind == Kind::Pso) {
                let Ok(b) = sixng_core::scan::read_entry(&a.path, e) else { continue };
                let tag = 0xa5ea_6310u32;
                if !b.windows(4).any(|w| w == tag.to_le_bytes() || w == tag.to_be_bytes()) {
                    continue;
                }
                if let Some(p) = sixng_core::pso::parse(&b) {
                    lists.extend(sixng_core::wardrobe::variation_lists(&p.to_json()));
                }
            }
            // dirt / blood presets from common.rpf's graphics definitions, if indexed
            let dirt = ws
                .resolve("common")
                .ok()
                .and_then(|ca| {
                    let cix = ws.load_index(&ca).ok()?;
                    cix.entries.iter().filter(|e| e.kind == Kind::Xml).find_map(|e| {
                        let b = sixng_core::scan::read_entry(&ca.path, e).ok()?;
                        let s = String::from_utf8_lossy(&b);
                        s.contains("<CGraphicsDefinitionsData>").then(|| sixng_core::wardrobe::dirt_presets(&s))
                    })
                })
                .unwrap_or_default();
            // layered-material presets (`sixng materials`), if built
            let presets = sixng_core::matlib::Index::load(&ws);
            let mut res = serde_json::Map::new();
            for id in ids {
                let off = id.rsplit('@').next().unwrap_or(id).trim_start_matches("0x");
                let off = u64::from_str_radix(off, 16).map_err(|_| anyhow::anyhow!("bad offset {id}"))?;
                let e = ix.entries.iter().find(|e| e.off == off).ok_or_else(|| anyhow::anyhow!("no entry at {off:x}"))?;
                let r = sixng_core::resource::Resource::load_meta(&a.path, e)?;
                let m = sixng_core::meta7a::Meta::parse(&r).ok_or_else(|| anyhow::anyhow!("not a meta resource"))?;
                let vs = sixng_core::wardrobe::variations(&m, &pre, &tu, &a.id);
                let vs: Vec<_> = vs
                    .iter()
                    .map(|v| {
                        let mut d: Vec<&str> = v.parts.iter().filter_map(|p| p.drawable.as_deref()).collect();
                        d.dedup();
                        let remap: Vec<String> = v.parts.iter().flat_map(|p| p.tex_remap.iter().map(|(a, b)| format!("{a}={b}"))).collect();
                        let mut tints: Vec<String> = v.parts.iter().filter_map(|p| Some(format!("{}={}", p.drawable.as_deref()?, p.tint.as_ref()?.spec))).collect();
                        tints.dedup();
                        // per drawable: the preset and its sub-materials' base colours (sRGB rrggbb, null = none)
                        let pc: serde_json::Map<String, serde_json::Value> = v
                            .parts
                            .iter()
                            .filter_map(|p| {
                                let (d, pr) = (p.drawable.as_deref()?, p.preset.as_deref()?);
                                let cols = presets.as_ref()?.colours(pr)?;
                                Some((d.to_string(), json!({"preset": pr, "sub_materials": cols.iter().map(|c| c.map(|c| format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2]))).collect::<Vec<_>>()})))
                            })
                            .collect();
                        let dv: serde_json::Map<String, serde_json::Value> = v.parts.iter().flat_map(|p| p.tags.values().flatten()).filter_map(|w| dirt.get(w).map(|d| (w.clone(), d.clone()))).collect();
                        let listed = u32::from_str_radix(&v.id, 16).ok().and_then(|i| lists.get(&i)).map(|&(m, c, s)| json!({"model": format!("{m:08x}"), "outfit_type": format!("{c:08x}"), "scale": s}));
                        json!({"id": v.id, "scale": v.scale, "listed": listed, "tags": v.tags, "parts": d.iter().map(|n| format!("^{n}$")).collect::<Vec<_>>().join(","), "tex_remap": remap.join(","), "tints": tints.join(","), "dirt": dv, "preset_colours": pc, "items": v.parts})
                    })
                    .collect();
                res.insert(e.id.clone(), json!(vs));
            }
            out.print(&serde_json::Value::Object(res));
        }
        Cmd::ScriptDocs { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let sel: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Pso).collect();
            let t = Instant::now();
            let (ok, bad) = sixng_core::scriptdoc::export(&a, &sel, po)?;
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "documents": ok, "other": bad, "seconds": t.elapsed().as_secs_f64(), "out": po.join("script_docs")}));
        }
        Cmd::AudioMeta { archive, out: po } => {
            let a = ws.resolve(archive)?;
            let ix = ws.load_index(&a)?;
            let sel: Vec<_> = ix.entries.iter().filter(|e| e.kind == Kind::Bin).collect();
            let t = Instant::now();
            // The archive's audio index, if scanned, links sounds to streams.
            let aix = sixng_core::audio::load_index(&ws.work, &a.id).ok();
            let banks: Vec<(u64, std::collections::HashSet<u32>)> = aix.as_ref().map(|ix| ix.banks.iter().map(|b| (b.off, b.streams.iter().map(|s| s.id).collect())).collect()).unwrap_or_default();
            let sizes: Vec<(u64, u64)> = aix.as_ref().map(|ix| ix.banks.iter().map(|b| (b.off, b.size)).collect()).unwrap_or_default();
            let (ok, bad, containers, list, objects, voices) = sixng_core::audiometa::export(&a, &sel, &banks, &sizes, po)?;
            // speech voices: which bank holds each voice's takes of a context, for `dialogue-links`
            let speech = if voices.is_empty() {
                None
            } else {
                sixng_core::audiometa::save_voices(&ws.work, &a.id, &voices)?;
                Some(json!({"voices": voices.len(), "contexts": voices.values().map(|c| c.len()).sum::<usize>(), "file": sixng_core::audiometa::voices_path(&ws.work, &a.id)}))
            };
            // which container (bank name hash) each bank holds, for `sixng audio`
            let named = if containers.is_empty() {
                None
            } else {
                sixng_core::audiometa::save_containers(&ws.work, &a.id, &containers)?;
                sixng_core::audiometa::save_groups(&ws.work, &a.id, &sixng_core::audiometa::bank_groups(&list))?;
                sixng_core::audiometa::save_objects(&ws.work, &a.id, &objects)?;
                let c = sixng_core::audiometa::bank_container(&containers);
                // bank names into the name dictionary (needs `sixng names` first)
                let streams: std::collections::BTreeMap<u64, Vec<u32>> = aix.as_ref().map(|ix| ix.banks.iter().map(|b| (b.off, b.streams.iter().map(|s| s.id).collect())).collect()).unwrap_or_default();
                let names = match sixng_core::names::add_bank_names(&ws.work, &a.id, &c, &streams) {
                    Ok(r) => r,
                    Err(e) => json!({"error": e.to_string()}),
                };
                Some(json!({"banks": c.len(), "from_sounds": containers.values().filter(|m| m.values().any(|n| *n > 0)).count(), "bank_list_entries": list.len(), "names": names, "file": sixng_core::audiometa::containers_path(&ws.work, &a.id)}))
            };
            out.print(&json!({"ok": true, "archive": a.id, "scanned": sel.len(), "decoded": ok, "failed": bad, "linked_to_banks": !banks.is_empty(), "bank_containers": named, "speech_voices": speech, "seconds": t.elapsed().as_secs_f64(), "out": po.join("audio_meta")}));
        }
        Cmd::Radio { archive, out: po, station, music_only } => {
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let mut cat = sixng_core::radio::extract_from_archive(&ws.game, &ws.work, &a)?;
            if *music_only {
                for st in &mut cat.stations {
                    for tl in &mut st.tracklists {
                        tl.tracks.retain(|tr| tr.title_key.is_some());
                    }
                    st.tracklists.retain(|tl| !tl.tracks.is_empty());
                }
                for tl in &mut cat.orphan_tracklists {
                    tl.tracks.retain(|tr| tr.title_key.is_some());
                }
                cat.orphan_tracklists.retain(|tl| !tl.tracks.is_empty());
            }
            if let Some(pat) = station.as_deref() {
                let re = regex::RegexBuilder::new(pat).case_insensitive(true).build()?;
                cat.stations.retain(|st| {
                    st.display_name.as_deref().is_some_and(|s| re.is_match(s))
                        || st.name.as_deref().is_some_and(|s| re.is_match(s))
                        || re.is_match(&st.hash)
                });
                cat.orphan_tracklists.clear();
            }
            let dir = po.join("radio");
            std::fs::create_dir_all(&dir)?;
            let file = dir.join("radio.json");
            sixng_core::atomic::write(&file, serde_json::to_vec_pretty(&cat)?)?;
            out.print(&json!({
                "ok": true,
                "archive": a.id,
                "stations_shown": cat.stations.len(),
                "summary": cat.summary,
                "file": file,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        Cmd::Audio { archive, rescan, min_seconds, limit } => {
            use sixng_core::audio;
            let a = ws.resolve(archive)?;
            let t = Instant::now();
            let ix = match (rescan, audio::load_index(&ws.work, &a.id)) {
                (false, Ok(ix)) => ix,
                _ => {
                    let ix = audio::scan(&a.path, &a.id, pr)?;
                    audio::save_index(&ws.work, &ix)?;
                    ix
                }
            };
            let mut layouts = std::collections::BTreeMap::<String, usize>::new();
            let mut codecs = std::collections::BTreeMap::<String, usize>::new();
            let mut secs = 0.0;
            for s in ix.banks.iter().flat_map(|b| &b.streams) {
                *layouts.entry(s.layout.clone()).or_default() += 1;
                if s.layout != "none" {
                    *codecs.entry(format!("{}", s.codec)).or_default() += 1;
                    secs += s.seconds();
                }
            }
            // bank names: each bank's container hash (from `audio-meta`) and
            // its name where the dictionary has one
            let containers = sixng_core::audiometa::load_containers(&ws.work, &a.id).map(|c| sixng_core::audiometa::bank_container(&c)).unwrap_or_default();
            let bank_name = |off: u64| containers.get(&off).map(|h| (format!("{h:08x}"), sixng_core::names::lookup(*h, sixng_core::names::Ctx::Audio)));
            let named = ix.banks.iter().filter(|b| bank_name(b.off).is_some_and(|(_, n)| n.is_some())).count();
            // stream names recovered by `audio-meta` / `names`
            let stream_names = sixng_core::names::all_stream_names(&ws.work, &ix);
            let list: Vec<_> = ix
                .banks
                .iter()
                .filter(|b| b.streams.iter().any(|s| s.layout != "none" && s.seconds() >= *min_seconds))
                .take(if *limit == 0 { usize::MAX } else { *limit })
                .map(|b| {
                    let (container, name) = bank_name(b.off).map_or((None, None), |(c, n)| (Some(c), n));
                    json!({"bank": format!("{:x}", b.off), "container": container, "name": name, "size": b.size, "seconds": b.seconds(), "streams": b.streams.iter().enumerate().filter(|(_, s)| s.layout != "none" && s.seconds() >= *min_seconds).map(|(i, s)| json!({"index": i, "id": format!("{:08x}", s.id), "name": stream_names.get(&b.off).and_then(|m| m.get(&s.id)), "name_from": if b.names.contains_key(&s.id) { Some("stored") } else { stream_names.get(&b.off).and_then(|m| m.get(&s.id)).map(|_| "search") }, "hash": stream_names.get(&b.off).and_then(|m| m.get(&s.id)).map(|n| format!("{:08x}", sixng_core::meta7a::joaat(n))), "seconds": s.seconds(), "samples": s.samples, "rate": s.rate, "codec": s.codec, "channels": s.channels, "layout": s.layout})).collect::<Vec<_>>()})
                })
                .collect();
            out.print(&json!({"ok": true, "archive": a.id, "index": audio::index_path(&ws.work, &a.id), "banks": ix.banks.len(), "banks_with_container": ix.banks.iter().filter(|b| containers.contains_key(&b.off)).count(), "banks_named": named, "streams_named": stream_names.values().map(|m| m.len()).sum::<usize>(), "streams_by_layout": layouts, "codec_bytes": codecs, "total_seconds": secs, "list": list, "seconds": t.elapsed().as_secs_f64(), "note": ix.note}));
        }
        Cmd::AudioExport { archive, bank, stream, format, out: dir, min_seconds, all } => {
            use sixng_core::audio;
            let a = ws.resolve(archive)?;
            let ix = audio::load_index(&ws.work, &a.id)?;
            if !["opus", "wav", "both", "awc"].contains(&format.as_str()) {
                bail!("--format must be opus, wav, both or awc");
            }
            let banks: Vec<&audio::Bank> = match bank {
                Some(h) => {
                    let off = u64::from_str_radix(h.trim_start_matches("0x"), 16)?;
                    vec![ix.banks.iter().find(|b| b.off == off).ok_or_else(|| anyhow!("no bank at {off:#x}"))?]
                }
                None if *all => ix.banks.iter().collect(),
                None => bail!("give --bank <hex> or --all"),
            };
            let sid = stream.as_ref().map(|h| u32::from_str_radix(h.trim_start_matches("0x"), 16)).transpose()?;
            let t = Instant::now();
            let (mut files, mut errors) = (Vec::new(), Vec::new());
            for (i, b) in banks.iter().enumerate() {
                pr("export", i as u64, banks.len() as u64);
                let bytes = audio::read_bank(&a.path, b)?;
                if format == "awc" {
                    std::fs::create_dir_all(dir)?;
                    let p = dir.join(format!("{:x}.awc", b.off));
                    sixng_core::atomic::write(&p, &bytes)?;
                    files.push(p.display().to_string());
                    continue;
                }
                for s in &b.streams {
                    if sid.map_or(false, |x| x != s.id) || s.layout == "none" || s.seconds() < *min_seconds {
                        continue;
                    }
                    match audio::export_stream(&bytes, b, s, dir, format) {
                        Ok(f) => files.extend(f),
                        Err(e) => errors.push(e.to_string()),
                    }
                }
            }
            pr("export", banks.len() as u64, banks.len() as u64);
            out.print(&json!({"ok": true, "files": files.len(), "first": files.iter().take(20).collect::<Vec<_>>(), "errors": errors.len(), "first_errors": errors.iter().take(10).collect::<Vec<_>>(), "seconds": t.elapsed().as_secs_f64()}));
        }
        Cmd::RawDecode { .. } => unreachable!("handled before game_root"),
        Cmd::Inspect { id } => {
            let (aid, _) = id.rsplit_once('@').ok_or_else(|| anyhow!("id must be <archive>@<hexoffset>"))?;
            let a = ws.resolve(aid)?;
            let ix = ws.load_index(&a)?;
            let (e, member) = export::ModelResolver::new(&ix.entries).resolve(&ix.entries, &id)?;
            let selected = member.map(|name| export::member_entry(e, name)).transpose()?;
            let e = selected.as_ref().unwrap_or(e);
            let mut v = entry_json(e, true);
            if matches!(e.kind, Kind::RageObj | Kind::Resource) {
                let r = sixng_core::resource::Resource::load(&a.path, e)?;
                if e.rtype.as_deref() == Some("txd") {
                    v["textures"] = json!(sixng_core::texture::find_textures(&r));
                } else {
                    let mut info = sixng_core::drawable::describe(&r);
                    if let Some(name) = member {
                        sixng_core::drawable::select_member(&r, &mut info, name)?;
                    }
                    v["drawable"] = json!(info);
                }
            } else {
                let data = sixng_core::scan::read_entry(&a.path, e)?;
                v["head_hex"] = json!(sixng_core::rpf9::hex(&data[..data.len().min(64)]));
            }
            out.print(&json!({"ok": true, "entry": v}));
        }
    }
    Ok(())
}

type TocVisit<'a> = dyn FnMut(&mut dyn sixng_core::rpf9toc::ArchiveCipher, &mut std::fs::File, u64, &sixng_core::rpf9toc::Toc, &[sixng_core::rpf9toc::FileEntry]) -> Result<()> + 'a;

/// Visit the table of contents at `base` and those of the archives stored
/// inside it. An archive without a known entry column is visited with no
/// entries.
fn toc_walk(cipher: &mut dyn sixng_core::rpf9toc::ArchiveCipher, f: &mut std::fs::File, base: u64, visit: &mut TocVisit) -> Result<()> {
    use sixng_core::rpf9toc;
    let toc = rpf9toc::open_toc(cipher, f, base).map_err(|e| anyhow!("table of contents at {base:#x}: {e:#}"))?;
    let entries = if toc.has_entries() { toc.files()? } else { Vec::new() };
    visit(cipher, f, base, &toc, &entries)?;
    for off in rpf9toc::nested_archives(f, base, &entries) {
        toc_walk(cipher, f, base + off, visit)?;
    }
    Ok(())
}

fn apply_look_part_to_export_opts(
    eo: &mut ExportOptions,
    game_root: &std::path::Path,
    key: &str,
    p: &sixng_core::pedlook::LookPart,
) {
    let key_low = key.to_ascii_lowercase();
    for (from, to) in &p.tex_remap {
        if let (Ok(k), Ok(v)) = (u64::from_str_radix(from, 16), u64::from_str_radix(to, 16)) {
            eo.tex_remap.entry(k).or_insert(v);
        }
    }
    let skin_part = matches!(p.slot.as_str(), "head" | "body upper" | "body lower")
        || sixng_core::pedlook::is_skin_insert(&p.slot);
    if !p.skins.is_empty() {
        let src: &[(String, String)] = if skin_part || p.preset.is_none() { &p.skins } else { &p.skins[..1] };
        let pairs: Vec<(u64, u64)> = src
            .iter()
            .filter_map(|(a, n)| Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(n, 16).unwrap_or(0))))
            .filter(|&(a, _)| {
                if skin_part {
                    true
                } else if matches!(a, 0x2e67_9672_2388_9f9d | 0xd228_8f45_8ac8_c7e2) {
                    false
                } else if p.preset.is_some() {
                    sixng_core::ttpf::global(game_root)
                        .get(a)
                        .is_some_and(|(_, t)| sixng_core::clothskin::is_srgb_format(t.dxgi_format) && t.width > 8 && t.height > 8)
                } else {
                    true
                }
            })
            .collect();
        if !pairs.is_empty() {
            eo.part_skins.entry(key_low.clone()).or_insert(pairs);
        }
    }
    if !p.decorations.is_empty() {
        eo.part_decorations
            .entry(key_low.clone())
            .or_insert_with(|| p.decorations.iter().filter_map(|n| u32::from_str_radix(n, 16).ok()).collect());
    }
    if (!p.decorations.is_empty() || !p.skin_overlays.is_empty()) && eo.skin_tone == 0 {
        if let Some(t) = p.skin_tone.as_deref().and_then(|t| u32::from_str_radix(t, 16).ok()) {
            eo.skin_tone = t;
        }
    }
    if p.preset_colours.iter().any(|c| c.is_some()) {
        eo.part_colours.entry(key_low.clone()).or_insert_with(|| p.preset_colours.clone());
        if let Some(h) = p.preset.as_deref().and_then(|h| u32::from_str_radix(h, 16).ok()) {
            eo.part_presets.entry(key_low.clone()).or_insert(h);
        }
    } else if let Some(c) = p.colour {
        eo.part_flat_colours.entry(key_low.clone()).or_insert([c[1], c[2], c[3]]);
    }
    if let Some((pal, t)) = p.tint.as_ref().and_then(|t| Some((u32::from_str_radix(&t.palette, 16).ok()?, t))) {
        eo.ped_tints.entry(key_low).or_insert((pal, t.rows));
    }
}

fn export_standalone_hair(
    ws: &export::Workspace,
    a: &sixng_core::game::ArchiveInfo,
    ix: &sixng_core::scan::ArchiveIndex,
    sel: &[&sixng_core::scan::Entry],
    items: &[export::ExportedItem],
    applied_guids: &std::collections::HashMap<String, String>,
    oa: &OutArgs,
) -> Result<Vec<serde_json::Value>> {
    let hair_mesh_req: Option<(sixng_core::hairexport::HairMeshStyle, f32)> = match (oa.hair_mesh, oa.hair_ribbons) {
        (Some(style), Some(mm)) => Some((style, mm)),
        (Some(style), None) => Some((style, 0.0)),
        (None, Some(mm)) => Some((sixng_core::hairexport::HairMeshStyle::Ribbons, mm)),
        (None, None) => None,
    };
    let want_any = oa.hair || oa.hair_abc || hair_mesh_req.is_some();
    if !want_any || sel.is_empty() {
        return Ok(Vec::new());
    }
    let is_packs = a.id.eq_ignore_ascii_case("packs.rpf") || a.id.eq_ignore_ascii_case("packs");
    let loaded_packs = if is_packs {
        None
    } else {
        let pa = ws.resolve("packs")?;
        let pix = ws.load_index(&pa)?;
        Some((pa, pix))
    };
    let (pa, pix) = match &loaded_packs {
        Some((pa, pix)) => (pa, pix),
        None => (a, ix),
    };
    let links = sixng_core::hairlink::get(&ws.work, pa, &pix.entries).map_err(|e| anyhow!(e))?;
    let raw_tables = sixng_core::hairtables::load_or_build(ws, pa)
        .map_err(|e| eprintln!("--hair: strand tables not read: {e:#}"))
        .ok();
    let tables = raw_tables.as_ref().map(sixng_core::hairtone::StrandData::from_json);
    let asset_sets = sixng_core::hairsets::get(&ws.work, pa, &pix.entries);
    let cat = sixng_core::groom::catalog_cached(&ws.work, pa, &pix.entries)?;
    let o = sixng_core::hairexport::Options {
        density: oa.hair_density,
        max_strands: oa.hair_max,
        points: oa.hair_points,
        guides: !oa.hair_no_guides,
        settle: !oa.hair_no_settle,
    };
    let baked_rig = matches!(
        oa.rig,
        sixng_core::outfit::RigMode::Simple | sixng_core::outfit::RigMode::BakedHelpers
    );
    let mut reports = Vec::new();
    for (e, item) in sel.iter().zip(items.iter()) {
        if item.status != "ok" && item.status != "skipped" {
            continue;
        }
        let Some(dname) = e.name.as_deref() else { continue };
        let dname_lo = dname.to_ascii_lowercase();
        let Some(link) = links
            .by_placeholder(&dname_lo)
            .filter(|l| l.confidence >= 0.5 && !l.grooms.is_empty())
        else {
            continue;
        };
        let grooms = links.uncontested(link);
        if grooms.is_empty() {
            continue;
        }
        let model_dir = oa
            .out
            .join("models")
            .join(sixng_core::game::index_stem(&a.id))
            .join(export::export_base_name(e));
        let glb_path = item
            .files
            .iter()
            .find(|f| f.ends_with(".glb") && !f.ends_with(".hair.glb"))
            .map(|f| oa.out.join(f))
            .filter(|p| p.is_file())
            .or_else(|| {
                ["model.glb", "model_lod0.glb", "model_lod1.glb", "model_lod2.glb", "model_lod3.glb"]
                    .iter()
                    .map(|n| model_dir.join(n))
                    .find(|p| p.is_file())
            });
        let Some(glb_path) = glb_path else { continue };
        let glb_bytes = std::fs::read(&glb_path)?;
        let glb_dir = glb_path.parent();
        let guid = applied_guids.get(&dname_lo).map(String::as_str);
        let (colour, pset, params, garment_surface_tint) =
            sixng_core::hairexport::garment_fur_sets(asset_sets, guid, &link.placeholder, tables.as_ref());
        let active_skin_tint = garment_surface_tint
            .then(|| sixng_core::hairexport::SkinTint::from_glb_in(&glb_bytes, glb_dir, None))
            .flatten();
        let surface_deform = baked_rig
            .then(|| sixng_core::hairexport::SurfaceDeform::from_drawable_and_glb(a, e, &glb_bytes, ""))
            .flatten();
        let ribbon_skeleton = if hair_mesh_req.is_some() {
            sixng_core::hairexport::glb_skeleton(&glb_bytes)
        } else {
            Vec::new()
        };
        let ribbon_skel_has_pose = ribbon_skeleton.iter().any(|j| j.pose.is_some());
        let slot = sixng_core::pedlook::slot_of(&link.placeholder);
        let mut mat_maps: std::collections::HashMap<u64, Option<sixng_core::groom::MatMap>> =
            std::collections::HashMap::new();
        let (mut prims, mut ribbon_prims, mut rows) = (Vec::new(), Vec::new(), Vec::new());
        for off in &grooms {
            let mut g = sixng_core::groom::load(pa, &pix.entries, *off)?;
            let body_shape_deformed = surface_deform.as_ref().is_some_and(|sd| sd.deform_groom(&mut g));
            let bones = cat.iter().find(|c| c.off == *off).map(|c| c.bones.clone()).unwrap_or_default();
            let piece_name = format!("{}_{off:x}", slot.replace(' ', "_"));
            let mut ex = json!({
                "slot": slot,
                "placeholder": link.placeholder,
                "groom": format!("{off:x}"),
                "bones": bones,
                "garment_fur": true,
                "surface_mesh": link.placeholder,
            });
            if let Some((c, set)) = &colour {
                ex["colour_set"] = json!(format!("{set:08x}"));
                ex["colour_source"] = json!(match (c, active_skin_tint.is_some()) {
                    (sixng_core::hairexport::HairColour::Set(_), true) => "strand tables + garment albedo",
                    (sixng_core::hairexport::HairColour::Set(_), false) => "strand tables",
                    (sixng_core::hairexport::HairColour::Presets(_), _) => "item presets",
                });
            } else if active_skin_tint.is_some() {
                ex["colour_source"] = json!("garment albedo");
            }
            if active_skin_tint.is_some() {
                ex["tint_weight"] = json!(g.tint_weight);
            }
            if let (Some(n), Some(_)) = (pset, params) {
                ex["param_set"] = json!(format!("{n:08x}"));
            }
            let mat_map = if g.mat_map != 0 {
                mat_maps
                    .entry(g.mat_map)
                    .or_insert_with(|| sixng_core::groom::MatMap::load(&ws.game, g.mat_map))
                    .as_ref()
            } else {
                None
            };
            if mat_map.is_some() {
                ex["mat_map"] = json!(format!("{:016x}", g.mat_map));
                ex["mat_map_source"] = json!("groom");
            }
            if body_shape_deformed {
                ex["body_shape_deformed"] = json!(true);
            }
            let ribbon_opts = hair_mesh_req.map(|(style, mm)| sixng_core::hairexport::RibbonOptions {
                half_width_m: (mm > 0.0).then_some(mm * 0.001),
                style,
                max_triangles: 0,
                skeleton: &ribbon_skeleton,
                fallback_bones: &bones,
                skeleton_has_pose: ribbon_skel_has_pose,
            });
            let (p, rp, mut sum) = sixng_core::hairexport::piece_with_ribbons(
                &g,
                &piece_name,
                &o,
                colour.as_ref().map(|c| &c.0),
                active_skin_tint.as_ref(),
                params,
                None,
                None,
                mat_map,
                None,
                ribbon_opts.as_ref(),
                ex,
            );
            sum["colour_set"] = json!(colour.as_ref().map(|c| format!("{:08x}", c.1)));
            sum["slot"] = json!(slot);
            sum["placeholder"] = json!(link.placeholder);
            sum["confidence"] = json!(link.confidence);
            if body_shape_deformed {
                sum["body_shape_deformed"] = json!(true);
            }
            rows.push(sum);
            prims.extend(p);
            if let Some(rprim) = rp {
                ribbon_prims.push(rprim);
            }
        }
        let mut rep = json!({
            "drawable": dname,
            "pieces": rows,
        });
        if let Some((style, mm)) = hair_mesh_req {
            let file = glb_path.with_extension("hair.glb");
            let total_verts: usize = ribbon_prims.iter().map(|p| p.positions.len()).sum();
            let total_tris: usize = ribbon_prims.iter().map(|p| p.indices.len() / 3).sum();
            let bytes = sixng_core::hairexport::ribbons_glb_with_style(
                &format!("{dname}_hair"),
                ribbon_prims,
                &ribbon_skeleton,
                style,
                json!({
                    "drawable": dname,
                    "format": style.as_str(),
                    "ribbon_width_mm": mm,
                    "skinned": !ribbon_skeleton.is_empty(),
                    "coordinate_system": "model space (Z-up metres) converted to glTF Y-up (x, z, -y), as the model"
                }),
            );
            let size = bytes.len();
            sixng_core::atomic::write(&file, bytes)?;
            rep["file"] = json!(file);
            rep["bytes"] = json!(size);
            rep["format"] = json!(style.as_str());
            rep["mesh_style"] = json!(style.as_str());
            rep["mesh_sides"] = json!(style.sides());
            rep["ribbon_width_mm"] = json!(mm);
            rep["vertices"] = json!(total_verts);
            rep["triangles"] = json!(total_tris);
            rep["skinned"] = json!(!ribbon_skeleton.is_empty());
        } else if oa.hair {
            let file = glb_path.with_extension("hair.glb");
            let bytes = sixng_core::gltf::strands_glb(
                &format!("{dname}_hair"),
                &prims,
                json!({
                    "drawable": dname,
                    "coordinate_system": "model space (Z-up metres) converted to glTF Y-up (x, z, -y), as the model"
                }),
            );
            let size = bytes.len();
            sixng_core::atomic::write(&file, bytes)?;
            rep["file"] = json!(file);
            rep["bytes"] = json!(size);
            rep["format"] = json!("curves");
        }
        if oa.hair_abc {
            let space = sixng_core::alembic::AbcSpace::parse(&oa.abc_space).map_err(|e| anyhow!(e))?;
            let origin_off = sixng_core::hairexport::glb_origin_offset_cm(&glb_bytes, &oa.abc_origin, space)
                .map_err(|e| anyhow!(e))?;
            let user_off = match oa.abc_offset.as_deref() {
                Some(s) => sixng_core::alembic::parse_offset_cm(s).map_err(|e| anyhow!(e))?,
                None => sixng_core::alembic::env_offset_cm().map_err(|e| anyhow!(e))?.unwrap_or([0.0; 3]),
            };
            let offset_cm = [
                origin_off[0] + user_off[0],
                origin_off[1] + user_off[1],
                origin_off[2] + user_off[2],
            ];
            let abc_opts = sixng_core::alembic::AbcOptions { space, offset_cm };
            let abc_file = glb_path.with_extension("hair.abc");
            let abc_bytes = sixng_core::alembic::strands_abc_with(&format!("{dname}_hair"), &prims, abc_opts);
            let abc_size = abc_bytes.len();
            sixng_core::atomic::write(&abc_file, abc_bytes)?;
            rep["abc_file"] = json!(abc_file);
            rep["abc_bytes"] = json!(abc_size);
            rep["abc_space"] = json!(space.as_str());
        }
        reports.push(rep);
    }
    Ok(reports)
}

fn do_export_collect(
    ws: &export::Workspace,
    a: &sixng_core::game::ArchiveInfo,
    ix: &sixng_core::scan::ArchiveIndex,
    sel: &[&sixng_core::scan::Entry],
    oa: &OutArgs,
    pr: Progress,
) -> Result<serde_json::Value> {
    let game_root = &ws.game;
    let (dec, est) = export::estimate(sel);
    if oa.dry_run {
        return Ok(json!({"archive": a.id, "selected": sel.len(), "decompressed_bytes": dec, "estimated_output_bytes": est,
            "ids": sel.iter().take(50).map(|e| &e.id).collect::<Vec<_>>()}));
    }
    let t = Instant::now();
    export::set_rig_mode(oa.rig);
    let mut eo = oa.opts();
    let mut applied_variants: Vec<serde_json::Value> = Vec::new();
    let mut applied_guids: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(var_num) = oa.variant.filter(|&n| n >= 1) {
        for e in sel {
            let Some(dname) = e.name.as_deref() else { continue };
            match sixng_core::pedlook::drawable_variants(game_root, a, ix, dname) {
                Ok(vset) if !vset.variants.is_empty() => {
                    if let Some(v) = vset.variants.get(var_num - 1) {
                        apply_look_part_to_export_opts(&mut eo, game_root, dname, &v.part);
                        if let Some(g) = v.part.guid.as_deref() {
                            applied_guids.insert(dname.to_ascii_lowercase(), g.to_string());
                        }
                        eo.force = true;
                        applied_variants.push(json!({
                            "drawable": dname,
                            "variant": var_num,
                            "total": vset.variants.len(),
                            "label": v.label,
                            "summary": v.summary,
                        }));
                    } else {
                        eprintln!(
                            "warning: --variant {var_num} out of range for {dname} (has {} variation(s)); exporting default",
                            vset.variants.len()
                        );
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!("warning: --variant {var_num} lookup failed for {dname}: {err}");
                }
            }
        }
    }
    let raw_dir = if sel.len() == 1 {
        oa.out
            .join("models")
            .join(sixng_core::game::index_stem(&a.id))
            .join(export::export_base_name(sel[0]))
            .join("raw_textures")
    } else {
        oa.out.join("raw_textures")
    };
    let raw_guard = oa.raw_textures.then(|| sixng_core::rawtex::enter(raw_dir));
    let items = export::export_many_in_index(a, ix, sel, &eo, pr)?;
    let raw_report = match raw_guard {
        Some(g) => g.finish()?,
        None => None,
    };
    let hair_reports = export_standalone_hair(ws, a, ix, sel, &items, &applied_guids, oa)?;
    let ok = items.iter().filter(|i| i.status == "ok").count();
    let skipped = items.iter().filter(|i| i.status == "skipped").count();
    // Keep the summary short: id + message only (full detail is in manifest.jsonl).
    let n_err = items.iter().filter(|i| i.status == "error").count();
    let errors: Vec<_> = items.iter().filter(|i| i.status == "error").take(50)
        .map(|i| json!({"id": i.id, "name": i.name, "error": i.error})).collect();
    let n_warn: usize = items.iter().map(|i| i.warnings.len()).sum();
    let warnings: Vec<_> = items.iter().flat_map(|i| i.warnings.iter().map(move |w| json!({"id": i.id, "warning": w}))).take(50).collect();
    let mut summary = json!({"archive": a.id, "selected": sel.len(), "exported": ok, "skipped": skipped,
        "error_count": n_err, "errors": errors, "warning_count": n_warn, "warnings": warnings, "seconds": t.elapsed().as_secs_f64(), "out": oa.out,
        "manifest": oa.out.join("manifest.jsonl"), "rig": oa.rig.as_str()});
    if !applied_variants.is_empty() {
        summary["variants"] = json!(applied_variants);
    }
    if !hair_reports.is_empty() {
        summary["hair"] = json!(hair_reports);
    }
    if let Some(rr) = raw_report {
        summary["raw_textures"] = rr;
    }
    Ok(summary)
}

fn do_export(ws: &export::Workspace, a: &sixng_core::game::ArchiveInfo, ix: &sixng_core::scan::ArchiveIndex, sel: &[&sixng_core::scan::Entry], oa: &OutArgs, pr: Progress, out: &Out) -> Result<()> {
    let v = do_export_collect(ws, a, ix, sel, oa, pr)?;
    out.print(&json!({"ok": true, "result": v}));
    Ok(())
}

/// joaat(lower-case model name) -> name, from the recovered entry names of
/// every indexed archive (with and without the `_hi` suffix).
fn model_names(ws: &sixng_core::export::Workspace) -> std::collections::HashMap<u32, String> {
    sixng_core::vehicles::model_names(ws)
}

/// Compares a height map with the map bake's 8 m collision top-surface grid.
fn heightmap_check(m: &sixng_core::heightmap::HeightMap, dir: &std::path::Path) -> Result<serde_json::Value> {
    let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("meta.json"))?)?;
    let hb = std::fs::read(dir.join("heights_8m.bin"))?;
    let h8: Vec<f32> = hb.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    let cell_m = meta["cell_m"].as_f64().unwrap_or(2.0) as f32;
    let cell = cell_m * meta["coarse_cells"].as_f64().unwrap_or(4.0) as f32;
    let (x0, y1) = (meta["x0"].as_f64().unwrap_or(0.0) as f32, meta["y1"].as_f64().unwrap_or(0.0) as f32);
    let w = (meta["w"].as_u64().unwrap_or(0) as f32 * cell_m / cell) as usize;
    let h = if w > 0 { h8.len() / w } else { 0 };
    let [cx, cy] = m.cell();
    let mut d = Vec::new();
    let mut sea_vs_land = 0usize;
    for r in 0..m.height {
        for c in 0..m.width {
            let x = m.min[0] + (c as f32 + 0.5) * cx;
            let y = m.min[1] + (r as f32 + 0.5) * cy;
            let (gc, gr) = (((x - x0) / cell).floor(), ((y1 - y) / cell).floor());
            if gc < 0.0 || gr < 0.0 || gc as usize >= w || gr as usize >= h {
                continue;
            }
            let rz = h8[gr as usize * w + gc as usize];
            if !rz.is_finite() || rz < -1000.0 {
                continue;
            }
            let v = m.samples[r * m.width + c];
            if v <= m.fill {
                if rz > 5.0 {
                    sea_vs_land += 1;
                }
                continue;
            }
            d.push(m.z(v) - rz);
        }
    }
    if d.is_empty() {
        anyhow::bail!("no overlap with the map bake grid");
    }
    let n = d.len() as f64;
    let mean = d.iter().map(|&x| x as f64).sum::<f64>() / n;
    let mut a: Vec<f32> = d.iter().map(|x| x.abs()).collect();
    d.sort_by(|p, q| p.total_cmp(q));
    a.sort_by(|p, q| p.total_cmp(q));
    let q = |v: &Vec<f32>, f: f64| v[((v.len() - 1) as f64 * f) as usize];
    let within = |t: f32| a.iter().filter(|&&x| x <= t).count() as f64 / n;
    Ok(json!({
        "reference": "collision top surface, 8 m grid (map bake)",
        "land_samples_compared": d.len(),
        "diff": "height map minus collision top, metres",
        "mean_diff_m": mean, "median_diff_m": q(&d, 0.5), "p10_diff_m": q(&d, 0.1), "p90_diff_m": q(&d, 0.9),
        "median_abs_m": q(&a, 0.5), "p90_abs_m": q(&a, 0.9),
        "within_3m": within(3.0), "within_10m": within(10.0),
        "sea_samples_over_land_gt_5m": sea_vs_land,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_bake_res_across_export_subcommands() {
        let cases: &[(&[&str], u32)] = &[
            (&["sixng", "extract", "packs", "-o", "out"], 0),
            (&["sixng", "extract", "packs", "-o", "out", "--bake-res", "4k"], 4096),
            (&["sixng", "extract-category", "people", "-o", "out", "--bake-res", "2048"], 2048),
            (&["sixng", "outfit", "demo", "-o", "out/demo.glb", "--bake-res", "8K"], 8192),
            (&["sixng", "vehicle", "demo", "-o", "out/demo.glb", "--bake-res", "1k"], 1024),
            (&["sixng", "weapon", "demo", "-o", "out/demo.glb", "--bake-res", "AUTO"], 0),
        ];
        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("failed for {argv:?}: {e}"));
            let got = match cli.cmd.expect("parsed command") {
                Cmd::Extract { out, .. } | Cmd::ExtractCategory { out, .. } => out.bake_res,
                Cmd::Outfit { bake_res, .. }
                | Cmd::Vehicle { bake_res, .. }
                | Cmd::Weapon { bake_res, .. } => bake_res,
                _ => panic!("unexpected command variant"),
            };
            assert_eq!(got, *expected, "argv={argv:?}");
        }
        assert!(Cli::try_parse_from(["sixng", "outfit", "demo", "-o", "out/demo.glb", "--bake-res", "16k"]).is_err());
    }

    #[test]
    fn cli_parses_extract_rig_and_variant_flags() {
        use sixng_core::outfit::RigMode;
        let cases: &[(&[&str], RigMode, Option<usize>)] = &[
            (&["sixng", "extract", "packs", "-o", "out"], RigMode::Native, None),
            (&["sixng", "extract", "packs", "-o", "out", "--rig", "clean"], RigMode::Clean, None),
            (&["sixng", "extract", "packs", "-o", "out", "--rig", "helpers", "--variant", "2"], RigMode::BakedHelpers, Some(2)),
            (&["sixng", "extract-category", "people", "-o", "out", "--rig", "simple", "--variant", "1"], RigMode::Simple, Some(1)),
        ];
        for (argv, exp_rig, exp_var) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("failed for {argv:?}: {e}"));
            let (got_rig, got_var) = match cli.cmd.expect("parsed command") {
                Cmd::Extract { out, .. } | Cmd::ExtractCategory { out, .. } => (out.rig, out.variant),
                _ => panic!("unexpected command variant"),
            };
            assert_eq!(got_rig, *exp_rig, "argv={argv:?}");
            assert_eq!(got_var, *exp_var, "argv={argv:?}");
        }
        assert!(Cli::try_parse_from(["sixng", "extract", "packs", "-o", "out", "--rig", "bogus"]).is_err());
    }

    #[test]
    fn cli_parses_extract_hair_flags() {
        let cli = Cli::try_parse_from([
            "sixng",
            "extract",
            "packs",
            "-o",
            "out",
            "--rig",
            "helpers",
            "--variant",
            "1",
            "--hair",
            "--hair-abc",
            "--hair-ribbons",
            "1.25",
            "--hair-density",
            "0.5",
            "--hair-max",
            "6000",
            "--hair-points",
            "5",
            "--hair-no-guides",
        ])
        .expect("extract hair flags parse");
        match cli.cmd.expect("cmd") {
            Cmd::Extract { out, .. } => {
                assert!(out.hair);
                assert!(out.hair_abc);
                assert_eq!(out.hair_ribbons, Some(1.25));
                assert!((out.hair_density - 0.5).abs() < 1e-6);
                assert_eq!(out.hair_max, 6000);
                assert_eq!(out.hair_points, 5);
                assert!(out.hair_no_guides);
                assert_eq!(out.variant, Some(1));
                assert_eq!(out.hair_mesh, None);
            }
            _ => panic!("unexpected command variant"),
        }
    }

    #[test]
    fn cli_parses_hair_mesh_flag_for_outfit_and_extract() {
        use sixng_core::hairexport::HairMeshStyle;
        for (val, exp) in [
            ("ribbons", HairMeshStyle::Ribbons),
            ("crossed", HairMeshStyle::Crossed),
            ("tubes", HairMeshStyle::Tubes(3)),
            ("tubes4", HairMeshStyle::Tubes(4)),
            ("tubes6", HairMeshStyle::Tubes(6)),
        ] {
            let cli_ext = Cli::try_parse_from([
                "sixng", "extract", "packs", "-o", "out", "--hair-mesh", val,
            ])
            .unwrap_or_else(|e| panic!("extract --hair-mesh {val} failed: {e}"));
            match cli_ext.cmd.expect("cmd") {
                Cmd::Extract { out, .. } => assert_eq!(out.hair_mesh, Some(exp)),
                _ => panic!("unexpected command variant"),
            }
            let cli_out = Cli::try_parse_from([
                "sixng", "outfit", "sample_ped", "-o", "out.glb", "--hair-mesh", val, "--hair-ribbons", "0.8",
            ])
            .unwrap_or_else(|e| panic!("outfit --hair-mesh {val} failed: {e}"));
            match cli_out.cmd.expect("cmd") {
                Cmd::Outfit { hair_mesh, hair_ribbons, .. } => {
                    assert_eq!(hair_mesh, Some(exp));
                    assert_eq!(hair_ribbons, Some(0.8));
                }
                _ => panic!("unexpected command variant"),
            }
        }
        assert!(Cli::try_parse_from(["sixng", "extract", "packs", "-o", "out", "--hair-mesh", "invalid"]).is_err());
    }

    #[test]
    fn cli_parses_shops_flags() {
        let cli = Cli::try_parse_from([
            "sixng",
            "shops",
            "--build",
            "--kind",
            "clothing",
            "--shop-type",
            "0x11110001",
            "--store",
            "aaaa0001",
            "--slot",
            "Tops",
            "--fit",
            "female",
            "--search",
            "jacket",
            "--limit",
            "25",
        ])
        .expect("shops flags parse");
        match cli.cmd.expect("cmd") {
            Cmd::Shops { build, kind, shop_type, store, slot, fit, search, drawable, limit, out } => {
                assert!(build);
                assert_eq!(kind.as_deref(), Some("clothing"));
                assert_eq!(shop_type.as_deref(), Some("0x11110001"));
                assert_eq!(store.as_deref(), Some("aaaa0001"));
                assert_eq!(slot.as_deref(), Some("Tops"));
                assert_eq!(fit.as_deref(), Some("female"));
                assert_eq!(search.as_deref(), Some("jacket"));
                assert_eq!(drawable, None);
                assert_eq!(limit, 25);
                assert_eq!(out, None);
            }
            _ => panic!("unexpected command variant"),
        }
    }
}
