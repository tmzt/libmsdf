//! SDF draw command type and evaluation functions.
//!
//! `SdfDrawCmd` is the unified GPU-uploadable draw command format; both the
//! GPU (wgpu) renderer and CPU reference evaluation consume it.

/// Draw type constants for SdfDrawCmd.params[0].
pub const DRAW_TYPE_BOX: f32 = 0.0;
pub const DRAW_TYPE_SLAB: f32 = 1.0;
pub const DRAW_TYPE_CIRCLE: f32 = 2.0;
/// Straight line stroke between two ABSOLUTE points. pos = A, params:
/// `[3, thickness, anim_idx, param_bank index -> (B.xy, reserved)]` - the
/// same lowering as [`DRAW_TYPE_BEZIER`] with the control points dropped.
/// `size` is unused. Not a horizontal bar across `pos`/`size`, which is what
/// it was until the endpoints were given: the shader's `sd_segment` was always
/// general and only the `case 3u` body was not, so the one way to draw a
/// diagonal was a Bezier with collinear controls - exact, but 24 flattened
/// sub-segments per fragment for an answer one segment call gives closed-form.
pub const DRAW_TYPE_LINE: f32 = 3.0;
pub const DRAW_TYPE_TEXT: f32 = 4.0;
pub const DRAW_TYPE_TEXTURE: f32 = 5.0;
// 6 and 7 are RETIRED. They were `RIBBON_BEGIN`/`RIBBON_END`, control
// commands the shader interpreted with a single "current scissor" register.
// A clip is now resolved on the CPU and carried per instance in
// [`SdfDrawCmd::clip`], so there is no control command and no register — and
// therefore no "do not nest" rule either. The numbers stay unused rather than
// being recycled: an old lowered frame must not decode as a new shape.
pub const DRAW_TYPE_MSDF_TEXT: f32 = 8.0;
/// Outline (rounded rect stroke, no fill). params: [9, radius, thickness, 0]
pub const DRAW_TYPE_OUTLINE: f32 = 9.0;
/// Cubic Bézier stroke (nav-graph arcs). pos = P0, size = P3 (absolute),
/// params: [10, thickness, anim_idx, param_bank index → (C1.xy, C2.xy)].
/// Whether the stroke casts a drop shadow is [`XFORM_RAISED`], the same slot
/// every other type reads it from.
pub const DRAW_TYPE_BEZIER: f32 = 10.0;
/// Rounded box with per-corner radii (e.g. the M3 modal nav drawer: square
/// against the screen edge, rounded on the trailing side). Like SLAB but the
/// four corner radii live in the aux param bank as [tl, tr, br, bl] (screen
/// space, +x right / +y down). params: [11, 0, anim_idx, param_bank index].
pub const DRAW_TYPE_SLAB_PC: f32 = 11.0;
/// Filled closed path, even-odd (see `drawlist::path`). `pos`/`size` are the
/// control-hull bound of its segments, params:
/// `[12, seg_count, anim_idx, param_bank index]`. The segments are
/// `2 * seg_count` consecutive vec4s in the aux param bank, two per segment:
/// `[p0.x, p0.y, ctrl.x, ctrl.y]`, `[p2.x, p2.y, kind, 0]`, where kind 0 is a
/// line from p0 to p2 and kind 1 a y-monotone quadratic p0 -> ctrl -> p2, all
/// in absolute logical pixels. `seg_count == 0` draws nothing.
pub const DRAW_TYPE_PATH_FILL: f32 = 12.0;

/// Capacity of the aux param bank, in vec4 entries (64 KiB): the size of the
/// renderer's `param_bank` storage buffer, and the limit `DrawList::lower`
/// keeps filled paths inside (a path whose segments would pass it is lowered
/// with no segments rather than left to upload truncation).
pub const PARAM_BANK_CAPACITY: usize = 4096;

/// `xform[1]`, the per-instance **raised** flag: `0.0` (the default) is flat
/// and casts nothing; this value makes the instance cast the renderer's drop
/// shadow.
///
/// **A shadow is declared, never inherited.** It used to be the other way
/// round — every filled shape cast one and `XFORM_FLAT` opted out — which was
/// a default nothing had chosen: all fifteen `elevation` declarations in
/// authored TSX were `elevation={0}`, i.e. authors only ever fighting it. It
/// also could not be right, because the shader derives the shadow from the
/// SHAPE and not from the instance's alpha, so a fully transparent filled box
/// still dimmed what was behind it (the drawer scrim declared 0.4 and landed
/// at an effective 0.49).
///
/// It lives in `xform` rather than in `params` because `params` is already full
/// on two of the four shadow-casting types (`params[1]` is the radius for SLAB
/// and CIRCLE, `params[3]` the aux-bank index for SLAB_PC), while `xform[1..4]`
/// were reserved on *every* type — so one decode in the shader covers all four
/// rather than four per-type ones. Mirrored in `sdf_render.wgsl`'s shadow block
/// — keep the two in sync.
///
/// Bézier strokes read this same slot. They used to carry their own opt-in
/// (a high bit on the param_bank index) because their default differed from
/// the filled shapes'; once both default to no shadow the two flags said the
/// identical thing, so there is one.
pub const XFORM_RAISED: f32 = 1.0;

/// Maximum draw commands per frame.
pub const MAX_DRAW_CMDS: usize = 4096;

/// Maximum animation bank entries.
pub const MAX_ANIMS: usize = 32;

/// Maximum texture bank entries.
pub const MAX_TEXTURES: usize = 8;

/// Segments used to flatten a cubic Bézier for CPU distance evaluation
/// (matches BEZIER_FLATTEN_STEPS in sdf_render.wgsl).
pub const BEZIER_FLATTEN_STEPS: u32 = 24;

/// GPU texture descriptor — stored in texture_bank, 16 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuTexture {
    pub width: u32,
    pub height: u32,
    pub layer: u32, // index into texture_2d_array
    pub flags: u32, // format, filtering mode
}

impl GpuTexture {
    pub const NONE: Self = Self {
        width: 0,
        height: 0,
        layer: 0,
        flags: 0,
    };
}

/// Animation descriptor — stored in AnimBank, referenced by SdfDrawCmd.params[2].
/// 16 bytes, GPU-uploadable.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anim {
    /// Oscillation frequency in Hz. 0 = no oscillation (effectively off).
    pub freq: f32,
    /// Duty cycle 0.0-1.0. 1.0 = always on, 0.5 = blink.
    pub duty: f32,
    /// Packed bank ref for enable flag (bank_type << 16 | slot). 0 = always enabled.
    pub enable_ref: u32,
    pub _pad: u32,
}

impl Anim {
    pub const NONE: Self = Self {
        freq: 0.0,
        duty: 1.0,
        enable_ref: 0,
        _pad: 0,
    };
}

/// The axis-aligned region an instance is allowed to paint into, in the same
/// logical pixels as [`SdfDrawCmd::pos`].
///
/// **A clip is per-instance data, not a control command.** The scissor used to
/// be a pair of instructions in the stream (`RIBBON_BEGIN`/`RIBBON_END`) that
/// the shader interpreted with one "currently active region" register, which
/// forced two things: clips could not nest, and *leaving* an inner clip had to
/// restate the enclosing rect or the enclosing bound was silently handed away
/// to everything drawn afterwards. Resolving the stack on the CPU and
/// snapshotting the answer per instance — the same shape
/// `DrawList::instance_effects` already had for blur/ombré — removes the
/// register, the ordering dependency and both failure modes; nesting is just
/// intersection, and an instance carries its own bound wherever it lands in
/// the stream. The cost is these four floats on every command.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ClipRect {
    /// Inclusive top-left corner.
    pub min: [f32; 2],
    /// Exclusive bottom-right corner.
    pub max: [f32; 2],
}

/// Half-extent of [`ClipRect::UNBOUNDED`]. Deliberately a large FINITE number
/// rather than `f32::INFINITY`: this value is uploaded into a storage buffer
/// and compared in WGSL, and infinities are the kind of thing a downlevel
/// GLES/WebGL backend is allowed to be creative about. `1e30` is ~2.5e25
/// screens wide at any sane DPI, so it cannot be reached by real geometry, and
/// `max - min` still finishes finite.
pub const CLIP_UNBOUNDED_EXTENT: f32 = 1.0e30;

impl ClipRect {
    /// The clip an instance pushed outside any [`crate::DrawList::push_clip`]
    /// scope gets: so wide nothing can fall outside it, so the shader needs no
    /// "is there a clip" branch at all.
    pub const UNBOUNDED: Self = Self {
        min: [-CLIP_UNBOUNDED_EXTENT, -CLIP_UNBOUNDED_EXTENT],
        max: [CLIP_UNBOUNDED_EXTENT, CLIP_UNBOUNDED_EXTENT],
    };

