# OBSCURA patches

This branch (`obscura`) is the OBSCURA channel's fork of SixNG ([holdmysocks/SixNG](https://github.com/holdmysocks/SixNG)), kept at [manol3/SixNG](https://github.com/manol3/SixNG). Base: upstream `master` at v0.49.0 plus #918 (`e78164c6`).

Two patches. Both sit behind their own `sixng outfit` flag and are off by default. Without the flags, the output is byte-identical to upstream. Checked: the `--rig helpers` GLB of `a_f_x_aa_local_swim_mixed_high_00 --look 1` with the walk clip hashes `39f80846…3764`, the same as the upstream `e78164c6` build (the review's comparison, Gate G-59829), and still does after round 3 (Gate G-59859). Without the flag, the `--anim-only` face clip export (`cb2d92ec…ef73`) and the male `--look 31` walk export (`28561e24…c84d`) are byte-identical across rounds 1 to 3; they were not compared with an upstream build.

Nearly all of the code is in one new file, `crates/sixng-core/src/obscura.rs`. Upstream files get small hooks marked `OBSCURA patch A` / `OBSCURA patch B`, so a merge conflict stays small. The fix round of 12 December 2026 answered the review in `REVIEW-FORK-PATCHES-SOL.md` (Obscurios workspace). It was started as a work-in-progress branch, stopped, then finished, built and measured as round 3; every number below is from round 3.

## How the switches reach the exporter

The CLI opens a scope with `sixng_core::obscura::enter(Switches { keep_secondary, anim_morphs })` for the one `outfit` command. The switches are thread-local, and the guard is not `Send` (a compile-time check in `obscura.rs` fails the build if it ever becomes `Send`), so it always restores the thread whose switches it set. Nothing outside `obscura.rs` can write them except through `enter`. The outfit exporter reads them once when it starts (`obscura::current()`). The shared drawable rig reducer (`export.rs`, `simplify_rig_with`) never reads them, so `--rig helpers` on any other export is unchanged. A library caller sets the switches the same way, on the thread that runs the export.

## Patch A: `--keep-secondary` (breast secondary joints in `--rig helpers`)

**Flag:** `sixng outfit ... --rig helpers --keep-secondary` (refused without `--rig helpers`).

**Problem.** `--rig helpers` keeps only `SKEL_`, `MH_`, `RB_` and `FB_` joints (`is_baked_helper_bone`). It drops `SEC_L/R_Full_Breast` and `SEC_L/R_Mid_Breast`, so their skin weight collapses onto `MH_RibMid` and nothing can jiggle the bust. The garment helpers over the bust (`GM_Bra_*_Breast*`) are pruned too, and their weight goes to torso helpers. So a top would not follow a moving breast.

**Part roles.** Each part of the outfit gets a role (`obscura::part_role`):
- **body skin:** upper-body skin, skin zone 1 (`hand_*`, `bodynipples*`; `hairtone::part_skin_zone`);
- **bust garment:** a worn garment layer (`PartLayer::garment`) shaped by an `*_Upper_GarmentSurface_*` rig and by no `/accessory/` rig (bikini tops, bras, tops; not necklaces);
- **other:** everything else.

**What the flag does.**
1. Keeps the four breast joints `SEC_L_Full_Breast`, `SEC_L_Mid_Breast`, `SEC_R_Full_Breast` and `SEC_R_Mid_Breast`, and no other `SEC_*` joint. Like every kept joint, each gets a unit-scale, orthonormal bind at its shaped position. `SEC_*_Full_Breast` is re-parented past the pruned, scaled `BM_*_Breast` onto `MH_RibMid`.
2. Body skin keeps its weight on those joints.
3. **Transfer, only when a bust garment and a body skin are both present.** For each bust-garment vertex, the closest point is searched on all body-skin triangles within 5 cm. Degenerate and non-finite triangles and candidates are skipped. The vertex is transferred when the triangle under it carries breast weight on the vertex's own side (left or right of the midpoint between the two full joints). It then takes the barycentric skin weights of that point, whether or not it had a breast weight before. Every bust-garment vertex is counted once: `transferred`; `opposite_side` (the triangle carries only the other side's breast weight); `non_breast_skin` (the triangle carries no breast weight, for example a strap over the sternum); or `no_skin` (no body skin within 5 cm). Only `transferred` vertices change.
4. **Fold-back.** Every vertex that is not body skin and was not transferred, but rides a breast joint (a native `SEC_` weight on a garment, necklace and so on), has that weight moved to the nearest kept non-breast ancestor. That is exactly the joint the no-flag rig merges it into. A bust-garment vertex that rode a breast joint in the game but found no breast skin of its side is also counted as `unmatched`: the game moved it with the breast, and this export does not.
5. **Clip channels on the four joints**, decided from the real frame change (`obscura::secondary_channel_plan`). With `D = W_newparent⁻¹ · W_oldparent` and `F = W_old⁻¹ · W_new` (rest worlds):
   - **keep** when `D` and `F` are identity;
   - **rebase** when `D` is rigid and `F` is identity: rotation keys become `rot(D)·q`, translation keys `D·t`, and scale keys stay as they are (for a rigid `D`, `D·T·R·S = T'·R'·S`);
   - **drop** otherwise, for example under the scaled `BM_*_Breast` parent.

   When the helpers bake fails and the native rig is kept, there is no plan and nothing is touched. The clip report counts `secondary_channels: {kept, rebased, dropped}`.
