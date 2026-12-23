// Fragment shader: SDF-based 2D rendering pipeline.
// Extracted from matter-stream's matterstream-ui-gpu/shader_render.wgsl;
// Highbay additions: cubic-Bézier strokes (type 10), aux param bank
// (binding 12), and the lo-fi noise-distortion hook.
//
// Vertex stage: full-screen triangle (3 vertices, no vertex buffer).
// Fragment stage: iterate over DrawCmd nodes, evaluate SDF primitives,
// composite with alpha blending front-to-back.
//
// Each DrawCmd specifies type via params.x:
//   0 = Box, 1 = Slab (rounded rect), 2 = Circle, 3 = Line (segment), 4 = Text,
//   5 = Texture, 8 = MSDF Text, 9 = Outline,
//   10 = Cubic Bézier stroke, 11 = Slab per-corner, 12 = Filled path
//   (even-odd; params.y = segment count, params.w = param_bank index of its
//   2 * count vec4s: [p0.xy, ctrl.xy], [p2.xy, kind, 0], kind 0 = line,
//   1 = y-monotone quadratic; see DRAW_TYPE_PATH_FILL in core::sdf)
//   (6/7 are retired — see `clip` below)
//
// SdfRotate (xform.x, a separate per-instance field, not a params.x type):
// an optional rotation-about-a-pivot applied to `effective_pixel` BEFORE
// the type switch below, so every type — shapes and text alike — is
// rotated uniformly with no per-type special case.

// ── DrawCmd ──

struct DrawCmd {
    pos: vec2<f32>,
    size: vec2<f32>,
    color: vec4<f32>,
    params: vec4<f32>,   // [ty, radius, anim_idx, slot]
    // SdfRotate transform bank index (see param_bank, binding 12): 0 = none
    // (identity, the overwhelmingly common case), 1+ = 1-based index; the
    // forward affine lives at param_bank[(xform.x-1)*2] = [a,b,c,d] and
    // param_bank[(xform.x-1)*2+1] = [tx,ty,_,_].
    //
    // .y is the per-instance RAISED flag (XFORM_RAISED in core::sdf): 0 (the
    // default) = flat, this instance casts nothing; nonzero = it casts the
    // drop shadow. It is the paint layer's whole vocabulary for M3 elevation,
    // and it lives here rather than in `params` because `params` is already
    // full on SLAB/CIRCLE (radius) and SLAB_PC (aux index) — one decode below
    // covers every shadow-casting type, Bezier strokes included. .z is the
    // node-scoped blur radius and .w is the node-scoped alpha-ombre strength.
    xform: vec4<f32>,
    // Scissor region for THIS instance: [min.x, min.y, max.x, max.y], already
    // intersected with every enclosing clip by the CPU (libmsdf's
    // `DrawList::push_clip`). Unbounded is ±1e30, so no "is there a clip"
    // branch is needed.
    //
    // This used to be a pair of control commands (types 6/7) driving one
    // `in_ribbon` register threaded through the whole loop, which is why clips
    // could not nest: an inner clip overwrote the register and its END cleared
    // it, handing the enclosing bound away to everything drawn afterwards.
    // Carrying the resolved rect per instance makes both impossible and makes
    // this loop order-independent.
    clip: vec4<f32>,
};

struct GpuUniforms {
    time_delta: vec4<f32>,
    resolution: vec4<f32>,
    mouse: vec4<f32>,
    theme: vec4<f32>,
    vec4_bank: array<vec4<f32>, 16>,
    vec3_bank: array<vec4<f32>, 16>,
    int_bank: array<vec4<i32>, 4>,
    zero_page: array<vec4<u32>, 16>,
    // Font descriptor: [glyph_w, glyph_h, first_cp, last_cp]
    font: vec4<u32>,
    // Lo-fi hook: [distortion_amount_px, noise_scale, reserved, reserved]
    style_params: vec4<f32>,
    // Inlined from former separate storage buffers (GLES compat: max 4 storage)
    // .x = cmd_count; .y = the param bank row the screen tiles start at;
    // .z = the tile edge in pixels, 0 when the frame is drawn untiled.
    header: vec4<u32>,
    anim_bank: array<Anim, 32>,
    texture_bank: array<GpuTexture, 8>,
};

struct Anim {
    freq: f32,
    duty: f32,
    enable_ref: u32,
    _pad: u32,
};

struct GpuTexture {
    width: u32,
    height: u32,
    layer: u32,
    flags: u32,
};

// ── Bindings ──

@group(0) @binding(0) var<uniform> uniforms: GpuUniforms;
@group(0) @binding(1) var<storage, read> draw_cmds: array<DrawCmd>;
// bindings 2,3 merged into uniforms (header, anim_bank)
@group(0) @binding(4) var<storage, read> glyph_bitmap: array<u32>;
@group(0) @binding(5) var<storage, read> char_buffer: array<u32>;
@group(0) @binding(6) var tex_array: texture_2d_array<f32>;
@group(0) @binding(7) var tex_sampler: sampler;
// binding 8 merged into uniforms (texture_bank)

// MSDF atlas for high-quality text rendering
// A texture ARRAY: the layer is `(point size, style)` and it is selected per
// GLYPH, from `g1.w` of the table below - never from the draw list, which still
// packs a bare 16-bit glyph id and does not know textures are plural.
@group(0) @binding(9)  var msdf_atlas: texture_2d_array<f32>;
@group(0) @binding(10) var msdf_sampler: sampler;

