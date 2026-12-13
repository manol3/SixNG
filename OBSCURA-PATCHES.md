# OBSCURA patches

This branch (`obscura`) is the OBSCURA channel's fork of SixNG ([holdmysocks/SixNG](https://github.com/holdmysocks/SixNG)), kept at [manol3/SixNG](https://github.com/manol3/SixNG). Base: upstream `master` at v0.49.0 plus #918 (`e78164c6`).

Three patches. Each sits behind its own `sixng outfit` flag and is off by default. Without the flags, the output is byte-identical to upstream. Checked: the `--rig helpers` GLB of `a_f_x_aa_local_swim_mixed_high_00 --look 1` with the walk clip hashes `39f80846…3764`, the same as the upstream `e78164c6` build (the review's comparison, Gate G-59829), and still does after round 3 (Gate G-59859). Without the flag, the `--anim-only` face clip export (`cb2d92ec…ef73`) and the male `--look 31` walk export (`28561e24…c84d`) are byte-identical across rounds 1 to 3; they were not compared with an upstream build.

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

## Patch C: `--bake-rigs` (the game's run-time rig, baked per clip frame)

**Status: experimental, stopped at its gate (13 December 2026).** No variant beats `--rig helpers` on the walk; production stays on `--rig helpers` plus the shot verdict. The code stays behind its flag. Verdict, variant table and every review item: `BAKE.md`.

**Flags:** `sixng outfit ... --clip ... --bake-rigs` (native rig only; refused with `--rig clean|simple|helpers`, with `--pose`, without a clip, and for clips with facial control tracks). `--bake-no-legacy` leaves the `canonical@legacy` rigs out. `--bake-variant <spec>` picks the stages: `broad` (default), `broad-rest`, `surface-pose`, `surface-rest`, `surface-only-rest`, each with optional `+shapes`, `+context`, `+accessory`, `+heels`, `+cull`, `+other`, `+ties`, and the round-2 leads `+carry` (virtual names and rig-written floats carry from frame to frame; time and frame-time inputs fed when a rig reads one), `+tracks` / `+tracksset` (the clip's body-control float tracks feed the rigs, added to or replacing the look's values), `+garmentinputs` (each part's asset rig-preset floats feed the rigs), `+heelsboth` (both the full and the reduced-detail heel program) and `+shoeheel` (no bare-foot heel program when a shoe carries one).

**What the flag does.**
1. Per clip frame: clean native locals, the clip's keys, then the rigs the parts' rig sets list in `identity`, `deformation`, `deformation[1]` and `deformation[2]` that the variant's stages keep, in one priority order (ties: group, then listing order, reversed by `+ties`). Per-LOD variants are left out. Rigs SixNG runs at rest that no rig set lists are added. The `*-rest` variants write SixNG's fitted rest plus the difference between each frame's result and the default pose's (Fable's partial bake).
2. **Joints.** One shared skeleton; one instance of each part's own joints. Own joints that two parts merged into one exported joint are split (`<name>.bake<group>`, that part's influences remapped). A rig reads, in order: shared joints, its part's own joints, its part's private instances of names it wrote, the named outfit layer's joint or the only part that has the name, then the shared stage's virtual names. A rig moved to the shared stage (it writes only shared joints) keeps its listing part for those lookups. Writes go to shared joints, the part's own joints or the part's private instance; another part's joint is never written. A part's write over another part's value on a shared joint, without reading it, fails. The planner checks the schedule with the same lookup and output rule as the evaluator.
3. **Missing names.** A rig that reads a name it alone writes starts it at identity (as SixNG at rest). A rig reading a name nothing provides is skipped, with the trace (the rigs of the person's rig sets, every group, that write it), only when it moves no skinned joint and no later rig reads it; otherwise the export stops with that trace.
4. Every baked joint outside the all-`SKEL_` skeleton hangs from its nearest kept ancestor with full local channels. Kept `SKEL_` channels are the clip's; a rig that changes a kept joint, a baked local that needs shear above 1e-4, or a written `SKEL_` chain more than 0.05 mm from the bake stops the export.
5. The evaluator: `0x57` is the distance between two points; `0x86` reads its fourth count, and every `0x86` block's span is checked (up to 3 bytes of padding, only zero bytes after the last block). Dictionaries `canonical@legacy` and `pipelined@source` are found next to the other two. Default paths keep their old reading.

The report: `bake_rigs` (variant, schedule with stages, `leads` (each part's asset rig-preset floats and the rigs that read them, heel programs dropped, time inputs read), split joints, skipped rigs and missing-name traces, self-initialised reads, `bind_check` with the pose rigs' worst output against input) and per clip `bake_rigs` (frames, channels, gaps, overlaps of one priority, `float_tracks` (each float track of the clip: body control, rig input or unread), writes over shared-stage values, float inputs read as zero, `hip_abdomen_trace`: per program the largest change it applies to hip and abdomen helpers and whose values it read).

**Measured:** see `BAKE.md` (round 1 and the fix round). Without the flag the output stays byte-identical to `fork-4a67cd1e`.

**Files:** `crates/sixng-core/src/obscura_bake.rs` (new); `crates/sixng-core/src/bodyshape.rs` (patch C section, the `exec` split, `0x57` and the `0x86` fourth list behind `fixed`, `mouth_rig_path_for`, some helpers `pub(crate)`); `crates/sixng-core/src/export.rs` (`ped_skin`: rest rig paths, `obscura_bake::capture`); `crates/sixng-core/src/outfit.rs` (guards, `plan` with joint splits, `bind_check`, `reparent`, `bake_clip`, the report); `crates/sixng-core/src/lib.rs`; `crates/sixng-cli/src/main.rs` (three flags, `obscura_bake::enter_with`).

**Tests** (`cargo test -p sixng-core --lib obscura_bake`): `distance_block_0x57_runs_only_in_the_bake`, `additive_block_reads_its_fourth_list`, `additive_block_with_the_wrong_span_fails_loudly`, `additive_block_trailing_bytes_must_be_padding`, `legacy_dictionary_is_routed_and_probed_next_to_canonical`, `collision_blocks_skip_their_rig_and_other_unknown_blocks_fail`, `missing_bone_input_and_unknown_input_kind_fail_loudly`, `lower_detail_variants_are_left_out`, `skel_joint_under_a_helper_is_not_kept`, `parts_placing_one_exported_joint_differently_fail_loudly`, `each_part_drives_its_own_instance_of_a_same_named_joint`, `a_part_overwriting_another_parts_value_fails_and_a_chained_write_passes`, `writes_to_another_parts_joint_stay_private_to_the_writer`, `reads_of_a_joint_several_parts_have_go_to_the_named_layer_only`, `baked_channels_reproduce_the_rig_result_under_the_kept_parent`, `a_rig_writing_a_kept_skel_joint_fails`, `rest_relative_output_is_the_rest_at_the_default_pose`, `carried_state_accumulates_across_frames_and_fresh_frames_do_not`, `stages_and_variants`.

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

   - Patch C: `crates/sixng-core/src/bodyshape.rs` (its patch C section, the `exec` split and the `fixed` arms in `0x86` and `0x57`), `export.rs` (`ped_skin`: `rest_paths`, `bake_rest_body`, the `obscura_bake::capture` block), `outfit.rs` (the `bake_sw` block, `bake_plan` after `attach_accessories`, `bake_clip` after `clip_channels`, `rep["bake_rigs"]`), `lib.rs` and the three CLI flags.

   `grep -n "obscura::\|obscura_bake" crates` lists every hook.
4. Check upstream's own changes against the patches. Did helpers mode change which joints it keeps, or start keeping `SEC_*` itself? Did the anim-only path, the morph-channel writer or the empty-materials output change? Then adapt or retire the patch.
5. Build and test through PC Gate: `cargo test --workspace`, then `cargo build --release -p sixng-cli -p sixng-gui`.
6. Rerun the regression checks with the new `target\release\sixng.exe`:
   - default `--rig helpers` output (no flag) is byte-identical to the new upstream tag's own build, and so is the `--anim-only` face clip without the flag;
   - Patch A: the four joints, unit binds, 0 mm rest difference, and the 15° turn under 2 mm of relative motion on both sides, on `a_f_x_aa_local_swim_mixed_high_00 --look 1`; on `a_m_x_aa_local_swim_mixed_high_00 --look 31`, 0 mm deformation against the no-flag export over the walk;
   - Patch B: the face clip above holds the head's morph channels with unique names, they change over time, and the Khronos validator reports 0 errors;
   - the 20-person fit test of the GTA VI plan does not get worse.
7. Only then switch the production SixNG folder to the new build, and push `obscura` to `origin`.

Upstream pull requests are the owner's call. None has been opened.
