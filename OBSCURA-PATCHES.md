# OBSCURA patches

This branch (`obscura`) is the OBSCURA channel's fork of SixNG ([holdmysocks/SixNG](https://github.com/holdmysocks/SixNG)), kept at [manol3/SixNG](https://github.com/manol3/SixNG). Base: upstream `master` at v0.49.0 plus #918 (`e78164c6`).

Two patches. Both sit behind their own `sixng outfit` flag and are off by default. Without the flags, the output is byte-identical to upstream (checked: the `--rig helpers` GLB of `a_f_x_aa_local_swim_mixed_high_00 --look 1` with the walk clip has the same SHA-256 before and after the patch).

Nearly all of the code is in one new file, `crates/sixng-core/src/obscura.rs`. Upstream files get small hooks marked `OBSCURA patch A` / `OBSCURA patch B`, so a merge conflict stays small.

## Patch A: `--keep-secondary` (breast secondary joints in `--rig helpers`)

**Flag:** `sixng outfit ... --rig helpers --keep-secondary` (refused without `--rig helpers`).

**Problem.** `--rig helpers` keeps only `SKEL_`, `MH_`, `RB_` and `FB_` joints (`is_baked_helper_bone`). It drops `SEC_L/R_Full_Breast` and `SEC_L/R_Mid_Breast`, so their skin weight collapses onto `MH_RibMid` and nothing can jiggle the bust. The garment helpers over the bust (`GM_Bra_*_Breast*`) are pruned too. The rule that hands their weight on never targets `SEC_`.

**What the flag does.**
1. Keeps every `SEC_*` joint. Like every kept joint, it gets a unit-scale, orthonormal bind at its shaped position. `SEC_*_Full_Breast` is re-parented past the pruned, scaled `BM_*_Breast` onto `MH_RibMid`.
2. A pruned breast garment joint (`GM_*` with "breast" in its name, lateral only) gives its weight to the nearest same-side kept `SEC_*` joint within 14 cm. Any other joint keeps the upstream rule.
3. Every garment vertex that then rides a `SEC_*` joint takes the body skin's weights instead: they are interpolated (barycentric) at the closest point on the body skin, within 5 cm. "Garment" means a primitive with weight on any native `GM_*` joint. "Body skin" means the non-garment primitive with the most `SEC_*`-weighted vertices. Step 2 alone was not enough: on the test model the cup's `GM_Bra` share was about 55%, so mapping it all to `SEC_` gave the top about 0.8 `SEC_` share over skin with about 0.44. Under a 15° turn the top then left the skin by up to 6.9 mm.
4. Drops clip channels on `SEC_*` joints, if a clip has any. Their keys are local to the pruned native parent, so they would misplace the re-parented joint. The clip report counts them as `secondary_channels_dropped`.

Rest positions are not changed. Only weights move.

**Measured** (`a_f_x_aa_local_swim_mixed_high_00 --look 1`, walk `gameplay@locomotion@female_type@ambient01@walk@stance_neutral/move`, plain glTF linear-blend skinning in numpy):
- The GLB has `SEC_L_Full_Breast`, `SEC_L_Mid_Breast`, `SEC_R_Full_Breast` and `SEC_R_Mid_Breast`. Every inverse bind has unit axes (all 384 joints between 1.000000 and 1.000000).
- Rest shape against the same export without the flag: 0.0 mm on all 20 meshes.
- `SEC_L_Full_Breast` turned 15° about each of its local axes. For the 2,591 bikini-top vertices within 30 mm of the skin, the top moves with its closest skin surface point within 0.74 mm at most (limit 2 mm), at rest and at walk t = 0.5 s. The native `--rig clean` export scores 7.3 mm on the same test.

**Files:** `crates/sixng-core/src/obscura.rs` (new), `crates/sixng-core/src/outfit.rs` (`simplify_rig_with`: keep rule, target pick, garment set, transfer call; the outfit exporter drops `SEC_*` clip channels), `crates/sixng-core/src/lib.rs`, `crates/sixng-cli/src/main.rs` (flag).

**Tests** (`cargo test -p sixng-core --lib obscura`):
- `default_helpers_rig_is_unchanged_without_the_switch`
- `keep_secondary_keeps_sec_joints_with_unit_binds_and_moves_bra_weights`
- `keep_secondary_top_follows_a_turned_full_breast`
- `breast_garment_joint_targets_nearest_same_side_sec_joint`
- `closest_point_barycentric_is_exact_inside_and_on_edges`
- `drop_secondary_channels_only_drops_sec_joints`

