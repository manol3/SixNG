# Patch C: the game's run-time rig, baked per clip frame

Working notes of the `obscura-bake` branch (step 3 of the GTA VI plan, `3-Skill\proofs\game-route\gta6-research\FINAL-PLAN.md` in the Obscurios workspace), 12 and 13 December 2026. The patch is described in `OBSCURA-PATCHES.md`, "Patch C". Nothing here is the owner's acceptance.

**Where it stopped: stop point 3 passed. Stop points 2, 4 and 5 were measured and missed their targets (below). Stop point 6 was not started.**

## Method (as built)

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

## Measurements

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

## What is left

- **Why the waist gets worse in the walk.** The garment pose and shape rigs run, but parts of their inputs are unknown: 2 to 9 float inputs per rig read zero (garment surface rigs `5f33531a` and `ea8b1dfb`, the contextual compression rigs, the combo shape weights the look does not set), and the arm against chest collision rigs are skipped. The game also hides inner layers with cull volumes, hide masks and cloth surfels (`deformation.cloth.surfels` is not run), which the waistband between a top and a bottom likely needs. The next test: rerun s13, s05 and s20 with the layer and hide export of the Unreal base round, and with the cull-volume rigs' output applied.
- **The three people that stop:** find where the bones `094c8629`, `089d5760` and `0a151ee3` live (likely a `_full` or cloth twin not in the export), or rule a skip.
- **Stop point 2 strictly:** the legacy rigs' 0.015 to 0.05 degrees at the default pose; and whether the heels, glasses and garment shape rigs SixNG skips at rest belong in the normal export too.
- **Stop point 6** (mover and foot anchors) not started.
- Same-priority overlaps (for example `ChestRegular_tShirts_Garment_PoseDeformation_Male` on `GM_U01_C_Spine*`) run in listing order; the game's tie-break is not known.
