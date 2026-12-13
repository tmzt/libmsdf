---
title: Frame cost - shading only what each command covers, culling, and caching
date: 2026-12-12
status: In implementation
covers: >
  The cost of a frame in libmsdf's GPU renderer, which today shades every
  pixel of the target once per draw command. Covers a measurement step
  (a cost model, a frame dump and GPU timing, calibrated on a Galaxy S23);
  folding each command's conservative bounds into its per-instance clip
  at lowering; culling commands that cover nothing; screen-tile binning so
  each pixel loops only over the commands that can reach it, with the
  in-shader compositing kept exactly as it is; a horizontal reject and a
  shorter glyph loop for text runs; per-command quads as the measured
  alternative to tiles, and why they are not the first choice; caching
  (unchanged frames, retained layers, dirty tiles, shaped runs and the
  lowered frame), each with what invalidates it; what an app can do on
  its own side, with Felt's numbers; the API and version consequences;
  the dependents that move; and the tests across every app that uses
  libmsdf.
sources:
  - >
    Owner (Tim), 2026-12-12, in Felt's session: "for libmsdf we need a
    comprehensive plan, we might also want to consider caching in places.
    we also need to identify what parts of the screen are yielding so many
    draw commands". Earlier the same day the owner chose to fix Felt's own
    command count first (Felt's board ink made solid) and to keep this
    change for later, noting that it is breaking and needs testing across
    the apps that use libmsdf.
  - >
    Felt's draw command census, 2026-12-12, at the S23's size (384 x
    823.47 dp, scale 2.8125, 1080 x 2316 px = 2.50 M px), Felt
    out/ui/20261212_01_draw_command_census/census.md and out/ui/log.md.
    Per screen, commands / work today (G fragment evaluations, the model
    of section 2) / work if shaded only in each command's bounds:
    board at hex 11, 389 / 1.39 / 0.024 (129 commands wholly off screen,
    30% of the work); hex 11 opened with the drill over the Hex Intro,
    495 / 2.59 / 0.028; the Hex Intro alone, 198 / 0.79 / 0.016; hex 11's
    table in hand 1, 213 to 216 / 0.79 / 0.009 to 0.014; the table with
    the deck view open, 520 / 2.62 / 0.032. Screen tiles of 32 px: 0.015
    to 0.053 G. Path fills are 43% of the board's work today and 68% with
    the deck view open (146 to 710 segments a frame), under 7 M in bounds.
    Text runs are 2% of today's work but the largest part of the in-bounds
    work on the table screens (5 to 19 M of 9 to 32 M). CPU per frame for
    the app's draw, flush and lowering, release on an M4: 0.56 to 2.56 ms.
    The settings drawer (libcontrols) adds 18 instances.
  - >
    Felt's S23 GPU times, out/poker/log.md: the board at 1,355 commands
    (dashed ink) took 1,888.8 ms of GPU time a frame and the Adreno 740
    then faulted (20261212_15); with solid ink (389 here, 473 on the
    phone) about 1.2 s; the drill over the Hex Intro about 2.2 s
    (20261212_18). Both give about 1.17 G modelled evaluations a second.
  - >
    libmsdf at 97b0f07 (0.7.0; main at 548672c adds only documents):
    src/gpu/sdf_render.wgsl draws a full-screen triangle (vs_main, no
    vertex buffer) whose fs_main loops `for i in 0..header.x` over every
    DrawCmd (112 bytes: pos, size, color, params, xform, clip), tests the
    per-instance clip, rejects text outside its vertical band only, then
    evaluates the shape (a path fill loops over its segments, a cubic
    stroke over 24 sub-segments, an MSDF run over all its glyphs) and
    composites front to back with `blend_over`; a pixel no command covers
    is discarded. The pipeline's blend state is `BlendState::REPLACE`
    (src/gpu/mod.rs). Five storage buffers are bound (draw_cmds,
    glyph_bitmap, char_buffer, glyph_table, param_bank). Every frame the
    app rebuilds its DrawList, `lower_with` copies the char buffer and
    resolves glyphs, and the renderer uploads draws, chars and params.
  - >
    The apps under ~/src that use libmsdf, from their Cargo.toml files and
    a search for the renderer calls, 2026-12-12 (section 9).
related:
  - "docs/design/20261021_02_RENDER_TRAIT_PLAN.md (DrawList and Render, which layers build on)"
  - "docs/design/20261028_02_SCOPED_APPEND_PLAN.md (kept lists appended under scopes)"
  - "libcontrols, the first dependent to move (Rule 5.5)"
  - "Felt docs/design/20261211_01_AD_BREAKS_PLAN.md and Felt CHANGES.md, 2026-12-12 (the S23 fault, the solid ink, the ad's own Activity)"
  - "libmorph docs/design/20261212_01_MEMORY_SAMPLES_PLAN.md (the frame and memory logging used in the phone checks)"
depends_on: []
living_sections:
  - "11. Measurements (one entry per run, appended as amendments)"
---

# Frame cost: shading only what each command covers, culling, and caching

## 1. The problem

libmsdf's renderer draws a frame as one full-screen triangle. Its fragment
shader visits every draw command for every pixel: it loads the 112-byte
command, tests its clip, and, inside the clip, evaluates the shape. A
command that covers a 20 x 20 dp pip is evaluated over the whole screen
when its clip is unbounded or is a large panel's. So a frame costs about
pixels x commands, and the costliest commands (path fills, which loop over
their segments, and text runs, which loop over their glyphs) multiply it
again.

On a Galaxy S23 at 1080 x 2316 this put Felt's board at about 1.9 s of GPU
time a frame at 1,355 commands, where the GPU faulted, and still about
1.2 s at 389 to 473 commands after Felt cut its own commands. A frame must
take under 16 ms. Felt's census (sources) shows that shading each command
only where it can draw would cut the shader's work 50 to 100 times on every
screen measured, before any caching.

## 2. The cost model, and the numbers it gives

For one lowered frame at W x H pixels:

- **Visits:** every pixel visits every command: `commands x W x H`. A visit
  is a storage load and four compares.
- **Evaluations:** a pixel inside a command's clip evaluates it once; a
  path fill once per segment; a cubic stroke 24 times; an MSDF or bitmap
  text run once per glyph, for pixels in its vertical band
  (`pos.y - 4 .. pos.y + size.y + 4`) across the whole clip width.
- **In bounds:** the same, but only for pixels inside the command's
  conservative bounds (section 4) intersected with its clip.

On the S23, 1.17 G evaluations a second fits both logged frames (board 1.39
G, about 1.2 s; drill 2.59 G, about 2.2 s). The model ignores visits;
step 1 measures them.

| Screen (Felt, S23 size) | Commands | Today (G) | In bounds (G) | 32 px tiles (G) |
| --- | ---: | ---: | ---: | ---: |
| Board at hex 11 | 389 | 1.39 | 0.024 | 0.032 |
| Drill over the Hex Intro | 495 | 2.59 | 0.028 | 0.041 |
| Hex Intro | 198 | 0.79 | 0.016 | 0.025 |
| Table, hand 1, betting | 216 | 0.79 | 0.009 | 0.015 |
| Table, deck view open | 520 | 2.62 | 0.032 | 0.053 |

At 1.17 G a second, 0.03 G is about 26 ms and 0.015 G about 13 ms, before
visits. Text runs are the largest remaining part (5 to 19 M on the table
screens), which section 6 addresses.

## 3. Step order and the principle

Each change is justified by measured numbers before it is made, and each
is checked against golden renders of every app (section 10). Changes that
keep the shader's per-pixel arithmetic and order exactly as they are come
first, because they draw the same pixels: bounds in the clip (section 4),
culling (section 5), tiles (section 6). Changes that alter compositing
(per-command quads, section 7) or add retained state (caching, section 8)
come after, only if the numbers still call for them.

## 4. Conservative bounds, folded into the clip at lowering

`DrawList::lower` and `lower_with` compute, for each instance, a
conservative screen-space bound and intersect it with the instance's
resolved clip before writing `SdfDrawCmd::clip`:

- box, slab, per-corner slab, circle, outline, texture: `position .. position
  + size`;
- line: the box of its two end points, grown by half its thickness;
- cubic stroke: the box of its four control points, grown by half its
  thickness (a cubic lies inside its control hull);
- path fill: its control-hull bound, which `position` and `size` already
  hold;
- MSDF and bitmap text: the run's line box, `pos.x` (already shifted left by
  the margin) to `pos.x + size.x`, `pos.y .. pos.y + size.y`, grown by the
  4 px the band test allows;