    /// The rect at `pos` with `size`, as callers of `push_clip` spell it.
    /// A negative extent is clamped to zero rather than inverting the rect.
    pub fn from_pos_size(pos: [f32; 2], size: [f32; 2]) -> Self {
        Self {
            min: pos,
            max: [pos[0] + size[0].max(0.0), pos[1] + size[1].max(0.0)],
        }
    }

    /// The overlap of two clips — what nesting one inside another means.
    ///
    /// A miss yields an EMPTY rect (zero extent) rather than an inverted one,
    /// and empty is a real answer: a row scrolled fully out of its viewport
    /// has no pixels, and this says exactly that.
    pub fn intersect(self, other: Self) -> Self {
        let min = [self.min[0].max(other.min[0]), self.min[1].max(other.min[1])];
        let max = [
            self.max[0].min(other.max[0]).max(min[0]),
            self.max[1].min(other.max[1]).max(min[1]),
        ];
        Self { min, max }
    }

    /// Top-left corner, the `pos` half of the `pos`/`size` spelling.
    pub fn pos(self) -> [f32; 2] {
        self.min
    }

    /// Extent, the `size` half of the `pos`/`size` spelling.
    pub fn size(self) -> [f32; 2] {
        [self.max[0] - self.min[0], self.max[1] - self.min[1]]
    }

    /// Whether this is [`ClipRect::UNBOUNDED`] — i.e. no clip was in force.
    pub fn is_unbounded(self) -> bool {
        self == Self::UNBOUNDED
    }

    /// Whether the clip admits no pixels at all.
    pub fn is_empty(self) -> bool {
        self.max[0] <= self.min[0] || self.max[1] <= self.min[1]
    }

    /// Whether `point` is inside — the CPU statement of the shader's reject,
    /// min-inclusive / max-exclusive.
    pub fn contains(self, point: [f32; 2]) -> bool {
        point[0] >= self.min[0]
            && point[0] < self.max[0]
            && point[1] >= self.min[1]
            && point[1] < self.max[1]
    }

    /// The wire form: `[min.x, min.y, max.x, max.y]`.
    pub fn to_wire(self) -> [f32; 4] {
        [self.min[0], self.min[1], self.max[0], self.max[1]]
    }
}

/// A single SDF draw command. repr(C) for GPU buffer upload.
///
/// Wire format: 80 bytes (20 × f32).
/// ```text
/// pos:    [f32; 2]   x, y
/// size:   [f32; 2]   w, h
/// color:  [f32; 4]   r, g, b, a (0.0-1.0)
/// params: [f32; 4]   [type, radius, anim_idx, slot]
///   params[0] = draw type (DRAW_TYPE_*)
///   params[1] = radius (Slab, Circle) / thickness (Outline, Bezier, Line)
///     / segment count (Path fill)
///   params[2] = anim_bank index (0 = no animation, 1+ = AnimBank[idx-1])
///   params[3] = slot (Text: string ref; Bezier/Line/Slab-per-corner/Path
///     fill: param_bank index, bitcast; a path's segments are the
///     `2 * params[1]` vec4s starting there, see [`DRAW_TYPE_PATH_FILL`])
/// xform:  [f32; 4]   [xform_idx, raised, blur_radius, alpha_ombre]
///   xform[1] = [`XFORM_RAISED`] to cast this instance's drop shadow, 0.0
///     (the default for every instance) to stay flat.
///   xform[0] = SdfRotate transform bank index (0 = none/identity, 1+ =
///     `param_bank[(idx-1)*2]` = [a,b,c,d], `param_bank[(idx-1)*2+1]` =
///     [tx,ty,_,_] — the forward affine `x'=a*x+b*y+tx`, `y'=c*x+d*y+ty`.
///     Applied to `effective_pixel` BEFORE any per-type SDF evaluation (see
///     `sdf_render.wgsl`'s xform block and `sdf_eval_with_params` below) so
///     every draw type — shapes and text alike — sees the pre-rotation
///     frame uniformly, with no per-type special case.
///   xform[2] = non-negative node-scoped edge-softening radius in logical
///     pixels; xform[3] = node-scoped bottom-fade strength, 0..1.
/// clip:   [f32; 4]   [min.x, min.y, max.x, max.y] — see [`ClipRect`].
///   The region this instance may paint into, already intersected with every
///   enclosing clip. [`SdfDrawCmd::NO_CLIP`] when none was in force.
/// ```
/// A trailing full vec4 (rather than a lone scalar) is deliberate: WGSL
/// pads a storage-buffer array's stride up to its element's own alignment
/// (16, forced by the vec4 members), so a scalar 5th field would leave 12
/// bytes of stride padding the Rust-side struct wouldn't otherwise have,
/// silently misaligning every command after the first when uploaded as raw
/// bytes. Full vec4s keep both sides at an already-16-byte-aligned 80.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdfDrawCmd {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub color: [f32; 4],
    pub params: [f32; 4],
    pub xform: [f32; 4],
    pub clip: [f32; 4],
}

impl SdfDrawCmd {
    /// The `clip` field of an instance under no clip scope — the wire form of
    /// [`ClipRect::UNBOUNDED`]. NOT `[0.0; 4]`: an all-zero clip is an EMPTY
    /// rect, which would make the instance invisible.
    pub const NO_CLIP: [f32; 4] = [
        -CLIP_UNBOUNDED_EXTENT,
        -CLIP_UNBOUNDED_EXTENT,
        CLIP_UNBOUNDED_EXTENT,
        CLIP_UNBOUNDED_EXTENT,
    ];

    pub const ZERO: Self = Self {
        pos: [0.0; 2],
        size: [0.0; 2],
        color: [0.0; 4],
        params: [0.0; 4],
        xform: [0.0; 4],
        clip: Self::NO_CLIP,
    };

    /// Draw type from params[0].
    pub fn draw_type(&self) -> f32 {
        self.params[0]
    }

    /// Radius from params[1] (Slab, Circle) / thickness (Outline, Bézier).
    pub fn radius(&self) -> f32 {
        self.params[1]
    }

    /// Slot/string index from params[3] (Text).
    pub fn slot(&self) -> f32 {
        self.params[3]
    }
}

// ── SDF evaluation functions (pure math, shared between CPU and shader) ──

/// Signed distance to a rounded box centered at origin.
/// `half_size` = (w/2, h/2), `radius` = corner radius.
/// Returns negative inside, positive outside.
pub fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - half_w + radius;
    let qy = py.abs() - half_h + radius;
    let outside = (qx.max(0.0) * qx.max(0.0) + qy.max(0.0) * qy.max(0.0)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Signed distance to a box (axis-aligned, no rounding).
pub fn sd_box(px: f32, py: f32, half_w: f32, half_h: f32) -> f32 {
    sd_rounded_box(px, py, half_w, half_h, 0.0)
}

/// Signed distance to a rounded box with independent per-corner radii.
/// `radii` = [top-left, top-right, bottom-right, bottom-left] in screen space
/// (+x right, +y down). Selects the radius for the quadrant `(px, py)` lands in
/// then evaluates the standard rounded-box distance — the exact per-corner
/// isometry with [`sd_rounded_box`] (matches the `sd_rounded_box_pc` WGSL fn).
pub fn sd_rounded_box_per_corner(
    px: f32,
    py: f32,
    half_w: f32,
    half_h: f32,
    radii: [f32; 4],
) -> f32 {
    let r = if px > 0.0 {
        if py > 0.0 { radii[2] } else { radii[1] } // right side: br / tr
    } else if py > 0.0 {
        radii[3] // bl
    } else {
        radii[0] // tl
    };
    sd_rounded_box(px, py, half_w, half_h, r)
}

/// Signed distance to a circle centered at origin.
pub fn sd_circle(px: f32, py: f32, radius: f32) -> f32 {
    (px * px + py * py).sqrt() - radius
}

/// Signed distance to a line segment from (ax,ay) to (bx,by), with thickness.
pub fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, thickness: f32) -> f32 {
    sd_segment_raw(px, py, ax, ay, bx, by) - thickness * 0.5
}

