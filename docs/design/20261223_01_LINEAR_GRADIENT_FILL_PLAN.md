---
title: Linear gradient fills
date: 2026-12-23
status: Implemented
covers: >
  One additive `DrawList` method, `push_fill_gradient(instance, gradient,
  elevation)`, and one new public type, `LinearGradient`. Together they fill
  a box, a rounded box or a circle with a two-stop linear colour gradient,
  worked out for each pixel in the shader and dithered so 8-bit targets
  show no steps. Covers the data layout (a gradient bank in the draw list,
  lowered into the existing `param_bank`), the shader change, how the
  splice and translate methods carry gradients, the tests, and the patch
  release 0.8.1. Every existing instance draws exactly as before.
sources:
  - >
    Owner (Tim), 2026-12-23, in the Beat the Shoe session: "this might also
    need proper gradients in libmsdf", then "write the gradient plan, if
    solid fill already works we could just use that". That asks for this
    plan as a Draft only. It is not an approval to build it, and the status
    stays `Draft` until the owner approves it.
  - >
    libfelt crates/libfelt-bake/src/baccarat.rs at f1da3bd: `gradient_box`,
    which draws a gradient as 16 to 32 horizontal strips, each a clip scope
    and a fill of its own colour. On the chip rack and the trim the steps
    show, and each box costs that many instances.
  - >
    src/drawlist/mod.rs at e75b676: `SdfInstance` (:279, an exhaustive
    struct with public fields), `push_fill` (:1084), the side channels
    `instance_transforms` / `instance_elevation` / `instance_effects` /
    `instance_clips` (:513-540), `translate_from` (:702), `append_from`
    (:781), `append_scoped` (:895), and the lowering of instances to
    commands (~:1810-1900). In that lowering, `params` is `[ty, radius,
    anim, slot]`, and `slot` (`params.w`) is always `0.0` for `Box`,
    `RoundedBox` and `Circle`.
  - >
    src/gpu/sdf_render.wgsl at e75b676: the `DrawCmd` layout (:26-45,
    `xform` fully used: transform, raised, blur, ombre), `param_bank`
    (binding 12), and the shape fill (:866-876), whose colour is
    `cmd.color.rgb` and whose alpha is multiplied by the ombre and the
    animation.
