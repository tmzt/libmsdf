# Renders

Review images for libmsdf's work, newest last. Each entry says what the
images show, the code that makes them and how to make them again. The
images live under the gitignored `out/`, one directory per run.

## 2026-12-23 02:01 EST — linear gradient fills: a gradient beside 24 strips

**What:** a 110 × 100 rounded box filled with a brown vertical gradient. On the left it is drawn with `DrawList::push_fill_gradient`, one instance. On the right the same box is drawn as 24 clipped strips, 24 instances, the way callers drew gradients before 0.8.1. At normal contrast the two look alike, and the strips' bands are faint. The second image shows each pixel's difference from the mean of its 9-row column window, magnified 20×. The gradient leaves only the even texture of its 4×4 dither, and the strips show their 24 bands.

**Code:** `src/drawlist/mod.rs` (`push_fill_gradient`, lowering) and `src/gpu/sdf_render.wgsl` (the shape fill, `bayer4`). The render is `tests/gradient_fill.rs`, `a_gradient_beside_the_same_box_drawn_as_strips`.

**Make again:** `LIBMSDF_GRADIENT_OUT=$PWD/out/gradient/20261223_01_gradient_vs_strips cargo test -p libmsdf --features gpu-tests --test gradient_fill`, then scale it 4× and take the residual, as `out/gradient/log.md` describes.

**Images:**

![A gradient box (left, one instance) beside the same box as 24 strips (right), at 4×](./out/gradient/20261223_01_gradient_vs_strips/gradient_vs_strips_x4.png)

![The difference from a 9-row mean, ×20: the gradient shows only fine dither, the strips show 24 bands](./out/gradient/20261223_01_gradient_vs_strips/residual_x20.png)
