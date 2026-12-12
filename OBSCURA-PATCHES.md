# OBSCURA patches

This branch (`obscura`) is the OBSCURA channel's fork of SixNG ([holdmysocks/SixNG](https://github.com/holdmysocks/SixNG)), kept at [manol3/SixNG](https://github.com/manol3/SixNG). Base: upstream `master` at v0.49.0 plus #918 (`e78164c6`).

Two patches. Both sit behind their own `sixng outfit` flag and are off by default. Without the flags, the output is byte-identical to upstream. Checked: the `--rig helpers` GLB of `a_f_x_aa_local_swim_mixed_high_00 --look 1` with the walk clip hashes `39f80846…3764` before and after the patches, and the `--anim-only` face clip export without the flag is byte-identical too.

Nearly all of the code is in one new file, `crates/sixng-core/src/obscura.rs`. Upstream files get small hooks marked `OBSCURA patch A` / `OBSCURA patch B`, so a merge conflict stays small. Round 2 (12 December 2026) answered the review in `REVIEW-FORK-PATCHES-SOL.md` (Obscurios workspace).

## How the switches reach the exporter

The CLI opens a scope with `sixng_core::obscura::enter(Switches { keep_secondary, anim_morphs })` for the one `outfit` command. The switches are thread-local, and the guard is not `Send`. The outfit exporter reads them once when it starts (`obscura::current()`). The shared drawable rig reducer (`export.rs`, `simplify_rig_with`) never reads them, so `--rig helpers` on any other export is unchanged. A library caller sets the switches the same way, on the thread that runs the export.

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
3. **Transfer, only when a bust garment and a body skin are both present.** For each bust-garment vertex, the closest point is searched on all body-skin triangles within 5 cm. Degenerate and non-finite triangles and candidates are skipped. The vertex is transferred when the triangle under it carries breast weight on the vertex's own side (left or right of the midpoint between the two full joints). It then takes the barycentric skin weights of that point, whether or not it had a breast weight before. If the triangle carries only the other side's breast weight, it is counted as `opposite_side` and left alone. If it is over skin with no breast weight, it is left alone.
4. **Fold-back.** Every vertex that is not body skin and was not transferred, but rides a breast joint (a native `SEC_` weight on a garment, necklace and so on), has that weight moved to the nearest kept non-breast ancestor. That is exactly the joint the no-flag rig merges it into. A vertex that rode a breast joint but found no breast skin of its side is counted as `unmatched`.
5. **Clip channels on the four joints**, decided from the real frame change (`obscura::secondary_channel_plan`). With `D = W_newparent⁻¹ · W_oldparent` and `F = W_old⁻¹ · W_new` (rest worlds):
   - **keep** when `D` and `F` are identity;
   - **rebase** when `D` is rigid and `F` is identity: rotation keys become `rot(D)·q`, translation keys `D·t`, and scale keys are dropped;
   - **drop** otherwise, for example under the scaled `BM_*_Breast` parent.

   When the helpers bake fails and the native rig is kept, there is no plan and nothing is touched. The clip report counts `secondary_channels: {kept, rebased, dropped}`.
6. Rest positions are not changed. Only weights move.

The export report gains `rig.keep_secondary`: `kept_joints`, `body_parts`, `garment_parts`, `eligible_pair`, `transfer` {`garment_vertices`, `transferred`, `unmatched`, `opposite_side`, `folded`, `skipped_triangles`} and `channel_plan`.