- every kind grows by the antialiasing ramp (1 px), by three times its blur
  radius (`xform.z`), and, when it casts a drop shadow (`xform.y` nonzero),
  by the shadow's offset and spread as `core::sdf` defines them;
- under a rotation (`xform.x` nonzero), the bound is the rotated box of the
  unrotated bound, computed from the same transform the shader undoes.

The shader is unchanged: its clip test already rejects a pixel before the
type switch, so evaluations fall to the in-bounds figure. Visits stay.
`core::sdf` gains `conservative_bounds(&SdfDrawCmd, &[[f32; 4]]) ->
[f32; 4]` (crate-private) with a unit test per kind, and a property test
that for random instances every pixel the CPU mirror (`core::sdf`'s
rasterizer) covers lies inside the bound.

## 5. Culling

A command whose bounds-in-clip is empty, or wholly outside the target,
is dropped at lowering: it is not uploaded and not visited. On Felt's board
that is 129 of 389 commands. Lowering reports what it dropped in a new
field `SdfFrame::culled: u32` (additive, as `SdfFrame` is a plain struct
with public fields; see section 9 for whether that is breaking).

## 6. Screen tiles, with compositing kept as it is

The main change. Each frame is binned into square tiles of `T` pixels
(`T` chosen by measurement in step 5, 16 or 32; 32 is about 2,440 tiles at
1080 x 2316):