// Per-glyph atlas lookup: 2 × vec4<u32> per entry
// g0 = [glyph_id, atlas_xy_packed, atlas_wh_packed, advance_x_bits]
// g1 = [baseline_row_bits, px_per_em_bits, x_margin_bits, atlas_layer]
@group(0) @binding(11) var<storage, read> glyph_table: array<vec4<u32>>;

// Aux per-instance data: Bezier control points (C1.xy, C2.xy), a line's far
// endpoint (B.xy), per-corner slab radii, future lo-fi per-instance
// parameters. Indexed by bitcast<u32>(cmd.params.w).
@group(0) @binding(12) var<storage, read> param_bank: array<vec4<f32>>;

// The param bank's own rows. The buffer holds the frame's screen tiles after
// them (gpu/tiles.rs), so the per-instance reads below are bounded by this,
// not by arrayLength.
const PARAM_BANK_ROWS: u32 = 4096u;

// Word `w` of the screen tiles' array, which starts at param bank row
// `uniforms.header.y`. Each word is a whole number stored as an f32.
fn tile_word(w: u32) -> u32 {
    let at = uniforms.header.y + w / 4u;
    return u32(param_bank[at][w % 4u]);
}

// ── Vertex shader: full-screen triangle ──

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VertexOutput {
    var out: VertexOutput;
    let x = f32(i32(vi & 1u)) * 4.0 - 1.0;
    let y = f32(i32(vi >> 1u)) * 4.0 - 1.0;
    out.position = vec4<f32>(x, y, 0.0, 1.0);
    let scale = max(uniforms.resolution.z, 1.0);
    out.uv = vec2<f32>(
        (x + 1.0) * 0.5 * uniforms.resolution.x / scale,
        (1.0 - (y + 1.0) * 0.5) * uniforms.resolution.y / scale
    );
    return out;
}

// ── SDF primitives ──

fn sd_box(p: vec2<f32>, half_size: vec2<f32>) -> f32 {
    let d = abs(p) - half_size;
    return length(max(d, vec2<f32>(0.0))) + min(max(d.x, d.y), 0.0);
}

fn sd_rounded_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    return sd_box(p, half_size - vec2<f32>(r)) - r;
}

// Rounded box with independent per-corner radii. `radii` = (tl, tr, br, bl) in
// screen space (+x right, +y down): pick the quadrant's radius, then evaluate
// the standard rounded-box distance (mirrors core::sdf::sd_rounded_box_per_corner).
fn sd_rounded_box_pc(p: vec2<f32>, half_size: vec2<f32>, radii: vec4<f32>) -> f32 {
    var r: f32;
    if p.x > 0.0 {
        r = select(radii.y, radii.z, p.y > 0.0); // right: tr / br
    } else {
        r = select(radii.x, radii.w, p.y > 0.0); // left: tl / bl
    }
    let rr = min(r, min(half_size.x, half_size.y));
    return sd_box(p, half_size - vec2<f32>(rr)) - rr;
}

fn sd_circle(p: vec2<f32>, radius: f32) -> f32 {
    return length(p) - radius;
}

/// Distance to a stroked segment from `a` to `b`. `thickness` is the FULL
/// stroke width, so the stroke reaches half of it either side of the
/// centreline - the same convention as sd_cubic_stroke below and as
/// `core::sdf::sd_segment`, which is the CPU mirror of this function.
///
/// It used to take the HALF width here while the CPU mirror took the full
/// width, so the two agreed on the geometry and disagreed on the argument;
/// the only caller (case 3u) passed `cmd.size.y * 0.5` to compensate.
fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>, thickness: f32) -> f32 {
    return sd_segment_raw(p, a, b) - thickness * 0.5;
}