/// Unsigned distance to a line segment (no thickness applied).
fn sd_segment_raw(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Point on a cubic Bézier at parameter `t`.
pub fn cubic_point(p0: [f32; 2], c1: [f32; 2], c2: [f32; 2], p3: [f32; 2], t: f32) -> [f32; 2] {
    let u = 1.0 - t;
    let w0 = u * u * u;
    let w1 = 3.0 * u * u * t;
    let w2 = 3.0 * u * t * t;
    let w3 = t * t * t;
    [
        w0 * p0[0] + w1 * c1[0] + w2 * c2[0] + w3 * p3[0],
        w0 * p0[1] + w1 * c1[1] + w2 * c2[1] + w3 * p3[1],
    ]
}

/// Signed distance to a stroked cubic Bézier (flattened to
/// `BEZIER_FLATTEN_STEPS` segments; matches the WGSL implementation).
/// Negative inside the stroke.
pub fn sd_cubic_stroke(
    px: f32,
    py: f32,
    p0: [f32; 2],
    c1: [f32; 2],
    c2: [f32; 2],
    p3: [f32; 2],
    thickness: f32,
) -> f32 {
    let mut prev = p0;
    let mut dmin = f32::MAX;
    for i in 1..=BEZIER_FLATTEN_STEPS {
        let t = i as f32 / BEZIER_FLATTEN_STEPS as f32;
        let pt = cubic_point(p0, c1, c2, p3, t);
        dmin = dmin.min(sd_segment_raw(px, py, prev[0], prev[1], pt[0], pt[1]));
        prev = pt;
    }
    dmin - thickness * 0.5
}

/// Unsigned distance to the quadratic Bézier `a -> b -> c`, closed form
/// (Inigo Quilez's `sdBezier`): `(B(t) - p) · B'(t) = 0` reduced to a
/// depressed cubic, Cardano for one real root, the trigonometric form for
/// three, `t` clamped to [0, 1]. Exact up to f32 rounding for a
/// non-degenerate quadratic (`a - 2b + c` not near zero, which filled-path
/// lowering guarantees by demoting those to lines). Mirrors `ud_quad` in
/// `sdf_render.wgsl` - keep the two in sync.
fn ud_quad(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f32 {
    let dot = |u: [f32; 2], v: [f32; 2]| u[0] * v[0] + u[1] * v[1];
    let aa = [b[0] - a[0], b[1] - a[1]];
    let bb = [a[0] - 2.0 * b[0] + c[0], a[1] - 2.0 * b[1] + c[1]];
    let cc = [aa[0] * 2.0, aa[1] * 2.0];
    let d = [a[0] - p[0], a[1] - p[1]];
    let kk = 1.0 / dot(bb, bb);
    let kx = kk * dot(aa, bb);
    let ky = kk * (2.0 * dot(aa, aa) + dot(d, bb)) / 3.0;
    let kz = kk * dot(d, aa);
    let pp = ky - kx * kx;
    let p3 = pp * pp * pp;
    let q = kx * (2.0 * kx * kx - 3.0 * ky) + kz;
    let h = q * q + 4.0 * p3;
    // Squared distance from p to the curve point at t.
    let at = |t: f32| {
        let e = [
            d[0] + (cc[0] + bb[0] * t) * t,
            d[1] + (cc[1] + bb[1] * t) * t,
        ];
        dot(e, e)
    };
    let res = if h >= 0.0 {
        let h = h.sqrt();
        let x0 = (h - q) * 0.5;
        let x1 = (-h - q) * 0.5;
        let u0 = x0.signum() * x0.abs().powf(1.0 / 3.0);
        let u1 = x1.signum() * x1.abs().powf(1.0 / 3.0);
        at((u0 + u1 - kx).clamp(0.0, 1.0))
    } else {
        let z = (-pp).sqrt();
        let v = (q / (pp * z * 2.0)).clamp(-1.0, 1.0).acos() / 3.0;
        let m = v.cos();
        let n = v.sin() * 1.732_050_8;
        let t0 = ((m + m) * z - kx).clamp(0.0, 1.0);
        let t1 = ((-n - m) * z - kx).clamp(0.0, 1.0);
        at(t0).min(at(t1))
    };
    res.sqrt()
}

/// The x at which the GPU path segment `p0 -> c -> p2` (a line when
/// `is_quad` is false) meets the horizontal line `y`, which the caller has
/// checked lies in `[min(p0.y, p2.y), max(p0.y, p2.y))`. Segments are
/// y-monotone, so there is exactly one such point. Mirrors `path_crossing`
/// in `sdf_render.wgsl` - keep the two in sync.
fn path_crossing_x(y: f32, p0: [f32; 2], c: [f32; 2], p2: [f32; 2], is_quad: bool) -> f32 {
    if !is_quad {
        let t = (y - p0[1]) / (p2[1] - p0[1]);
        return p0[0] + t * (p2[0] - p0[0]);
    }
    let a = p0[1] - 2.0 * c[1] + p2[1];
    let b = 2.0 * (c[1] - p0[1]);
    let cy = p0[1] - y;
    let t = if a.abs() < 1e-6 {
        -cy / b
    } else {
        let disc = (b * b - 4.0 * a * cy).max(0.0);
        let sb = if b < 0.0 { -1.0 } else { 1.0 };
        let s = -0.5 * (b + sb * disc.sqrt());
        let t1 = s / a;
        if (-1e-4..=1.0 + 1e-4).contains(&t1) {
            t1
        } else if s != 0.0 {
            cy / s
        } else {
            0.0
        }
    }
    .clamp(0.0, 1.0);
    let u = 1.0 - t;
    u * u * p0[0] + 2.0 * u * t * c[0] + t * t * p2[0]
}

/// Signed distance to a filled path (even-odd), negative inside. `segments`
/// holds the path's GPU segments as param-bank rows, two per segment:
/// `[p0.x, p0.y, ctrl.x, ctrl.y]`, `[p2.x, p2.y, kind, 0]` (kind 0 line,
/// 1 y-monotone quadratic; see [`DRAW_TYPE_PATH_FILL`]).
///
/// The sign is the parity of crossings of a ray toward +x (half-open in y,
/// so a shared vertex counts once and a horizontal segment never). The
/// magnitude is the minimum distance to any segment, measured only for
/// segments whose hull bound expanded by `band` contains the point, and
/// clamped to `band`; pass `f32::INFINITY` for the unclamped distance.
/// Mirrors `sd_path_fill` in `sdf_render.wgsl` (case 12u) - keep the two in
/// sync.
pub fn sd_path_fill(px: f32, py: f32, segments: &[[f32; 4]], band: f32) -> f32 {
    let mut inside = false;
    let mut dmin = band;
    for pair in segments.chunks_exact(2) {
        let p0 = [pair[0][0], pair[0][1]];
        let c = [pair[0][2], pair[0][3]];
        let p2 = [pair[1][0], pair[1][1]];
        let is_quad = pair[1][2] >= 0.5;
        let lo = [p0[0].min(c[0]).min(p2[0]), p0[1].min(c[1]).min(p2[1])];
        let hi = [p0[0].max(c[0]).max(p2[0]), p0[1].max(c[1]).max(p2[1])];
        if py >= p0[1].min(p2[1])
            && py < p0[1].max(p2[1])
            && hi[0] > px
            && path_crossing_x(py, p0, c, p2, is_quad) > px
        {
            inside = !inside;
        }
        if px >= lo[0] - band && px <= hi[0] + band && py >= lo[1] - band && py <= hi[1] + band {
            let d = if is_quad {
                ud_quad([px, py], p0, c, p2)
            } else {
                sd_segment_raw(px, py, p0[0], p0[1], p2[0], p2[1])
            };
            dmin = dmin.min(d);
        }
    }
    if inside { -dmin } else { dmin }
}

/// Evaluate the SDF for a single draw command at pixel position (px, py).
/// Returns (distance, color) — negative distance means inside.
/// Commands that need the aux param bank (Bezier control points, a line's far
/// endpoint, per-corner slab radii, a path's segments) fall back to degenerate values; use
/// [`sdf_eval_with_params`] for those.
pub fn sdf_eval(cmd: &SdfDrawCmd, px: f32, py: f32) -> (f32, [f32; 4]) {
    sdf_eval_with_params(cmd, px, py, &[])
}

/// Undo a command's `SdfRotate` (see `SdfDrawCmd::xform` doc) so the
/// remainder of evaluation runs in the shape's pre-rotation frame, exactly
/// mirroring `sdf_render.wgsl`'s xform block — keep the two in sync.
/// `xform[0] == 0` (no rotation, overwhelmingly the common case) is a no-op.
fn undo_xform(cmd: &SdfDrawCmd, px: f32, py: f32, param_bank: &[[f32; 4]]) -> (f32, f32) {
    let idx = cmd.xform[0] as u32;
    if idx == 0 {
        return (px, py);
    }
    let base = ((idx - 1) * 2) as usize;
    let (Some(row0), Some(row1)) = (param_bank.get(base), param_bank.get(base + 1)) else {
        return (px, py);
    };
    let (rel_x, rel_y) = (px - row1[0], py - row1[1]);
    // Inverse of a rotation matrix is its transpose — exact for the
    // quarter-turn case, whose entries are only ever 0/1/-1.
    (
        row0[0] * rel_x + row0[2] * rel_y,
        row0[1] * rel_x + row0[3] * rel_y,
    )
}

/// Evaluate the SDF for a single draw command, with access to the aux
/// param bank (`param_bank[bitcast(params[3])]` = Bezier C1.xy/C2.xy, a
/// line's far endpoint B.xy, or per-corner slab radii; also where `SdfRotate`
/// transforms live - see [`SdfDrawCmd::xform`]).
pub fn sdf_eval_with_params(
    cmd: &SdfDrawCmd,
    px: f32,
    py: f32,
    param_bank: &[[f32; 4]],
) -> (f32, [f32; 4]) {
    let (px, py) = undo_xform(cmd, px, py, param_bank);
    let cx = cmd.pos[0] + cmd.size[0] * 0.5;
    let cy = cmd.pos[1] + cmd.size[1] * 0.5;
    let local_x = px - cx;
    let local_y = py - cy;
    let hw = cmd.size[0] * 0.5;
    let hh = cmd.size[1] * 0.5;

    let d = match cmd.draw_type() as u32 {
        0 => sd_box(local_x, local_y, hw, hh), // Box
        1 => sd_rounded_box(local_x, local_y, hw, hh, cmd.radius()), // Slab
        2 => sd_circle(local_x, local_y, hw.min(hh)), // Circle
        3 => {
            // Line: pos = A, params[1] = thickness, param bank holds B.xy.
            // Degenerate fallback (index past the bank): B = A, a disc of the
            // stroke radius at A - mirrors `case 3u` in sdf_render.wgsl.
            //
            // This arm has always read the endpoints out of the command rather
            // than deriving a bar from the rect the way the shader did, so it
            // was the CPU mirror that was right about the SHAPE and wrong about
            // where the second point lives (it read `size`) and about the
            // thickness (hardcoded 1.0). Both now come from the wire format.
            let a = cmd.pos;
            let idx = cmd.params[3].to_bits() as usize;
            let b = match param_bank.get(idx) {
                Some(entry) => [entry[0], entry[1]],
                None => a,
            };
            sd_segment(px, py, a[0], a[1], b[0], b[1], cmd.params[1])
        }
        4 => sd_box(local_x, local_y, hw, hh), // Text (placeholder box)
        9 => {
            // Outline: rounded-rect stroke
            let box_d = sd_rounded_box(local_x, local_y, hw, hh, cmd.radius());
            box_d.abs() - cmd.params[2] * 0.5
        }
        10 => {
            // Bézier stroke: pos = P0, size = P3, param bank holds C1/C2.
            let p0 = cmd.pos;
            let p3 = cmd.size;
            let idx = cmd.params[3].to_bits() as usize;
            let (c1, c2) = match param_bank.get(idx) {
                Some(ctrl) => ([ctrl[0], ctrl[1]], [ctrl[2], ctrl[3]]),
                None => (p0, p3),
            };
            sd_cubic_stroke(px, py, p0, c1, c2, p3, cmd.radius().max(1.0))
        }
        11 => {
            // Per-corner slab: param bank holds [tl, tr, br, bl].
            let idx = cmd.params[3].to_bits() as usize;
            let radii = param_bank.get(idx).copied().unwrap_or([cmd.radius(); 4]);
            sd_rounded_box_per_corner(local_x, local_y, hw, hh, radii)
        }
        12 => {
            // Filled path: params[1] = segment count, the 2n segment rows at
            // param_bank[bitcast(params[3])]. Mirrors `case 12u` in
            // sdf_render.wgsl, bound reject and band clamp included - keep
            // the two in sync. Nothing to draw (1e6, the shader's "no hit")
            // for n == 0, a range past the bank, or a point outside the bound.
            let n = cmd.params[1] as usize;
            let base = cmd.params[3].to_bits() as usize;
            let band = 1.0 + cmd.xform[2].max(0.0);
            let margin = if cmd.xform[1] >= 0.5 {
                band + 8.0
            } else {
                band
            };
            match param_bank.get(base..base + 2 * n) {
                Some(rows)
                    if n > 0
                        && px >= cmd.pos[0] - margin
                        && px <= cmd.pos[0] + cmd.size[0] + margin
                        && py >= cmd.pos[1] - margin
                        && py <= cmd.pos[1] + cmd.size[1] + margin =>
                {
                    sd_path_fill(px, py, rows, band)
                }
                _ => 1e6,
            }
        }
        _ => f32::MAX,
    };

    (d, cmd.color)
}

/// Evaluate SDF with time-based animation from AnimBank.
/// `time_ms` = elapsed milliseconds from GlobalUniforms.
/// `anim_bank` = current animation descriptors.
/// `int_bank` = for reading enable flags.
/// Returns (distance, animated_color) with alpha modulated by animation.
pub fn sdf_eval_animated(
    cmd: &SdfDrawCmd,
    px: f32,
    py: f32,
    time_ms: f32,
    anim_bank: &[Anim],
    int_bank: &[i32],
) -> (f32, [f32; 4]) {
    let (d, mut color) = sdf_eval(cmd, px, py);

    // params[2] = anim_bank index. 0 = no animation, 1+ = AnimBank[idx-1]
    let anim_idx = cmd.params[2] as u32;
    if anim_idx > 0 {
        let idx = (anim_idx - 1) as usize;
        if idx < anim_bank.len() {
            let anim = &anim_bank[idx];

            // Read enable from packed int_bank ref
            let enabled = if anim.enable_ref != 0 {
                let slot = (anim.enable_ref & 0xFFFF) as usize;
                if slot < int_bank.len() {
                    int_bank[slot] as f32
                } else {
                    0.0
                }
            } else {
                1.0 // no enable ref = always enabled
            };

            if anim.freq > 0.0 {
                let time_s = time_ms / 1000.0;
                let phase = (time_s * anim.freq * std::f32::consts::TAU).sin();
                let threshold = 1.0 - anim.duty * 2.0;
                let pulse = smoothstep(0.0, 0.1, phase - threshold);
                color[3] *= enabled * pulse;
            } else {
                // freq=0: static, just apply enable
                color[3] *= enabled;
            }
        }
    }

    (d, color)
}

// ── Conservative bounds (frame cost plan, section 4) ──

/// Every pixel a command can change lies inside its conservative bound, in
/// the same screen space its clip is tested in (before the rotation undo).
/// [`conservative_bounds`] returns `[min.x, min.y, max.x, max.y]`.
///
/// The margins, beyond the shape itself:
/// - the antialiasing ramp and blur: a fill is zero once its distance
///   reaches `0.5 + blur` (`smoothstep(-0.5 - blur, 0.5 + blur, d)`), so
///   every kind grows by `1 + 3 * blur`;
/// - a raised box, slab, per-corner slab or circle has **no bound**: the
///   shader blends its drop shadow at every pixel in its clip, at zero
///   alpha far from the shape, and `blend_over` with a zero-alpha source
///   still recomputes `rgb * a / a`, which moves a pixel by one ulp and
///   can flip it across a rounding step (1/255 on a few pixels of
///   libmsdf's golden scenes). Skipping those blends would move pixels, so
///   these commands keep their clip. A raised cubic stroke or path fill
///   blends its shadow only inside its own reject below, which carries the
///   shadow's 8;
/// - an outline reaches half its thickness outside its box, a line half
///   its thickness around its two points;
/// - a cubic stroke and a path fill are evaluated only inside the shader's
///   own bound reject (control hull plus its margin), so that reject is the
///   bound;
/// - an MSDF text run samples only inside its glyphs' cells, which span
///   `pos.y .. pos.y + size.y` vertically; horizontally the cells' extent
///   is known only where the run was pushed (`DrawList::push_shaped_text`
///   measures it and passes it here as `text_x`, absolute and unrotated),
///   and without it the run has no horizontal bound;
/// - then everything grows by 1 plus 1e-4 of its largest coordinate, for
///   the difference between this arithmetic and the shader's.
///
/// Under a rotation (`xform.x` nonzero, the transform in the param bank)
/// the bound is the box of the unrotated bound's four corners mapped by the
/// forward transform. `None` means the command has no bound (bitmap text,
/// a type this does not know, a degenerate value): it keeps its clip.
pub(crate) fn conservative_bounds(
    cmd: &SdfDrawCmd,
    param_bank: &[[f32; 4]],
    text_x: Option<[f32; 2]>,
) -> Option<[f32; 4]> {
    const UNB: f32 = CLIP_UNBOUNDED_EXTENT;
    let ty = cmd.params[0] as u32;
    let blur = cmd.xform[2].max(0.0);
    let raised = cmd.xform[1] >= 0.5;
    let idx = cmd.params[3].to_bits() as usize;
    let (x0, x1) = (
        cmd.pos[0].min(cmd.pos[0] + cmd.size[0]),
        cmd.pos[0].max(cmd.pos[0] + cmd.size[0]),
    );
    let (y0, y1) = (
        cmd.pos[1].min(cmd.pos[1] + cmd.size[1]),
        cmd.pos[1].max(cmd.pos[1] + cmd.size[1]),
    );
    let shadow = if raised { 8.0 } else { 0.0 };
    if raised && matches!(ty, 0 | 1 | 2 | 11) {
        return None;
    }
    let (mut b, grow) = match ty {
        // Box, slab, per-corner slab, texture: the box.
        0 | 1 | 11 | 5 => ([x0, y0, x1, y1], 0.0),
        // Circle: its radius about the box's centre.
        2 => {
            let (cx, cy) = (
                cmd.pos[0] + cmd.size[0] * 0.5,
                cmd.pos[1] + cmd.size[1] * 0.5,
            );
            let r = cmd.params[1].abs();
            ([cx - r, cy - r, cx + r, cy + r], 0.0)
        }
        // Line: its two points, half its thickness around them.
        3 => {
            let a = cmd.pos;
            let e = param_bank.get(idx).map(|r| [r[0], r[1]]).unwrap_or(a);
            (
                [
                    a[0].min(e[0]),
                    a[1].min(e[1]),
                    a[0].max(e[0]),
                    a[1].max(e[1]),
                ],
                cmd.params[1].abs() * 0.5,
            )
        }
        // Outline: half its thickness (params.z) outside its box.
        9 => ([x0, y0, x1, y1], cmd.params[2].abs() * 0.5),
        // Cubic stroke: the shader's own control-hull reject.
        10 => {
            let (p0, p3) = (cmd.pos, cmd.size);
            let (c1, c2) = match param_bank.get(idx) {
                Some(c) => ([c[0], c[1]], [c[2], c[3]]),
                None => (p0, p3),
            };
            let t = cmd.params[1].max(1.0);
            (
                [
                    p0[0].min(p3[0]).min(c1[0]).min(c2[0]),
                    p0[1].min(p3[1]).min(c1[1]).min(c2[1]),
                    p0[0].max(p3[0]).max(c1[0]).max(c2[0]),
                    p0[1].max(p3[1]).max(c1[1]).max(c2[1]),
                ],
                t + shadow,
            )
        }
        // Path fill: the shader's own reject, its hull grown by the band.
        12 => ([x0, y0, x1, y1], 1.0 + blur + shadow),
        // MSDF text: the cells' rows, and their columns where known.
        8 => {
            let (tx0, tx1) = match text_x {
                Some([a, b]) => (a - 4.0, b + 4.0),
                None => (-UNB, UNB),
            };
            (
                [tx0, cmd.pos[1] - 4.0, tx1, cmd.pos[1] + cmd.size[1] + 4.0],
                0.0,
            )
        }
        _ => return None,
    };
    let g = grow + 1.0 + 3.0 * blur;
    b = [b[0] - g, b[1] - g, b[2] + g, b[3] + g];

    let xform = cmd.xform[0] as u32;
    if xform != 0 {
        let base = ((xform - 1) * 2) as usize;
        if let (Some(m), Some(t)) = (param_bank.get(base), param_bank.get(base + 1)) {
            if b[0] <= -UNB || b[2] >= UNB {
                // A run with no horizontal bound has none once rotated.
                return None;
            }
            let mut r = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for (x, y) in [(b[0], b[1]), (b[2], b[1]), (b[0], b[3]), (b[2], b[3])] {
                let (sx, sy) = (m[0] * x + m[1] * y + t[0], m[2] * x + m[3] * y + t[1]);
                r = [r[0].min(sx), r[1].min(sy), r[2].max(sx), r[3].max(sy)];
            }
            b = r;
        }
    }
    let largest = b
        .iter()
        .filter(|v| v.abs() < UNB)
        .fold(0.0f32, |m, v| m.max(v.abs()));
    let slop = 1.0 + 1e-4 * largest;
    let out = [
        if b[0] <= -UNB { -UNB } else { b[0] - slop },
        b[1] - slop,
        if b[2] >= UNB { UNB } else { b[2] + slop },
        b[3] + slop,
    ];
    out.iter().all(|v| v.is_finite()).then_some(out)
}

/// Smoothstep interpolation (matches WGSL smoothstep).
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Check if any animation in the bank is active (freq > 0 or enable != 0).
/// Used to determine refresh rate — if no animations, can drop to low FPS.
pub fn any_animation_active(anim_bank: &[Anim], int_bank: &[i32]) -> bool {
    anim_bank.iter().any(|a| {
        if a.freq > 0.0 {
            if a.enable_ref != 0 {
                let slot = (a.enable_ref & 0xFFFF) as usize;
                slot < int_bank.len() && int_bank[slot] != 0
            } else {
                true
            }
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_param_bank_is_still_64_kib() {
        assert_eq!(PARAM_BANK_CAPACITY * 16, 64 * 1024);
    }

    #[test]
    fn sd_box_inside() {
        assert!(sd_box(0.0, 0.0, 10.0, 10.0) < 0.0);
    }

    #[test]
    fn sd_box_outside() {
        assert!(sd_box(15.0, 0.0, 10.0, 10.0) > 0.0);
    }

    #[test]
    fn sd_rounded_box_corner() {
        // Point at corner, just outside the rounding
        let d = sd_rounded_box(9.0, 9.0, 10.0, 10.0, 2.0);
        assert!(d < 0.0); // inside the rounded box
    }

    #[test]
    fn sd_rounded_box_per_corner_squares_and_rounds() {
        // Square on the leading (left) corners, rounded on the trailing (right)
        // corners — the M3 modal drawer shape. radii = [tl, tr, br, bl].
        let radii = [0.0, 8.0, 8.0, 0.0];
        // Top-left corner (square) contains its near-corner point…
        assert!(sd_rounded_box_per_corner(-9.0, -9.0, 10.0, 10.0, radii) < 0.0);
        assert!(sd_rounded_box_per_corner(-9.0, 9.0, 10.0, 10.0, radii) < 0.0);
        // …while the top-right/bottom-right corners are cut away by the radius.
        assert!(sd_rounded_box_per_corner(9.0, -9.0, 10.0, 10.0, radii) > 0.0);
        assert!(sd_rounded_box_per_corner(9.0, 9.0, 10.0, 10.0, radii) > 0.0);
    }

    #[test]
    fn sdf_eval_per_corner_slab_reads_param_bank() {
        // 20×20 box centered at (10,10); square left, rounded right.
        let cmd = SdfDrawCmd {
            pos: [0.0, 0.0],
            size: [20.0, 20.0],
            color: [1.0; 4],
            params: [DRAW_TYPE_SLAB_PC, 0.0, 0.0, f32::from_bits(0)],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let bank = [[0.0f32, 8.0, 8.0, 0.0]]; // [tl, tr, br, bl]
        // Near the top-left corner (square) → inside.
        assert!(sdf_eval_with_params(&cmd, 1.0, 1.0, &bank).0 < 0.0);
        // Near the top-right corner (rounded) → outside.
        assert!(sdf_eval_with_params(&cmd, 19.0, 1.0, &bank).0 > 0.0);
    }

    #[test]
    fn sd_circle_center() {
        assert!(sd_circle(0.0, 0.0, 5.0) < 0.0);
    }

    #[test]
    fn sd_circle_outside() {
        assert!(sd_circle(10.0, 0.0, 5.0) > 0.0);
    }

    #[test]
    fn sdf_eval_box() {
        let cmd = SdfDrawCmd {
            pos: [10.0, 10.0],
            size: [20.0, 20.0],
            color: [1.0, 0.0, 0.0, 1.0],
            params: [DRAW_TYPE_BOX, 0.0, 0.0, 0.0],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let (d, _) = sdf_eval(&cmd, 20.0, 20.0); // center
        assert!(d < 0.0);
        let (d, _) = sdf_eval(&cmd, 0.0, 0.0); // outside
        assert!(d > 0.0);
    }

    #[test]
    fn cubic_endpoints() {
        let p0 = [10.0, 10.0];
        let p3 = [90.0, 50.0];
        let c1 = [30.0, -20.0];
        let c2 = [70.0, 80.0];
        let a = cubic_point(p0, c1, c2, p3, 0.0);
        let b = cubic_point(p0, c1, c2, p3, 1.0);
        assert!((a[0] - p0[0]).abs() < 1e-5 && (a[1] - p0[1]).abs() < 1e-5);
        assert!((b[0] - p3[0]).abs() < 1e-5 && (b[1] - p3[1]).abs() < 1e-5);
    }

    #[test]
    fn bezier_stroke_on_and_off_curve() {
        // A straight "curve" (collinear controls) behaves like a segment.
        let p0 = [0.0, 0.0];
        let c1 = [25.0, 0.0];
        let c2 = [75.0, 0.0];
        let p3 = [100.0, 0.0];
        let on = sd_cubic_stroke(50.0, 0.0, p0, c1, c2, p3, 4.0);
        let off = sd_cubic_stroke(50.0, 20.0, p0, c1, c2, p3, 4.0);
        assert!(on < 0.0, "point on curve should be inside stroke: {on}");
        assert!(off > 0.0, "point 20px off curve should be outside: {off}");
    }

    #[test]
    fn sdf_eval_bezier_uses_param_bank() {
        // Arc bowing upward: midpoint of the curve is far from the chord.
        let cmd = SdfDrawCmd {
            pos: [0.0, 100.0],
            size: [100.0, 100.0], // P3
            color: [1.0; 4],
            params: [DRAW_TYPE_BEZIER, 6.0, 0.0, f32::from_bits(0)],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let params = [[30.0f32, 0.0, 70.0, 0.0]]; // C1, C2 pull the curve to y≈25..75
        let mid = cubic_point([0.0, 100.0], [30.0, 0.0], [70.0, 0.0], [100.0, 100.0], 0.5);
        let (d_on, _) = sdf_eval_with_params(&cmd, mid[0], mid[1], &params);
        assert!(d_on < 0.0, "curve midpoint should be inside stroke: {d_on}");
        // Chord midpoint is far from the bowed curve.
        let (d_chord, _) = sdf_eval_with_params(&cmd, 50.0, 100.0, &params);
        assert!(
            d_chord > 10.0,
            "chord midpoint should be outside: {d_chord}"
        );
    }

    #[test]
    fn sdf_eval_line_reads_its_far_endpoint_from_the_param_bank() {
        // A diagonal from (10,10) to (90,90), 4px wide.
        let cmd = SdfDrawCmd {
            pos: [10.0, 10.0],
            size: [0.0, 0.0], // unused by a Line
            color: [1.0; 4],
            params: [DRAW_TYPE_LINE, 4.0, 0.0, f32::from_bits(0)],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let bank = [[90.0f32, 90.0, 0.0, 0.0]]; // B.xy, zw reserved
        // On the diagonal.
        assert!(sdf_eval_with_params(&cmd, 50.0, 50.0, &bank).0 < 0.0);
        // The corner of the bounding box the diagonal misses - which is where
        // a horizontal-bar reading of pos/size would have put ink.
        assert!(sdf_eval_with_params(&cmd, 90.0, 10.0, &bank).0 > 10.0);
        // params[1] is the FULL width: 4px wide reaches 2px either side.
        let edge = sdf_eval_with_params(&cmd, 50.0 + 2.0f32.sqrt(), 50.0 - 2.0f32.sqrt(), &bank).0;
        assert!(
            edge.abs() < 1e-4,
            "2px off the centreline is the stroke edge: {edge}"
        );
    }

    #[test]
    fn sdf_eval_line_without_the_bank_degenerates_to_a_disc_at_its_start() {
        // Mirrors `case 3u`'s out-of-range fallback (B = A): a bounded blob at
        // A rather than ink stretching to wherever a stale slot decoded to.
        let cmd = SdfDrawCmd {
            pos: [10.0, 10.0],
            size: [0.0, 0.0],
            color: [1.0; 4],
            params: [DRAW_TYPE_LINE, 4.0, 0.0, f32::from_bits(7)], // no such slot
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        assert!(sdf_eval(&cmd, 10.0, 10.0).0 < 0.0, "the disc covers A");
        assert!(sdf_eval(&cmd, 50.0, 50.0).0 > 0.0, "and nothing else");
    }

    // ── SdfRotate (xform) — mirrors the `sdf_render.wgsl` xform block ──────

    #[test]
    fn sdf_eval_undoes_a_quarter_turn_so_a_rotated_box_still_hits_at_its_drawn_spot() {
        // A 40x10 box at (0,0), rotated 90 degrees about its own center
        // (20,5) — on screen this reads as a 10x40 box. Evaluating at a
        // point that lies on the ROTATED shape (but well outside the
        // unrotated pos/size box) must land inside once xform is undone.
        let cmd = SdfDrawCmd {
            pos: [0.0, 0.0],
            size: [40.0, 10.0],
            color: [1.0; 4],
            params: [DRAW_TYPE_BOX, 0.0, 0.0, 0.0],
            xform: [1.0, 0.0, 0.0, 0.0], // transform bank id 1 -> param_bank[0..2]
            clip: SdfDrawCmd::NO_CLIP,
        };
        // Quarter(1) about pivot (20,5): a=0,b=-1,c=1,d=0, tx=25,ty=-15
        // (see drawlist::tests for the derivation of this exact matrix).
        let bank = [[0.0f32, -1.0, 1.0, 0.0], [25.0, -15.0, 0.0, 0.0]];
        // (20, -10) is inside the drawn (rotated) 10x40 box (it spans
        // x:[15,25], y:[-15,25]) but well outside the original 40x10
        // pos/size box (y:[0,10]) entirely.
        let (d_on, _) = sdf_eval_with_params(&cmd, 20.0, -10.0, &bank);
        assert!(
            d_on < 0.0,
            "point on the rotated box should be inside: {d_on}"
        );
        // (35, 5) is inside the UN-rotated footprint (x:[0,40], y:[0,10])
        // but outside the rotated one (x:[15,25]) — must now read outside.
        let (d_off, _) = sdf_eval_with_params(&cmd, 35.0, 5.0, &bank);
        assert!(
            d_off > 0.0,
            "point outside the rotated box should be outside: {d_off}"
        );
    }

    #[test]
    fn xform_zero_is_a_no_op_even_with_a_nonempty_bank() {
        // The overwhelmingly common case (no rotation): xform[0] == 0 must
        // never consult param_bank at all, so a caller can share the same
        // bank across rotated and unrotated commands safely.
        let cmd = SdfDrawCmd {
            pos: [10.0, 10.0],
            size: [20.0, 20.0],
            color: [1.0; 4],
            params: [DRAW_TYPE_BOX, 0.0, 0.0, 0.0],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let bank = [[9.0f32, 9.0, 9.0, 9.0], [9.0, 9.0, 9.0, 9.0]];
        let (d, _) = sdf_eval_with_params(&cmd, 20.0, 20.0, &bank);
        assert!(d < 0.0);
    }

    // ── Filled path (DRAW_TYPE_PATH_FILL), plan step 4 ──────────────────

    use crate::drawlist::path::{PathBuilder, lower_path};

    fn rows(path: &crate::drawlist::Path) -> Vec<[f32; 4]> {
        let (segs, _, _) = lower_path(path).unwrap();
        segs.iter().flat_map(|s| s.to_rows()).collect()
    }

    fn rect(b: &mut PathBuilder, x0: f32, y0: f32, x1: f32, y1: f32, clockwise: bool) {
        b.move_to([x0, y0]);
        if clockwise {
            b.line_to([x1, y0]).line_to([x1, y1]).line_to([x0, y1]);
        } else {
            b.line_to([x0, y1]).line_to([x1, y1]).line_to([x1, y0]);
        }
        b.close();
    }

    #[test]
    fn path_fill_sign_is_even_odd_whatever_the_hole_direction() {
        for hole_clockwise in [true, false] {
            let mut b = PathBuilder::new();
            rect(&mut b, 0.0, 0.0, 100.0, 100.0, true);
            rect(&mut b, 30.0, 30.0, 70.0, 70.0, hole_clockwise);
            let r = rows(&b.build().unwrap());
            let d = |x, y| sd_path_fill(x, y, &r, f32::INFINITY);
            assert!(d(10.0, 50.0) < 0.0, "in the ring");
            assert!(d(85.0, 15.0) < 0.0, "in the ring");
            assert!(d(50.0, 50.0) > 0.0, "in the hole");
            assert!(d(150.0, 50.0) > 0.0, "outside");
            assert!(d(-5.0, -5.0) > 0.0, "outside");
            assert!((d(50.0, 50.0) - 20.0).abs() < 1e-4);
            assert!((d(10.0, 50.0) + 10.0).abs() < 1e-4);
        }
    }

    #[test]
    fn path_fill_parity_level_with_a_vertex_and_a_horizontal_edge() {
        // A diamond: rays level with its left and right vertices.
        let diamond = PathBuilder::new()
            .move_to([50.0, 0.0])
            .line_to([100.0, 50.0])
            .line_to([50.0, 100.0])
            .line_to([0.0, 50.0])
            .build()
            .unwrap();
        let r = rows(&diamond);
        assert!(sd_path_fill(20.0, 50.0, &r, f32::INFINITY) < 0.0);
        assert!(sd_path_fill(-10.0, 50.0, &r, f32::INFINITY) > 0.0);
        assert!(sd_path_fill(110.0, 50.0, &r, f32::INFINITY) > 0.0);
        // Level with the top vertex.
        assert!(sd_path_fill(-10.0, 0.0, &r, f32::INFINITY) > 0.0);
        // An L: a ray level with the inner horizontal edge (y = 50).
        let l = PathBuilder::new()
            .move_to([0.0, 0.0])
            .line_to([100.0, 0.0])
            .line_to([100.0, 50.0])
            .line_to([50.0, 50.0])
            .line_to([50.0, 100.0])
            .line_to([0.0, 100.0])
            .build()
            .unwrap();
        let r = rows(&l);
        assert!(sd_path_fill(25.0, 50.0, &r, f32::INFINITY) < 0.0);
        assert!(sd_path_fill(-10.0, 50.0, &r, f32::INFINITY) > 0.0);
        assert!(sd_path_fill(120.0, 50.0, &r, f32::INFINITY) > 0.0);
        assert!(sd_path_fill(75.0, 75.0, &r, f32::INFINITY) > 0.0);
        assert!(sd_path_fill(75.0, 25.0, &r, f32::INFINITY) < 0.0);
        // Level with the top edge (y = 0) and the bottom edge (y = 100).
        assert!(sd_path_fill(-10.0, 0.0, &r, f32::INFINITY) > 0.0);
        assert!(sd_path_fill(-10.0, 100.0, &r, f32::INFINITY) > 0.0);
    }

    /// The trowel blade of the tower defense game's tool icon, on its 24 px
    /// design grid scaled by `s`.
    fn blade(s: f32) -> crate::drawlist::Path {
        PathBuilder::new()
            .move_to([4.0, 14.0])
            .cubic_to([7.0, 6.0], [13.0, 3.0], [20.0, 2.0])
            .cubic_to([18.0, 9.0], [14.0, 13.0], [8.0, 16.0])
            .close()
            .build()
            .unwrap()
            .mapped(|[x, y]| [x * s, y * s])
    }

    fn quad_pt(r: &[[f32; 4]], t: f32) -> [f32; 2] {
        let (p0, c, p2) = ([r[0][0], r[0][1]], [r[0][2], r[0][3]], [r[1][0], r[1][1]]);
        let u = 1.0 - t;
        [
            u * u * p0[0] + 2.0 * u * t * c[0] + t * t * p2[0],
            u * u * p0[1] + 2.0 * u * t * c[1] + t * t * p2[1],
        ]
    }

    #[test]
    fn path_fill_distance_agrees_with_dense_sampling() {
        let r = rows(&blade(10.0));
        let pairs: Vec<&[[f32; 4]]> = r.chunks_exact(2).collect();
        // Dense polyline of every segment.
        let mut poly: Vec<([f32; 2], [f32; 2])> = Vec::new();
        for pair in &pairs {
            const N: usize = 2000;
            let mut prev = quad_pt(pair, 0.0);
            for i in 1..=N {
                let q = quad_pt(pair, i as f32 / N as f32);
                poly.push((prev, q));
                prev = q;
            }
        }
        let mut seed: u32 = 0x9e37_79b9;
        let mut rnd = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        let mut worst = 0.0f32;
        for _ in 0..500 {
            let pair = pairs[(rnd() * pairs.len() as f32) as usize % pairs.len()];
            let on = quad_pt(pair, rnd());
            let p = [on[0] + (rnd() - 0.5) * 8.0, on[1] + (rnd() - 0.5) * 8.0];
            let brute = poly
                .iter()
                .map(|&(a, b)| sd_segment_raw(p[0], p[1], a[0], a[1], b[0], b[1]))
                .fold(f32::INFINITY, f32::min);
            let d = sd_path_fill(p[0], p[1], &r, f32::INFINITY).abs();
            worst = worst.max((d - brute).abs());
        }
        assert!(worst < 0.01, "worst disagreement {worst} px");
    }

    #[test]
    fn path_fill_magnitude_is_clamped_to_the_band() {
        let r = rows(&blade(10.0));
        // Far outside, and deep inside the blade.
        assert_eq!(sd_path_fill(500.0, 500.0, &r, 1.5), 1.5);
        let inside = sd_path_fill(110.0, 100.0, &r, f32::INFINITY);
        assert!(inside < -5.0, "{inside}");
        assert_eq!(sd_path_fill(110.0, 100.0, &r, 1.5), -1.5);
    }

    fn circle_path(cx: f32, cy: f32, r: f32) -> crate::drawlist::Path {
        let k = 0.552_284_8 * r;
        PathBuilder::new()
            .move_to([cx + r, cy])
            .cubic_to([cx + r, cy + k], [cx + k, cy + r], [cx, cy + r])
            .cubic_to([cx - k, cy + r], [cx - r, cy + k], [cx - r, cy])
            .cubic_to([cx - r, cy - k], [cx - k, cy - r], [cx, cy - r])
            .cubic_to([cx + k, cy - r], [cx + r, cy - k], [cx + r, cy])
            .build()
            .unwrap()
    }

    #[test]
    fn a_four_cubic_circle_agrees_with_sd_circle() {
        let r = rows(&circle_path(100.0, 100.0, 60.0));
        let mut worst = 0.0f32;
        for i in 0..720 {
            let a = i as f32 / 720.0 * std::f32::consts::TAU;
            for dr in [-3.0, -1.0, -0.5, 0.0, 0.5, 1.0, 3.0] {
                let (x, y) = (100.0 + (60.0 + dr) * a.cos(), 100.0 + (60.0 + dr) * a.sin());
                let want = sd_circle(x - 100.0, y - 100.0, 60.0);
                let got = sd_path_fill(x, y, &r, f32::INFINITY);
                worst = worst.max((got - want).abs());
            }
        }
        assert!(worst < 0.05, "worst {worst} px");
    }

    #[test]
    fn sdf_eval_reads_a_path_from_the_param_bank() {
        let path = circle_path(50.0, 50.0, 20.0);
        let (segs, pos, size) = lower_path(&path).unwrap();
        let mut bank = vec![[9.0f32; 4]]; // something before it
        bank.extend(segs.iter().flat_map(|s| s.to_rows()));
        let cmd = SdfDrawCmd {
            pos,
            size,
            color: [1.0; 4],
            params: [
                DRAW_TYPE_PATH_FILL,
                segs.len() as f32,
                0.0,
                f32::from_bits(1),
            ],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        assert_eq!(sdf_eval_with_params(&cmd, 50.0, 50.0, &bank).0, -1.0);
        assert!((sdf_eval_with_params(&cmd, 70.5, 50.0, &bank).0 - 0.5).abs() < 0.02);
        assert_eq!(sdf_eval_with_params(&cmd, 5.0, 5.0, &bank).0, 1e6);
        // No bank: nothing to draw.
        assert_eq!(sdf_eval(&cmd, 50.0, 50.0).0, 1e6);
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::*;
    use crate::drawlist::{
        DrawEffects, DrawList, Elevation, PathBuilder, SdfInstance, SdfKind, SdfRotate,
    };

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 40) as f32) / ((1u64 << 24) as f32)
        }
        fn range(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * self.next()
        }
    }

    fn one(list: &DrawList) -> (SdfDrawCmd, Vec<[f32; 4]>) {
        let frame = list.lower();
        assert_eq!(frame.draws.len(), 1);
        (frame.draws[0], frame.param_bank)
    }

    fn inside(b: [f32; 4], x: f32, y: f32) -> bool {
        x >= b[0] && x < b[2] && y >= b[1] && y < b[3]
    }

    fn bound(cmd: &SdfDrawCmd, params: &[[f32; 4]]) -> [f32; 4] {
        conservative_bounds(cmd, params, None).expect("a bound")
    }

    #[test]
    fn a_box_is_bounded_by_itself_and_the_ramp() {
        let mut l = DrawList::new();
        l.push(SdfInstance {
            kind: SdfKind::Box,
            position: [10.0, 20.0],
            size: [30.0, 40.0],
            color: [1.0; 4],
            anim: 0,
        });
        let (c, p) = one(&l);
        let b = bound(&c, &p);
        assert!(b[0] <= 9.0 && b[1] <= 19.0 && b[2] >= 41.0 && b[3] >= 61.0);
        assert!(b[0] > 7.0 && b[2] < 43.0, "{b:?} is tight");
    }

    /// A raised box blends its (zero-alpha) shadow at every pixel of its
    /// clip, which can move a pixel by an ulp: it keeps its clip.
    #[test]
    fn a_raised_box_has_no_bound() {
        let mut l = DrawList::new();
        l.push_fill(
            SdfInstance {
                kind: SdfKind::RoundedBox { radius: 4.0 },
                position: [100.0, 100.0],
                size: [50.0, 50.0],
                color: [1.0; 4],
                anim: 0,
            },
            Elevation::Raised,
        );
        let (c, p) = one(&l);
        assert_eq!(conservative_bounds(&c, &p, None), None);
        assert_eq!(c.clip, SdfDrawCmd::NO_CLIP);
    }

    #[test]
    fn an_outline_reaches_half_its_thickness_outside() {
        let mut l = DrawList::new();
        l.push(SdfInstance {
            kind: SdfKind::Outline {
                radius: 2.0,
                thickness: 10.0,
            },
            position: [0.0, 0.0],
            size: [20.0, 20.0],
            color: [1.0; 4],
            anim: 0,
        });
        let (c, p) = one(&l);
        let b = bound(&c, &p);
        assert!(b[0] <= -5.5 && b[2] >= 25.5, "{b:?}");
    }

    #[test]
    fn a_line_and_a_cubic_follow_their_points() {
        let mut l = DrawList::new();
        l.push_line([10.0, 10.0], [200.0, 50.0], 6.0, [1.0; 4]);
        let (c, p) = one(&l);
        let b = bound(&c, &p);
        assert!(
            b[0] <= 7.0 && b[2] >= 203.0 && b[3] >= 53.0 && b[3] < 60.0,
            "{b:?}"
        );
        let mut l = DrawList::new();
        l.push_bezier(
            [0.0, 0.0],
            [50.0, -80.0],
            [100.0, 80.0],
            [150.0, 0.0],
            2.0,
            [1.0; 4],
        );
        let (c, p) = one(&l);
        let b = bound(&c, &p);
        assert!(b[1] <= -82.0 && b[3] >= 82.0 && b[2] >= 152.0, "{b:?}");
    }

    #[test]
    fn a_quarter_turn_swaps_the_box() {
        let mut l = DrawList::new();
        l.push_rotate(SdfRotate::Quarter(1), [0.0, 0.0]);
        l.push(SdfInstance {
            kind: SdfKind::Box,
            position: [10.0, 0.0],
            size: [100.0, 10.0],
            color: [1.0; 4],
            anim: 0,
        });
        l.push_rotate_end();
        let (c, p) = one(&l);
        let b = bound(&c, &p);
        // A tall thin box once turned.
        assert!(b[3] - b[1] > 100.0 && b[2] - b[0] < 20.0, "{b:?}");
    }

    #[test]
    fn text_without_its_cells_has_no_horizontal_bound() {
        let c = SdfDrawCmd {
            pos: [10.0, 20.0],
            size: [100.0, 30.0],
            color: [1.0; 4],
            params: [DRAW_TYPE_MSDF_TEXT, 6.0, 0.15, 0.0],
            xform: [0.0; 4],
            clip: SdfDrawCmd::NO_CLIP,
        };
        let b = conservative_bounds(&c, &[], None).unwrap();
        assert!(b[0] <= -1e29 && b[2] >= 1e29);
        assert!(b[1] <= 16.0 && b[3] >= 54.0 && b[3] < 60.0);
        let b = conservative_bounds(&c, &[], Some([5.0, 130.0])).unwrap();
        assert!(b[0] <= 1.0 && b[2] >= 134.0 && b[2] < 140.0);
    }

    /// For random instances of every shape kind, under random blur,
    /// elevation and rotation, every point the CPU mirror covers (fill, and
    /// the drop shadow of a raised box, slab or circle) lies inside the bound.
    #[test]
    fn every_covered_point_lies_inside_the_bound() {
        let mut g = Lcg(0x5eed);
        for case in 0..160 {
            let mut l = DrawList::new();
            let blur = if g.next() < 0.3 {
                g.range(0.0, 4.0)
            } else {
                0.0
            };
            if blur > 0.0 {
                l.begin_effects(DrawEffects {
                    blur_radius: blur,
                    alpha_ombre: 0.0,
                });
            }
            let rotated = g.next() < 0.3;
            if rotated {
                let r = if g.next() < 0.5 {
                    SdfRotate::Quarter(1 + (g.next() * 3.0) as i32)
                } else {
                    SdfRotate::Radians(g.range(-3.0, 3.0))
                };
                l.push_rotate(r, [g.range(50.0, 150.0), g.range(50.0, 150.0)]);
            }
            let raised = if g.next() < 0.4 {
                Elevation::Raised
            } else {
                Elevation::Flat
            };
            let (x, y) = (g.range(40.0, 120.0), g.range(40.0, 120.0));
            let (w, h) = (g.range(1.0, 80.0), g.range(1.0, 80.0));
            let color = [1.0; 4];
            let kind = case % 8;
            let inst = |k| SdfInstance {
                kind: k,
                position: [x, y],
                size: [w, h],
                color,
                anim: 0,
            };
            match kind {
                0 => l.push_fill(inst(SdfKind::Box), raised),
                1 => l.push_fill(
                    inst(SdfKind::RoundedBox {
                        radius: g.range(0.0, 30.0),
                    }),
                    raised,
                ),
                2 => l.push_fill(
                    inst(SdfKind::RoundedBoxPerCorner {
                        radii: [g.range(0.0, 20.0), 0.0, g.range(0.0, 20.0), 5.0],
                    }),
                    raised,
                ),
                3 => l.push_fill(inst(SdfKind::Circle), raised),
                4 => l.push(inst(SdfKind::Outline {
                    radius: g.range(0.0, 10.0),
                    thickness: g.range(0.5, 10.0),
                })),
                5 => l.push_line(
                    [x, y],
                    [x + g.range(-60.0, 60.0), y + g.range(-60.0, 60.0)],
                    g.range(0.5, 10.0),
                    color,
                ),
                6 => {
                    let t = g.range(0.5, 8.0);
                    let pts = [
                        [x + g.range(-60.0, 60.0), y + g.range(-60.0, 60.0)],
                        [x + g.range(-60.0, 60.0), y + g.range(-60.0, 60.0)],
                        [x + g.range(-60.0, 60.0), y + g.range(-60.0, 60.0)],
                    ];
                    if raised == Elevation::Raised {
                        l.push_bezier_shadowed([x, y], pts[0], pts[1], pts[2], t, color);
                    } else {
                        l.push_bezier([x, y], pts[0], pts[1], pts[2], t, color);
                    }
                }
                _ => {
                    let mut b = PathBuilder::new();
                    b.move_to([x, y]);
                    b.line_to([x + w, y + g.range(-20.0, 20.0)]);
                    b.quad_to([x + w + 20.0, y + h], [x + g.range(0.0, w), y + h]);
                    b.close();
                    l.push_path_fill(&b.build().unwrap(), color, raised)
                        .unwrap();
                }
            }
            if rotated {
                l.push_rotate_end();
            }
            if blur > 0.0 {
                l.end_effects();
            }
            let (cmd, params) = one(&l);
            let ty = cmd.params[0] as u32;
            let Some(b) = conservative_bounds(&cmd, &params, None) else {
                assert!(matches!(ty, 0 | 1 | 2 | 11) && cmd.xform[1] >= 0.5);
                continue;
            };
            let mut py = -120.0f32;
            while py < 320.0 {
                let mut px = -120.0f32;
                while px < 320.0 {
                    let (d, _) = sdf_eval_with_params(&cmd, px, py, &params);
                    if d < 0.5 + blur {
                        assert!(
                            inside(b, px, py),
                            "case {case} (type {ty}): ({px}, {py}) is covered (d {d}) \
                             outside {b:?}"
                        );
                    }
                    px += 0.75;
                }
                py += 0.75;
            }
        }
    }
}