1. **Binning, on the CPU at lowering.** For each command in order, its
   bounds-in-clip (section 4) give the tiles it touches; its index is
   appended to each of those tiles' lists. The lists are written as one
   `u32` array: a header of `(offset, count)` per tile, then the indices,
   each tile's in the commands' order. At 500 commands touching a few
   tiles each this is well under a millisecond (step 5 measures it).
2. **Upload without a new binding.** The array is appended to
   `param_bank` (binding 12, `array<vec4<f32>>`, read with `bitcast`), so
   the shader still binds five storage buffers and no device limit
   changes. Its offset and the tile size go in the uniform header
   (`header.y`, `header.z`).
3. **The shader.** `fs_main` finds its tile from the pixel and loops only
   over that tile's indices, in order, doing for each exactly what it does
   today. Order, arithmetic, `blend_over`, the discard and `REPLACE` are
   unchanged, so every pixel's result is bit-identical to today's.
4. **Text runs.** The band reject gains the horizontal test (`pos.x ..
   pos.x + size.x`, with the same 4 px), and a run whose glyphs are laid
   left to right skips glyphs whose cell ends left of the pixel and stops
   at the first whose cell starts right of it. The run's "one shape" rule
   (largest coverage across its glyphs) is kept: only glyphs that cannot
   cover the pixel are skipped.

Tiles cost a little more than bounds alone (0.015 to 0.053 G against 0.009
to 0.032 G, sections 2) because a tile is shaded for every command that
touches any part of it, but they also remove the visits: a pixel visits
only its tile's commands. Step 5 measures both on the S23.

## 7. Per-command quads: measured, not first

The alternative is to draw each command as an instanced quad over its
bounds, with a fragment shader that evaluates that one command. It shades
the fewest pixels (the "in bounds" column), but:

- it cannot keep `BlendState::REPLACE`: today a covered pixel takes the
  shader's own composite of every command over transparent, replacing the
  target; per-command quads must blend each command into the target, so a
  translucent command over an earlier pass draws differently (Felt works
  around this today by drawing the felt as its list's first command;
  apps rendering with `render_full_scaled_load` would see the change);
- blending happens in the target's format (8-bit sRGB on Felt's phone)
  after every command instead of once in `f32`, so overlapping translucent
  ink rounds differently;
- the text run's "one shape" rule needs the run to stay one quad.

So quads change what apps see and are breaking; tiles do not. This plan
measures quads in step 6 as a prototype behind a constructor option, and
adopts them only if tiles miss the targets of section 10 and the owner
agrees to the visual change.

## 8. Caching, and what invalidates each cache

Each cache is added only if step 7's numbers show the frame still needs it
after tiles, and each is off unless the app turns it on.

