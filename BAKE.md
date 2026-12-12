# Patch C: the game's run-time rig, baked per clip frame

Working notes of the `obscura-bake` branch (step 3 of the GTA VI plan, `3-Skill\proofs\game-route\gta6-research\FINAL-PLAN.md` in the Obscurios workspace). The patch itself is described in `OBSCURA-PATCHES.md`, "Patch C".

## Method

`sixng outfit ... --bake-rigs` (native rig only). Per clip frame:

1. Clean native locals: the shared skeleton's bind-relative locals and each garment's stored locals. Every joint the clip keys takes the clip's value.
2. Body chain on the shared skeleton: the rest body rigs SixNG already runs (`LOD0_Body_Shapes`, mouth, teeth), then the run-time entries (`deformation`, `deformation[1]`, `deformation[2]`) of the body rig sets (rig paths under `/body/`), in group, then priority order, `canonical@legacy` included.
3. Each part on its own copy: the rest garment chain SixNG runs, then the part's own run-time entries in group and priority order. `GarmentSurface` rigs run again here, after the body pose rigs.
4. Model transforms with the game's per-axis scale rule, per part, merged into the exported skeleton.
5. Every non-`SKEL_` joint a part bakes hangs from its nearest `SKEL_` ancestor and gets full local channels (translation, rotation, scale), constant channels as one key. `SKEL_` channels are the clip's.

Status: in progress. Measurements below.