related:
  - docs/design/20261212_01_FRAME_COST_PLAN.md (In implementation). This
    plan adds no command and no binding, so its tiles and bounds are
    unaffected: a gradient instance is binned like a plain one.
  - ~/src/libfelt/docs/design/20261222_01_LIBFELT_PLAN.md (the first user:
    the bake's `gradient_box`)
  - ~/src/BeatTheShoe/docs/design/20261222_01_BEAT_THE_SHOE_PLAN.md (the
    second user: the HUD's trim, buttons and tabs)
---

# Linear gradient fills

## 1. Goal

libmsdf fills a shape with a single colour. The only gradient it has is
the node-scoped alpha ombre (`DrawEffects::alpha_ombre`), which fades alpha
from top to bottom and cannot change colour. Users draw a colour gradient
today as many strips, each clipped and filled in its own colour:

- the steps show wherever the strips are wider than about 2 px;
- a box costs 16 to 32 instances and as many clip scopes, so a gradient is
  the most expensive thing on a HUD.

This plan adds a true linear gradient for the three shapes that callers
fill: `Box`, `RoundedBox` and `Circle`. The colour is worked out for each
pixel in the shader, at the cost of one instance.

Out of scope: gradients on outlines, lines, Bézier strokes, path fills,
per-corner rounded boxes and text. Each of those already uses `params.w`.
Radial gradients and more than two stops are also out of scope. Section 7
lists all of these as open questions.

## 2. Interface

In `src/drawlist/mod.rs`, re-exported at the crate root like `SdfInstance`:

```rust
/// A two-stop linear colour gradient, in the same logical-pixel space as
/// the instance it fills, before any open rotation (it turns with the
/// shape). Pixels before `from` take `colors[0]` and pixels past `to` take
/// `colors[1]`; between them, the colour is mixed along the axis from
/// `from` to `to`. Colours are straight RGBA, 0.0 to 1.0, like
/// `SdfInstance::color`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinearGradient {
    pub from: [f32; 2],
    pub to: [f32; 2],
    pub colors: [[f32; 4]; 2],
}

impl LinearGradient {
    /// From the top of `pos`/`size` to its bottom: `top` to `bottom`.
    pub fn vertical(pos: [f32; 2], size: [f32; 2], top: [f32; 4], bottom: [f32; 4]) -> Self;
}

impl DrawList {
    /// Fill `instance` with `gradient` at `elevation`, as `push_fill`
    /// does with a single colour. `instance.color`'s alpha multiplies both
    /// stops' alpha, and its RGB is ignored. Only `SdfKind::Box`,
    /// `RoundedBox` and `Circle` take a gradient: any other kind is pushed
    /// with `push_fill` unchanged, and a `debug_assert!` names the kind.
    /// `from == to` fills with `colors[1]`.
    pub fn push_fill_gradient(
        &mut self,
        instance: SdfInstance,
        gradient: LinearGradient,
        elevation: Elevation,
    );
}
```

## 3. Data layout

1. **The draw list.** It gains `gradients: Vec<LinearGradient>` and a side
   channel `instance_gradients: Vec<u32>`, pushed in `push` alongside
   `instance_transforms`. It holds 0 for no gradient (every instance
   pushed any other way), or the gradient's 1-based index into
   `gradients`. `clear` empties both.
2. **Splicing and moving.**
   - `append_from` and `append_scoped` copy `other`'s gradients and rebase
     its indices by `self.gradients.len()`, as they rebase the transform
     bank.
   - `append_scoped` and `translate_from` move `from` and `to` by the same
     offset as the instance's position. A gradient is in the instance's
     own space, so the open rotation applies to it as it does to the shape,
     with no extra work.
3. **Lowering.** For an instance whose gradient index is `g > 0`:
   - three entries are appended to `param_bank`:
     `[from.x, from.y, to.x, to.y]`, `colors[0]` and `colors[1]`, each
     stop's alpha already multiplied by `instance.color`'s alpha;
   - `params.w` is set to `f32::from_bits(first_entry_index + 1)`;
   - `color` is set to `[0, 0, 0, instance.color[3]]`, which the shader
     ignores for gradient fills.

   For `Box`, `RoundedBox` and `Circle`, `params.w` is always `0.0` today,
   whose bits are 0. So a nonzero `params.w` on those three types means a
   gradient, and every existing command lowers to the same bits as before.
4. **No new binding, no new command type.** `DrawCmd` is unchanged. The
   bank is the existing `param_bank`, whose size limit applies as it does
   now: each gradient costs 48 bytes.

## 4. Shader

In `sdf_render.wgsl`'s shape fill (:866-876), before `shape_color` is
built:

```wgsl
var rgb = cmd.color.rgb;
var a = cmd.color.a;
let grad = bitcast<u32>(cmd.params.w);
if (ty == 0u || ty == 1u || ty == 2u) && grad != 0u {
    let i = grad - 1u;
    let ax = param_bank[i];          // from.xy, to.xy
    let c0 = param_bank[i + 1u];
    let c1 = param_bank[i + 2u];
    let axis = ax.zw - ax.xy;
    let len2 = max(dot(axis, axis), 1e-6);
    let t = clamp(dot(effective_pixel - ax.xy, axis) / len2, 0.0, 1.0);
    let c = mix(c0, c1, t);
    // Ordered 4x4 dither, ±0.5 of an 8-bit step, so 8-bit targets show no
    // bands.
    let dth = (bayer4(vec2<u32>(pixel)) - 0.5) / 255.0;
    rgb = c.rgb + vec3<f32>(dth);
    a = c.a;
}
```

The `fill_alpha` line then uses `a` in place of `cmd.color.a`, and
`shape_color` uses `rgb`. The ombre, the animation, the blur and the
drop shadow apply to a gradient fill exactly as they do to a plain one.

- `effective_pixel` is the pixel after the instance's inverse rotation,
  the same space as `cmd.pos`.
- `bayer4` is a new 16-entry constant-array function. `pixel` is the
  screen pixel `fs_main` already computes (:382).
- The stops are mixed in the straight RGBA the caller gives. This is the
  same space `SdfInstance::color` is in, so a gradient from a colour to
  itself draws exactly like a plain fill of that colour, apart from the
  dither.

## 5. Tests

In `tests/gradient_fill.rs`, behind the `gpu-tests` feature. Tests 1 to
4 render headless, as `tests/golden_render.rs` does (`DrawList` to
`GpuSdfRenderer` to readback); tests 5 to 7 need no GPU:

1. **Endpoints and middle.** A 200 × 100 box with a vertical gradient from
   red to blue. The pixel rows at the top, middle and bottom read red, the
   midpoint mix and blue, within 2/255 per channel (the dither's bound).
2. **No steps.** Along the same box's middle column, no two adjacent rows
   differ by more than 3/255 in any channel.
3. **Rounded and round.** A rounded box (radius 20) and a circle with a
   gradient have the same edge coverage as their plain fills: the alpha
   channels match within 1/255.
4. **Rotation.** A box filled under
   `push_rotate(SdfRotate::Quarter(1), pivot)` shows its
   gradient turned with it.
5. **Unchanged commands.** In `src/drawlist/mod.rs`'s tests, a list with
   no gradient lowers to the same frame digest as at e75b676, using the
   existing `frame_digest` helper (:4262).
6. **Splices.** `append_from`, `append_scoped` (with an offset) and
   `translate_from` of a list holding gradients lower to the same frame as
   drawing them in place, as the existing splice tests check for
   transforms.
7. **Other kinds.** `push_fill_gradient` with an `Outline` panics under
   `debug_assertions` and draws the plain fill otherwise.

## 6. Versioning (Rule 5)

`LinearGradient` and `push_fill_gradient` are new. No existing type,
signature or behaviour changes: `SdfInstance` and `DrawCmd` keep their
fields, and every existing command lowers to the same bits. Under Rule 5.4
the release is strictly additive: **0.8.1**. Its `VERSIONS.md` entry lists
the two additions.

## 7. Steps

1. **The draw list.** Add `LinearGradient`, `gradients`,
   `instance_gradients`, `push_fill_gradient`, and the rebasing in
   `append_from`, `append_scoped`, `translate_from` and `clear`.
   **Done when:** tests 5, 6 and 7 pass, and the existing suite passes
   unchanged.
2. **Lowering and shader.** Write the gradient into `param_bank` and
   `params.w`, and add section 4's code and `bayer4` to the shader.
   **Done when:** tests 1 to 4 pass, and `golden_render` and the other
   render tests pass unchanged.
3. **Release.** Set the version to 0.8.1, with its `VERSIONS.md` entry and
   tag `v0.8.1`. Add a desktop render of a gradient box beside the same box
   drawn as 24 strips, under `out/gradient/`, logged in the area's log.
   **Done when:** the tag is pushed and the render shows the gradient box
   with no visible steps, at one instance against 24.

The users adopt it in their own repositories after the release. This is
not a step of this plan:
- libfelt's bake replaces `gradient_box` with `push_fill_gradient`, and its
  `--check` re-bake changes the atlas bytes once;
- Beat the Shoe's HUD replaces its strip gradients.

## 8. Open questions

1. **More shapes.** Outlines, per-corner rounded boxes and path fills
   already use `params.w`. A gradient on them needs another slot, for
   example a second `param_bank` entry reached through the aux index. Left
   out until a user needs it.
2. **Text.** Gold-banded labels (libfelt's old `label` with `gold`) would
   need the gradient in the MSDF text branch. Left out: the painted labels
   no longer use it.
3. **Radial gradients and more stops.** A radial gradient is one more
   `LinearGradient`-like type with a centre and radius, using the same
   bank entries. Left out until a user needs it.
4. **Mixing space.** The stops are mixed in the straight values the caller
   gives. Mixing in linear light would brighten the middle of
   dark-to-light gradients. Kept as is, so a gradient matches plain fills
   and the old strips.

## Amendment — 2026-12-23 01:57 EST: approved; built as 0.8.1

The owner approved this plan on 2026-12-23: "yes, build the gradient plan". It is built as written, in the three steps of section 7, and released as 0.8.1. Its two small departures are recorded in CHANGES.md at this time:
- the dither uses the device pixel `in.position.xy`;
- a gradient that finds `param_bank` full is drawn as a plain fill of its midpoint.

## Amendment — 2026-12-23 01:57 EST: implementation started; the plan is immutable

This commit implements step 1. The status is now `In implementation`, and the document changes from here on only on the owner's explicit instruction.

## Amendment — 2026-12-23 02:01 EST: implemented

Every step is done and its **Done when:** holds. The status is now `Implemented`.

- **Step 1**, the draw list, in 2ff537f. Tests 5, 6 and 7 pass, and so does the existing suite.
- **Step 2**, lowering and shader, in 969d6fa. Tests 1 to 4 pass, with test 2's limit as CHANGES.md records (adb5dd9). `golden_render` and the other render tests pass unchanged.
- **Step 3**, the release, in 4b3da71 and 796354b. 0.8.1 is tagged `v0.8.1` and pushed. The render `out/gradient/20261223_01_gradient_vs_strips/` shows the gradient box with no visible steps, at one instance against 24. It is logged in `out/gradient/log.md` and `docs/RENDERS.md` (17ae438).

The departures are in CHANGES.md: the dither's device pixel and the full-bank fallback (1ea63cf), and test 2's limit (adb5dd9).