## Patch B: `--anim-morphs` (facial morph curves in `--anim-only`)

**Flag:** `sixng outfit ... --anim-only --anim-morphs` (refused without `--anim-only`).

**Problem.** `--anim-only` clears all meshes after the clip loop. The GLB writer then skips every morph-weight channel whose mesh is missing. So a face clip (for example `face@face_human@gen_female@moods@base/gf_agitated_base_01`, 92 facial controls) exports its joint channels but loses every FACS morph curve (`face_000_l_innerbrow_raise` ...).

**What the flag does.** It keeps only the primitives that some clip's morph channels drive (the head with its 423 targets, and the teeth when their jaw keys move). They are written with their `extras.targetNames`, skin and skeleton, but no materials and no textures. Every other primitive is emptied, so group and primitive indices stay valid and the writer skips them. The glTF form is the standard one: a skinned mesh with morph targets, plus an animation channel with `target.path = "weights"` on its node. The export report gains `anim_morphs: {meshes_kept, morph_channels}`.

**Measured** (same model, `--rig helpers`, the clip above): without the flag, 0 meshes and 17 joint channels (no morph channel). With it, 2 meshes (head with 423 targets, teeth with 4) and 2 morph-weight channels, each with 618 keyframes over 0 to 10.283 s. 119 head targets change, for example `face_003_r_innerbrow_lower` from 0.051 to 0.243 and `face_031_r_eye_squint` from 0.274 to 0.326. File: 20.9 MB, against 0.27 MB without the flag.

**Not yet checked:** the import into Unreal 5.9 (step 3 of the GTA VI plan). The form is the one the glTF importer reads for morph target curves on a skeletal mesh, but no Unreal job has run on it.

**Files:** `crates/sixng-core/src/obscura.rs`, `crates/sixng-core/src/outfit.rs` (the `anim_only` block after the clip loop, and the report), `crates/sixng-cli/src/main.rs` (flag). `gltf.rs` is unchanged.

**Tests:**
- `retain_morph_driven_keeps_only_animated_prims_and_indices`
- `anim_only_glb_keeps_morph_channels_with_target_names` (writes a GLB and reads back its meshes, `targetNames` and `weights` channel)

## Carrying the patches onto a new upstream tag

On every upstream release (the author tags almost daily):

1. `git fetch upstream --tags` and note the new tag, for example `v0.50.0`.
2. `git checkout obscura`, then `git merge <tag>`. (A rebase keeps the history linear, but it rewrites the pushed branch. Prefer the merge.)
3. Resolve conflicts. They can only touch the hooks:
   - `crates/sixng-core/src/lib.rs`: `pub mod obscura;`.
   - `crates/sixng-core/src/outfit.rs`, in `simplify_rig_with`: the `keep_sec` line before the keep loop; `|| (keep_sec && crate::obscura::is_secondary_bone(&j.name))` in the `BakedHelpers` keep rule; the `secondary_target_for(...)...unwrap_or_else(|| pick_pruned_gm_target(...))` wrap; `let garments = ...` before the bake loop; the `transfer_bust_weights` call after `*joints = new_joints;`.
   - `crates/sixng-core/src/outfit.rs`, in the outfit exporter: the `drop_secondary_channels` block right after `clip_channels(...)`; the `anim_morphs()` branch in the `if anim_only { ... }` block after the clip loop; `rep["anim_morphs"]`.
   - `crates/sixng-cli/src/main.rs`: the two fields at the end of `Cmd::Outfit`, the same two names in its destructuring, and the four guard and `set_*` lines at the top of the `Cmd::Outfit` arm.
   
   `grep -n "obscura::" crates` lists every hook.
4. Check upstream's own changes against the patches. Did helpers mode change which joints it keeps, or start keeping `SEC_*` itself? Did the anim-only path or the morph-channel writer change? Then adapt or retire the patch.
5. Build and test through PC Gate: `cargo test --workspace`, then `cargo build --release -p sixng-cli -p sixng-gui`.
6. Rerun the regression checks with the new `target\release\sixng.exe`:
   - default `--rig helpers` output (no flag) is byte-identical to the new upstream tag's own build;
   - Patch A: the `SEC_` joints, unit binds, 0 mm rest difference and the 15° turn under 2 mm on `a_f_x_aa_local_swim_mixed_high_00 --look 1`;
   - Patch B: the face clip above holds the head's morph channels, and they change over time;
   - the 20-person fit test of the GTA VI plan does not get worse.
7. Only then switch the production SixNG folder to the new build, and push `obscura` to `origin`.

Upstream pull requests are the owner's call. None has been opened.
