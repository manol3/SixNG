# Patch C: the game's run-time rig, baked per clip frame

Working notes of the `obscura-bake` branch (step 3 of the GTA VI plan, `3-Skill\proofs\game-route\gta6-research\FINAL-PLAN.md` in the Obscurios workspace). The patch is described in `OBSCURA-PATCHES.md`, "Patch C". Nothing here is the owner's acceptance.

## Verdict of round 2 (13 December 2026, evening): STOPPED again

**The owner reopened the bake on new research ("Lets do everything from the five things except watch the engine"; `5-References\Research\2026-12-13-port-tools\` in the Obscurios workspace). Five leads were tested on s05, s09, s13, s20 and s19 with the same frozen measurement and both scores. None changes the walk at the waist, and no variant clears the gate. The bake stops behind its flag; production stays on `--rig helpers` plus the shot verdict.**

Each lead ran on its own on two bases: `broad-rest` (rest-relative, replays SixNG's rest within 0.001 mm) and `broad` (clean locals). Each cell: walk, largest per-object count / largest frame sum; `=` marks a file byte-identical to its base; bold is no worse than helpers on both scores.

| Variant | s05 walk | s09 walk | s13 walk | s20 walk | s19 walk | s05 idle | s09 idle | s13 idle | s20 idle | s19 idle | Neutral | Clears |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| native | 14 / 39 | 14 / 14 | 40 / 42 | 10 / 16 | 6 / 6 | 10 / 16 | 7 / 7 | 18 / 18 | 5 / 6 | 0 / 0 | | |
| helpers | 18 / 44 | 18 / 18 | 33 / 36 | 16 / 16 | 3 / 3 | 17 / 24 | 7 / 7 | 18 / 19 | 3 / 6 | 0 / 0 | | |
| `broad-rest` | 33 / 155 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad-rest+carry` | 33 / 155= | 49 / 49= | 169 / 171= | 16 / 20= | **2 / 2**= | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad-rest+tracks` | 33 / 155= | 49 / 49= | 169 / 171= | 16 / 20= | **2 / 2**= | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad-rest+garmentinputs` | 33 / 155 | 49 / 49 | 169 / 171= | 16 / 20 | **2 / 2**= | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad-rest+shoeheel` | 33 / 155 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad-rest+heelsboth` | 33 / 155 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 22 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 0.001 mm | no |
| `broad` | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 25 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 20.118 mm | no |
| `broad+carry` | 33 / 158= | 49 / 49= | 169 / 171= | 16 / 20= | **2 / 2**= | 18 / 25 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 20.118 mm | no |
| `broad+tracks` | 33 / 158= | 49 / 49= | 169 / 171= | 16 / 20= | **2 / 2**= | 18 / 25 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 20.118 mm | no |
| `broad+garmentinputs` | 33 / 158 | 49 / 49 | 169 / 171= | 16 / 20 | **2 / 2**= | 18 / 25 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 20.118 mm | no |
| `broad+shoeheel` | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 25 | 3 / 3 | 63 / 64 | 6 / 9 | 0 / 0 | 20.118 mm | no |
| `broad+heelsboth` | 33 / 158 | 49 / 53 | 169 / 171 | 16 / 20 | **2 / 2** | 18 / 25 | 3 / 4 | 63 / 64 | 6 / 9 | 0 / 0 | 40.241 mm | no |

- **Lead 1, state across frames (`+carry`): no change.** RIG0 has no time, frame-time, variable or spring block: the scheduled programs use only the 32 decoded maths, curve, blend and copy blocks (plus `0x44`/`0x47` in the skipped collision rigs). None of the float inputs the five schedules read (155 on s20) matches 18 time or frame-time names. State can only persist through names a program reads back: s19's `TightShortSleeve_TShirts_Garment_Shapes_Female` reads 12 names it writes, but what it writes does not depend on them. Carrying names and rig-written floats from frame to frame (and feeding time inputs when read) leaves all ten exports byte-identical. Springs, if any, live outside RIG0 (`deformation.secmotion.bound` writes bounds for the engine).
- **Lead 2, body-shape tracks (`+tracks`, `+tracksset`): no change, no data.** Both test clips (female and male walk and idle) carry 24 float tracks each, all one track kind (`2deefadd`), all constant over the clip; none is a body control (`gc*`) and none is read by any scheduled rig. Feeding them leaves every export byte-identical. The archived spec's animated body controls are not in these clips.
- **Lead 3, per-garment inputs (`+garmentinputs`): real data, no change at the waist.** GTA VI keeps per-asset rig-preset floats in its asset registry (`179c8d5c` presets, `f8586c9e` float inputs), the counterpart of GTA V's `expressionMods`; SixNG fed them only to heads. Read by scheduled rigs: the shoes' hem floats (s20 sneakers `19d0a390` into the jeans' `SlimHemAdjustment`, s09 boat shoes `58a3b8c3` into `SlimHemNoTuckAdjustment`), neckwear floats on s05 (`4afd8355`, `7e6cea33`, `19810841`, `d1bfe59b`) and compression floats (`fdbdcb37`, `cbc1bbf2`, `44f16e30`, `e1ed2327`) into contextual rigs. Effect: the s20 jeans hem moves up to 19.8 mm and the s09 chinos hem 3.5 mm over the shoes, the s05 necklace 15.5 mm; the compression floats change nothing (their context input stays zero). Scores unchanged on all five. (The s05 measured file also re-fed the head's mouth floats in the wrong order, moving head and teeth 15 mm; fixed after measuring, heads are skipped now; no checked pair covers the head.)
- **Lead 4, the heel trap: confirmed, and already avoided.** The bake runs one copy since round 1 (per-LOD copies are left out). Running both (`+heelsboth`) doubles the heel pose: the default-pose gap on feet and shoes goes from 20.1 to 40.2 mm (s05, s09), feet and shoes move 19 to 20 mm, and s09's walk frame sum rises from 49 to 53 (idle 3 to 4). Leaving out the bare-foot heel program when a shoe carries one (`+shoeheel`) moves the shoes up to 28.6 mm and the feet under 0.1 mm; scores unchanged.
- **Lead 5, OpenSix as a second opinion: not possible here.** OpenSix 1.7.2 (`OpenSix.exe`, 148,634,393 bytes, sha256 `f3bd1b22…c95c`) runs portably through PC Gate with nothing installed (`--version` reports 1.7.2; app data and temp redirected to scratch, nothing written there). Its command line has only `search`, `export` of archive entries and `--version`; the clip export with helper bones ("Export 30 fps" in the animation player) is in the GUI only, behind native save dialogs, which this session cannot drive. No helper-bone comparison was made. Its documentation says it also lacks the game's run-time garment inputs and picks garment programs by file name, so a comparison would mostly show selection and input differences (CHECK-1).

What is left is the same as after the fix round: the regression sits in the garment pose rigs at the waist of tops over bottoms, and the likely missing pieces are the run-time cull-volume and surfel consumers, garment order and the contextual inputs that stay zero. Watching the engine (excluded by the owner this round) is the remaining way to get them.

## Verdict of the fix round (13 December 2026): STOPPED

**No variant clears the gate. The bake stops here; production stays on `--rig helpers` plus the shot verdict. The code stays behind `--bake-rigs`.** The gate (the lead's stop rule after `REVIEW-BAKE-SOL.md`): one variant that replays neutral within 0.01 mm for the pose stages under test, shows no new walk regression against helpers on any of s05, s09, s13, s20 and s19 under both scores, and keeps the shot-level properties.

Walk scores with one measurement for every file (native default-pose coverage frozen per person; same covered vertex IDs, topology, outer edge faces and sample times; on-key and between-key times). Each cell: largest per-object count / largest frame sum. Bold: no worse than helpers on both.

| Variant | Neutral replay | s05 walk | s09 walk | s13 walk | s20 walk | s19 walk |
|---|---|---|---|---|---|---|
| native | | 14 / 39 | 14 / 14 | 40 / 42 | 10 / 16 | 6 / 6 |
| helpers | | 18 / 44 | 18 / 18 | 33 / 36 | 16 / 16 | 3 / 3 |
| `surface-rest` | 0.001 mm (rest-relative) | 33 / 155 | 49 / 49 | 169 / 171 | 17 / 20 | **2 / 2** |
| `surface-rest-nolegacy` | 0.001 mm (rest-relative) | 33 / 149 | 50 / 50 | 152 / 155 | 18 / 19 | **1 / 1** |
| `surface-only-rest` | 0.001 mm (rest-relative) | 27 / 90 | **18 / 18** | 102 / 107 | 17 / 21 | 13 / 15 |
| `surface-only-rest-nolegacy` | 0.001 mm (rest-relative) | 27 / 92 | **15 / 15** | 94 / 100 | 18 / 22 | 10 / 11 |
| `surface-rest+shapes` | 0.001 mm (rest-relative) | 33 / 155 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** |
| `surface-rest+shapes-nolegacy` | 0.001 mm (rest-relative) | 33 / 149 | 50 / 50 | 152 / 155 | 18 / 20 | **2 / 2** |
| `surface-pose` | no (up to 49.0 mm) | 33 / 136 | 41 / 41 | 165 / 167 | 51 / 95 | 28 / 48 |
| `surface-pose-nolegacy` | no (up to 49.0 mm) | 32 / 139 | 42 / 42 | 153 / 156 | 57 / 104 | 27 / 46 |
| `surface-pose+shapes` | no (up to 19.4 mm) | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** |
| `surface-pose+shapes-nolegacy` | no (up to 19.4 mm) | 37 / 156 | 50 / 50 | 152 / 155 | 18 / 20 | **2 / 2** |
| `surface-pose+shapes+context` | no (up to 19.4 mm) | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** |
| `surface-pose+shapes+context-nolegacy` | no (up to 19.4 mm) | 37 / 156 | 50 / 50 | 152 / 155 | 18 / 20 | **2 / 2** |
| `surface-pose+shapes+ties` | no (up to 19.4 mm) | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** |
| `surface-pose+shapes+ties-nolegacy` | no (up to 19.4 mm) | 37 / 156 | 50 / 50 | 152 / 155 | 18 / 20 | **2 / 2** |
| `broad` | no (up to 20.1 mm) | 33 / 158 | 49 / 49 | 169 / 171 | 16 / 20 | **2 / 2** |
| `broad-nolegacy` | no (up to 20.1 mm) | 37 / 156 | 50 / 50 | 152 / 155 | 18 / 20 | **2 / 2** |

What decides it:
- **Every variant regresses on s05, s13 and s20** under both scores (best cases: s05 27 / 90 against helpers 18 / 44, s13 94 / 100 against 33 / 36, s20 16 / 20 against 16 / 16), so no variant clears.
- **Neutral replay:** the rest-relative variants write SixNG's fitted rest exactly at the default pose (0.001 mm on all five people). The clean-local variants do not: without the identity garment shapes the surface rerun drops the shape offsets (4.7 to 49 mm), and with them s05's `LooseMidWaistLong_Shorts_Garment_PoseDeformation_Male` still moves 23.9 mm at the default pose (shorts 7.4 mm), s09's polo stays 2.2 mm off (surface and shape order, pose rigs 0.0003 mm) and s19's tucked tee 19.4 mm. `broad` adds the heels and glasses rigs SixNG never runs at rest (13.8 to 20.1 mm, explained).
- **Where the regression comes from:** the garment pose rigs. Removing them (`surface-only-rest`) takes s09 from 49 back to 18 (legacy on) and 15 (legacy off; native 14, helpers 18) and s05's frame sum from 155 to 90, but s19 needs them (13 without, 2 with) and s20 and s05 still regress. Identity shapes, contextual rigs and reversed ties change nothing on the walk once the shapes are in (identical scores on all five people). Legacy off helps s13 (152 against 169) and s19 (1 against 2 at best), changes s05 and s09 little, and raises s20's per-object count (18 against 16).
- **Shot-level properties:** the bake changes only joint channels (no mask, cull or vertex change), so a real crossing in the geometry still shows in the shot; the s20 waistband and s05 shorts crossings are still counted. The s13 tied-shirt opening cannot be judged by this probe: none of the shorts points the shirt covers at rest lies within 40 mm of the shirt's 20 open-edge faces, so the opening is outside the covered set; it stays with the shot verdict (step 2). The shorts through the shirt rise on every variant (s13 walk 94 to 169 against helpers 33).
- **Better than helpers anywhere:** s19 (walk 2 or 1 against 3 under every variant with garment pose rigs), s09 without garment pose rigs (`surface-only-rest-nolegacy` 15 / 15 against 18 / 18) and the s09 idle (2 or 3 against 7). Not enough for the gate.

### Ranked for later (not started this round)

| Rank | Missing piece | Why now first |
|---|---|---|
| 1 | Garment order and the runtime cull-volume and surfel consumers at the waist | The regression lives in the garment pose rigs at the waist of tops over bottoms; the game likely hides those panels (`SurfelWaist_CullVolumes_*`, layer-2 waist copies run but nothing consumes their volumes). Static hide masks already remove 232 to 1,570 triangles on these bottoms, none on s13's shorts. |
| 2 | The garment pose rigs' real inputs | They read zero for 2 to 9 float inputs each (surface `5f33531a`, `ea8b1dfb`, compression, breath, combo weights). One of them likely gates the waist correction. Trace each to a binding or default first. |
| 3 | Cloth surfels and weights (`deformation.cloth.*`) | Listed on every look; may position the waist transfer. Trace their outputs before any solver. |
| 4 | `0x44` and `0x47` collision programs | Arm against chest; weak link to the waist. |

## The fix round: review items

From `REVIEW-BAKE-SOL.md` (Obscurios workspace, `3-Skill\proofs\game-route\gta6-research\`):

- **Blocker 1, parts overwriting each other: fixed.** Part instances for own and virtual joints: each part keeps one instance of its own joints; a rig writes only shared joints, its own part's joints or a private instance in its part's scope (SixNG's per-part copies at rest: the eyes' generic `GarmentSurfaceFemale` writes every `GM_` name and no longer reaches the jeans). Reads go to shared joints, the part's own, the part's private instances, then the named outfit layer's joint or the only part that has it (several owners and no layer: no route, the export stops). Own joints that two parts merged into one exported joint are split (`<name>.bake<group>`, that part's influences remapped): 6 joints on s05, 21 on s13, 11 on s19, none on s09 and s20. A part's write over another part's value on a shared joint, without reading it, fails. The synthetic test that expected a later writer to win is replaced (`a_part_overwriting_another_parts_value_fails_and_a_chained_write_passes`, `each_part_drives_its_own_instance_of_a_same_named_joint`, `writes_to_another_parts_joint_stay_private_to_the_writer`, `reads_of_a_joint_several_parts_have_go_to_the_named_layer_only`).
- **Blocker 2, planner and evaluator disagree: fixed.** One lookup (`read_slot_from`) and one output rule (`write_slot`) used by both; a shared-stage rig keeps its listing part for lookups. The three names: s11 `094c8629` no longer occurs (the first failure was the old global lookup); s11 now stopped on `7c2a5ac5`, read by `AttachGunToScubaTank_Straps_Accessory_BaseDeformation_Female` on the shared stage, owned by both `backpacktank_fr1_000` and `gilettactical_fr1_000` and written by `Scuba_Backpacks_Accessory_BaseDeformation_Female`: the listing part's own joint now resolves it, and s11 bakes. s12 `089d5760`: read with 32 more names by `SurfelWaist_CullVolumes_Garment_BaseDeformation_Female` (bikini top); no part has them and no rig of the person's rig sets in any group writes them; the rig moves no skinned joint and nothing reads it, so it is skipped with that trace, and s12 bakes. s19 `0a151ee3`: read and written only by `TightShortSleeve_TShirts_Garment_Shapes_Female` (kind 3, translation, `deformation[2]` 2530), with 11 more names of the same kind; a name a rig alone writes starts at identity, as SixNG reads it at rest (`self_initialised_reads` lists the 12), and s19 bakes.
- **Blocker 3, the schedule tested mainly at neutral: measured and answered.** Staged variants on the same frames: rest-relative surface-first control (`surface-rest`: Fable's method, the fitted rest plus each frame's difference from the default pose), surface only (`surface-only-rest`), clean-local surface plus pose replay (`surface-pose`), then `+shapes`, `+context` and `+ties` one at a time, and `broad`, each with both legacy settings. Per-program read and write traces at hip and abdomen helpers on every walk and idle frame are in each export report (`hip_abdomen_trace`; below). Verdict above.
- **4, inputs incomplete: carried.** The zero-read floats are listed per rig in every clip report (`zero_float_inputs`); not traced to bindings this round (ranked 2 above).
- **5, unenforced shear and origin bounds: fixed.** A baked local needing shear above 1e-4 or a written `SKEL_` chain more than 0.05 mm from the bake stops the export. **Kept channels a rig writes: fixed.** Any change a rig makes to a kept `SKEL_` joint stops the export (all kept joints compared, keyed or not; test `a_rig_writing_a_kept_skel_joint_fails`). **Times between keys: answered.** The measurement samples a 12 Hz grid offset from the keys (49 to 84 between-key times per clip) as well as on-key times; both subsets are scored separately in `measure.json`. Between-key walk scores exceed on-key ones by 0 to 6 on some files, native included (s05 native 39 against 38), so the difference is the sampling, not the bake.
- **6, `0x86` trailing bytes: fixed.** Up to 3 bytes of padding after a block, and only zero bytes after the last one (test `additive_block_trailing_bytes_must_be_padding`). The other block-proof notes stand (`0x57` proven at neutral only).
- **Empty identity diagnostic: fixed.** `identity_rigs_reading_clip_keyed_bones` now checks the scheduled `identity`-group rigs.
- **C, mixed scores: fixed.** Both scores are reported separately everywhere in this file.

### Measurement (this round)

`G:\Temp\obscura\sixng-bake\scripts\fit_common.py` and `measure_round2.py`: check.py's rule in plain glTF maths; per person the native default-pose coverage (pairs, covered vertex IDs, outer edge faces) is taken once and applied to native, helpers and every variant; each file must match native topology (vertex count and triangles per mesh) or it is refused (all matched). Samples per clip: every 4th native key time and a 12 Hz grid at +0.0123 s (between keys). Scores: largest per-object visible count on one frame, and largest sum over objects on one frame, never mixed. Native and helpers are the gta6-autofit sample files.

### Per-program traces (walk, hip and abdomen helpers)

The largest change each program applies to hip, pelvis, spine, waist and abdomen joints on a walk frame, and whose values it read (export reports, `hip_abdomen_trace`):
- s05 (`surface-rest`): `LOD0_Body_Shapes_Male` 71.1 mm, `HipsWaistband_Lower_GarmentSurface_Male` 60.7 mm, `AbdomenBack_Upper_GarmentSurface_Male` 56.1 mm, `LOD3Core_Body_BaseDeformation_Male` 49.2 mm (writes absolute values), `Shorts_Lower_GarmentSurface_Male` 47.8 mm, `LooseMidWaistLong_Shorts_Garment_PoseDeformation_Male` 44.9 mm (reads the two shorts surfaces), `WaistRegular_tShirts_Garment_PoseDeformation_Male` 28.4 mm (reads the tank's abdomen surfaces). 14 channel ties at one priority (`WaistRegular` and `ChestRegular` tee pose rigs at 2540).
- s09: `TightMidWaist_Pants_Garment_PoseDeformation_Male` 63.3 mm (reads the chinos' waistband and thigh surfaces), `HipsWaistband` 59.0 mm, `AbdomenBack` 54.6 mm, `WaistRegular_tShirts` 28.4 mm; 15 ties.
- s13: `TiedWaist_Shirts_Garment_PoseDeformation_Female` 52.7 mm (reads the layer-2 waist copy `RegularUpper02Waist_CullVolumes_Garment_BaseDeformation_Female`), `SkinTightMidWaist_Shorts_Garment_PoseDeformation_Female` 38.7 mm, `CroppedSkinTight_TankTops_Garment_PoseDeformation_Female` 32.8 mm; no ties.
- s20: `HipsWaistband_Lower_GarmentSurface_Female` 51.8 mm, `Thighs` 42.8 mm, `AbdomenBack` 42.2 mm, `SlimMidWaist_Pants_Garment_PoseDeformation_Female` 39.6 mm; no ties.

## Round 1 (12 December 2026)

Kept for the record; its fit numbers used per-file coverage and mixed scores (see the review).

**Where it stopped: stop point 3 passed. Stop points 2, 4 and 5 were measured and missed their targets (below). Stop point 6 was not started.**

### Method (round 1)

`sixng outfit ... --bake-rigs` (native rig only; `--bake-no-legacy` leaves the legacy rigs out for comparisons). Per clip frame:

1. Clean native locals: the shared skeleton's bind-relative locals and each part's stored locals. Every joint the clip keys takes the clip's value.
2. **One schedule, in priority order.** Every rig the parts' rig sets list in `identity`, `deformation`, `deformation[1]` and `deformation[2]` runs every frame, sorted by priority, then group, then listing order. This is what the data says: the legacy `Core` rigs (priorities 1003 to 1005) write absolute helper values, and `LOD0_Body_Shapes_Female` is listed in `deformation` at 1500, after them. Run in that order, the legacy rigs return their input at the default pose (0.015 degrees); run after a separate shape pass, they were 2 degrees off, as Fable found on the fitted rest.
3. Left out: per-LOD variants (`LOD2_...`, `..._LOD2_...`; `LOD3Core`, `LOD2TwistAdd` and the like stay), groups `pose.*`, `deformation.cloth.*` and `deformation.secmotion.bound` (reported), and rigs with blocks `0x44` or `0x47` (arm against chest collision; skipped with a warning).
4. **One joint namespace**, as on the game's one skeleton: shared joints, then every part's own joints stored per exported joint (two garments' `GM_U01_` joints that merged are one joint), readable and writable by any rig. A rig that writes shared joints and none of its own part's runs once on the shared skeleton (heels on the feet, neck and core rigs).
5. Rigs SixNG runs at rest that no rig set lists (mouth and teeth shapes; the generic garment surface rig of a part with no rig set) are added at priority 0, 1500 or 1999.
6. Model transforms with the game's per-axis scale rule, per part, into the exported skeleton.
7. Every baked non-`SKEL_` joint (and the six `SKEL_` joints that hang under helpers, such as `SKEL_L_Acromion` under `BM_L_Clavicle`) hangs from its nearest all-`SKEL_` ancestor and gets full local channels (translation, rotation, scale; constant channels as one key). Inverse binds and rest node transforms are the normal export's. Kept `SKEL_` channels are the clip's.
8. Own joints no rig moves (watches, rings) and accessories `attach_accessories` re-parents ride their parent rigidly, as in the normal export.

Fails loudly: unknown block types, unknown input kinds, a rig that reads a bone the person lacks when its output reaches a skinned joint or a later rig (otherwise it is skipped and reported), dictionaries it cannot read, `0x86` blocks whose span breaks the four-list layout, and parts that place one exported joint differently. Two rigs of one priority writing one channel run in listing order and are reported (`same_priority_overlaps`).

### Measurements (round 1)

Tools: `G:\Temp\obscura\sixng-bake\scripts\` (`fit_plain.py`: check.py's rule in plain glTF maths on every key frame, with regions by normal direction in the game's axes; `compare_glb.py`; `export_twenty.py`; `check_twenty.ps1` runs the fixed `gta6-autofit\scripts\check.py` unchanged). s20 = `a_f_x_aa_junkie_mixed_mixed_low_00 --look 0`, walk and idle as in gta6-autofit, `--in-place`.

**Stop point 1, passed.** `cargo test --workspace` (sixng-core 796 passed, 8 ignored, 11 of them new bake tests; the other crates 186, 10, 3 and 1 passed) and `cargo build --release -p sixng-cli -p sixng-gui`, through PC Gate. Without the flag the s20 GLB is byte-identical to the frozen `fork-4a67cd1e` build (sha256 `84b263d4…aac4`).

**Stop point 2, missed narrowly for skin, widely where SixNG skips rigs at rest.** At the default pose every pose rig returns its input: worst `Body_PoseDeformation` 0.001 mm, `NeckTrapDeformation` 0.001 mm, legacy `Core` 0.015 degrees (s20); 0.05 degrees on the male rigs. Against SixNG's own rest, s20's body skin and head are within 0.02 mm, the tank top 0.01 mm, the jeans 0.00 mm; across the 17 baked people, body skin 0.02 to 0.08 mm. Not within 0.01 mm: the legacy rigs' small rotation. Larger, by design: rigs that SixNG never runs at rest and the game lists (heels on feet and shoes, 13.8 to 20.3 mm; glasses 2.4 to 5.8 mm; some garment shape rigs, shorts up to 7.7 mm, toenails 9.2 mm). The native GLB's own default pose is up to 0.6 mm (jeans) off SixNG's rest because its helpers sit under non-uniformly scaled parents and glTF drops the shear; the baked GLB carries SixNG's rest exactly (shear residual 1.4e-6, `SKEL_` forward kinematics within 0.002 mm of the bake).

**Stop point 3, measured.** Legacy rigs off against on, same s20 walk and idle (plain maths, every second frame). Walk: 146 joints move more than 0.1 mm, 119 more than 1 mm; worst `MH_L_HipFront` 45.9 mm, `MH_L_HumerusHead` 42.3 mm, `BM_L_DeltoidFront` 41.2 mm, the tank top's `GM_U01_R_UpperArm01_CF` 28.9 mm. Per garment, worst vertex (median and 90th percentile of the worst frame): upper body skin 35.8 mm (0.0, 4.7), jeans 20.7 mm (1.3, 6.2), tank top 11.0 mm (2.1, 5.4), head 5.6 mm, feet, shoes and teeth 0. Idle: upper body 29.0 mm, tank top 7.9 mm, head 4.0 mm, jeans 3.3 mm. The legacy rigs drive the shoulders and hips.

**Stop point 4, missed.** s20, jeans through the tank top, plain maths, every frame (walk 174, idle 209), summed point-frames by region of the jeans normal:

| | Walk worst frame | Walk back | Walk left, right, up, front | Idle worst frame | Idle back | Idle left, right, front |
|---|---|---|---|---|---|---|
| Native (no flag) | 11 | 182 | 467, 96, 128, 0 | 5 | 418 | 34, 0, 26 |
| Baked | 16 | 167 | 293, 221, 192, 151 | 6 | 33 | 627, 209, 8 |
| Baked, legacy off | 18 | 198 | 244, 268, 303, 181 | 6 | 0 | 627, 209, 158 |

The back waistband is not 0. The baked back points are fewer and shallower: walk 8 vertices with median depth 6.3 mm (native 6 vertices, 20.8 mm), idle 2 vertices, 16 point-frames at every second frame, median 2.8 mm (native 2 vertices, 210 point-frames, 7.8 mm). Skin through the tank top gets worse: walk worst frame 24 against 12, idle 7 against 1. The tank top has no open edge after welding (a closed double layer), so the edge band skips nothing on it. Fixed `check.py` (Blender, guard 0.0011 mm): native 12 raw and 22 after the auto-fix, helpers 9 and 24 (RESULTS-FITTED-REST.md), **baked 27 and 34**; jeans through the tank top 23, skin through it 21 (worst frame in the walk).

**Stop point 5, missed.** 17 of 20 baked; three stop loudly on a rig that reads a bone the export lacks while moving skinned joints: s11 `SleeveRoll_Features_Garment_Shapes_Female` (bone `094c8629`), s12 `SurfelWaist_CullVolumes_Garment_BaseDeformation_Female` (`089d5760`), s19 `TightShortSleeve_TShirts_Garment_Shapes_Female` (`0a151ee3`). Fixed `check.py`, raw / after auto-fix:

| | Native | Helpers | Baked |
|---|---|---|---|
| s01 | 33 / 30 | 31 / 22 | 31 / 43 |
| s02 | 3 / 3 | 3 / 3 | **0 / 0** |
| s03 | 0 / 0 | 0 / 0 | 0 / 0 |
| s04 | 3 / 0 | 3 / 0 | **0 / 0** |
| s05 | 14 / 15 | 23 / 25 | 162 / 96 |
| s06 | 2 / 2 | 2 / 2 | **0 / 1** |
| s07 | 7 / 10 | 7 / 10 | 11 / 11 |
| s08 | 10 / 17 | 8 / 13 | 23 / 27 |
| s09 | 7 / 5 | 6 / 5 | 37 / 29 |
| s10 | 4 / 4 | 4 / 3 | 7 / 8 |
| s11 | 2 / 1 | 40 / 24 | not baked |
| s12 | 0 / 0 | 40 / 7 | not baked |
| s13 | 32 / 78 | 26 / 75 | 198 / 195 |
| s14 to s16 | 0, 0, 0 | 0, 0, 2 | 0, 0, 0 |
| s17 | 6 / 3 | 6 / 4 | 8 / 7 |
| s18 | 0 / 0 | 0 / 0 | 2 / 0 |
| s19 | 3 / 15 | 2 / 16 | not baked |
| s20 | 12 / 22 | 9 / 24 | 27 / 34 |

Passes at 10 or less raw: baked 10 of 17 (native 16 of 20, helpers 15 of 20). Better than helpers: s02, s04, s06, s16. Worse: s05, s07, s08, s09, s10, s13, s17, s18, s20; the big rises are tops over bottoms at the waist in the walk (s13 cargo shorts through a tied shirt 196; s05 shorts through a sports tank top 31 and skin through it 20; s09 chinos through a polo 37; s20 jeans through the tank top 23).

### What was left after round 1

- **Why the waist gets worse in the walk.** The garment pose and shape rigs run, but parts of their inputs are unknown: 2 to 9 float inputs per rig read zero (garment surface rigs `5f33531a` and `ea8b1dfb`, the contextual compression rigs, the combo shape weights the look does not set), and the arm against chest collision rigs are skipped. The game also hides inner layers with cull volumes, hide masks and cloth surfels (`deformation.cloth.surfels` is not run), which the waistband between a top and a bottom likely needs. The next test: rerun s13, s05 and s20 with the layer and hide export of the Unreal base round, and with the cull-volume rigs' output applied.
- **The three people that stop:** find where the bones `094c8629`, `089d5760` and `0a151ee3` live (likely a `_full` or cloth twin not in the export), or rule a skip.
- **Stop point 2 strictly:** the legacy rigs' 0.015 to 0.05 degrees at the default pose; and whether the heels, glasses and garment shape rigs SixNG skips at rest belong in the normal export too.
- **Stop point 6** (mover and foot anchors) not started.
- Same-priority overlaps (for example `ChestRegular_tShirts_Garment_PoseDeformation_Male` on `GM_U01_C_Spine*`) run in listing order; the game's tie-break is not known.