fn sd_segment_raw(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

// ── Cubic Bézier stroke (nav-graph arcs) ──

const BEZIER_FLATTEN_STEPS: u32 = 24u;

fn cubic_point(p0: vec2<f32>, c1: vec2<f32>, c2: vec2<f32>, p3: vec2<f32>, t: f32) -> vec2<f32> {
    let u = 1.0 - t;
    return u * u * u * p0
        + 3.0 * u * u * t * c1
        + 3.0 * u * t * t * c2
        + t * t * t * p3;
}

/// Distance to a stroked cubic Bézier, flattened to BEZIER_FLATTEN_STEPS
/// segments (matches sd_cubic_stroke in core::sdf). Negative inside.
fn sd_cubic_stroke(p: vec2<f32>, p0: vec2<f32>, c1: vec2<f32>, c2: vec2<f32>, p3: vec2<f32>, thickness: f32) -> f32 {
    var prev = p0;
    var dmin = 1e6;
    for (var i: u32 = 1u; i <= BEZIER_FLATTEN_STEPS; i = i + 1u) {
        let t = f32(i) / f32(BEZIER_FLATTEN_STEPS);
        let pt = cubic_point(p0, c1, c2, p3, t);
        dmin = min(dmin, sd_segment_raw(p, prev, pt));
        prev = pt;
    }
    return dmin - thickness * 0.5;
}

// ── Filled path (type 12) ──
//
// Mirrors core::sdf's ud_quad, path_crossing_x and sd_path_fill line for
// line - keep the two in sync. Segments are param_bank row pairs
// [p0.xy, ctrl.xy], [p2.xy, kind, 0]; kind 0 = line, 1 = y-monotone
// quadratic (see DRAW_TYPE_PATH_FILL in core::sdf).

/// Unsigned distance to the quadratic Bézier a0 -> b0 -> c0, closed form
/// (Inigo Quilez's sdBezier): a depressed cubic, Cardano for one real root,
/// the trigonometric form for three, t clamped to [0, 1].
fn ud_quad(p: vec2<f32>, a0: vec2<f32>, b0: vec2<f32>, c0: vec2<f32>) -> f32 {
    let a = b0 - a0;
    let b = a0 - 2.0 * b0 + c0;
    let c = a * 2.0;
    let d = a0 - p;
    let kk = 1.0 / dot(b, b);
    let kx = kk * dot(a, b);
    let ky = kk * (2.0 * dot(a, a) + dot(d, b)) / 3.0;
    let kz = kk * dot(d, a);
    let pp = ky - kx * kx;
    let p3 = pp * pp * pp;
    let q = kx * (2.0 * kx * kx - 3.0 * ky) + kz;
    let h = q * q + 4.0 * p3;
    var res: f32;
    if h >= 0.0 {
        let hs = sqrt(h);
        let x = (vec2<f32>(hs, -hs) - q) * 0.5;
        // pow(0, y) is exp2(y * log2(0)); select keeps a zero root exact.
        let ax = abs(x);
        let cbrt = select(vec2<f32>(0.0), pow(ax, vec2<f32>(1.0 / 3.0)), ax > vec2<f32>(0.0));
        let uv = sign(x) * cbrt;
        let t = clamp(uv.x + uv.y - kx, 0.0, 1.0);
        let e = d + (c + b * t) * t;
        res = dot(e, e);
    } else {
        let z = sqrt(-pp);
        let v = acos(clamp(q / (pp * z * 2.0), -1.0, 1.0)) / 3.0;
        let m = cos(v);
        let n = sin(v) * 1.7320508;
        let t0 = clamp((m + m) * z - kx, 0.0, 1.0);
        let t1 = clamp((-n - m) * z - kx, 0.0, 1.0);
        let e0 = d + (c + b * t0) * t0;
        let e1 = d + (c + b * t1) * t1;
        res = min(dot(e0, e0), dot(e1, e1));
    }
    return sqrt(res);
}

/// The x where the y-monotone segment p0 -> c -> p2 (a line when !is_quad)
/// meets the horizontal line `y`, which the caller has checked lies in
/// [min(p0.y, p2.y), max(p0.y, p2.y)). Exactly one root lies in [0, 1].
fn path_crossing(y: f32, p0: vec2<f32>, c: vec2<f32>, p2: vec2<f32>, is_quad: bool) -> f32 {
    if !is_quad {
        let tl = (y - p0.y) / (p2.y - p0.y);
        return p0.x + tl * (p2.x - p0.x);
    }
    let a = p0.y - 2.0 * c.y + p2.y;
    let b = 2.0 * (c.y - p0.y);
    let cy = p0.y - y;
    var t: f32;
    if abs(a) < 1e-6 {
        t = -cy / b;
    } else {
        let disc = max(b * b - 4.0 * a * cy, 0.0);
        let sb = select(1.0, -1.0, b < 0.0);
        let s = -0.5 * (b + sb * sqrt(disc));
        let t1 = s / a;
        if t1 >= -1e-4 && t1 <= 1.0 + 1e-4 {
            t = t1;
        } else if s != 0.0 {
            t = cy / s;
        } else {
            t = 0.0;
        }
    }
    t = clamp(t, 0.0, 1.0);
    let u = 1.0 - t;
    return u * u * p0.x + 2.0 * u * t * c.x + t * t * p2.x;
}

/// Signed distance to the filled path whose `n` segments start at
/// param_bank[base]: sign by even-odd crossings of a ray toward +x
/// (half-open in y), magnitude the minimum segment distance within `band`,
/// clamped to it. Deep inside or outside, segments are only counted.
fn sd_path_fill(q: vec2<f32>, base: u32, n: u32, band: f32) -> f32 {
    var inside = false;
    var dmin = band;
    for (var i: u32 = 0u; i < n; i = i + 1u) {
        let r0 = param_bank[base + 2u * i];
        let r1 = param_bank[base + 2u * i + 1u];
        let p0 = r0.xy;
        let c = r0.zw;
        let p2 = r1.xy;
        let is_quad = r1.z >= 0.5;
        let lo = min(min(p0, c), p2);
        let hi = max(max(p0, c), p2);
        if q.y >= min(p0.y, p2.y) && q.y < max(p0.y, p2.y) && hi.x > q.x {
            if path_crossing(q.y, p0, c, p2, is_quad) > q.x {
                inside = !inside;
            }
        }
        if all(q >= lo - vec2<f32>(band)) && all(q <= hi + vec2<f32>(band)) {
            var d: f32;
            if is_quad {
                d = ud_quad(q, p0, c, p2);
            } else {
                d = sd_segment_raw(q, p0, p2);
            }
            dmin = min(dmin, d);
        }
    }
    return select(dmin, -dmin, inside);
}

// ── Lo-fi pencil-sketch hook (Phase 8) ──
//
// The Phase-5 contract is the plumbing: a per-frame distortion amount in
// uniforms.style_params.x (px) and noise scale in .y, applied to the sample
// position before SDF evaluation. Phase 8 replaces this placeholder
// sin-jitter with the real pencil noise field (and may add per-instance
// parameters via param_bank).
fn lofi_distort(p: vec2<f32>) -> vec2<f32> {
    let amount = uniforms.style_params.x;
    if amount <= 0.0 {
        return p;
    }
    let scale = max(uniforms.style_params.y, 0.05);
    let jitter = vec2<f32>(
        sin(p.y * scale) * 0.7 + sin(p.y * scale * 2.7 + 1.3) * 0.3,
        sin(p.x * scale * 1.1 + 0.7) * 0.7 + sin(p.x * scale * 3.1 + 2.1) * 0.3,
    );
    return p + jitter * amount;
}

/// MSDF median: the middle value of RGB channels gives the signed distance.
fn msdf_median(r: f32, g: f32, b: f32) -> f32 {
    return max(min(r, g), min(max(r, g), b));
}

/// Alpha-blend src over dst (premultiplied alpha).
fn blend_over(dst: vec4<f32>, src: vec4<f32>) -> vec4<f32> {
    let out_a = src.a + dst.a * (1.0 - src.a);
    if out_a < 0.001 {
        return vec4<f32>(0.0);
    }
    let out_rgb = (src.rgb * src.a + dst.rgb * dst.a * (1.0 - src.a)) / out_a;
    return vec4<f32>(out_rgb, out_a);
}

// ── Fragment shader ──

// The 4x4 Bayer matrix, as a threshold in [0, 1) for pixel `p`.
fn bayer4(p: vec2<u32>) -> f32 {
    var m = array<f32, 16>(
        0.0, 8.0, 2.0, 10.0,
        12.0, 4.0, 14.0, 6.0,
        3.0, 11.0, 1.0, 9.0,
        15.0, 7.0, 13.0, 5.0,
    );
    return (m[(p.y % 4u) * 4u + (p.x % 4u)] + 0.5) / 16.0;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let pixel = lofi_distort(in.uv);

    // Start transparent so we can be composited on top of prior passes
    // without obliterating them. Pixels that no SDF cmd covers get
    // `discard`ed at the tail of the shader and the destination content
    // passes through unchanged.
    var result = vec4<f32>(0.0, 0.0, 0.0, 0.0);

    // Screen tiles (frame cost plan, section 6): when the frame is binned,
    // loop only over this pixel's tile's commands, in draw order. A pixel
    // off the grid loops over every command, as an untiled frame does.
    var count = uniforms.header.x;
    var list_at = 0u;
    var tiled = false;
    let tile_px = uniforms.header.z;
    if tile_px != 0u {
        let gw = tile_word(0u);
        let gh = tile_word(1u);
        let tile = floor(in.uv * max(uniforms.resolution.z, 1.0) / f32(tile_px));
        if tile.x >= 0.0 && tile.y >= 0.0 && tile.x < f32(gw) && tile.y < f32(gh) {
            let t = u32(tile.y) * gw + u32(tile.x);
            list_at = tile_word(2u + 2u * t);
            count = tile_word(3u + 2u * t);
            tiled = true;
        }
    }

    for (var j: u32 = 0u; j < count; j = j + 1u) {
        var i = j;
        if tiled {
            i = tile_word(list_at + j);
        }
        let cmd = draw_cmds[i];
        let ty = u32(cmd.params.x);

        // Per-instance scissor, min-inclusive / max-exclusive, tested in
        // SCREEN space (before the rotation undo below) — the same frame the
        // CPU resolved the rect in.
        if pixel.x < cmd.clip.x || pixel.x >= cmd.clip.z ||
           pixel.y < cmd.clip.y || pixel.y >= cmd.clip.w {
            continue;
        }

        var effective_pixel = pixel;

        // SdfRotate: undo the instance's rotation-about-a-pivot BEFORE
        // anything below reads effective_pixel, so every draw type inherits
        // it uniformly (MSDF/bitmap text read effective_pixel directly;
        // shapes read it via `p = effective_pixel - center` just below) —
        // no per-type special case. xform.x == 0 (no rotation) is the
        // overwhelmingly common path and costs one branch.
        //
        // The forward transform is `x' = a*x + b*y + tx`, `y' = c*x + d*y +
        // ty`; it is always a pure rotation (the [a,b;c,d] part is
        // orthogonal — never a general affine), so its inverse is its own
        // transpose. That is exact for a quarter-turn (a/b/c/d are only
        // ever 0/1/-1, chosen by the CPU side without any sin/cos call —
        // see `SdfRotate::Quarter` in libmsdf's drawlist), which is what
        // keeps a 90-degree-rotated rect landing back on the exact pixel
        // grid instead of a fraction of a pixel off it.
        let xform_idx = u32(cmd.xform.x);
        if xform_idx != 0u {
            let base = (xform_idx - 1u) * 2u;
            if base + 1u < PARAM_BANK_ROWS {
                let row_ab_cd = param_bank[base];       // [a, b, c, d]
                let row_txty = param_bank[base + 1u];   // [tx, ty, 0, 0]
                let rel = effective_pixel - row_txty.xy;
                effective_pixel = vec2<f32>(
                    row_ab_cd.x * rel.x + row_ab_cd.z * rel.y,
                    row_ab_cd.y * rel.x + row_ab_cd.w * rel.y,
                );
            }
        }

        // Cheap vertical-band reject for the TEXT commands (4u bitmap,
        // 8u MSDF) — the only per-fragment loops in this shader. A text
        // draw occupies the vertical span [pos.y, pos.y + size.y]; a
        // fragment outside it can't cover any glyph, so skip before
        // entering the char loop. Shapes are single-eval and cheap, and
        // their radius can exceed size.y, so they are NOT reject-gated.
        if ty == 4u || ty == 8u {
            if effective_pixel.y < cmd.pos.y - 4.0 ||
               effective_pixel.y > cmd.pos.y + cmd.size.y + 4.0 {
                continue;
            }
        }

        let center = cmd.pos + cmd.size * 0.5;
        let p = effective_pixel - center;

        var d: f32 = 1e6;
        var shadow_d: f32 = 1e6;
        // Whether shadow_d (above) is meaningful for this command: box, slab,
        // circle and Bezier-stroke shapes have a shadow to cast, an outline
        // and a text run do not. Having one is not the same as casting it —
        // the elevation gate below decides that, and it decides it once for
        // every type.
        var shadow_on: bool = false;

        switch ty {
            case 0u: {
                let half = cmd.size * 0.5;
                d = sd_box(p, half);
                shadow_d = sd_box(p - vec2<f32>(2.0, 3.0), half);
                shadow_on = true;
            }
            case 1u: {
                let half = cmd.size * 0.5;
                let radius = cmd.params.y;
                d = sd_rounded_box(p, half, radius);
                shadow_d = sd_rounded_box(p - vec2<f32>(2.0, 3.0), half, radius);
                shadow_on = true;
            }
            case 11u: { // Per-corner rounded box — radii in the aux param bank
                let half = cmd.size * 0.5;
                let pidx = bitcast<u32>(cmd.params.w);
                var radii = vec4<f32>(0.0);
                if pidx < PARAM_BANK_ROWS {
                    radii = param_bank[pidx];
                }
                d = sd_rounded_box_pc(p, half, radii);
                shadow_d = sd_rounded_box_pc(p - vec2<f32>(2.0, 3.0), half, radii);
                shadow_on = true;
            }
            case 2u: {
                let radius = cmd.params.y;
                d = sd_circle(p, radius);
                shadow_d = sd_circle(p - vec2<f32>(1.5, 2.0), radius);
                shadow_on = true;
            }
            case 3u: { // Line - straight stroke between two absolute points
                // pos = A; params.y = thickness; params.w = bitcast param_bank
                // index holding (B.xy, reserved). Lowered exactly like the
                // Bezier below (case 10u), minus the two control points, and
                // evaluated in ABSOLUTE space for the same reason - the
                // endpoints are absolute, so `effective_pixel` is the frame
                // they are in, not the rect-centred `p`.
                //
                // This used to derive A and B from the rect, which made it a
                // horizontal bar and nothing else; sd_segment was already
                // general and only its caller was not. A diagonal drawn as a
                // degenerate Bezier is exact but costs BEZIER_FLATTEN_STEPS
                // sd_segment_raw calls per fragment to reach this same answer.
                //
                // Degenerate fallback (index past the bank): B = A, which
                // sd_segment_raw resolves to a disc of the stroke radius at A
                // rather than to ink somewhere unrelated.
                let a = cmd.pos;
                var b = a;
                let pidx = bitcast<u32>(cmd.params.w);
                if pidx < PARAM_BANK_ROWS {
                    b = param_bank[pidx].xy;
                }
                d = sd_segment(effective_pixel, a, b, cmd.params.y);
            }
            case 4u: { // Text — bitmap font atlas
                let glyph_w = uniforms.font.x;
                let glyph_h = uniforms.font.y;
                let first_cp = uniforms.font.z;

                if glyph_w > 0u && glyph_h > 0u {
                    let packed = bitcast<u32>(cmd.params.w);
                    let char_offset = packed >> 16u;
                    let char_count = packed & 0xFFFFu;

                    let text_x = cmd.pos.x;
                    let text_y = cmd.pos.y;
                    let text_size = cmd.size.y;
                    let scale_f = max(text_size / f32(glyph_h), 1.0);
                    let advance = f32(glyph_w + 1u) * scale_f;

                    let cb_len = arrayLength(&char_buffer);
                    let gb_len = arrayLength(&glyph_bitmap);
                    for (var ci: u32 = 0u; ci < char_count; ci = ci + 1u) {
                        let cb_idx = char_offset + ci;
                        if cb_idx >= cb_len { break; }
                        let cp = char_buffer[cb_idx];
                        let glyph_idx = clamp(cp, first_cp, uniforms.font.w) - first_cp;

                        let char_x = text_x + f32(ci) * advance;
                        let local_x = effective_pixel.x - char_x;
                        let local_y = effective_pixel.y - text_y;

                        if local_x >= 0.0 && local_x < f32(glyph_w) * scale_f &&
                           local_y >= 0.0 && local_y < f32(glyph_h) * scale_f {
                            let gx = u32(local_x / scale_f);
                            let gy = u32(local_y / scale_f);
                            let gbm_idx = glyph_idx * glyph_h + gy;
                            if gbm_idx >= gb_len { continue; }
                            let row_byte = glyph_bitmap[gbm_idx];
                            let bit = glyph_w - 1u - gx;
                            if (row_byte & (1u << bit)) != 0u {
                                d = -1.0;
                                break;
                            }
                        }
                    }
                }
            }
            case 5u: { // Texture
                let tex_idx = u32(cmd.params.y);
                let half = cmd.size * 0.5;
                if abs(p.x) < half.x && abs(p.y) < half.y {
                    let uv = (p + half) / cmd.size;
                    let tex = uniforms.texture_bank[tex_idx];
                    // textureSampleLevel: this sample is inside a
                    // non-uniform `if` (per-fragment rect test) —
                    // implicit derivatives there are UB and hang some
                    // mobile GPUs. Textures are non-mipmapped, so LOD 0
                    // is exact.
                    let color_sample = textureSampleLevel(tex_array, tex_sampler, uv, i32(tex.layer), 0.0);
                    let blend_alpha = color_sample.a * cmd.color.a;
                    if blend_alpha > 0.001 {
                        let tinted = vec4<f32>(color_sample.rgb * cmd.color.rgb, blend_alpha);
                        result = blend_over(result, tinted);
                    }
                }
            }
            case 8u: { // MSDF Text — uniform em-square projection
                // The distance range the ATLAS was baked with, in atlas
                // texels. It is NOT the screen-space range: the glyph cell is
                // scaled to the line box, so the field is minified with it
                // (see `screen_px_range` below).
                let atlas_px_range = max(cmd.params.y, 1.0);
                let x_margin_frac = cmd.params.z;
                let packed = bitcast<u32>(cmd.params.w);
                let char_offset = packed >> 16u;
                let char_count = packed & 0xFFFFu;

                let line_h = cmd.size.y;
                // line_x is the actual origin of the first glyph.
                // cmd.pos.x was shifted left by x_margin_frac * line_h in
                // the drawlist lowering.
                let line_x = cmd.pos.x + x_margin_frac * line_h;
                let line_y = cmd.pos.y;

                let atlas_dim = vec2<f32>(textureDimensions(msdf_atlas));

                var cursor_x: f32 = 0.0;
                // **A run's glyphs are one shape**: the pixel's coverage is the
                // largest any glyph gives it, composited once after the loop.
                // Compositing glyph over glyph instead compounds two
                // antialiased edges where neighbours overlap, which beaded
                // every cell join of terminal box drawing (terminal fonts
                // plan; CHANGES.md). Glyphs that do not overlap draw exactly
                // as before.
                var text_alpha: f32 = 0.0;

                let char_buf_len = arrayLength(&char_buffer);
                let glyph_tbl_len = arrayLength(&glyph_table);
                for (var ci: u32 = 0u; ci < char_count; ci = ci + 1u) {
                    // Bounds-guard every storage read: an out-of-range
                    // char_offset / gt_idx here is a GPU pagefault on
                    // some drivers (device lost), not a benign garbage
                    // read.
                    let ce_idx = char_offset + ci;
                    if ce_idx >= char_buf_len { break; }
                    let entry = char_buffer[ce_idx];
                    let gt_idx = entry >> 16u;
                    let delta_biased = f32(entry & 0xFFFFu);
                    let delta_px = (delta_biased - 2048.0) / 16.0;

                    if gt_idx * 2u + 1u >= glyph_tbl_len { continue; }
                    let g0 = glyph_table[gt_idx * 2u];
                    let g1 = glyph_table[gt_idx * 2u + 1u];

                    let atlas_gx = f32(g0.y & 0xFFFFu);
                    let atlas_gy = f32(g0.y >> 16u);
                    let atlas_gw = f32(g0.z & 0xFFFFu);
                    let atlas_gh = f32(g0.z >> 16u);

                    // Fetch projection metrics from g1
                    let baseline_row = bitcast<f32>(g1.x);
                    let px_per_em_atlas = bitcast<f32>(g1.y);
                    let x_margin = bitcast<f32>(g1.z);
                    // Which array layer this cell lives in. Was the constant
                    // 0 and read nowhere, so a table uploaded from an atlas
                    // that has one layer selects layer 0 exactly as before.
                    let atlas_layer = g1.w;

                    // Scale: atlas pixels per screen pixel.
                    // To avoid clipping, we map the entire line_h box to the entire atlas_gh cell.
                    let scale = atlas_gh / line_h;
                    // Derived EM size on screen:
                    let font_size = px_per_em_atlas / scale;

                    // Screen-space distance range (Chlumsky's `screenPxRange`).
                    // The baked field spans `atlas_px_range` TEXELS; the cell is
                    // minified by `scale` texels per screen pixel, so on screen
                    // the field spans `atlas_px_range / scale` PIXELS. Feeding
                    // the atlas-space range straight into the alpha ramp (as
                    // this did before) makes the ramp `scale`× too steep — at
                    // 12px text on 48px cells that is 3.08×, a near-binary
                    // threshold that drops any feature thinner than one pixel
                    // whenever it falls between two pixel centres (Roboto's 't'
                    // crossbar is 0.069em ≈ 0.83px at 12px). Clamping at 1.0
                    // keeps the ramp at least a pixel wide under extreme
                    // minification, which is also where the baked range runs
                    // out — see FontAtlas::min_antialiased_font_size.
                    let screen_px_range = max(atlas_px_range / scale, 1.0);

                    let advance_x_norm = bitcast<f32>(g0.w);
                    let advance_px = advance_x_norm * font_size + delta_px;

                    let gx = line_x + cursor_x;
                    let gy = line_y;

                    // Screen pixel → atlas cell pixel
                    // Shift by x_margin so the font origin (fx=0) maps to the cursor (gx)
                    let acx = (effective_pixel.x - gx) * scale + x_margin;
                    // Vertical mapping: line_y corresponds to the atlas cell top (0.0).
                    // The scale ensures the line box maps perfectly to the gs x gs cell.
                    let acy = (effective_pixel.y - gy) * scale;

                    // Sample within cell, MSDF masks via distance field
                    // The layer bound is checked with the cell bounds, and
                    // it SKIPS THE DRAW rather than clamping: a clamped array
                    // index samples layer 0, which draws a real glyph from the
                    // wrong cut at the wrong size - the wrong render that
                    // looks right. Nothing at all is the honest failure, and
                    // the CPU side refuses the mismatch before a frame
                    // (`upload_msdf_atlas`). The advance is applied either way,
                    // so a run's layout does not depend on it.
                    if acx >= 0.0 && acx < atlas_gw &&
                       acy >= 0.0 && acy < atlas_gh &&
                       atlas_layer < textureNumLayers(msdf_atlas) {
                        // Offset by 0.5 to sample from pixel centers and avoid edge bleed.
                        // Clamped to the cell's last texel centre: in a cell's last half
                        // texel the bilinear filter would otherwise blend in the zeroed
                        // padding, which is "outside", and cut a dark row under a glyph
                        // whose ink reaches the cell edge (box drawing on the terminal
                        // symbol page, terminal fonts plan; CHANGES.md). Ink that stops
                        // short of the edge samples the same texels as before.
                        let u = (atlas_gx + min(acx + 0.5, atlas_gw - 0.5)) / atlas_dim.x;
                        let v = (atlas_gy + min(acy + 0.5, atlas_gh - 0.5)) / atlas_dim.y;

                        // textureSampleLevel (explicit LOD 0), NOT
                        // textureSample: this call sits inside a
                        // per-fragment char loop AND a non-uniform if —
                        // implicit-derivative sampling there is UB in
                        // WGSL. MSDF atlases are single-level, so LOD 0
                        // is exact and derivative-free.
                        let sample = textureSampleLevel(msdf_atlas, msdf_sampler, vec2<f32>(u, v), atlas_layer, 0.0);
                        let sd = msdf_median(sample.r, sample.g, sample.b);

                        // Standard: sd > 0.5 is inside. (sd - 0.5) *
                        // screen_px_range is the signed distance to the
                        // outline in SCREEN pixels, so + 0.5 is the pixel's
                        // coverage — proper analytic antialiasing.
                        let softened_range = screen_px_range / (1.0 + max(cmd.xform.z, 0.0));
                        let ombre_y = clamp((effective_pixel.y - cmd.pos.y) / max(cmd.size.y, 1.0), 0.0, 1.0);
                        let ombre_alpha = 1.0 - clamp(cmd.xform.w, 0.0, 1.0)
                            * smoothstep(0.0, 1.0, ombre_y);
                        let alpha = clamp(softened_range * (sd - 0.5) + 0.5, 0.0, 1.0) * ombre_alpha;

                        text_alpha = max(text_alpha, alpha);
                    }

                    cursor_x += advance_px;
                }
                if text_alpha > 0.01 {
                    let glyph_color = vec4<f32>(cmd.color.rgb, cmd.color.a * text_alpha);
                    result = blend_over(result, glyph_color);
                }
            }
            case 9u: { // Outline — rounded rect stroke, no fill
                let half = cmd.size * 0.5;
                let radius = cmd.params.y;
                let thickness = cmd.params.z;
                let box_d = sd_rounded_box(p, half, radius);
                d = abs(box_d) - thickness * 0.5;
            }
            case 10u: { // Cubic Bézier stroke (containment / flow arcs)
                // pos = P0, size = P3 (absolute coords); params.y =
                // thickness; params.w = bitcast param_bank index holding
                // (C1.xy, C2.xy). Whether the stroke casts a shadow is the
                // xform.y elevation flag every other type reads, declared by
                // dashed-border corner arcs so they read uniformly with the
                // straight dash boxes; nav-graph arcs and icon glyphs say
                // nothing and stay unshadowed. It is decoded here rather than
                // at the gate below only because the bbox reject needs it.
                // Degenerate fallback: straight segment.
                let p0 = cmd.pos;
                let p3 = cmd.size;
                var c1 = p0;
                var c2 = p3;
                let wants_shadow = cmd.xform.y >= 0.5;
                let pidx = bitcast<u32>(cmd.params.w);
                if pidx < PARAM_BANK_ROWS {
                    let ctrl = param_bank[pidx];
                    c1 = ctrl.xy;
                    c2 = ctrl.zw;
                }
                let thickness = max(cmd.params.y, 1.0);
                // Control-hull bbox reject: the curve lies inside the
                // convex hull of its control points. Padded further when
                // shadowed so the offset+blurred shadow (reaches ~7px past
                // the stroke, see the shadow block below) isn't clipped.
                let margin = vec2<f32>(select(thickness, thickness + 8.0, wants_shadow));
                let bb_min = min(min(p0, p3), min(c1, c2)) - margin;
                let bb_max = max(max(p0, p3), max(c1, c2)) + margin;
                if effective_pixel.x >= bb_min.x && effective_pixel.x <= bb_max.x &&
                   effective_pixel.y >= bb_min.y && effective_pixel.y <= bb_max.y {
                    d = sd_cubic_stroke(effective_pixel, p0, c1, c2, p3, thickness);
                    if wants_shadow {
                        shadow_d = sd_cubic_stroke(effective_pixel - vec2<f32>(2.0, 3.0), p0, c1, c2, p3, thickness);
                        shadow_on = true;
                    }
                }
            }
            case 12u: { // Filled path, even-odd; segments in param_bank
                // pos/size = the segments' control-hull bound; params.y =
                // segment count (0 draws nothing); params.w = bitcast index
                // of its 2 * count rows. Evaluated at effective_pixel like
                // Line and BezierStroke, because the segments are absolute.
                // band = AA half-width + blur: beyond it the fill's
                // smoothstep is saturated, so the clamped distance changes
                // no pixel. The shadow's band is 4, the far end of its ramp.
                let n = u32(cmd.params.y);
                let base = bitcast<u32>(cmd.params.w);
                let wants_shadow = cmd.xform.y >= 0.5;
                let band = 1.0 + max(cmd.xform.z, 0.0);
                let margin = select(band, band + 8.0, wants_shadow);
                let q = effective_pixel;
                if n > 0u && base + 2u * n <= PARAM_BANK_ROWS &&
                   q.x >= cmd.pos.x - margin && q.x <= cmd.pos.x + cmd.size.x + margin &&
                   q.y >= cmd.pos.y - margin && q.y <= cmd.pos.y + cmd.size.y + margin {
                    d = sd_path_fill(q, base, n, band);
                    if wants_shadow {
                        shadow_d = sd_path_fill(q - vec2<f32>(2.0, 3.0), base, n, 4.0);
                        shadow_on = true;
                    }
                }
            }
            default: {
            }
        }

        // Elevation, per instance: a shape casts the drop shadow only when it
        // DECLARES that it is raised (xform.y == XFORM_RAISED). `xform.y` is 0
        // for every instance that says nothing, so saying nothing is flat.
        //
        // It used to be the reverse — every filled shape cast one and the flag
        // suppressed it — which was inherited behaviour rather than a design:
        // authored TSX only ever used `elevation` to turn it OFF, and because
        // the shadow is derived from the SHAPE and not from the instance's
        // alpha, a fully transparent filled box still dimmed what was behind
        // it.
        //
        // Applied here rather than in each `case` so it reads as one rule over
        // every caster, filled shapes and Bezier strokes alike.
        if cmd.xform.y < 0.5 {
            shadow_on = false;
        }

        // Shadow (skip for outline/text, and for anything that did not declare
        // itself raised — see shadow_on above)
        if shadow_on {
            let shadow_alpha = 0.15 * (1.0 - smoothstep(-1.0, 4.0, shadow_d));
            let shadow_color = vec4<f32>(0.0, 0.0, 0.0, shadow_alpha);
            result = blend_over(result, shadow_color);
        }

        // Animation
        var anim_alpha: f32 = 1.0;
        let anim_idx = u32(cmd.params.z);
        let has_anim = step(0.5, f32(anim_idx));
        if has_anim > 0.0 {
            let a = uniforms.anim_bank[max(anim_idx, 1u) - 1u];
            let has_enable = step(0.5, f32(a.enable_ref));
            let slot = a.enable_ref & 0xFFFFu;
            let pack = slot / 4u;
            let comp = slot % 4u;
            let bank_val = f32(uniforms.int_bank[min(pack, 3u)][min(comp, 3u)]);
            let enabled = mix(1.0, bank_val, has_enable);
            let time_s = uniforms.time_delta.x / 1000.0;
            let phase = sin(time_s * a.freq * 6.283185);
            let threshold = 1.0 - a.duty * 2.0;
            let pulse = smoothstep(0.0, 0.1, phase - threshold);
            let has_freq = step(0.001, a.freq);
            anim_alpha = mix(enabled, enabled * pulse, has_freq);
        }

        // Shape fill (skip for texture and MSDF text — they blend internally)
        if ty != 5u && ty != 8u {
            let blur = max(cmd.xform.z, 0.0);
            let ombre_y = clamp((effective_pixel.y - cmd.pos.y) / max(cmd.size.y, 1.0), 0.0, 1.0);
            let ombre_alpha = 1.0 - clamp(cmd.xform.w, 0.0, 1.0)
                * smoothstep(0.0, 1.0, ombre_y);
            // Linear gradient fills plan, section 4: a box, rounded box or
            // circle whose params.w is nonzero names its gradient's three
            // param_bank entries (1-based); every other command reads 0.
            var fill_rgb = cmd.color.rgb;
            var fill_a = cmd.color.a;
            let grad = bitcast<u32>(cmd.params.w);
            if ty <= 2u && grad != 0u {
                let gi = grad - 1u;
                let ax = param_bank[gi];
                let c0 = param_bank[gi + 1u];
                let c1 = param_bank[gi + 2u];
                let axis = ax.zw - ax.xy;
                let len2 = max(dot(axis, axis), 1e-6);
                let t = select(
                    clamp(dot(effective_pixel - ax.xy, axis) / len2, 0.0, 1.0),
                    1.0,
                    dot(axis, axis) < 1e-6,
                );
                let c = mix(c0, c1, t);
                // An ordered 4x4 dither of half an 8-bit step, per device
                // pixel (CHANGES.md, 2026-12-23), so no bands show.
                let dth = (bayer4(vec2<u32>(in.position.xy)) - 0.5) / 255.0;
                fill_rgb = c.rgb + vec3<f32>(dth);
                fill_a = c.a;
            }
            let fill_alpha = fill_a * anim_alpha * ombre_alpha
                * (1.0 - smoothstep(-0.5 - blur, 0.5 + blur, d));
            if fill_alpha > 0.001 {
                let shape_color = vec4<f32>(fill_rgb, fill_alpha);
                result = blend_over(result, shape_color);
            }
        }
    }

    // If no draw covered this pixel, discard so the destination content
    // (from a prior pass on the same target) shows through.
    if result.a < 0.001 {
        discard;
    }

    return result;
}