1. **Unchanged frames.** The renderer keeps a hash of the last lowered
   frame (draws, chars, params, target size, scale) and, when the app
   asks with `render_*_cached`, skips shading if it is unchanged and the
   app's target is a retained texture the renderer owns, copying that
   texture instead. Invalidated by any byte of the frame changing, a
   resize, a scale change, any command with an animation (`anim` nonzero)
   or the lo-fi distortion on, and a device or surface loss. Felt's shell
   draws every frame on Android because skipped frames left the screen
   stale; this cache keeps the frame cheap without skipping the present.
2. **Dirty tiles.** With tiles, a tile whose command list and the bytes of
   each command in it are the same as last frame's is not shaded again;
   the retained texture keeps its pixels, and only changed tiles are drawn
   (a scissored pass, `LoadOp::Load`). Invalidated per tile by any change
   to its list or commands, and wholly by a resize, scale change,
   animation or loss, as above.
3. **Retained layers.** A kept `DrawList` (Felt's printed board: its hexes
   and labels) is rendered once into a texture and composited as one
   texture command (type 5) at an offset. API: `LayerCache` with
   `layer(id, &DrawList, rect) -> SdfInstance`. Invalidated by the layer's
   content hash, its size, the scale, and a pan that leaves its rendered
   margin (the texture covers the visible rect plus one screen of margin,
   so Felt's 1080 x 2316 board would hold about 1080 x 4600 px, 19 MB; the
   measurement in step 7 decides whether that memory is worth it).
4. **Shaped runs and lowered text.** Felt shapes every label every frame
   (`TextShaper::shape`); a cache keyed by `(atlas, text)` keeps the
   shaped run, and `lower_with` keeps resolved glyph entries keyed by
   `(atlas, glyph run)`. Invalidated by an atlas change (`AtlasSet` gains
   a generation counter). CPU only; step 1 measures CPU time on the S23
   (0.56 to 2.56 ms on an M4 today).

## 9. API, versions and dependents