**The 2 mm limit is relative motion** (the lead's ruling, 12 December 2026). The covered top vertices are those within 30 mm of the torso skin at rest. Under a 15° turn of `SEC_*_Full_Breast` about each local axis, each covered vertex's displacement, minus the displacement of its closest skin surface point (barycentric on the closest torso triangle), must stay under 2 mm. Both sides are checked. The rest clearance between top and skin is the game's own fit and is not judged.

**Measured** (round 2, `a_f_x_aa_local_swim_mixed_high_00 --look 1`, walk `gameplay@locomotion@female_type@ambient01@walk@stance_neutral/move`, plain glTF linear-blend skinning in numpy):
- **Joints:** the four breast joints are kept, and all 384 inverse binds have unit axes. Rest shape against the no-flag export: 0.0 mm on all 20 meshes.
- **Transfer:** 1,344 of the bikini's 2,908 vertices took skin weights. 0 unmatched, 0 opposite-side, 0 folded.
- **Turn test** (2,591 covered vertices at rest, 2,586 at walk t = 0.5 s): worst relative motion is 0.735 mm left at rest, 0.743 mm left in the walk, 0.719 mm right at rest and 0.679 mm right in the walk. 0 vertices over 2 mm on any axis.
- **Walk against the no-flag export** (8 frames): every vertex whose weights did not change is 0.000 mm off, and the body skin is 0.000 mm off. The transferred cup vertices differ by up to 4.39 mm, because they now follow the skin.
- **Male swim look** `a_m_x_aa_local_swim_mixed_high_00 --look 31` (no top, so no eligible pair): 831 torso vertices carry their breast weight on the kept `SEC_` joints instead of the parent joint the no-flag rig merges them into. This is by design: without that weight the kept joints would move nothing, and a bare chest could not jiggle. Until something animates those joints, each one rides its parent rigidly, so the skinned torso is identical. Measured: 0.000 mm over 8 walk frames against the no-flag export. No garment weight changed.

**Files:** `crates/sixng-core/src/obscura.rs` (new); `crates/sixng-core/src/outfit.rs` (`simplify_rig_with_secondary`, the private `simplify_rig_impl` with the keep rule, channel plan and transfer call; in the outfit exporter, the switch read, part roles, plan application and report); `crates/sixng-core/src/lib.rs`; `crates/sixng-cli/src/main.rs` (flag and scope).

**Tests** (`cargo test -p sixng-core --lib obscura`):
- `switch_guard_scopes_and_restores`
- `plain_simplify_never_keeps_secondary_joints`
- `keeps_only_the_breast_joints_with_unit_binds`
- `cup_over_breast_takes_skin_weights_and_everything_else_matches_no_flag`
- `without_a_bust_garment_garments_fold_back_and_only_skin_rides`
- `top_follows_a_turned_full_breast`
- `degenerate_first_triangle_never_wins_and_never_gives_joint_zero`
- `channel_plan_keeps_rebases_or_drops_by_real_frame_change`
- `part_roles_from_names_rigs_and_layers`

## Patch B: `--anim-morphs` (facial morph curves in `--anim-only`)

**Flag:** `sixng outfit ... --anim-only --anim-morphs` (refused without `--anim-only`, and refused for `-o *.obj` before anything loads).

**Problem.** `--anim-only` clears all meshes after the clip loop. The GLB writer then skips every morph-weight channel whose mesh is missing. So a face clip (for example `face@face_human@gen_female@moods@base/gf_agitated_base_01`, 92 facial controls) exports its joint channels but loses every FACS morph curve (`face_000_l_innerbrow_raise` ...).

**What the flag does.**
1. Keeps only the primitives that some clip's morph channels drive (the head with its 423 targets, and the teeth when their jaw keys move). They keep skin and skeleton, with no materials and no textures. Every other primitive is emptied, so group and primitive indices stay valid and the writer skips them.
2. **Unique target names.** Unreal 5.9's glTF reader (`GenerateNames()`) replaces every target name in the file as soon as two collide, and the head and teeth both carry `face_037_jaw_forward`, `face_038_jaw_left`, `face_039_jaw_open` and `face_040_jaw_right`. So the mesh with the most targets (the head) keeps every name exactly. Every other kept mesh gets the prefix `<part name up to the first _>_`, for example `teethmodular_face_039_jaw_open`. Any remaining clash gets `_<group>_<prim>` appended. To drive a separately imported teeth asset with this clip, its targets need the same prefixed names.
3. **Valid normals.** A zero-length or non-finite normal on a kept mesh is replaced by the area-weighted normal of its triangles (+Z if it has none). The head has one, at vertex 4668.
4. **No empty arrays.** The shared writer leaves `"materials": []`, which glTF forbids. On this path the GLB's JSON chunk is rewritten without empty `materials`, `images`, `textures` and `samplers`. The BIN chunk is untouched. The no-flag path keeps its old bytes.

The export report gains `anim_morphs`: {`meshes_kept`, `morph_channels`, `normals_repaired`, `renamed_targets`, `renamed_meshes`, `rename_rule`}.

**Measured** (round 2, same model, `--rig helpers`, the clip above):
- **Without the flag:** 0 meshes, 17 joint channels.
- **With it:** 2 meshes and 2 morph-weight channels of 618 keyframes over 0 to 10.283 s.
  - The head has 423 targets, its names identical to the round-1 export; 119 of them change, for example `face_003_r_innerbrow_lower` from 0.051 to 0.243.
  - The teeth have 4 targets, all prefixed `teethmodular_`.
  - 427 target names, 427 distinct. 1 normal repaired. No `materials` key.
- **Khronos glTF Validator 2.0.0-dev.3.10** (npm `gltf-validator`, run locally): 0 errors, 0 warnings, 8 infos (`UNUSED_OBJECT`). Round 1's file had 2 errors (`EMPTY_ENTITY /materials` and `ACCESSOR_VECTOR3_NON_UNIT` on the head's NORMAL).
- File: 20.9 MB.

**Not yet checked:** the import into Unreal 5.9 (step 3 of the GTA VI plan).

**Files:** `crates/sixng-core/src/obscura.rs`; `crates/sixng-core/src/outfit.rs` (the switch read and `.obj` guard at the top of the exporter, the `anim_only` block after the clip loop, the GLB post-pass, the report); `crates/sixng-cli/src/main.rs` (flag, `.obj` guard). `gltf.rs` is unchanged.

**Tests:**
- `retain_morph_driven_keeps_only_animated_prims_and_indices`
- `flagged_face_glb_has_unique_names_valid_normals_and_no_empty_arrays`: writes a head-plus-teeth GLB with a zero normal, then checks no duplicate target name across meshes, the head names exact, the teeth prefixed, unit normals, no `materials` key and an unchanged BIN chunk.
- `drop_empty_arrays_leaves_other_glbs_alone`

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