6. Rest positions are not changed. Only weights move.

The export report gains `rig.keep_secondary`: `kept_joints`, `body_parts`, `garment_parts`, `eligible_pair`, `transfer` {`garment_vertices`, `transferred`, `opposite_side`, `non_breast_skin`, `no_skin`, `unmatched`, `folded`, `skipped_triangles`, `max_distance_m`} and `channel_plan` (joint name and action).

**The 2 mm limit is relative motion** (the lead's ruling, 12 December 2026). The covered top vertices are those within 30 mm of the torso skin at rest. Under a 15° turn of `SEC_*_Full_Breast` about each local axis, each covered vertex's displacement, minus the displacement of its closest skin surface point (barycentric on the closest torso triangle), must stay under 2 mm. Both sides are checked. The rest clearance between top and skin is the game's own fit and is not judged.

**Measured** (round 3, 12 December 2026, `a_f_x_aa_local_swim_mixed_high_00 --look 1`, walk `gameplay@locomotion@female_type@ambient01@walk@stance_neutral/move`, plain glTF linear-blend skinning in numpy; Gate jobs G-59859, G-59862, G-59865 to G-59867):
- **Joints:** the four breast joints are kept (384 skin joints against 380 without the flag). All 384 inverse binds have unit axes, and each breast joint's rest world matches its bind to 0.0 mm. Rest shape against the no-flag export: 0.0 mm on all 20 meshes. Positions and indices are identical on all 20.
- **Transfer:** the bikini (`brabikini_fr1_002`) is the bust garment and `hand_fr1_000_nude_cull` the body skin. Of its 2,908 vertices, 1,344 took skin weights and 1,564 are over skin with no breast weight; 0 opposite side, 0 without skin in reach, 0 unmatched, 0 folded, 0 triangles skipped.
- **Weights against the no-flag export:** 1,203 body-skin vertices carry weight on the breast joints. Read each breast joint as its nearest non-breast ancestor, and every one of the 10,440 body-skin vertices has exactly the no-flag weights. The only other changed weights are the 1,344 transferred cup vertices. All weights sum to 1, use at most 8 joints, valid indices and no joint twice.
- **Turn test** (2,591 covered vertices at rest, 2,586 at walk t = 0.5 s): worst relative motion is 0.735 mm left at rest, 0.743 mm left in the walk, 0.719 mm right at rest and 0.679 mm right in the walk. 0 vertices over 2 mm on any of the three local axes, on either side. The turn moves the skin by up to 14.3 mm.
- **Walk against the no-flag export** (8 frames, 0 to 3.5 s): every vertex whose weights did not change is 0.000 mm off, and the body skin is 0.000 mm off. The transferred cup vertices differ by up to 4.39 mm, because they now follow the skin.
- **Clip channels:** the plan drops all four (their native parent `BM_*_Breast` is scaled). This walk has no keys on them: 69 channels with and without the flag.
- **Male swim look** `a_m_x_aa_local_swim_mixed_high_00 --look 31`, male walk (no top, so no eligible pair; Gate G-59864, G-59869, G-59873, G-59874): the four joints are kept. Nothing is transferred or folded, and no garment weight changes. 831 torso vertices of `hand_mr1_000_nude_cull` carry their breast share on the kept joints instead of `MH_RibMid`, the joint the no-flag rig merges it into. Read each breast joint as its parent, and all 9,914 torso vertices have exactly the no-flag weights. This is by design: a kept joint with no skin weight moves nothing, so a bare chest could not jiggle in Unreal. Until something animates those joints, each one rides its parent rigidly. Measured: 0.000 mm on all 9 meshes over 8 walk frames against the no-flag export, with 69 clip channels either way.

**Files:** `crates/sixng-core/src/obscura.rs` (new); `crates/sixng-core/src/outfit.rs` (`simplify_rig_with_secondary`, the private `simplify_rig_impl` with the keep rule, channel plan and transfer call; in the outfit exporter, the switch read, part roles, plan application and report); `crates/sixng-core/src/lib.rs`; `crates/sixng-cli/src/main.rs` (flag and scope).

**Tests** (`cargo test -p sixng-core --lib obscura`):
- `switch_guard_scopes_and_restores`
- `plain_simplify_never_keeps_secondary_joints`
- `keeps_only_the_breast_joints_with_unit_binds`
- `cup_over_breast_takes_skin_weights_and_everything_else_matches_no_flag`: a cup vertex weighted only to a torso garment helper is transferred; a strap over the sternum and a necklace keep their no-flag weights; every garment vertex is counted once.
- `searches_every_body_skin_primitive`: the covered breast patch sits in a second body-skin part.
- `garment_far_from_skin_is_reported_and_left_alone`: a top 20 cm off the skin is reported as `no_skin`, its riding vertex as `unmatched`, and keeps no-flag weights.
- `without_a_bust_garment_garments_fold_back_and_only_skin_rides`
- `top_follows_a_turned_full_breast`
- `degenerate_first_triangle_never_wins_and_never_gives_joint_zero`
- `channel_plan_keeps_rebases_or_drops_by_real_frame_change`
- `part_roles_from_names_rigs_and_layers`

## Patch B: `--anim-morphs` (facial morph curves in `--anim-only`)

**Flag:** `sixng outfit ... --anim-only --anim-morphs` (refused without `--anim-only`, and refused for `-o *.obj` before anything loads).

**Problem.** `--anim-only` clears all meshes after the clip loop. The GLB writer then skips every morph-weight channel whose mesh is missing. So a face clip (for example `face@face_human@gen_female@moods@base/gf_agitated_base_01`, 88 facial control tracks) exports its joint channels but loses every FACS morph curve (`face_000_l_innerbrow_raise` ...).

**What the flag does.**
1. Keeps only the primitives that some clip's morph channels drive (the head with its 423 targets, and the teeth when their jaw keys move). They keep skin and skeleton, with no materials and no textures. Every other primitive is emptied, so group and primitive indices stay valid and the writer skips them.
2. **Unique target names.** Unreal 5.9's glTF reader (`GenerateNames()`) replaces every target name in the file as soon as two collide, and the head and teeth both carry `face_037_jaw_forward`, `face_038_jaw_left`, `face_039_jaw_open` and `face_040_jaw_right`. So the mesh with the most targets (the head) keeps every name exactly. Every other kept mesh gets the prefix `<part name up to the first _>_`, for example `teethmodular_face_039_jaw_open`. Any remaining clash gets `_<group>_<prim>` appended. To drive a separately imported teeth asset with this clip, its targets need the same prefixed names.
3. **Valid normals.** A zero-length or non-finite normal on a kept mesh is replaced by the area-weighted normal of its triangles (+Z if it has none). The head has one, at vertex 4668.
4. **No empty arrays.** The shared writer leaves `"materials": []`, which glTF forbids. On this path the GLB's JSON chunk is rewritten without empty `materials`, `images`, `textures` and `samplers`. The BIN chunk is untouched. The no-flag path keeps its old bytes.

The export report gains `anim_morphs`: {`meshes_kept`, `morph_channels`, `normals_repaired`, `renamed_targets`, `renamed_meshes`, `rename_rule`}.

**Measured** (round 3, same model, `--rig helpers`, the clip above; Gate G-59871, G-59872, G-59875 to G-59877):
- **Without the flag:** 0 meshes, 17 joint channels, the same bytes as in rounds 1 and 2 (`cb2d92ec…ef73`). The validator still reports the writer's 2 errors (`EMPTY_ENTITY` on `/materials` and `/meshes`); that path is left as it was.
- **With it:** 2 meshes and 2 morph-weight channels of 618 keyframes over 0 to 10.283 s, beside the same 17 joint channels.
  - The head (`head_fr1_cau_085_m_full`) has 423 targets, its names identical, in order, to the head of the ordinary full outfit export (the no-flag walk export above). 119 of them change, for example `face_003_r_innerbrow_lower` from 0.051 to 0.243.
  - The teeth have 4 targets, all prefixed `teethmodular_`; 3 of them change.
  - 427 target names, 427 distinct. 1 normal repaired (head vertex 4668, zero length in the full export too); every kept normal is unit length. No `materials` key and no empty top-level array.
- **Khronos glTF Validator 2.0.0-dev.3.10** (npm `gltf-validator`, run locally): 0 errors, 0 warnings, 8 infos (`UNUSED_OBJECT`). The round-1 file still gives its 2 errors (`EMPTY_ENTITY /materials` and `ACCESSOR_VECTOR3_NON_UNIT` on the head's NORMAL).
- **`-o face.obj` with the flag:** refused before anything loads, with `--anim-morphs writes a GLB; -o *.obj cannot hold animation`; no file is written (Gate G-59860).
- File: 20.9 MB.

**Not yet checked:** the import into Unreal 5.9 (step 3 of the GTA VI plan).

**Files:** `crates/sixng-core/src/obscura.rs`; `crates/sixng-core/src/outfit.rs` (the switch read and `.obj` guard at the top of the exporter, the `anim_only` block after the clip loop, the GLB post-pass, the report); `crates/sixng-cli/src/main.rs` (flag, `.obj` guard). `gltf.rs` is unchanged.

**Tests:**
- `retain_morph_driven_keeps_only_animated_prims_and_indices`
- `flagged_face_glb_has_unique_names_valid_normals_and_no_empty_arrays`: writes a head-plus-teeth GLB with a zero normal, then checks no duplicate target name across meshes, the head names exact, the teeth prefixed, unit normals, no `materials` key and an unchanged BIN chunk.
- `drop_empty_arrays_leaves_other_glbs_alone`

## Patch F: `--face-layers` and `--anim-sibling-meshes` (faces, branch `obscura-face`)

Both act only with `--anim-only --anim-morphs` and are refused without them. Without the flags the output is byte-identical: the face clip `face@face_human@gen_male@blinks/gm_full_01` of `a_f_x_aa_junkie_mixed_mixed_low_00 --look 0` with `--anim-only --anim-morphs` hashes the same as the frozen `fork-4a67cd1e` build's, and so does an `--anim-only` walk without `--anim-morphs` exported by both builds (Obscurios `gta6-face\results\default-output.json`, Gate G-60321, G-60323 and G-60324).

Code: `crates/sixng-core/src/obscura_face.rs` (new). Hooks: `lib.rs` (`pub mod obscura_face;`); `outfit.rs`: `add_facial_rigs`, `eval_facial_clip` and `add_facial_expressions` each split into a wrapper plus a `*_from` / `eval_facial_controls` function that takes control tracks (same logic), the `face_layers` block right after the clip loop, the `siblings_of_root_joint` line after `drop_empty_top_level_arrays`, and `rep["face_layers"]`; `sixng-cli/src/main.rs`: the two flags, their guards and the `obscura_face::enter` scope.

**`--face-layers <SPEC>`.** Merges several face clips at the level of the game's facial controls and runs the merged controls through the head's expression solver once, so the combination correctives see the real expression. One glTF animation, `face_layers`, replaces the per-clip ones. SPEC: `;`-separated `base[:at]=<dictionary>/<clip>` (the mood; loops; `at` = start inside the clip), `gaze[:at]=<clip>` (loops), `blink:<start>=<clip>` (repeatable; `start` = shot time), `length=<s>`, optional `fps=<n>` (60). Every clip named must also be passed with `--clip`. Policy (ours; the game's own blend priority is not decoded): every control comes from the base; the gaze layer owns `face_l_eye` and `face_r_eye`; during a blink each signed eyelid control (negative closes, positive widens) blends from the base toward the blink with `e = |blink| / max|blink|`, so the authored close peak is held exactly and the lid returns to the base. The bone channels come from the canonical face rigs over the merged controls. The report gains `face_layers` with the policy, layers, the per-frame merged eye and eyelid controls and the blink envelope.

Why: the step 4 review (Obscurios `gta6-research\REVIEW-FACES-SOL.md`, section C) found the mood's wide-eye morphs opposing the blink's close morphs on every lid vertex, so layering solved clips by adding weights left a slit. Measured on two heads: with the merge the wide shape is 0.0 at every full-close key and both close shapes reach 1.0.

**`--anim-sibling-meshes`.** Moves every childless, transform-free skinned mesh node that is a scene root under the parent of the skin's root joint (the non-joint wrapper). JSON chunk only; BIN chunk and channel targets unchanged; a GLB without that wrapper is returned unchanged. Why: Unreal 5.9's glTF reader keeps a skinned mesh's morph-weight channels only when the mesh node shares the root joint's parent (`InterchangeGltfTranslator.cpp`, `bReuseMeshNode`); in the default layout the face clips import without curves.

**Tests** (`cargo test -p sixng-core --lib obscura`): `spec_parses_roles_times_and_rejects_bad_input`, `blink_holds_its_peak_over_a_wide_mood_and_hands_back`, `sibling_meshes_move_under_the_root_joints_parent_and_keep_the_bin`, `switches_scope_and_restore`.

### Patch F, lid amounts: `lids=` and `blink:<start>@<l>,<r>` (branch `obscura-lids`)

13 December 2026, round 3 step 3 (the lid recipe; Obscurios `gta6-face\README.md`, "Lid recipe"). Two more `--face-layers` items, off unless given: `lids=<l>,<r>` sets a squint per eye for every blink, and `blink:<start>@<l>,<r>=<clip>` gives one blink its own. Over each blink the squint control (`face_l_eye_squint`, `face_r_eye_squint`) blends from the base toward `max(base, amount)` with that side's eyelid weight, so a full close holds `max(base, amount)`, a mood's own squint is never added twice, and outside the blinks the control is the base's. The merged controls go through the solver as before. The report gains `lids` (the amounts per blink) and the per-frame squint controls. Without these items the merge, the GLB and the policy text are unchanged: the s20 blink variant (`--face-layers`, no lid item) and an `--anim-only` walk (no new flag) are byte-identical to the frozen `fork-819b2694` build (Obscurios `gta6-face\results\lids-default-output.json`, Gate G-61629).

**What it showed, and why the recipe does not use it.** A sweep through every head's solver (21 exports, squint 0 to 1 in 0.05 steps, one blink each; G-61621) found that the squint control also drives the close-plus-squint corrective (`face_225_l_eyelid_close_x_eye_squint`, `face_226_...`) at the same weight, and that corrective undoes the squint on the lid: no head that leaks at close 1.0 closes at any squint through the solver. As morph weights added after the solve, squint closes 20 of the 21 exports. The lid recipe is therefore applied after the solve, in Obscurios `gta6-face\prep_face.py`. This switch stays as the measurement tool; merging it is the lead's call.

Code: `obscura_face.rs` only (`Layer.squint`, `LayerSpec.lids`, `lid_pair`, the squint branch in `merge_controls`); the CLI help line in `sixng-cli/src/main.rs`. Test: `lid_recipe_adds_squint_over_the_blink_once` (recipe at full close, half at half close, the mood's larger squint kept, a blink's own amount, nothing outside the blinks, no squint track without a recipe); `spec_parses_roles_times_and_rejects_bad_input` covers the new items. Gate: patch tests and release build G-61581 (19 passed).

## Carrying the patches onto a new upstream tag

On every upstream release (the author tags almost daily):

1. `git fetch upstream --tags` and note the new tag, for example `v0.50.0`.
2. `git checkout obscura`, then `git merge <tag>`. (A rebase keeps the history linear, but it rewrites the pushed branch. Prefer the merge.)
3. Resolve conflicts. They can only touch the hooks:
   - `crates/sixng-core/src/lib.rs`: `pub mod obscura;`.
   - `crates/sixng-core/src/outfit.rs`, at `simplify_rig_with`: the function now forwards to `simplify_rig_impl(groups, joints, mode, None, &mut None)`, and `simplify_rig_with_secondary` sits beside it. If upstream changed the body of `simplify_rig_with`, carry its changes into `simplify_rig_impl`. Inside it: the `keep_sec` line before the keep loop, `|| (keep_sec && crate::obscura::is_breast_secondary(&j.name))` in the `BakedHelpers` keep rule, and the `sec_plan` / `transfer_bust_weights` block around `*joints = new_joints;`.
   - `crates/sixng-core/src/outfit.rs`, in `export_outfit_lod_complete_with_baked_skins`:
     - the `let sw = crate::obscura::current();` block after the `parts.is_empty()` check;
     - `part_roles` (declared before the part loop, pushed before `groups.push`);
     - `sec_report` and the `simplify_rig_with_secondary` call in the rig match;
     - the `apply_channel_plan` block right after `clip_channels(...)`;
     - the `anim_morphs` branch in the `if anim_only { ... }` block;
     - the `drop_empty_top_level_arrays` line after `mesh_glb_with`;
     - `rep["anim_morphs"]` and `rep["rig"]["keep_secondary"]`.
   - `crates/sixng-cli/src/main.rs`: the two fields at the end of `Cmd::Outfit`, the same two names in its destructuring, and the guard lines and `obscura::enter` scope at the top of the `Cmd::Outfit` arm.

   `grep -n "obscura::" crates` lists every hook.
4. Check upstream's own changes against the patches. Did helpers mode change which joints it keeps, or start keeping `SEC_*` itself? Did the anim-only path, the morph-channel writer or the empty-materials output change? Then adapt or retire the patch.
5. Build and test through PC Gate: `cargo test --workspace`, then `cargo build --release -p sixng-cli -p sixng-gui`.
6. Rerun the regression checks with the new `target\release\sixng.exe`:
   - default `--rig helpers` output (no flag) is byte-identical to the new upstream tag's own build, and so is the `--anim-only` face clip without the flag;
   - Patch A: the four joints, unit binds, 0 mm rest difference, and the 15° turn under 2 mm of relative motion on both sides, on `a_f_x_aa_local_swim_mixed_high_00 --look 1`; on `a_m_x_aa_local_swim_mixed_high_00 --look 31`, 0 mm deformation against the no-flag export over the walk;
   - Patch B: the face clip above holds the head's morph channels with unique names, they change over time, and the Khronos validator reports 0 errors;
   - the 20-person fit test of the GTA VI plan does not get worse.
7. Only then switch the production SixNG folder to the new build, and push `obscura` to `origin`.

Upstream pull requests are the owner's call. None has been opened.