- Sections 4, 5 and 6 change no signature. They change behaviour a caller
  can observe only through `SdfFrame` (the clip rects it carries, fewer
  draws after culling, the tile array in `param_bank`) and the uniform
  header. `SdfFrame` is a public struct with public fields that apps read
  (Felt's census did), so changing what its fields hold is not strictly
  additive: **0.8.0** under Rule 5.4, with the change marked **Breaking**
  in VERSIONS.md, even though every rendered pixel stays the same.
- Section 7, if adopted: **Breaking** (compositing), in a later minor
  release.
- Section 8's caches: additive (new methods and types), in the release
  that adds them or a patch after.
- The dependents, from their Cargo.toml files on 2026-12-12, with their
  pins and renderer calls:

  | App | Pin | Uses |
  | --- | --- | --- |
  | libcontrols | 97b0f07 (and 4de319c in a sub-crate) | `GpuSdfRenderer::new`, `render_draw_list`, `render_full_scaled_clear_into` |
  | Felt | 97b0f07 (through libcontrols' pin) | `new_with_atlas_set`, `render_full_scaled_load_into` |
  | flankr, flankr-persistent-services | bd7383d | `new_with_atlas_set`, `render_draw_list_in`, `render_full_scaled_load` |
  | highbay-nx (and highbay-nx-rebuild) | 97b0f07 | `new_with_msdf`, `render_draw_list` |
  | libvoicexn | 97b0f07 | `new_with_msdf_layers`, `render_draw_list` |
  | ShotToss | 97b0f07 | `new_with_msdf_layers`, `render_full_scaled_load_into` |
  | Pomscapade | 25e0709 and 97b0f07 | `new_with_atlas_set`, `render_full_scaled_clear_into`, `render_full_scaled_load_into` |
  | bubble | 25e0709 | `new_with_atlas_set`, `new_with_msdf_layers`, `render_full_scaled_clear_into` |
  | highbay, NoblesKeep, sigilweaver, tinytrowel | a vendored copy in `deps/libmsdf` (69e6c5c, b375be3) | `new*`, `render_frame`, `render_draw_list`, `render_full_scaled_*` |

  libcontrols moves first and takes a minor release of its own (Rule 5.5);
  Felt and the other apps then move to that libcontrols. The vendored
  copies are moved only on the owner's say (section 12).

## 10. Tests and targets

- **Golden renders, before and after, for every app.** Step 2 captures a
  baseline from each app above that can render headless (libmsdf's own
  `golden_render`, libcontrols' examples, Felt's scripted renders of the
  board, the Hex Intro, the table and the deck view, and the others'
  scripted or example renders), at each app's usual sizes. Sections 4 to
  6 must match the baseline exactly (zero differing pixels) on the Mac's
  Metal backend and on the S23's Vulkan; a quads prototype is compared with
  a tolerance of 3/255 per channel and at most 0.1% of pixels beyond 1/255.
- **Unit tests:** bounds per kind (section 4); culling; tile binning
  (every command lands in every tile its bounds touch, in order); the
  text skip (a run's coverage is unchanged at every pixel of a test grid).
- **GPU time on the S23:** Felt's ad-debug build logs the slowest GPU time
  each second, and step 1 adds GPU timestamps around the pass. Targets on
  the S23 at 1080 x 2316: every Felt screen in section 2 under **16 ms**
  of GPU time a frame, aimed at under 8 ms; the board's scrolling and the
  deck view's animation drawing every frame without the GPU fault. The
  other apps: no frame slower than before on any screen measured.

## 11. Measurements (living section)

Each run of step 1, 5, 6 or 7 is appended here as an amendment: the app,
the screen, the device, commands, the model's figures and the measured GPU
time.

## 12. Open questions for the owner

1. Tiles first, with quads only as a measured fallback (sections 6 and
   7)?
2. Is 0.8.0 right for sections 4 to 6, given that no pixel changes but
   `SdfFrame`'s contents do (section 9)?
3. Which dependents move in this round: all of section 9's table, or
   libcontrols and Felt first, the rest as each app is next worked on? And
   the vendored copies in highbay, NoblesKeep, sigilweaver and tinytrowel?
4. The targets of section 10 (16 ms, aimed at 8 ms on the S23)?
5. Should Felt make the changes of section 13 now, ahead of libmsdf?

## 13. What an app can do on its own side

From Felt's census; any app can do the same:

- **Cull off-screen items** before drawing them (Felt's board: 129 of 389
  commands, 30% of the work today; nothing after section 5).
- **Clip each costly command to its own bounds** with `push_clip` around
  it (a path-filled pip, a card face): the shader's clip test then skips
  the shape everywhere else. This gives section 4's saving today, without
  a libmsdf release, at the price of a clip scope per command.
- **Avoid full-screen fills drawn several times**: Felt clears to the
  felt, then draws a full-screen felt rectangle, then the board's table
  colour and the board's felt (about 7.5 M in-bounds evaluations of 24 M
  on the board).
- **Prefer cheap kinds where the look allows**: a path-filled suit pip
  loops over 8 to 12 segments a pixel; a pip made of circles and a
  triangle, or a glyph from an atlas, costs one evaluation.

## 14. Steps

1. **Measure.** A frame dump (`SdfFrame`'s draws, chars and params as
   bytes, written by an example from any app's lowered frame) and an
   example `frame_cost` that prints section 2's model for a dump; GPU
   timestamp queries around the render pass, logged by an example on the
   device; and CPU time of `lower_with`. Run on Felt's five screens on the
   S23 and the Mac.
   **Done when:** section 11 holds an amendment with the model's figures
   and the measured GPU time for Felt's five screens on the S23, and the
   model's evaluations-per-second figure from those runs.
2. **Baselines.** Golden renders of every dependent in section 9's table
   that renders headless, stored under each app's `out/` (its evidence
   area), with a script in libmsdf `scripts/` that renders and compares
   them.
   **Done when:** the script renders every baseline twice with zero
   differing pixels (the renders are deterministic), and lists the apps it
   could not render and why.
3. **Bounds in the clip.** Section 4.
   **Done when:** the bounds tests pass; every baseline matches with zero
   differing pixels; on the S23 Felt's board takes at most a third of its
   step 1 GPU time.
4. **Culling.** Section 5.
   **Done when:** Felt's board lowers to 260 or fewer commands at hex 11;
   every baseline matches with zero differing pixels.
5. **Tiles and the text skip.** Section 6, with T of 16 and 32 measured.
   **Done when:** the binning and text tests pass; every baseline matches
   with zero differing pixels on Metal and Vulkan; every Felt screen of
   section 2 takes under 16 ms of GPU time on the S23; section 11 holds
   the numbers for both tile sizes.
6. **Quads prototype (only if step 5 misses 16 ms).** Section 7 behind a
   constructor option, measured and compared with a tolerance.
   **Done when:** section 11 holds its S23 times and its differences
   against the baselines, and the owner has decided whether to adopt it.
7. **Caching (only where step 5's numbers call for it).** Section 8's
   caches in the order the numbers rank them, each behind its own call.
   **Done when:** each cache added has a test of every invalidation listed
   for it, and section 11 holds its S23 GPU and CPU times with and without
   it.
8. **Release and dependents.** 0.8.0 with its VERSIONS.md entry
   (**Breaking**: `SdfFrame`'s contents), then libcontrols' release on it,
   then Felt and the other dependents the owner names (section 12, 3), each
   in its own repository and commits.
   **Done when:** the tag `v0.8.0` is on the release commit, libcontrols
   has released on it, and Felt's ad-debug build on the S23 logs no frame
   over 16 ms of GPU time across the board, a hex's table and the deck
   view.

## Amendment — 2026-12-12 21:15 EST: the owner's answers to section 12's questions 1 to 4

The owner answered section 12's first four questions. Question 5, whether
Felt makes section 13's changes ahead of libmsdf, stays open. This
amendment replaces the parts of sections 7, 9, 10 and 14 that left these
choices to the owner.

1. **Tiles first.** Section 6's screen tiles are built first. Section 7's
   per-command quads stay a fallback, built only if step 5 misses 16 ms
   (step 6, unchanged).
2. **0.8.0, Breaking.** The release of sections 4 to 6 is 0.8.0 and is
   marked **Breaking** in VERSIONS.md. No pixel is meant to move, but a
   frame's cost, `SdfFrame`'s contents and the renderer's performance
   characteristics change. So each app opts in by bumping its dependency
   to 0.8, not by taking a compatible update. Step 8's entry names both
   changes: `SdfFrame`'s contents, and the different cost
   characteristics.
3. **Dependents this round: libcontrols and Felt.** Step 8 moves
   libcontrols (its release on 0.8.0) and then Felt. The other dependents
   in section 9's table, and the vendored copies in highbay, NoblesKeep,
   sigilweaver and tinytrowel, do not move this round. Each moves when it
   is next worked on, as its own bump.
   Step 2's baselines still cover every dependent that renders headless,
   so that steps 3 to 5 prove no pixel moves anywhere. Step 8's
   **Done when:** is unchanged, and the "other dependents the owner names"
   it mentions are none this round.
4. **Targets as written.** Section 10's targets stand: under 16 ms of GPU
   time on the S23 for every Felt screen of section 2, aimed at 8 ms.

## Amendment — 2026-12-12 21:24 EST: the owner's answer to section 12's question 5

The owner answered question 5: yes. Felt makes section 13's changes now,
ahead of libmsdf, because it will want them anyway. They are Felt's work,
in Felt's repository and recorded in its CHANGES.md, and no step of this
plan depends on them. Step 1 measures Felt as it is when step 1 runs, so
section 2's figures, which were taken before these changes, stay as the
census they were.

## Amendment — 2026-12-12 22:31 EST: implementation started; this document is immutable

Implementation has started, on the owner's approval of this plan and its
answers above ("test with tiles first": screen tiles before any card atlas
or caching). This commit is step 1's. The status is now
`In implementation`, and this document is immutable (Rule 1.5): it changes
only on the owner's explicit instruction, and departures are recorded in
CHANGES.md (Rule 1.7). Section 11 stays a living section: each run is
appended as an amendment.

## Amendment — 2026-12-12 22:31 EST: section 11, step 1 on the Mac

A step 1 run, the desktop half. The S23 half (Felt's ad-debug build with
the GPU timestamps of step 1) is to be added by the owner; until then
step 1's **Done when:** does not hold. Evidence:
`out/frame_cost/20261212_01_step1_felt_dumps/` and `out/frame_cost/log.md`.

Felt at 95aad29 (after its own section 13 changes), libmsdf at 17e2767,
1080 x 2316 px at scale 2.8125, the frame as Felt's shell renders it.
The census's "drill over the Hex Intro" no longer exists in Felt; its
stand-in is the counting area at step 5 checked with marks, the heaviest
moment. Model figures from `frame_cost`, GPU time from `frame_time` (Apple
M4, Metal, median of 30):

| Screen | Commands | Visits (G) | Evals today (G) | In bounds (G) | Tiles 16 (G) | Tiles 32 (G) | M4 GPU (ms) | S23 GPU (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Board at hex 11 | 271 | 0.678 | 0.572 | 0.027 | 0.031 | 0.035 | 53.3 | to be added |
| Counting area, step 5 checked (stand-in for the drill) | 503 | 1.258 | 0.874 | 0.024 | 0.031 | 0.036 | 88.2 | to be added |
| Hex Intro | 197 | 0.493 | 0.369 | 0.023 | 0.027 | 0.031 | 35.5 | to be added |
| Table, hand 1, betting | 215 | 0.538 | 0.408 | 0.015 | 0.018 | 0.022 | 39.2 | to be added |
| Table, counting area (the deck view) | 468 | 1.171 | 0.785 | 0.020 | 0.025 | 0.031 | 80.1 | to be added |

On the M4 the evaluations divided by the GPU time give 9.8 to 10.7 G
evaluations a second (section 2's S23 figure is 1.17 G). CPU per frame on
the M4 (draw, flush and `lower_with`, release): 500 to 1,454 us, of which
`lower_with` is 1 to 8 us.

## Amendment — 2026-12-13 00:10 EST: section 11, steps 3 to 5 on the Mac

The desktop half of steps 3 to 5. The S23 half (GPU times at each step,
both tile sizes, on Felt's ad-debug build) is to be added by the owner;
until then the S23 parts of steps 3 and 5's **Done when:** do not hold.
Evidence: `out/frame_cost/20261212_05_step3_felt/`, `_07_step4_felt/`,
`_08_step5_felt/` (with `vulkan/`), the app renders in `_03`, `_04`,
`_06` and `_09`, and `out/frame_cost/log.md`.

Felt at 95aad29 (the same five screens as the step 1 amendment, dumped
again at each step), 1080 x 2316 px at scale 2.8125. libmsdf at 39932ec
(step 3), 16105ce (step 4) and e93a980 (step 5). Model figures from
`frame_cost` on the step 4 dumps; GPU time from `frame_time` (Apple M4,
Metal, median of 30 frames at step 3 and of 60 at step 5):

| Screen | Commands | Culled | In bounds (G) | Tiles 16 (G) | Tiles 32 (G) | M4 step 1 (ms) | M4 step 3 (ms) | M4 T=16 (ms) | M4 T=32 (ms) | S23 step 3 (ms) | S23 T=16 (ms) | S23 T=32 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Board at hex 11 | 271 | 0 | 0.027 | 0.031 | 0.035 | 53.3 | 11.99 | 2.79 | 2.12 | to be added | to be added | to be added |
| Counting area, step 5 checked | 503 | 0 | 0.024 | 0.031 | 0.036 | 88.2 | 20.58 | 1.77 | 1.81 | to be added | to be added | to be added |
| Hex Intro | 197 | 0 | 0.023 | 0.027 | 0.031 | 35.5 | 8.90 | 1.77 | 1.80 | to be added | to be added | to be added |
| Table, hand 1, betting | 215 | 0 | 0.015 | 0.018 | 0.022 | 39.2 | 9.15 | 1.22 | 1.25 | to be added | to be added | to be added |
| Table, counting area (the deck view) | 468 | 0 | 0.020 | 0.025 | 0.031 | 80.1 | 19.11 | 1.62 | 1.67 | to be added | to be added | to be added |

Step 4 changed no GPU time: lowering culled nothing on these screens. The
board's 11 commands the model counted as empty lie wholly above the
screen, which lowering does not know (CHANGES.md, step 4), so step 4's
**Done when:** (260 or fewer) does not hold. The tiled renderer draws
the same pixels as the untiled one; untiled (`set_tile_px(0)`), step 5 is
about 20% slower than step 3 on the M4 (board 14.31 ms, counting area
checked 24.85, Hex Intro 10.57, table 10.98, deck view 23.08). CPU time
of the render call, binning included: 81 to 121 us at T=16 and 34 to 52
us at T=32 in the 60-frame run. Through MoltenVK (Vulkan on the M4) the
step 5 times are 1.20 to 3.04 ms at T=16 and 1.21 to 2.92 ms at T=32.
