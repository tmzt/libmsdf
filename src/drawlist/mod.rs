//! `DrawList` — the public render contract consumed by highbay_ui.
//!
//! A `DrawList` is a retained list of SDF/MSDF instances with per-instance
//! style. It lowers to an [`SdfFrame`] (packed `SdfDrawCmd`s + char buffer +
//! aux param bank) which the renderer draws in ONE full-screen-triangle
//! pass — the "single instanced draw path". The caller owns the wgpu
//! device/queue throughout (`GpuSdfRenderer` never creates them).
//!
//! Generalized from matter-stream's mtd1 lowering (`mtd1_to_sdf.rs`, same
//! author) away from the mtd1 container toward the Phase-7 node-graph:
//! highbay_ui's layout pass emits a `DrawList` per frame.

pub mod atlas_set;
pub mod dump;
pub mod path;
pub mod render;
pub mod stream;

pub use atlas_set::{AtlasId, AtlasRef, AtlasSet, AtlasSetError, MAX_SET_GLYPHS};
pub use dump::{FrameDump, FrameDumpError};
pub use path::{
    Contour, GpuPathSegment, PATH_CUBIC_TOLERANCE, PATH_LINE_DEMOTE, PATH_MAX_QUADS_PER_CUBIC,
    PATH_MAX_SEGMENTS, Path, PathBuilder, PathError, PathSegment,
};
pub use render::Render;

use crate::core::sdf::{
    ClipRect, DRAW_TYPE_BEZIER, DRAW_TYPE_BOX, DRAW_TYPE_CIRCLE, DRAW_TYPE_LINE,
    DRAW_TYPE_MSDF_TEXT, DRAW_TYPE_OUTLINE, DRAW_TYPE_PATH_FILL, DRAW_TYPE_SLAB, DRAW_TYPE_SLAB_PC,
    PARAM_BANK_CAPACITY, SdfDrawCmd, XFORM_RAISED, conservative_bounds,
};
use crate::font::atlas::FontAtlas;
use crate::font::shaper::ShapedRun;

/// Horizontal ink margin of an atlas cell as a fraction of the line box
/// (matches the 15% margin baked by `FontAtlasBuilder`).
pub const X_MARGIN_FRAC: f32 = 0.15;

/// Line box height as a multiple of font size (matches the 1.3× em-square
/// safety margin baked into atlas cells). Defined in `libmsdf-font`.
pub use crate::font::LINE_BOX_RATIO;

/// The narrowest alpha ramp the MSDF shader will use, in screen pixels.
/// Below one pixel the ramp stops being antialiasing and starts being a
/// threshold — see [`crate::FontAtlas::min_antialiased_font_size`].
pub const MIN_SCREEN_PX_RANGE: f32 = 1.0;

/// The screen-space distance range of an MSDF text run — Chlumsky's
/// `screenPxRange`, and the single source of truth for the number
/// `sdf_render.wgsl` (case `8u`) recomputes per fragment.
///
/// The atlas field spans `atlas_px_range` **texels** of a `cell_px` glyph
/// cell; that cell is drawn scaled to the run's line box (`font_size ×`
/// [`LINE_BOX_RATIO`]), so on screen the same field spans
/// `atlas_px_range × line_box_h / cell_px` **pixels**. Feeding the atlas-space
/// range into the alpha ramp instead over-sharpens it by the minification
/// factor and drops sub-pixel-thin glyph features; clamping at
/// [`MIN_SCREEN_PX_RANGE`] keeps the ramp usable at extreme minification.
pub fn screen_px_range(atlas_px_range: f32, cell_px: f32, font_size: f32) -> f32 {
    if cell_px <= 0.0 {
        return MIN_SCREEN_PX_RANGE;
    }
    (atlas_px_range * font_size * LINE_BOX_RATIO / cell_px).max(MIN_SCREEN_PX_RANGE)
}

/// [`screen_px_range`] for a cell of any height: the atlas field spans
/// `atlas_px_range` texels, and a glyph is drawn at `font_size / px_per_em`
/// screen pixels per texel, whatever its cell box. `px_per_em` is the
/// glyph's [`GlyphEntry::px_per_em`](crate::font::GlyphEntry). For a 1.3 em
/// cell it is [`screen_px_range`]; that one is kept for the 1.3 em cells it
/// was written for.
pub fn screen_px_range_in(atlas_px_range: f32, px_per_em: f32, font_size: f32) -> f32 {
    if px_per_em <= 0.0 {
        return MIN_SCREEN_PX_RANGE;
    }
    (atlas_px_range * font_size / px_per_em).max(MIN_SCREEN_PX_RANGE)
}

/// **How tall a run's box is per unit of font size**: the atlas's cell
/// height in em (per-atlas cell box plan, section 4.4). Exactly
/// [`LINE_BOX_RATIO`] for an atlas whose cells are the line box, so every
/// box drawn from one is the box it was before cell boxes existed.
fn cell_em_of(atlas: &FontAtlas) -> f32 {
    let cell = atlas.cell_box();
    if cell.is_line_box() {
        LINE_BOX_RATIO
    } else {
        cell.cell_em() as f32
    }
}

/// How far the atlas's cell top is above the line box top, in em.
fn cell_above_em_of(atlas: &FontAtlas) -> f32 {
    atlas.cell_box().above_em as f32
}

/// The SDF shape an instance renders. Geometry parameters that aren't the
/// bounding box live here; color/animation are per-instance fields.
///
/// `#[non_exhaustive]` since 0.3.0: a `match` on it outside libmsdf needs a
/// `_` arm, so a later kind is an additive change.
#[derive(Copy, Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SdfKind {
    /// Filled box; `position`/`size` are the rect.
    Box,
    /// Filled rounded box with corner `radius`.
    RoundedBox { radius: f32 },
    /// Filled rounded box with independent per-corner radii, `[top-left,
    /// top-right, bottom-right, bottom-left]` in screen space (+x right, +y
    /// down). The M3 modal navigation drawer uses this: square against the
    /// screen edge, rounded on the exposed trailing side. Lowers through the
    /// aux param bank like [`SdfKind::BezierStroke`].
    RoundedBoxPerCorner { radii: [f32; 4] },
    /// Filled circle inscribed in `size` (radius = min(w,h)/2).
    Circle,
    /// Straight line segment from `position` to `end` (both ABSOLUTE, exactly
    /// as [`SdfKind::BezierStroke`] reads them), stroked at `thickness`.
    ///
    /// **It is a segment between two points, not a bar across the rect.** It
    /// used to be the latter - "horizontal line across the rect: length =
    /// size.x, thickness = size.y" - which meant the only line this layer could
    /// draw was axis-aligned, and a caller wanting a diagonal had to reach for
    /// [`SdfKind::BezierStroke`] and pass collinear control points. That is
    /// exact (collinear controls flatten to collinear sub-segments) but the
    /// shader's `sd_cubic_stroke` flattens to `BEZIER_FLATTEN_STEPS = 24`
    /// sub-segments and calls `sd_segment_raw` in a loop PER FRAGMENT, so a
    /// straight line billed as a curve costs 24 distance evaluations to compute
    /// what one closed-form `sd_segment` gives exactly. The horizontal
    /// restriction was never in the SDF - `sd_segment(p, a, b, thickness)` has
    /// always taken two arbitrary points - only in the `case 3u` body that
    /// derived `a` and `b` from the rect. So the endpoints are given, and the
    /// general function is called with them.
    ///
    /// **The old horizontal bar is the a/b at the rect's mid-height**: a rect
    /// `pos`/`size` is `position = (pos.x, pos.y + size.y * 0.5)`,
    /// `end = (pos.x + size.x, pos.y + size.y * 0.5)`, `thickness = size.y` -
    /// the same pixels, asserted in `drawlist::tests`. [`DrawList::push_line`]
    /// is the door; `SdfInstance::size` is unused, like a Bezier's.
    Line { end: [f32; 2], thickness: f32 },
    /// Rounded-rect stroke (no fill). NOTE: `thickness` occupies the anim
    /// param slot in the wire format — outlines don't animate.
    Outline { radius: f32, thickness: f32 },
    /// Cubic Bézier stroke from `position` to `end` (absolute coords) with
    /// control points `c1`, `c2` — nav-graph containment/flow arcs. Whether
    /// it casts a drop shadow is an [`Elevation`] like every other kind's
    /// ([`DrawList::push_bezier_shadowed`]), not a property of the kind.
    BezierStroke {
        c1: [f32; 2],
        c2: [f32; 2],
        end: [f32; 2],
        thickness: f32,
    },
    /// A shaped MSDF text run referencing `char_count` packed entries at
    /// `char_start` in the list's char buffer. Produced by
    /// [`DrawList::push_shaped_text`].
    MsdfText {
        char_start: u32,
        char_count: u32,
        px_range: f32,
    },
    /// A filled closed path (even-odd), lowered to line and quadratic segments
    /// held in the list's own path-segment bank at `seg_start..seg_start+seg_count`.
    /// `SdfInstance::position`/`size` are the segments' control-hull bound.
    /// Produced by [`DrawList::push_path_fill`]; not meant to be built by hand.
    PathFill { seg_start: u32, seg_count: u32 },
}

impl SdfKind {
    /// Move every point this kind carries in ABSOLUTE space by `(dx, dy)`.
    ///
    /// Most kinds carry none: `position` and `size` describe the whole shape,
    /// so an instance moves by moving `position` and the kind has nothing to
    /// say. The STROKES are the exceptions - [`SdfKind::BezierStroke`]'s `c1`,
    /// `c2` and `end`, and [`SdfKind::Line`]'s `end`, are absolute points
    /// beside `position`, not offsets from it. Bezier being the only exception
    /// is exactly why it was missed once already
    /// ([`DrawList::translate_from`]), so `Line` answers here in the same arm.
    ///
    /// **The match is exhaustive on purpose.** A wildcard arm would make the
    /// next kind that carries geometry outside `position` translate silently
    /// wrong, which is the failure this method exists to close; written this
    /// way it does not compile until someone answers for it.
    fn translate(&mut self, dx: f32, dy: f32) {
        match self {
            SdfKind::BezierStroke {
                c1,
                c2,
                end,
                thickness: _,
            } => {
                for point in [c1, c2, end] {
                    point[0] += dx;
                    point[1] += dy;
                }
            }
            SdfKind::Line { end, thickness: _ } => {
                end[0] += dx;
                end[1] += dy;
            }
            // `position`/`size` (and, for the slabs, radii that are lengths
            // rather than points) are the whole geometry.
            SdfKind::Box
            | SdfKind::RoundedBox { .. }
            | SdfKind::RoundedBoxPerCorner { .. }
            | SdfKind::Circle
            | SdfKind::Outline { .. }
            | SdfKind::MsdfText { .. } => {}
            // A path's points are ABSOLUTE too, but they live in the list's
            // path-segment bank, not in the kind (which holds indices), so
            // [`DrawList::translate_from`] moves them there.
            SdfKind::PathFill { .. } => {}
        }
    }
}

/// **Whether an instance casts the renderer's drop shadow** — the paint
/// layer's whole vocabulary for elevation.
///
/// **A shadow is declared, never inherited.** Every filled shape used to cast
/// one unconditionally, an inherited behaviour rather than a designed one, and
/// [`Elevation::Flat`] existed only to fight it. Three things say it was the
/// wrong default. Paint order between *non-overlapping* neighbours a few
/// pixels apart became visible. A surface spanning two abutting bands could
/// not be split into one node per band, because each band shadowed the one
/// below and drew a dark seam across it. And the shadow is derived from the
/// SHAPE rather than from the instance's alpha, so a fully transparent filled
/// box still dimmed what was behind it — which is how the drawer scrim landed
/// at an effective 0.49 while declaring 0.4. Every one of the fifteen
/// `elevation` declarations in authored TSX was `elevation={0}`: not one
/// author ever asked for the shadow, and all of them opted out of it.
///
/// So [`Elevation::Flat`] is now the default, and a caster says so.
///
/// **What this type is NOT.** It is not an M3 elevation scale. This layer owns
/// one shadow and knows whether to cast it; *which* elevation level a surface
/// is at, and therefore whether it should, is a design-system question that
/// belongs above the renderer — see `libteststand`'s and `libhbui`'s
/// `elevation` node prop, which map a declared M3 level onto this. Growing a
/// per-level shadow spec (offset/reach/alpha as a function of dp) is the
/// honest next step and is deliberately not taken here.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Elevation {
    /// **Flat**: the shape sits directly on whatever is behind it and casts
    /// nothing. M3 elevation level 0 — a `surface` app bar at rest, a status
    /// strip, any band abutting another band of the same surface — and what
    /// [`DrawList::push`] tags an instance with, so a caller that says nothing
    /// casts nothing.
    #[default]
    Flat,
    /// **Raised**: cast the soft offset drop shadow. The one thing a caller
    /// declares to get one, through [`DrawList::push_fill`] or
    /// [`DrawList::push_bezier_shadowed`].
    Raised,
}

/// Visual effects inherited by every instance emitted in a node scope.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct DrawEffects {
    /// Gaussian edge-softening radius in logical pixels.
    pub blur_radius: f32,
    /// Bottom-fade strength for an alpha ombré, from 0 (none) to 1 (full).
    pub alpha_ombre: f32,
}

impl Elevation {
    /// This elevation as the wire format's `xform[1]` (see
    /// [`crate::core::sdf::XFORM_RAISED`]).
    fn to_wire(self) -> f32 {
        match self {
            Elevation::Flat => 0.0,
            Elevation::Raised => XFORM_RAISED,
        }
    }
}

/// One instance in the draw list.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SdfInstance {
    pub kind: SdfKind,
    /// Top-left position in logical pixels (Bézier: start point; text: the
    /// line box origin as computed by `push_shaped_text`).
    pub position: [f32; 2],
    pub size: [f32; 2],
    /// Straight RGBA, 0.0–1.0.
    pub color: [f32; 4],
    /// Anim bank index (0 = none, 1+ = AnimBank[idx-1]).
    pub anim: u32,
}

/// A rotation to apply to every instance pushed while [`DrawList`]'s
/// transform stack is non-empty (see [`DrawList::push_rotate`]).
///
/// Tim, 2026-07-28 (relayed from the coordinator): **do not run trig for
/// right angles.** `cos(PI/2)` in `f32` is not exactly `0.0` — it is about
/// `-4.37e-8` — so building a rotation matrix from `sin`/`cos` at a
/// multiple of 90 degrees lands the geometry a fraction of a pixel off the
/// pixel grid: text resamples soft instead of crisp, edges that should be
/// exactly vertical/horizontal pick up a sub-pixel slope, and the AABB
/// [`rotate_rect`] derives for hit-testing no longer matches the drawn rect
/// exactly. [`SdfRotate::Quarter`] sidesteps this entirely: its matrix
/// entries are chosen by an integer `match`, never by `sin`/`cos`, so they
/// are exactly `0.0`/`1.0`/`-1.0` — a rotated axis-aligned rect is still an
/// EXACT axis-aligned rect. Taking the turn count as its own variant
/// (rather than snapping a radians value with an epsilon check) makes an
/// exact right angle the only thing `Quarter` can express — there is no
/// "nearly 90 degrees" value to accidentally construct.
///
/// [`SdfRotate::Radians`] is the escape hatch for genuinely arbitrary
/// angles; it is never exact and callers needing a right angle should use
/// `Quarter` instead. The Add-form tabs are exactly 90 degrees, so they use
/// `Quarter`. [`DrawList::push_marker`] is the caller `Radians` was written
/// for — an arrowhead sits at a Bézier's tangent, which is an angle no
/// integer turn count can express — and the rule above is not a reason to
/// "fix" it: what is banned is reaching for trig AT a right angle, not
/// `Radians` itself.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum SdfRotate {
    /// An exact multiple of 90 degrees, `(dx, dy) -> (-dy, dx)` per turn
    /// (screen space, +y down — this reads as clockwise on screen).
    /// Normalized mod 4, so `Quarter(-1) == Quarter(3)`.
    Quarter(i32),
    /// An arbitrary angle in radians. General trig matrix — not exact even
    /// when the value happens to be a right angle; use `Quarter` for those.
    Radians(f32),
}

impl SdfRotate {
    /// The forward 2x2 rotation matrix as `[m00, m01, m10, m11]`
    /// (row-major: `x' = m00*x + m01*y`, `y' = m10*x + m11*y`). Exact
    /// (0.0/1.0/-1.0 only, no float error) for [`SdfRotate::Quarter`].
    fn matrix2(self) -> [f32; 4] {
        match self {
            SdfRotate::Quarter(q) => match q.rem_euclid(4) {
                0 => [1.0, 0.0, 0.0, 1.0],
                1 => [0.0, -1.0, 1.0, 0.0],
                2 => [-1.0, 0.0, 0.0, -1.0],
                3 => [0.0, 1.0, -1.0, 0.0],
                _ => unreachable!("rem_euclid(4) is always 0..4"),
            },
            SdfRotate::Radians(theta) => {
                let (s, c) = theta.sin_cos();
                [c, -s, s, c]
            }
        }
    }
}

/// A composed forward affine transform: `x' = a*x + b*y + tx`, `y' = c*x +
/// d*y + ty`. Always a rotation (the 2x2 [a,b,c,d] part is orthogonal) about
/// some absolute pivot baked into `tx`/`ty` — never a general affine (no
/// scale/shear), which is what lets both the shader and [`rotate_rect`]
/// invert it by transposing the 2x2 part instead of a general matrix
/// inverse.
#[derive(Copy, Clone, Debug, PartialEq)]
struct RotationTransform {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    tx: f32,
    ty: f32,
}

impl RotationTransform {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };

    /// The transform for `rotation` about the absolute pivot `pivot`:
    /// `forward(v) = M * (v - pivot) + pivot`, expanded to affine form.
    /// Exact when `rotation` is [`SdfRotate::Quarter`] (`m00..m11` are
    /// exactly 0/1/-1, so every product/sum here is an exact float op).
    fn about(rotation: SdfRotate, pivot: [f32; 2]) -> Self {
        let [m00, m01, m10, m11] = rotation.matrix2();
        let (px, py) = (pivot[0], pivot[1]);
        Self {
            a: m00,
            b: m01,
            c: m10,
            d: m11,
            tx: px - m00 * px - m01 * py,
            ty: py - m10 * px - m11 * py,
        }
    }

    /// Compose so the result applies `inner` FIRST, then `outer` —
    /// `glPushMatrix`/`glRotate` semantics (`M' = M * R`; a vertex
    /// transforms via `M * (R * v)`). Nesting `push_rotate` while one is
    /// already active passes the previous top as `outer` and the
    /// newly-requested rotation as `inner`. Exact when both inputs are
    /// exact (composing two `Quarter` transforms stays exact: products and
    /// sums of `{-1,0,1}` introduce no rounding).
    fn compose(outer: &Self, inner: &Self) -> Self {
        Self {
            a: outer.a * inner.a + outer.b * inner.c,
            b: outer.a * inner.b + outer.b * inner.d,
            c: outer.c * inner.a + outer.d * inner.c,
            d: outer.c * inner.b + outer.d * inner.d,
            tx: outer.a * inner.tx + outer.b * inner.ty + outer.tx,
            ty: outer.c * inner.tx + outer.d * inner.ty + outer.ty,
        }
    }

    /// Apply the forward transform to a point.
    fn apply(&self, v: [f32; 2]) -> [f32; 2] {
        [
            self.a * v[0] + self.b * v[1] + self.tx,
            self.c * v[0] + self.d * v[1] + self.ty,
        ]
    }

    /// The axis-aligned bounding box of `rect`'s four corners under this
    /// transform: [`rotate_rect`]'s computation, which calls it, and the
    /// clip mapping of [`DrawList::append_scoped`]. Exact for translates
    /// and quarter turns, whose image of a box is a box; the looser bound
    /// for a free angle.
    fn map_rect(&self, rect: ClipRect) -> ClipRect {
        let corners = [
            [rect.min[0], rect.min[1]],
            [rect.max[0], rect.min[1]],
            [rect.min[0], rect.max[1]],
            [rect.max[0], rect.max[1]],
        ];
        let mut min = [f32::MAX, f32::MAX];
        let mut max = [f32::MIN, f32::MIN];
        for c in corners {
            let p = self.apply(c);
            min[0] = min[0].min(p[0]);
            min[1] = min[1].min(p[1]);
            max[0] = max[0].max(p[0]);
            max[1] = max[1].max(p[1]);
        }
        ClipRect { min, max }
    }
}

/// Rotate the axis-aligned rect `(pos, size)` by `rotation` about the
/// absolute `pivot`, returning the axis-aligned bounding box of the result
/// as `(pos, size)`. **Hit-testing must call this** rather than
/// re-deriving the matrix independently, so a click is tested against
/// exactly what got drawn ([`DrawList::push_rotate`]'s doc has the full
/// rationale).
///
/// For [`SdfRotate::Quarter`] this AABB is not an approximation: rotating
/// an axis-aligned rect by an exact multiple of 90 degrees yields another
/// axis-aligned rect (only w/h can swap), so the bounding box of its four
/// rotated corners **is** the rotated rect, bit-for-bit. For
/// [`SdfRotate::Radians`] this is the usual looser AABB bound.
pub fn rotate_rect(
    pos: [f32; 2],
    size: [f32; 2],
    rotation: SdfRotate,
    pivot: [f32; 2],
) -> ([f32; 2], [f32; 2]) {
    let t = RotationTransform::about(rotation, pivot);
    let ClipRect { min, max } = t.map_rect(ClipRect {
        min: pos,
        max: [pos[0] + size[0], pos[1] + size[1]],
    });
    (min, [max[0] - min[0], max[1] - min[1]])
}

/// GPU-ready lowered frame: what [`DrawList::lower`] produces and
/// `GpuSdfRenderer` consumes.
#[derive(Clone, Debug, Default)]
pub struct SdfFrame {
    pub draws: Vec<SdfDrawCmd>,
    pub char_buffer: Vec<u32>,
    pub param_bank: Vec<[f32; 4]>,
    /// Instances lowering dropped because no pixel can pass their clip
    /// once their bound is folded in (frame cost plan, section 5): they are
    /// not in `draws`, so they are neither uploaded nor visited.
    pub culled: u32,
}

/// A two-stop linear colour gradient, in the same logical-pixel space as
/// the instance it fills, before any open rotation (it turns with the
/// shape). Pixels before `from` take `colors[0]` and pixels past `to` take
/// `colors[1]`; between them, the colour is mixed along the axis from
/// `from` to `to`. Colours are straight RGBA, 0.0 to 1.0, like
/// [`SdfInstance::color`]. Filled with [`DrawList::push_fill_gradient`]
/// (linear gradient fills plan).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinearGradient {
    pub from: [f32; 2],
    pub to: [f32; 2],
    pub colors: [[f32; 4]; 2],
}

impl LinearGradient {
    /// From the top of `pos`/`size` to its bottom: `top` to `bottom`.
    pub fn vertical(pos: [f32; 2], size: [f32; 2], top: [f32; 4], bottom: [f32; 4]) -> Self {
        Self {
            from: pos,
            to: [pos[0], pos[1] + size[1]],
            colors: [top, bottom],
        }
    }

    fn translate(&mut self, dx: f32, dy: f32) {
        self.from[0] += dx;
        self.from[1] += dy;
        self.to[0] += dx;
        self.to[1] += dy;
    }
}

/// Retained draw list: instances + packed text chars + aux params.
#[derive(Clone, Debug, Default)]
pub struct DrawList {
    pub instances: Vec<SdfInstance>,
    chars: Vec<u32>,
    /// The lowered segments backing `PathFill` instances, each instance owning
    /// `seg_start..seg_start + seg_count` (see [`DrawList::push_path_fill`]).
    path_segments: Vec<GpuPathSegment>,
    /// The `SdfRotate` transform bank, in push order: an entry's 1-based
    /// index is what `instance_transforms` records for the instances pushed
    /// under it. Baked into the lowered [`SdfFrame`]'s `param_bank` (two
    /// consecutive vec4 slots per entry — see [`DrawList::lower`]).
    transforms: Vec<RotationTransform>,
    /// The active (possibly nested) rotation stack, holding 1-based
    /// `transforms` ids: [`DrawList::push_rotate`] composes a new entry onto
    /// `active_transform.last()` (or identity) and pushes its id here;
    /// [`DrawList::push_rotate_end`] pops it. `push_clip`/`push_clip_end`,
    /// `begin_effects`/`end_effects` and this are now the same shape: a CPU
    /// stack resolved at push time, snapshotted onto the instance. Nothing
    /// inherited defers to the consumer any more.
    active_transform: Vec<u32>,
    /// Parallel to `instances` (same length, same index): the 1-based
    /// `transforms` id each instance was tagged with at push time (`0` =
    /// none). Kept OUT of [`SdfInstance`] itself — deliberately — rather
    /// than as a field on it: dozens of call sites across `highbay_ui`
    /// construct `SdfInstance` literals directly (then hand them to
    /// [`DrawList::push`], the one and only place instances enter the
    /// list), and a struct-literal field every one of those has to name
    /// (even as an inert `0`) is exactly the kind of churn a side channel
    /// avoids: `push` is already the sole intercept point, so it can tag
    /// here without the instance's own shape ever needing to change.
    instance_transforms: Vec<u32>,
    /// Parallel to `instances` in exactly the way `instance_transforms` is,
    /// and a side channel for exactly the same reason (see its doc): the
    /// [`Elevation`] each instance was pushed at. [`DrawList::push`] tags
    /// [`Elevation::Flat`]; [`DrawList::push_fill`] is the door for anything
    /// else.
    instance_elevation: Vec<Elevation>,
    /// Stack of node-scoped visual effects. Every pushed instance snapshots
    /// the current top, so descendants inherit without special push methods.
    active_effects: Vec<DrawEffects>,
    /// Effects snapshot parallel to `instances`.
    instance_effects: Vec<DrawEffects>,
    /// Stack of scissor regions, each entry ALREADY intersected with the one
    /// below it (see [`DrawList::push_clip`]) — so the top is always the
    /// answer, with no walk. Resolving here rather than in the shader is what
    /// lets clips nest at all: the GPU used to hold one "current region"
    /// register, which made an inner clip's *end* clear the enclosing bound
    /// instead of returning to it.
    active_clips: Vec<ClipRect>,
    /// Clip snapshot parallel to `instances`, exactly as `instance_effects` is
    /// (and a side channel for the same reason — see `instance_transforms`).
    /// [`ClipRect::UNBOUNDED`] when nothing was clipping.
    instance_clips: Vec<ClipRect>,
    /// The atlas each instance's glyphs come from, parallel to `instances`
    /// like the other side channels: [`AtlasId::default()`] unless it was
    /// pushed from a set's handle ([`DrawList::push_shaped_text_with`]).
    /// Read by [`DrawList::lower_with`] for `MsdfText` instances only.
    instance_atlas: Vec<AtlasId>,
    /// The id [`DrawList::push`] records: set by the handle calls for the
    /// length of one push, and the default otherwise. Not a scope - nothing
    /// a caller opens or closes.
    pending_atlas: AtlasId,
    /// Parallel to `instances` like the other side channels: for an
    /// `MsdfText` run pushed by [`DrawList::push_shaped_text`], where its
    /// glyph cells reach horizontally, relative to the instance's position
    /// (frame cost plan, section 4). [`DrawList::lower`] folds it into the
    /// run's clip; `None` for everything else, and a run without it has no
    /// horizontal bound.
    instance_text: Vec<Option<TextCells>>,
    /// What [`DrawList::push`] records in `instance_text`: set by
    /// `push_shaped_text` for its one push.
    pending_text: Option<TextCells>,
    /// The gradients [`DrawList::push_fill_gradient`] pushed, one per
    /// instance that has one.
    gradients: Vec<LinearGradient>,
    /// Parallel to `instances` like `instance_text`: `0` for a plain fill,
    /// or the 1-based index into `gradients` of the instance's gradient.
    /// Read by lowering only while it lines up with `instances` (a caller
    /// can push into `instances` directly).
    instance_gradients: Vec<u32>,
    /// What [`DrawList::push`] records in `instance_gradients`: set by
    /// `push_fill_gradient` for its one push.
    pending_gradient: u32,
}

/// Where a text run's glyph cells reach horizontally, measured when it was
/// pushed, as the shader lays them out (`sdf_render.wgsl` case 8u).
/// `x0..x1` is relative to the instance's `position[0]`, so it stays right
/// when the instance is moved (translations move positions, rotations
/// are applied at lowering). `char_count` and `line_h` (the instance's
/// `size[1]`) are checked at lowering, so an entry that no longer matches
/// its instance is not used.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TextCells {
    char_count: u32,
    line_h: f32,
    x0: f32,
    x1: f32,
}

impl DrawList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.instances.clear();
        self.chars.clear();
        self.path_segments.clear();
        self.transforms.clear();
        self.active_transform.clear();
        self.instance_transforms.clear();
        self.instance_elevation.clear();
        self.active_effects.clear();
        self.instance_effects.clear();
        self.active_clips.clear();
        self.instance_clips.clear();
        self.instance_atlas.clear();
        self.pending_atlas = AtlasId::default();
        self.instance_text.clear();
        self.pending_text = None;
        self.gradients.clear();
        self.instance_gradients.clear();
        self.pending_gradient = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }

    /// The packed MSDF char entries backing `MsdfText` instances.
    pub fn chars(&self) -> &[u32] {
        &self.chars
    }

    /// The lowered segments backing `PathFill` instances.
    pub fn path_segments(&self) -> &[GpuPathSegment] {
        &self.path_segments
    }

    /// The 1-based id of the currently active [`DrawList::push_rotate`]
    /// scope (`0` = none) — what every instance pushed right now will be
    /// tagged with.
    fn active_transform(&self) -> u32 {
        self.active_transform.last().copied().unwrap_or(0)
    }

    /// Push a shape instance, tagging it (in the side-channel
    /// `instance_transforms`, not on `instance` itself) with whatever
    /// [`DrawList::push_rotate`] scope is currently active (`0` if none) —
    /// the single point every other push method routes through, so no
    /// caller has to know about the rotate stack.
    pub fn push(&mut self, instance: SdfInstance) {
        self.instance_transforms.push(self.active_transform());
        self.instance_elevation.push(Elevation::Flat);
        self.instance_effects
            .push(self.active_effects.last().copied().unwrap_or_default());
        self.instance_clips.push(self.active_clip());
        self.instance_atlas.push(self.pending_atlas);
        self.instance_text.push(self.pending_text.take());
        self.instance_gradients
            .push(std::mem::take(&mut self.pending_gradient));
        self.instances.push(instance);
    }

    /// The atlas instance `index` was pushed from: the handle's id for text
    /// pushed with [`DrawList::push_shaped_text_with`] or
    /// [`DrawList::push_icon_with`], and [`AtlasId::default()`] for
    /// everything else (or past the end).
    pub fn instance_atlas(&self, index: usize) -> AtlasId {
        self.instance_atlas.get(index).copied().unwrap_or_default()
    }

    /// The scissor in force right now — what an instance pushed at this moment
    /// will be bounded by. [`ClipRect::UNBOUNDED`] when no scope is open.
    pub fn active_clip(&self) -> ClipRect {
        self.active_clips
            .last()
            .copied()
            .unwrap_or(ClipRect::UNBOUNDED)
    }

    /// The scissor instance `index` was pushed under, or `None` if it was
    /// unbounded (or the index is past the end).
    ///
    /// This is the successor to reading `SdfKind::ClipBegin`/`ClipEnd` markers
    /// out of the stream and replaying them: an instance's bound is a property
    /// of the instance, so asking it is a lookup rather than a scan, and it
    /// cannot disagree with what the GPU will do.
    pub fn instance_clip(&self, index: usize) -> Option<ClipRect> {
        self.instance_clips
            .get(index)
            .copied()
            .filter(|clip| !clip.is_unbounded())
    }

    /// Every instance's resolved clip, parallel to [`DrawList::instances`].
    pub fn instance_clips(&self) -> &[ClipRect] {
        &self.instance_clips
    }

    /// Move every instance from `start` onward by `(dx, dy)` — **ink, the
    /// geometry an instance carries outside `position`, and scissor together**.
    ///
    /// For a host that renders a sub-scene in its own local coordinates and
    /// then places the result: draw into the list, then translate the range
    /// that appeared.
    ///
    /// **Why this is a method and not a loop at the call site.** An instance's
    /// bound is now per-instance data ([`DrawList::push_clip`]) rather than a
    /// pair of control commands in the stream. Under the old encoding a caller
    /// could translate a range by walking `instances` and adding to each
    /// `position`, and the clip came along because the markers WERE instances
    /// with positions of their own. Under this one that same loop moves the ink
    /// out from under its own scissor and the range disappears — silently, with
    /// a correct draw list, a successful draw call and no ink. That is not a
    /// hypothetical: it is what blanked the IDE's hi-fi pane, where 154 fully
    /// opaque instances were scissored to a rect 674px to their left.
    ///
    /// **And `position` is not the whole of an instance's geometry.**
    /// [`SdfKind::BezierStroke`] keeps three of its four points — `c1`, `c2`,
    /// `end` — inside the kind, in the SAME absolute space `position` is in.
    /// Moving `position` alone leaves those three where they were, so a 6px
    /// corner arc in a sub-scene placed 674px to the right becomes a 674px
    /// cubic reaching back to the sub-scene's own origin: a long slanted
    /// streak running far outside whatever shape it belonged to. That is the
    /// defect this method carried for as long as it has existed, and it was
    /// invisible because the ONE caller ([`highbay_ui`]'s hi-fi phone pane)
    /// previewed apps that happened to emit no curves — the first dashed
    /// border with a rounded corner inside that pane put four streaks per box
    /// on the screen and was misread as a curve-flattening bug.
    ///
    /// So every point moves by ONE operation that cannot be half-applied, and
    /// [`SdfKind::translate`]'s match is exhaustive so a new kind carrying
    /// absolute geometry has to answer for itself here.
    pub fn translate_from(&mut self, start: usize, dx: f32, dy: f32) {
        if start >= self.instances.len() {
            return;
        }
        for instance in &mut self.instances[start..] {
            instance.position[0] += dx;
            instance.position[1] += dy;
            instance.kind.translate(dx, dy);
            // Each path owns its own segment range, so nothing moves twice.
            if let SdfKind::PathFill {
                seg_start,
                seg_count,
            } = instance.kind
            {
                let range = seg_start as usize..(seg_start + seg_count) as usize;
                for seg in &mut self.path_segments[range] {
                    seg.translate(dx, dy);
                }
            }
        }
        for clip in &mut self.instance_clips[start..] {
            if clip.is_unbounded() {
                continue;
            }
            clip.min[0] += dx;
            clip.min[1] += dy;
            clip.max[0] += dx;
            clip.max[1] += dy;
        }
        // A gradient is in its instance's own space and owned by that one
        // instance, so it moves with it, once.
        if let Some(ids) = self.instance_gradients.get(start..) {
            for &g in ids {
                if g != 0 {
                    self.gradients[(g - 1) as usize].translate(dx, dy);
                }
            }
        }
        self.translate_transforms_from(start, dx, dy);
    }

    /// **Splice a separately-built list onto the end of this one**, keeping
    /// every tag each instance was pushed under.
    ///
    /// For a host that builds one PANE at a time - into its own list, so the
    /// result can be kept and re-used on a frame where that pane did not move -
    /// and then composes the panes in z-order. Appending is what makes the
    /// re-use possible at all: [`DrawList::push`] re-tags with whatever stacks
    /// are open RIGHT NOW, so replaying kept instances through it would put
    /// them under the wrong clip, the wrong effects and the wrong rotation.
    /// This copies the tags the source recorded instead.
    ///
    /// **Two of those tags are INDICES into banks and are rebased here.** A
    /// text instance names its glyphs as `char_start` into the source's char
    /// buffer, and a rotated instance names its matrix as a 1-based id into the
    /// source's transform bank; both banks are concatenated onto this list's,
    /// so both references move by the length this list already had. Everything
    /// else an instance carries - its position, its resolved scissor, its
    /// effects, its elevation - is ABSOLUTE and copies unchanged. That split is
    /// the whole of why this is a method: a caller cannot see the two banks,
    /// and a caller that copied `instances` alone would draw the first pane's
    /// glyphs under the second pane's text.
    ///
    /// **The destination must have no scope open.** An appended instance
    /// carries its own clip/effect/rotation and does NOT inherit the
    /// destination's, so appending inside an open [`DrawList::push_clip`] would
    /// silently escape it. Composing panes at top level is the intended use and
    /// has none open; the assertion says so rather than leaving it to a reader.
    ///
    /// # Why `append_from` and not `append`
    ///
    /// **So the drawing gates can SEE it.** This is one of the ways ink enters
    /// a list, and the three source-level composition-boundary checks
    /// (`libhbui/tests/drawing_allowlist.rs` and its two siblings) work by
    /// matching the API's own spelling in a module's source. `.append(` is
    /// `Vec::append` far more often than it is this - `libhbui`'s
    /// `charter::retire_pipelines` writes one in production code - so a needle
    /// spelled that way would fail a correct function and the only fixes
    /// available would be renaming it to dodge the check or widening an
    /// allowlist that is only ever supposed to shrink. `append_from` collides
    /// with nothing, so the gates can watch it outright.
    ///
    /// [`DrawList::push_fill`] is named for the same reason and says so: the
    /// API picks names the check can read, rather than asking the check to
    /// guess. `_from` follows [`DrawList::translate_from`].
    ///
    /// To place a kept list INSIDE open scopes (a cached section under a
    /// scroll pane's clip and translate), use [`DrawList::append_scoped`].
    pub fn append_from(&mut self, other: &DrawList) {
        debug_assert!(
            self.active_clips.is_empty()
                && self.active_effects.is_empty()
                && self.active_transform.is_empty(),
            "append into a list with a clip/effect/rotate scope still open: the \
             appended instances carry their OWN tags and would escape it",
        );
        let char_base = self.chars.len() as u32;
        let seg_base = self.path_segments.len() as u32;
        let transform_base = self.transforms.len() as u32;
        self.chars.extend_from_slice(&other.chars);
        self.path_segments.extend_from_slice(&other.path_segments);
        self.transforms.extend_from_slice(&other.transforms);
        self.instances.reserve(other.instances.len());
        for instance in &other.instances {
            let mut instance = *instance;
            match &mut instance.kind {
                SdfKind::MsdfText { char_start, .. } => *char_start += char_base,
                SdfKind::PathFill { seg_start, .. } => *seg_start += seg_base,
                _ => {}
            }
            self.instances.push(instance);
        }
        self.instance_transforms.extend(
            other
                .instance_transforms
                .iter()
                .map(|&id| if id == 0 { 0 } else { id + transform_base }),
        );
        self.instance_elevation
            .extend_from_slice(&other.instance_elevation);
        self.instance_effects
            .extend_from_slice(&other.instance_effects);
        self.instance_clips.extend_from_slice(&other.instance_clips);
        self.instance_atlas.extend_from_slice(&other.instance_atlas);
        self.instance_text.extend_from_slice(&other.instance_text);
        self.append_gradients(other, [0.0, 0.0]);
    }

    /// `other`'s gradients onto this list's bank, moved by `offset`, and its
    /// instances' ids rebased onto them (for [`DrawList::append_from`] and
    /// [`DrawList::append_scoped`]).
    fn append_gradients(&mut self, other: &DrawList, offset: [f32; 2]) {
        // Keep the side channel lined up with the instances already here.
        let have = self.instances.len() - other.instances.len();
        self.instance_gradients.resize(have, 0);
        let base = self.gradients.len() as u32;
        self.gradients.extend(other.gradients.iter().map(|g| {
            let mut g = *g;
            g.translate(offset[0], offset[1]);
            g
        }));
        let ids = &other.instance_gradients;
        self.instance_gradients
            .extend(
                (0..other.instances.len()).map(|i| match ids.get(i).copied().unwrap_or(0) {
                    0 => 0,
                    g => g + base,
                }),
            );
    }

    /// **Splice a separately recorded list onto the end of this one as if its
    /// calls were made now**, moved by `offset`, inside the clip, effects and
    /// rotate/translate scopes open on this list.
    ///
    /// For a kept list that is placed under open scopes rather than at top
    /// level: a scroll pane's cached section, recorded once in its own
    /// coordinates (top-left `[0, 0]`) and spliced every frame it is in range,
    /// inside the pane's viewport clip and scroll translate.
    /// [`DrawList::append_from`] cannot do that: it keeps each instance's own
    /// tags and asserts that nothing is open.
    ///
    /// # The rule
    ///
    /// The result is what replaying `other`'s calls now would give, with every
    /// coordinate moved by `offset`, except that **`other`'s own clips are
    /// mapped through the open transform** (below). With no transform open it
    /// is exactly the replay. Per appended instance, with `O` the open clip,
    /// `T` the open transform and `E` the open effects:
    ///
    /// - **geometry**: `other`'s, moved by `offset` - `position`, the absolute
    ///   points a stroke carries in its kind, and a path's segments;
    /// - **transform**: an instance `other` did not rotate takes `T` (none if
    ///   none is open); one `other` tagged with its entry `S` takes
    ///   `T ∘ S'`, where `S' = (M, t + d - M d)` is `S` moved by `offset`.
    ///   `other`'s rotations nest inside the open one, so an open rotation
    ///   turns the whole appended list about its pivot. Every entry of
    ///   `other`'s bank is mapped in order, so a tagged instance's id moves by
    ///   this list's bank length, as in `append_from`;
    /// - **clip**: an instance `other` did not clip takes `O`; one with a
    ///   resolved clip `C` takes `O ∩ map_T(C + offset)`, where `map_T` is the
    ///   bounding box of `T` applied to the rect's corners ([`rotate_rect`]'s
    ///   computation). That is exact for translates and quarter turns; under a
    ///   free angle it is the bounding box, the best a screen scissor can do.
    ///   A clip that misses `O` is empty, as a nested
    ///   [`DrawList::push_clip`] is;
    /// - **effects**: an instance's own, unless it is `DrawEffects::default()`,
    ///   when it takes `E` (or the default when none is open). An inner scope
    ///   replaces an outer one, as [`DrawList::begin_effects`] does. The one
    ///   case this cannot tell apart is `other` explicitly opening
    ///   `begin_effects(DrawEffects::default())` to cancel an outer effect:
    ///   appended under `E`, that ink takes `E`;
    /// - elevation, atlas, colour and anim copy unchanged, and `char_start` /
    ///   `seg_start` are rebased by this list's bank lengths.
    ///
    /// An `offset` of `[0.0, 0.0]` adds nothing, so at top level with nothing
    /// open the result is bit for bit [`DrawList::append_from`]'s.
    ///
    /// # Why the clips follow the open transform here and not in `push_clip`
    ///
    /// A [`DrawList::push_clip`] call is made by code that knows the screen
    /// and passes screen pixels; an open translate does not move it, which is
    /// why a router pushes a pane's clip already shifted. A kept list was
    /// recorded without knowing where it would be placed, so its clips are only
    /// right on screen if they move with its ink. Changing `push_clip` to do
    /// the same would change every existing caller.
    ///
    /// # `offset` or `push_translate`
    ///
    /// `push_translate(dx, dy)`, `append_scoped(&other, [0.0, 0.0])`,
    /// `push_translate_end()` and `append_scoped(&other, [dx, dy])` draw the
    /// same pixels. The offset form moves ink and clips on the CPU and adds no
    /// bank entry, so unrotated ink stays untagged when no transform is open.
    ///
    /// # Preconditions
    ///
    /// `other` must have no scope open (a `debug_assert!`): its open scopes
    /// are not resolved, and lowering it would assert too. This list may have
    /// any open; none is opened, closed or changed.
    ///
    /// # Why `append_scoped`
    ///
    /// For the drawing gates, as [`DrawList::append_from`]'s name is: it
    /// collides with no std method, so `libhbui/tests/drawing_allowlist.rs`
    /// and its two siblings can match `.append_scoped(` outright. It does not
    /// contain `append_from`, so it needs a needle of its own there.
    pub fn append_scoped(&mut self, other: &DrawList, offset: [f32; 2]) {
        debug_assert!(
            other.active_clips.is_empty()
                && other.active_effects.is_empty()
                && other.active_transform.is_empty(),
            "append_scoped from a list with a clip/effect/rotate scope still open: \
             its open scopes are not resolved onto its instances",
        );
        let [dx, dy] = offset;
        let moved = dx != 0.0 || dy != 0.0;
        let open_clip = self.active_clip();
        let open_id = self.active_transform();
        let open_transform = (open_id != 0).then(|| self.transforms[(open_id - 1) as usize]);
        let open_effects = self.active_effects.last().copied().unwrap_or_default();

        let char_base = self.chars.len() as u32;
        let seg_base = self.path_segments.len() as u32;
        let transform_base = self.transforms.len() as u32;

        // Glyph entries are atlas indices and advance deltas, not positions.
        self.chars.extend_from_slice(&other.chars);
        // Every segment belongs to exactly one of `other`'s paths, so each
        // moves once.
        self.path_segments.reserve(other.path_segments.len());
        for &seg in &other.path_segments {
            let mut seg = seg;
            if moved {
                seg.translate(dx, dy);
            }
            self.path_segments.push(seg);
        }
        // `S' = (M, t + d - M d)` draws `S`'s picture moved by `d`, then the
        // open transform applies after it.
        self.transforms.reserve(other.transforms.len());
        for &entry in &other.transforms {
            let mut entry = entry;
            if moved {
                entry.tx += dx - (entry.a * dx + entry.b * dy);
                entry.ty += dy - (entry.c * dx + entry.d * dy);
            }
            if let Some(open) = &open_transform {
                entry = RotationTransform::compose(open, &entry);
            }
            self.transforms.push(entry);
        }

        let n = other.instances.len();
        self.instances.reserve(n);
        self.instance_transforms.reserve(n);
        self.instance_effects.reserve(n);
        self.instance_clips.reserve(n);
        for (index, instance) in other.instances.iter().enumerate() {
            let mut instance = *instance;
            if moved {
                instance.position[0] += dx;
                instance.position[1] += dy;
                instance.kind.translate(dx, dy);
            }
            match &mut instance.kind {
                SdfKind::MsdfText { char_start, .. } => *char_start += char_base,
                SdfKind::PathFill { seg_start, .. } => *seg_start += seg_base,
                _ => {}
            }
            self.instances.push(instance);

            let id = other.instance_transforms[index];
            self.instance_transforms.push(if id == 0 {
                open_id
            } else {
                id + transform_base
            });

            let effects = other.instance_effects[index];
            self.instance_effects
                .push(if effects == DrawEffects::default() {
                    open_effects
                } else {
                    effects
                });

            let clip = other.instance_clips[index];
            self.instance_clips.push(if clip.is_unbounded() {
                open_clip
            } else {
                let mut clip = clip;
                if moved {
                    clip.min[0] += dx;
                    clip.min[1] += dy;
                    clip.max[0] += dx;
                    clip.max[1] += dy;
                }
                if let Some(open) = &open_transform {
                    clip = open.map_rect(clip);
                }
                open_clip.intersect(clip)
            });
        }
        self.instance_elevation
            .extend_from_slice(&other.instance_elevation);
        self.instance_atlas.extend_from_slice(&other.instance_atlas);
        self.instance_text.extend_from_slice(&other.instance_text);
        self.append_gradients(other, offset);
    }

    /// The third thing a translated instance's geometry lives in: the rotation
    /// transform it was drawn under ([`DrawList::push_rotate`]).
    ///
    /// An instance's `position` is in the PRE-rotation space its transform maps
    /// to the screen (`screen = M * v + t`), so adding `d` to `v` moves it on
    /// screen by `M * d` — sideways, for a quarter turn — about a pivot that
    /// stayed at the sub-scene's origin. Both are corrected by the one
    /// adjustment `t' = t + d - M * d`, which makes the composed map
    /// `M * v + t + d`: the same picture, moved by exactly `d`.
    ///
    /// A transform is SHARED (it is a bank entry, indexed 1-based by
    /// `instance_transforms`), and instances before `start` may be under the
    /// same one, so the moved copy is appended rather than edited in place and
    /// only the translated range is repointed at it. One copy per distinct
    /// transform in the range, not one per instance.
    ///
    /// No shipped app authors `rotate` yet, so this moves nothing today; it is
    /// here because a caller placing a sub-scene has no way to know whether the
    /// sub-scene rotated anything, and a translate that is correct only for
    /// unrotated ink is the same half-application as the one above.
    fn translate_transforms_from(&mut self, start: usize, dx: f32, dy: f32) {
        let mut moved: Vec<(u32, u32)> = Vec::new();
        for index in start..self.instance_transforms.len() {
            let id = self.instance_transforms[index];
            if id == 0 {
                continue;
            }
            let to = match moved.iter().find(|&&(from, _)| from == id) {
                Some(&(_, to)) => to,
                None => {
                    let mut copy = self.transforms[(id - 1) as usize];
                    copy.tx += dx - (copy.a * dx + copy.b * dy);
                    copy.ty += dy - (copy.c * dx + copy.d * dy);
                    self.transforms.push(copy);
                    let to = self.transforms.len() as u32;
                    moved.push((id, to));
                    to
                }
            };
            self.instance_transforms[index] = to;
        }
    }

    /// The DISTINCT scissor regions this list's ink was drawn under, in order
    /// of first appearance; unbounded ink contributes nothing.
    ///
    /// The answer to "how many regions does this component scissor, and where",
    /// which used to be read by counting `ClipBegin` markers in the stream. It
    /// is not the same number: a region re-entered after an inner clip closes
    /// counted twice as markers and counts once here, which is what was being
    /// asked all along.
    pub fn clip_regions(&self) -> Vec<ClipRect> {
        let mut out: Vec<ClipRect> = Vec::new();
        for &clip in &self.instance_clips {
            if !clip.is_unbounded() && !out.contains(&clip) {
                out.push(clip);
            }
        }
        out
    }

    /// Begin a node-scoped effects scope. Descendant instances inherit it.
    pub fn begin_effects(&mut self, effects: DrawEffects) {
        self.active_effects.push(effects);
    }

    /// End the innermost node-scoped effects scope.
    pub fn end_effects(&mut self) {
        self.active_effects.pop();
    }

    /// [`DrawList::push`], at an explicit [`Elevation`] — the one way to say
    /// that a filled shape casts a drop shadow.
    ///
    /// Named for the *fill* because that is the whole of what it affects: the
    /// four filled shape kinds and the Bézier stroke are the only shapes with
    /// a shadow to cast, and an `Outline` or an MSDF run never has one.
    /// Passing a kind that cannot cast is harmless and inert rather than an
    /// error — the shader simply has no shadow to raise.
    ///
    /// It routes through [`DrawList::push`] rather than beside it, so that
    /// method stays the single point at which an instance enters the list —
    /// which is what `libteststand`'s drawing-allowlist scan is written
    /// against. The name is likewise deliberate: that scan's `fill(` needle
    /// already matches `push_fill(`, so a module that reached for this
    /// instead of `push` to slip past the check would trip it anyway.
    pub fn push_fill(&mut self, instance: SdfInstance, elevation: Elevation) {
        self.push(instance);
        if let Some(last) = self.instance_elevation.last_mut() {
            *last = elevation;
        }
    }

    /// Fill `instance` with `gradient` at `elevation`, as
    /// [`DrawList::push_fill`] does with a single colour (linear gradient
    /// fills plan). `instance.color`'s alpha multiplies both stops' alpha,
    /// and its RGB is ignored. Only [`SdfKind::Box`], [`SdfKind::RoundedBox`]
    /// and [`SdfKind::Circle`] take a gradient: any other kind is pushed with
    /// `push_fill` unchanged, after a `debug_assert!` that names it.
    /// `from == to` fills with `colors[1]`.
    pub fn push_fill_gradient(
        &mut self,
        instance: SdfInstance,
        gradient: LinearGradient,
        elevation: Elevation,
    ) {
        let takes = matches!(
            instance.kind,
            SdfKind::Box | SdfKind::RoundedBox { .. } | SdfKind::Circle
        );
        debug_assert!(
            takes,
            "push_fill_gradient: {:?} takes no gradient (only Box, RoundedBox and Circle)",
            instance.kind
        );
        if takes {
            self.gradients.push(gradient);
            self.pending_gradient = self.gradients.len() as u32;
        }
        self.push_fill(instance, elevation);
    }

    /// Fill `path` with `color` at `elevation`, by the **even-odd** rule: two
    /// overlapping contours in one path cancel where they overlap (push
    /// overlapping parts as separate instances to union them).
    ///
    /// Lowers the path (cubics to quadratics within
    /// [`path::PATH_CUBIC_TOLERANCE`], monotone split) at push time, stores the
    /// segments in the list's path bank and pushes ONE instance through
    /// [`DrawList::push_fill`], so it is tagged with the active
    /// rotate/translate, clip and effects scopes like any other instance. Its
    /// `position`/`size` are the segments' control-hull bound.
    ///
    /// On error ([`PathError::TooManySegments`] past
    /// [`path::PATH_MAX_SEGMENTS`]) nothing is pushed and the list is
    /// unchanged. The name contains `fill(` for the same reason
    /// [`DrawList::push_fill`]'s does.
    pub fn push_path_fill(
        &mut self,
        path: &Path,
        color: [f32; 4],
        elevation: Elevation,
    ) -> Result<(), PathError> {
        let (segments, position, size) = path::lower_path(path)?;
        let seg_start = self.path_segments.len() as u32;
        let seg_count = segments.len() as u32;
        self.path_segments.extend_from_slice(&segments);
        self.push_fill(
            SdfInstance {
                kind: SdfKind::PathFill {
                    seg_start,
                    seg_count,
                },
                position,
                size,
                color,
                anim: 0,
            },
            elevation,
        );
        Ok(())
    }

    /// Begin a rotation scope: every instance pushed after this — until the
    /// matching [`DrawList::push_rotate_end`] — is rotated by `rotation`
    /// about the absolute `pivot`. Nestable, exactly like
    /// `glPushMatrix`/`glRotate`/`glPopMatrix`: a rotation pushed while
    /// another is already active composes ONTO it (applied to the instance
    /// first, with the enclosing rotation applied after), never replaces
    /// it. Mirrors [`DrawList::push_clip`]'s API shape.
    pub fn push_rotate(&mut self, rotation: SdfRotate, pivot: [f32; 2]) {
        let outer = self
            .active_transform
            .last()
            .map(|&id| self.transforms[(id - 1) as usize])
            .unwrap_or(RotationTransform::IDENTITY);
        let inner = RotationTransform::about(rotation, pivot);
        self.transforms
            .push(RotationTransform::compose(&outer, &inner));
        self.active_transform.push(self.transforms.len() as u32);
    }

    /// End the current [`DrawList::push_rotate`] scope, reverting to
    /// whatever scope (if any) enclosed it.
    pub fn push_rotate_end(&mut self) {
        self.active_transform.pop();
    }

    /// **Begin a translation scope**: every instance pushed until the matching
    /// [`DrawList::push_translate_end`] is moved by `(dx, dy)`. Nests and
    /// composes exactly as [`DrawList::push_rotate`] does, through the same
    /// bank, the same per-instance tag and the same shader path.
    ///
    /// # What this is for
    ///
    /// A SCROLL OFFSET. Tim, 2026-09-19: *"the translation should only apply to
    /// a grandparent, the matrix pushed on to the render list."* The offset of a
    /// scroller is one fact at one address; applying it by adding `dy` to every
    /// descendant's rectangle copies that fact into hundreds of places and makes
    /// a layout that has to be rebuilt whenever it moves
    /// (`HbLayout::translated_descendants` clones the layout and rebuilds the
    /// whole hit index to do it). One push here says the same thing once.
    ///
    /// # It cannot skew, and that is a property of the math rather than a hope
    ///
    /// [`RotationTransform`] is a general 2x3 affine, so the question is fair:
    /// the shader inverts a transform by TRANSPOSING its linear part, which is
    /// the inverse only for an orthogonal one. A translate is
    /// `[1 0; 0 1]` - the identity is orthogonal, its transpose is itself, and
    /// the shader's `rel = pixel - [tx, ty]` followed by an identity multiply is
    /// exactly `pixel - [dx, dy]`. Exact in floating point, too: the products
    /// are by `1.0` and `0.0`.
    ///
    /// **And composition preserves it.** Composing a translate with an enclosing
    /// transform leaves the enclosing linear part untouched -
    /// `a' = outer.a*1 + outer.b*0` is `outer.a`, and so on - and moves only
    /// `tx`/`ty`. So a scroller inside a rotated pane, a scroller inside a
    /// scroller, and any nesting of the two keep `[a b; c d]` exactly as
    /// orthogonal as the rotations alone made it.
    /// `a_translate_scope_never_skews` and
    /// `nesting_a_translate_keeps_the_linear_part_orthogonal` hold both halves.
    ///
    /// A SCALE would break that invariant and would need a real inverse in the
    /// shader; there is deliberately no `push_scale`.
    pub fn push_translate(&mut self, dx: f32, dy: f32) {
        let outer = self
            .active_transform
            .last()
            .map(|&id| self.transforms[(id - 1) as usize])
            .unwrap_or(RotationTransform::IDENTITY);
        let inner = RotationTransform {
            tx: dx,
            ty: dy,
            ..RotationTransform::IDENTITY
        };
        self.transforms
            .push(RotationTransform::compose(&outer, &inner));
        self.active_transform.push(self.transforms.len() as u32);
    }

    /// End the current [`DrawList::push_translate`] scope.
    ///
    /// The same pop as [`DrawList::push_rotate_end`] - one stack, because a
    /// translate and a rotation are one kind of thing to everything downstream -
    /// and named separately so a reader sees which push it matches.
    pub fn push_translate_end(&mut self) {
        self.active_transform.pop();
    }

    /// Push a straight line segment from `a` to `b` (absolute) at
    /// `thickness`.
    ///
    /// **Use this, not a Bezier with collinear controls, for anything
    /// straight.** Both draw the same pixels, but the Bezier path flattens to
    /// 24 sub-segments per fragment while this evaluates one closed-form
    /// segment distance - see [`SdfKind::Line`].
    ///
    /// A horizontal rule that used to be a rect is
    /// `push_line([x, y + h * 0.5], [x + w, y + h * 0.5], h, color)`.
    pub fn push_line(&mut self, a: [f32; 2], b: [f32; 2], thickness: f32, color: [f32; 4]) {
        self.push(SdfInstance {
            kind: SdfKind::Line { end: b, thickness },
            position: a,
            size: [0.0, 0.0],
            color,
            anim: 0,
        });
    }

    /// Convenience: push a cubic Bézier stroke from `p0` to `p3`.
    pub fn push_bezier(
        &mut self,
        p0: [f32; 2],
        c1: [f32; 2],
        c2: [f32; 2],
        p3: [f32; 2],
        thickness: f32,
        color: [f32; 4],
    ) {
        self.push(SdfInstance {
            kind: SdfKind::BezierStroke {
                c1,
                c2,
                end: p3,
                thickness,
            },
            position: p0,
            size: [0.0, 0.0],
            color,
            anim: 0,
        });
    }

    /// Same as [`DrawList::push_bezier`], but the stroke is
    /// [`Elevation::Raised`] and casts the offset drop shadow. For strokes
    /// that stand in for a raised shape's outline — e.g. the rounded-corner
    /// arcs of a dashed border whose straight runs are drawn as raised boxes
    /// — so the shadow reads continuously across both.
    pub fn push_bezier_shadowed(
        &mut self,
        p0: [f32; 2],
        c1: [f32; 2],
        c2: [f32; 2],
        p3: [f32; 2],
        thickness: f32,
        color: [f32; 4],
    ) {
        self.push_fill(
            SdfInstance {
                kind: SdfKind::BezierStroke {
                    c1,
                    c2,
                    end: p3,
                    thickness,
                },
                position: p0,
                size: [0.0, 0.0],
                color,
                anim: 0,
            },
            Elevation::Raised,
        );
    }

    /// Begin a rectangular scissor clip at `pos`/`size`. Instances pushed
    /// after this (until the matching [`DrawList::push_clip_end`]) are
    /// clipped to the rect — text included — so a caller can confine a
    /// sub-scene, e.g. a device "screen" or a scrolling viewport.
    ///
    /// **Nestable.** A clip pushed while another is open is the INTERSECTION
    /// with it, and ending it returns to the enclosing region rather than
    /// clearing anything. That used not to be true: the scissor was a pair of
    /// control commands driving one register in the shader, so an inner clip
    /// replaced the outer one and its end handed the outer bound away to
    /// everything drawn afterwards (fixed once at the caller in 2fcb8d0, which
    /// is the bug this encoding makes unrepresentable). Callers therefore do
    /// NOT need to intersect by hand, and do not need to restate an enclosing
    /// rect on the way out.
    ///
    /// Emits no instance: the resolved rect is snapshotted onto each instance
    /// pushed under it ([`DrawList::instance_clip`]).
    pub fn push_clip(&mut self, pos: [f32; 2], size: [f32; 2]) {
        let rect = ClipRect::from_pos_size(pos, size);
        let resolved = match self.active_clips.last() {
            Some(&outer) => outer.intersect(rect),
            None => rect,
        };
        self.active_clips.push(resolved);
    }

    /// End the innermost [`DrawList::push_clip`] region, reverting to whatever
    /// region (if any) encloses it.
    pub fn push_clip_end(&mut self) {
        self.active_clips.pop();
    }

    /// Push a shaped text run as an MSDF text instance.
    ///
    /// `pos` is the pen origin: x = first glyph origin, y = top of the line
    /// box (`font_size * LINE_BOX_RATIO` tall). Glyph advances come from
    /// the shaper (kerning included), encoded as deltas against the atlas's
    /// standard advances exactly like the extracted mtd1 lowering. Glyphs
    /// missing from the atlas fall back to the atlas's glyph 0 — the
    /// placeholder box — and only to table index 0 when the atlas has no
    /// glyph 0 either.
    ///
    /// Keep `font_size` at or above the atlas's
    /// [`FontAtlas::min_antialiased_font_size`] for `px_range`: that is where
    /// the baked field still covers a full pixel of alpha ramp. Below it
    /// antialiasing degrades smoothly (a continuously zooming view is expected
    /// to pass through it — the ZUI's nav graph and hi-fi phone both scale
    /// their type), so this is guidance, not a hard error. What IS asserted, in
    /// debug builds, is the point where the field has less than HALF a pixel of
    /// range left and antialiasing is simply gone
    /// ([`FontAtlas::antialiases_at`]): a fixed style down there is a bug, not
    /// a zoom level.
    ///
    /// A caller whose type is scaled off a region can ask
    /// [`FontAtlas::antialiases_at`] itself, before it composes anything, and
    /// decline a surface too small to carry its own type — which is the honest
    /// answer to a degenerate region, and the reason the assertion is phrased
    /// through that one method rather than repeating its arithmetic.
    ///
    /// Returns the width of the run in pixels.
    pub fn push_shaped_text(
        &mut self,
        run: &ShapedRun,
        atlas: &FontAtlas,
        pos: [f32; 2],
        font_size: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> f32 {
        debug_assert!(
            atlas.antialiases_at(font_size, px_range),
            "font size {font_size} leaves this atlas under half a pixel of \
             distance range (antialiasing floor {:.2}px for {}px cells at \
             px_range {px_range}) — glyph hairlines are gone at that size; \
             bake a finer atlas (smaller cells or a wider px_range) instead",
            atlas.min_antialiased_font_size(px_range),
            atlas.cell_px().unwrap_or(0.0),
        );
        let char_start = self.chars.len() as u32;
        let scale = font_size / run.units_per_em as f32;
        let mut total_advance = 0.0f32;
        let mut count = 0u32;
        // The run's cells, as the shader will lay them out (frame cost plan,
        // section 4): the line box and every glyph's table entry, here and
        // in the shader alike.
        let box_h = font_size * cell_em_of(atlas);
        let mut cells = Some((f32::MAX, f32::MIN));
        let mut cursor = 0.0f32;

        for g in &run.glyphs {
            let advance_px = g.x_advance as f32 * scale;
            // A glyph with no atlas cell falls back to the atlas's own glyph 0,
            // which a shipped bake draws as the placeholder box
            // ([`crate::font::ROBOTO_REGULAR_ASCII`]).
            //
            // The shaper already sends an UNCOVERED CODEPOINT here as glyph 0,
            // so that case is the first arm and needs nothing. This second arm
            // is the other way to lose a glyph: one the face carries but the
            // bake did not queue. That used to land on table index 0 - not a
            // fallback, just whatever cell happened to be packed first, which
            // for every shipped atlas is the space - so it drew blank, the same
            // invisible gap by a different route. Both routes now end at the
            // same visible box.
            //
            // An atlas with no glyph 0 (`FontAtlas::empty`, a partial bake)
            // keeps the old index-0 behaviour: there is nothing better to point
            // at, and inventing one would hide that the atlas is empty.
            let cell = atlas
                .glyph_table_index(g.glyph_id)
                .or_else(|| atlas.glyph_table_index(0));
            let (table_idx, std_advance_norm) = match cell {
                Some(idx) => (idx as u32, atlas.glyphs[idx].advance_x),
                None => (0, 0.5),
            };
            let std_advance_px = std_advance_norm * font_size;
            let delta_px = advance_px - std_advance_px;
            // Fixed-point 1/16 px, biased by 2048 (±128 px), like upstream.
            let delta_fixed = ((delta_px * 16.0) as i32 + 2048).clamp(0, 0xFFFF) as u32;
            self.chars.push((table_idx << 16) | delta_fixed);
            cells = match (cells, cell.map(|i| &atlas.glyphs[i])) {
                (Some((lo, hi)), Some(e)) if e.atlas_h > 0 && box_h > 0.0 => {
                    let gh = e.atlas_h as f32;
                    let cell_scale = gh / box_h;
                    let advance = e.advance_x * (e.px_per_em / cell_scale)
                        + (delta_fixed as f32 - 2048.0) / 16.0;
                    let start = cursor - e.x_margin / cell_scale;
                    let end = cursor + (e.atlas_w as f32 - e.x_margin) / cell_scale;
                    cursor += advance;
                    Some((lo.min(start), hi.max(end)))
                }
                // A cell the table may not hold, or one with no height
                // (which the shader maps across the whole band): no bound.
                _ => None,
            };
            total_advance += advance_px;
            count += 1;
        }

        // The instance box is the CELL box: the shader maps it onto the cell
        // (`scale = atlas_gh / cmd.size.y`). For an atlas whose cells are the
        // line box that is the line box at `pos`; a taller or shifted cell
        // overhangs it, `above_em` above `pos` (per-atlas cell box plan,
        // section 4.4), and the baseline lands where the line box puts it.
        let box_top = pos[1] - cell_above_em_of(atlas) * font_size;
        let left_margin = X_MARGIN_FRAC * box_h;
        let box_w = total_advance + 2.0 * left_margin;
        // The pen starts at `pos.x`, which is the instance's position plus
        // the margin (`line_x` in the shader).
        self.pending_text = cells
            .filter(|(lo, hi)| count > 0 && lo.is_finite() && hi.is_finite())
            .map(|(lo, hi)| TextCells {
                char_count: count,
                line_h: box_h,
                x0: lo + left_margin,
                x1: hi + left_margin,
            });

        self.push(SdfInstance {
            kind: SdfKind::MsdfText {
                char_start,
                char_count: count,
                px_range,
            },
            // The shader recovers the pen origin via pos.x + margin.
            position: [pos[0] - left_margin, box_top],
            size: [box_w, box_h],
            color,
            anim: 0,
        });

        total_advance
    }

    /// [`DrawList::push_shaped_text`] from an atlas in an [`AtlasSet`]: the
    /// same drawing, with the handle's id recorded on the instance, so
    /// [`DrawList::lower_with`] draws it from that atlas's cells.
    pub fn push_shaped_text_with(
        &mut self,
        run: &ShapedRun,
        atlas: AtlasRef<'_>,
        pos: [f32; 2],
        font_size: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> f32 {
        self.pending_atlas = atlas.id;
        let width = self.push_shaped_text(run, atlas.atlas, pos, font_size, px_range, color);
        self.pending_atlas = AtlasId::default();
        width
    }

    /// **Draw a terminal line** laid out by
    /// [`TerminalShaper::line`](crate::font::TerminalShaper::line), at `pos`
    /// (the line box's top left): each segment with
    /// [`DrawList::push_shaped_text_with`], from `text` or `symbols` as its
    /// source says, at `pos.x + column * cell_em * font_size`
    /// (`docs/design/20261023_01_TERMINAL_FONTS_PLAN.md`, section 4.7). Box
    /// drawing joins when lines are
    /// [`TerminalShaper::line_pitch_em`](crate::font::TerminalShaper::line_pitch_em)
    /// `* font_size` apart.
    ///
    /// Returns the width of the line in pixels: its columns times the cell.
    #[allow(clippy::too_many_arguments)]
    pub fn push_terminal_line(
        &mut self,
        line: &crate::font::TerminalLine,
        text: AtlasRef<'_>,
        symbols: AtlasRef<'_>,
        pos: [f32; 2],
        font_size: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> f32 {
        let cell = line.cell_em * font_size;
        for seg in &line.segments {
            let atlas = match seg.source {
                crate::font::TerminalSource::Text => text,
                crate::font::TerminalSource::Symbols => symbols,
            };
            let x = pos[0] + seg.column as f32 * cell;
            self.push_shaped_text_with(&seg.run, atlas, [x, pos[1]], font_size, px_range, color);
        }
        line.columns as f32 * cell
    }

    /// **Draw an edge marker — an arrowhead, a cardinality adornment — with
    /// its point pinned to `anchor` and its axis along `angle_rad`**, and
    /// return the axis-aligned bound of what was drawn.
    ///
    /// `run` is the marker glyph shaped by the caller, exactly as an icon is
    /// ([`crate::font::MARKER_ARROW`] through the same shaper that draws the
    /// text). Which glyph it is, is the *only* thing that distinguishes an
    /// arrowhead from a fork, a bar or a circle — so the second marker at the
    /// other end of an arc is this call with a different codepoint, not a
    /// second method. `size` is the marker's extent along the edge, in logical
    /// pixels, measured from `anchor` backwards.
    ///
    /// # What "anchored" means, and why nothing here restates the geometry
    ///
    /// A marker glyph is authored (`fonts/marker.py`) with its ink spanning
    /// `x in [0, advance]` and symmetric about the baseline, so its point is
    /// the advance-width point ON the baseline. This method therefore places
    /// the pen `size` back from `anchor` and lifts the line box by the cell's
    /// own `baseline_row` — both read off the baked
    /// [`GlyphEntry`](crate::font::GlyphEntry), neither written down again in
    /// Rust. Scale comes from the same place:
    /// `font_size = size / advance_x` makes the caller's `size` mean the
    /// advance, whatever the glyph's proportions turn out to be. Redraw the
    /// arrow at a different length in the font and this follows it.
    ///
    /// Then [`SdfRotate::Radians`] about `anchor`. A pivot is invariant under
    /// its own rotation, so the point stays exactly on `anchor` at every
    /// angle — which is the property a marker on a curve needs, and the reason
    /// the anchor is the pivot rather than the instance's centre.
    ///
    /// **`Radians` is correct here and is not a lint to fix.** [`SdfRotate`]'s
    /// doc bans trig at RIGHT angles, because `cos(PI/2)` is not `0.0` and a
    /// nearly-axis-aligned rect resamples soft. A curve's tangent is a
    /// genuinely arbitrary angle; there is no exact matrix to reach for, and
    /// [`SdfRotate::Quarter`] cannot express one.
    ///
    /// # The returned rect IS the drawn geometry
    ///
    /// It is [`rotate_rect`] applied to the instance this call just pushed, at
    /// the same rotation and the same pivot — read back off the list rather
    /// than recomputed, so a hit region derived from it cannot drift from the
    /// ink (CLAUDE.md item 5). Note it bounds the glyph's LINE BOX, which is
    /// taller than the marker's ink the way a line box is taller than a
    /// letter; it is a bound on what was drawn, not the marker's silhouette.
    ///
    /// `None`, drawing nothing, when the marker has no glyph in the face
    /// (`run` shaped to `.notdef`), no cell in the bake, or a degenerate size.
    /// A marker is geometry the renderer reached for by codepoint, not text a
    /// user typed, so the placeholder box would be a substitution that hides a
    /// missing asset — the same reasoning as
    /// [`crate::font::msymbols_codepoint`]'s `None`.
    pub fn push_marker(
        &mut self,
        run: &ShapedRun,
        atlas: &FontAtlas,
        anchor: [f32; 2],
        angle_rad: f32,
        size: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> Option<([f32; 2], [f32; 2])> {
        debug_assert_eq!(
            run.glyphs.len(),
            1,
            "a marker is ONE glyph; this run has {} and every one of them would \
             be laid out, widening the instance and pushing the marker off its \
             anchor",
            run.glyphs.len(),
        );
        let glyph = run.glyphs.first()?;
        if glyph.glyph_id == 0 {
            return None;
        }
        let entry = atlas.get_glyph(glyph.glyph_id)?;
        let cell_px = entry.atlas_h as f32;
        if !(size > 0.0) || !(entry.advance_x > 0.0) || cell_px <= 0.0 {
            return None;
        }

        let font_size = size / entry.advance_x;
        let cell_h = font_size * cell_em_of(atlas);
        // `sdf_render.wgsl` case 8u maps the cell onto the instance box with
        // `scale = atlas_gh / cell_h` and reads `acy = (py - box_y) * scale`,
        // so the baseline lands at `box_y + baseline_row / scale`. This is
        // that, solved for `box_y`, then moved to the line box top that
        // `push_shaped_text` takes (the same point for a line-box atlas).
        let pos = [
            anchor[0] - size,
            anchor[1] - entry.baseline_row * cell_h / cell_px + cell_above_em_of(atlas) * font_size,
        ];

        let rotation = SdfRotate::Radians(angle_rad);
        self.push_rotate(rotation, anchor);
        self.push_shaped_text(run, atlas, pos, font_size, px_range, color);
        self.push_rotate_end();

        let inst = self.instances.last()?;
        Some(rotate_rect(inst.position, inst.size, rotation, anchor))
    }

    /// **Draw ONE icon glyph, centred in a rect, sized so `em` is its em box**
    /// — and return the pen origin it was drawn from.
    ///
    /// The sibling of [`Self::push_marker`]: both take a glyph the caller
    /// resolved by codepoint and place it from the BAKED CELL's own metrics
    /// rather than from numbers restated in Rust. They differ only in what
    /// "placed" means — a marker is pinned by its point to a curve, an icon is
    /// centred in a box.
    ///
    /// # Why the arithmetic is what it is
    ///
    /// Three facts, all libmsdf's own, and nothing else:
    ///
    /// 1. **The cell maps onto the line box.** `sdf_render.wgsl` sets
    ///    `scale = cell_px / line_h` with `line_h = em *`[`LINE_BOX_RATIO`], so
    ///    cell row `r` lands at `pos.y + r * line_h / cell_px` and the baseline
    ///    is [`GlyphEntry::baseline_row`](crate::font::GlyphEntry) through that
    ///    same map.
    /// 2. **The pen origin is the ink's left edge** — the shader samples at
    ///    `acx = (x - pen_x) * scale + x_margin`.
    /// 3. **The bake centres ink in its cell**, which is what lets the ink
    ///    WIDTH be recovered from a cell that does not record one: the margin
    ///    left on one side is the margin left on the other, so
    ///    `ink = cell_px - 2 * x_margin`.
    ///
    /// The one thing that is a property of the ICON SET rather than of the
    /// bake: both shipped vocabularies draw an icon centred on a square design
    /// grid that is its em box (Material's own convention, and the contract
    /// `fonts/icon.py` asserts for the marks this repo drew). So centring the
    /// ink in `rect` centres the icon in it, and `em` sizes the design grid —
    /// the same contract a designer gets from a 24dp icon box.
    ///
    /// # `None` is the missing-asset answer
    ///
    /// Nothing is drawn when the run shaped to `.notdef` (the face has no such
    /// glyph), the bake queued no cell for it, or the size is degenerate. An
    /// icon is a NAME a developer wrote, so the placeholder box would be a
    /// substitution that makes a typo look like a rendering quirk — see
    /// [`crate::font::msymbols_codepoint`], which says it at length.
    pub fn push_icon(
        &mut self,
        run: &ShapedRun,
        atlas: &FontAtlas,
        rect_pos: [f32; 2],
        rect_size: [f32; 2],
        em: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> Option<[f32; 2]> {
        debug_assert_eq!(
            run.glyphs.len(),
            1,
            "an icon is ONE glyph; this run has {} and every one of them would \
             be laid out, widening the instance and pushing the icon off centre",
            run.glyphs.len(),
        );
        let glyph = run.glyphs.first()?;
        if glyph.glyph_id == 0 {
            return None;
        }
        let entry = atlas.get_glyph(glyph.glyph_id)?;
        let cell_px = entry.atlas_h as f32;
        if !(em > 0.0) || cell_px <= 0.0 {
            return None;
        }
        let cell_h = em * cell_em_of(atlas);
        let ink_w = (cell_px - 2.0 * entry.x_margin) * cell_h / cell_px;
        // The em box spans `em` upward from the baseline, so centring it in the
        // rect puts the baseline half an em below the rect's middle.
        let baseline_y = rect_pos[1] + rect_size[1] * 0.5 + em * 0.5;
        // The line box top `push_shaped_text` takes: the cell top, moved down
        // by the cell's overhang (the same point for a line-box atlas).
        let pos = [
            rect_pos[0] + (rect_size[0] - ink_w) * 0.5,
            baseline_y - entry.baseline_row * cell_h / cell_px + cell_above_em_of(atlas) * em,
        ];
        self.push_shaped_text(run, atlas, pos, em, px_range, color);
        Some(pos)
    }

    /// [`DrawList::push_icon`] from an atlas in an [`AtlasSet`], with the
    /// handle's id recorded on the instance, as
    /// [`DrawList::push_shaped_text_with`] does.
    #[allow(clippy::too_many_arguments)]
    pub fn push_icon_with(
        &mut self,
        run: &ShapedRun,
        atlas: AtlasRef<'_>,
        rect_pos: [f32; 2],
        rect_size: [f32; 2],
        em: f32,
        px_range: f32,
        color: [f32; 4],
    ) -> Option<[f32; 2]> {
        self.pending_atlas = atlas.id;
        let pos = self.push_icon(run, atlas.atlas, rect_pos, rect_size, em, px_range, color);
        self.pending_atlas = AtlasId::default();
        pos
    }

    /// Lower to the GPU wire format: one `SdfDrawCmd` per instance, plus
    /// the packed char buffer and the aux param bank (Bézier controls, and
    /// the `SdfRotate` transform bank — see below).
    ///
    /// A list with text pushed from a set's handle is lowered with
    /// [`DrawList::lower_with`]: lowered here, that text would draw from the
    /// wrong cells.
    pub fn lower(&self) -> SdfFrame {
        debug_assert!(
            self.instance_atlas
                .iter()
                .all(|&id| id == AtlasId::default()),
            "DrawList::lower called on a list with text pushed from an AtlasSet's handle — \
             lower it with lower_with(&set), or its glyphs index the wrong atlas",
        );
        self.lower_frame(self.chars.clone(), &[])
    }

    /// [`DrawList::lower`] against an [`AtlasSet`]: each `MsdfText`
    /// instance's glyph indices are moved up by its atlas's first entry in
    /// the set's merged glyph table. The draws, params and draw order are
    /// what `lower` gives.
    ///
    /// **Text from another set is left out, never drawn from the wrong
    /// cells.** An instance whose id is neither the default nor one this
    /// set handed out is a `debug_assert!` in debug builds, and in release
    /// is dropped from the frame and counted in one `log::warn!`, as filled
    /// paths that do not fit are. Every other instance lowers as it would
    /// have.
    pub fn lower_with(&self, set: &AtlasSet) -> SdfFrame {
        let mut chars = self.chars.clone();
        let mut dropped = vec![false; self.instances.len()];
        let mut foreign = 0usize;
        for (index, (inst, &id)) in self.instances.iter().zip(&self.instance_atlas).enumerate() {
            let SdfKind::MsdfText {
                char_start,
                char_count,
                ..
            } = inst.kind
            else {
                continue;
            };
            debug_assert!(
                set.slot(id).is_some(),
                "DrawList::lower_with: text instance {index} was pushed from atlas {id:?}, \
                 which set {} (of {} atlases) did not hand out",
                set.number(),
                set.len(),
            );
            let Some(slot) = set.slot(id) else {
                dropped[index] = true;
                foreign += 1;
                continue;
            };
            let base = set.table_bases()[slot];
            if base == 0 {
                continue;
            }
            let range = char_start as usize..(char_start + char_count) as usize;
            for c in &mut chars[range] {
                // `register` keeps every index under 16 bits.
                *c = (((*c >> 16) + base) << 16) | (*c & 0xFFFF);
            }
        }
        if foreign > 0 {
            log::warn!(
                "[sdf] lower_with: {foreign} text instance(s) from another atlas set dropped \
                 (this set is {})",
                set.number()
            );
        }
        self.lower_frame(chars, &dropped)
    }

    /// The lowering both [`DrawList::lower`] and [`DrawList::lower_with`]
    /// share, over a char buffer they prepared, leaving out the instances
    /// `dropped` marks (none, when it is empty).
    fn lower_frame(&self, char_buffer: Vec<u32>, dropped: &[bool]) -> SdfFrame {
        debug_assert!(
            self.active_transform.is_empty(),
            "DrawList::lower called with {} unclosed push_rotate scope(s) — every \
             push_rotate needs a matching push_rotate_end, or the leaked transform \
             silently keeps applying to every instance drawn afterward this frame",
            self.active_transform.len(),
        );
        debug_assert!(
            self.active_clips.is_empty(),
            "DrawList::lower called with {} unclosed push_clip scope(s) — every \
             push_clip needs a matching push_clip_end, or the leaked scissor \
             silently bounds every instance drawn afterward this frame",
            self.active_clips.len(),
        );

        let mut draws = Vec::with_capacity(self.instances.len());
        let mut culled = 0u32;
        let mut param_bank: Vec<[f32; 4]> = Vec::new();
        let mut paths_dropped = 0usize;

        // Bake the SdfRotate transform bank FIRST, at fixed slots [0..2N),
        // so an instance's 1-based `transform` id maps directly to
        // `param_bank[(id-1)*2]`/`[(id-1)*2+1]` with no extra bookkeeping —
        // every per-instance param_bank push below (Bézier controls,
        // per-corner radii) is appended after and never disturbs this
        // range.
        for t in &self.transforms {
            param_bank.push([t.a, t.b, t.c, t.d]);
            param_bank.push([t.tx, t.ty, 0.0, 0.0]);
        }

        debug_assert_eq!(
            self.instances.len(),
            self.instance_transforms.len(),
            "instances and instance_transforms are always pushed together in DrawList::push"
        );
        debug_assert_eq!(
            self.instances.len(),
            self.instance_elevation.len(),
            "instances and instance_elevation are always pushed together in DrawList::push"
        );
        debug_assert_eq!(
            self.instances.len(),
            self.instance_effects.len(),
            "instances and instance_effects are always pushed together in DrawList::push"
        );
        debug_assert_eq!(
            self.instances.len(),
            self.instance_clips.len(),
            "instances and instance_clips are always pushed together in DrawList::push"
        );

        // A run's measured cells are used only while the side channel still
        // lines up with the instances (a caller can push into `instances`
        // directly).
        let text_cells = (self.instance_text.len() == self.instances.len())
            .then_some(self.instance_text.as_slice());
        // Gradients likewise, only while their side channel lines up.
        let gradient_ids = (self.instance_gradients.len() == self.instances.len())
            .then_some(self.instance_gradients.as_slice());
        let mut gradients_dropped = 0usize;

        for (index, ((((inst, &transform), &elevation), &effects), &clip)) in self
            .instances
            .iter()
            .zip(&self.instance_transforms)
            .zip(&self.instance_elevation)
            .zip(&self.instance_effects)
            .zip(&self.instance_clips)
            .enumerate()
        {
            if dropped.get(index).copied().unwrap_or(false) {
                continue;
            }
            let anim = inst.anim as f32;
            let (pos, size, params) = match inst.kind {
                SdfKind::Box => (inst.position, inst.size, [DRAW_TYPE_BOX, 0.0, anim, 0.0]),
                SdfKind::RoundedBox { radius } => (
                    inst.position,
                    inst.size,
                    [DRAW_TYPE_SLAB, radius, anim, 0.0],
                ),
                SdfKind::RoundedBoxPerCorner { radii } => {
                    let idx = param_bank.len() as u32;
                    param_bank.push(radii);
                    (
                        inst.position,
                        inst.size,
                        [DRAW_TYPE_SLAB_PC, 0.0, anim, f32::from_bits(idx)],
                    )
                }
                SdfKind::Circle => {
                    let radius = inst.size[0].min(inst.size[1]) * 0.5;
                    (
                        inst.position,
                        inst.size,
                        [DRAW_TYPE_CIRCLE, radius, anim, 0.0],
                    )
                }
                SdfKind::Line { end, thickness } => {
                    // Same lowering shape as `BezierStroke` below: `pos` is the
                    // start point, `params[1]` the thickness, and the point
                    // that does not fit in `params` goes to the aux bank -
                    // `params` is `[ty, radius, anim_idx, slot]` and two of the
                    // four slots are already spoken for. The bank entry's `zw`
                    // is reserved (a Bezier's is C2; a line has no third point).
                    let idx = param_bank.len() as u32;
                    param_bank.push([end[0], end[1], 0.0, 0.0]);
                    (
                        inst.position,
                        inst.size,
                        [DRAW_TYPE_LINE, thickness, anim, f32::from_bits(idx)],
                    )
                }
                SdfKind::Outline { radius, thickness } => (
                    inst.position,
                    inst.size,
                    // params.z carries thickness in the wire format (shader
                    // quirk inherited from upstream) — anim unsupported.
                    [DRAW_TYPE_OUTLINE, radius, thickness, 0.0],
                ),
                SdfKind::BezierStroke {
                    c1,
                    c2,
                    end,
                    thickness,
                } => {
                    let idx = param_bank.len() as u32;
                    param_bank.push([c1[0], c1[1], c2[0], c2[1]]);
                    (
                        inst.position,
                        end,
                        [DRAW_TYPE_BEZIER, thickness, anim, f32::from_bits(idx)],
                    )
                }
                SdfKind::MsdfText {
                    char_start,
                    char_count,
                    px_range,
                } => {
                    let packed = (char_start << 16) | (char_count & 0xFFFF);
                    (
                        inst.position,
                        inst.size,
                        [
                            DRAW_TYPE_MSDF_TEXT,
                            px_range,
                            X_MARGIN_FRAC,
                            f32::from_bits(packed),
                        ],
                    )
                }
                SdfKind::PathFill {
                    seg_start,
                    seg_count,
                } => {
                    // The segments go in the aux bank, two vec4s each. A path
                    // that would pass the bank's capacity is lowered with no
                    // segments (drawing nothing) rather than left to the
                    // upload's truncation: the shader bounds-checks against
                    // the buffer size, so a truncated path would read stale
                    // segments from an earlier frame.
                    let idx = param_bank.len();
                    let range = seg_start as usize..(seg_start + seg_count) as usize;
                    let n = if idx + 2 * range.len() <= PARAM_BANK_CAPACITY {
                        for seg in &self.path_segments[range] {
                            param_bank.extend_from_slice(&seg.to_rows());
                        }
                        seg_count
                    } else {
                        paths_dropped += 1;
                        0
                    };
                    (
                        inst.position,
                        inst.size,
                        [
                            DRAW_TYPE_PATH_FILL,
                            n as f32,
                            anim,
                            f32::from_bits(idx as u32),
                        ],
                    )
                }
            };
            let xform = [
                transform as f32,
                elevation.to_wire(),
                effects.blur_radius.max(0.0),
                effects.alpha_ombre.clamp(0.0, 1.0),
            ];
            // Linear gradient fills plan, section 3.3: three bank entries
            // (the axis, then each stop with the instance's alpha folded
            // in), named by `params.w`, which these three kinds leave 0.
            let mut params = params;
            let mut color = inst.color;
            let gradient = match (inst.kind, gradient_ids.map(|g| g[index])) {
                (SdfKind::Box | SdfKind::RoundedBox { .. } | SdfKind::Circle, Some(g))
                    if g != 0 =>
                {
                    self.gradients.get((g - 1) as usize)
                }
                _ => None,
            };
            if let Some(g) = gradient {
                let a = inst.color[3];
                let [c0, c1] = g.colors.map(|c| [c[0], c[1], c[2], c[3] * a]);
                if param_bank.len() + 3 <= PARAM_BANK_CAPACITY {
                    let idx = param_bank.len() as u32;
                    param_bank.push([g.from[0], g.from[1], g.to[0], g.to[1]]);
                    param_bank.push(c0);
                    param_bank.push(c1);
                    params[3] = f32::from_bits(idx + 1);
                    color = [0.0, 0.0, 0.0, a];
                } else {
                    // CHANGES.md, 2026-12-23: a full bank draws the
                    // stops' midpoint as a plain fill.
                    gradients_dropped += 1;
                    color = std::array::from_fn(|i| (c0[i] + c1[i]) * 0.5);
                }
            }
            let mut cmd = SdfDrawCmd {
                pos,
                size,
                color,
                params,
                xform,
                clip: clip.to_wire(),
            };
            // Section 4 of the frame cost plan: the command's conservative
            // bound, intersected with its clip, so the shader's clip test
            // rejects every pixel the command cannot change.
            let text_x = match (inst.kind, text_cells.and_then(|t| t[index])) {
                (SdfKind::MsdfText { char_count, .. }, Some(t))
                    if t.char_count == char_count && t.line_h == inst.size[1] =>
                {
                    Some([inst.position[0] + t.x0, inst.position[0] + t.x1])
                }
                _ => None,
            };
            if let Some(b) = conservative_bounds(&cmd, &param_bank, text_x) {
                let bound = ClipRect {
                    min: [b[0], b[1]],
                    max: [b[2], b[3]],
                };
                cmd.clip = clip.intersect(bound).to_wire();
            }
            // Section 5: a clip no pixel can pass (min-inclusive,
            // max-exclusive) draws nothing; leave the command out. A NaN
            // clip is not empty here and is kept.
            if (ClipRect {
                min: [cmd.clip[0], cmd.clip[1]],
                max: [cmd.clip[2], cmd.clip[3]],
            })
            .is_empty()
            {
                culled += 1;
                continue;
            }
            draws.push(cmd);
        }

        if gradients_dropped > 0 {
            log::warn!(
                "[sdf] lower: {gradients_dropped} gradient fill(s) drawn plain, the param bank \
                 is full ({PARAM_BANK_CAPACITY} entries)"
            );
        }
        if paths_dropped > 0 {
            log::warn!(
                "[sdf] lower: {paths_dropped} filled path(s) dropped, the param bank is full \
                 ({PARAM_BANK_CAPACITY} entries)"
            );
        }

        SdfFrame {
            draws,
            char_buffer,
            param_bank,
            culled,
        }
    }
}

impl SdfFrame {
    /// Wrap into a full [`crate::core::RenderFrame`] at the given size.
    pub fn into_render_frame(self, width: u32, height: u32) -> crate::core::RenderFrame {
        let mut frame = crate::core::RenderFrame::new(width, height);
        frame.draws = self.draws;
        frame.char_buffer = self.char_buffer;
        frame.param_bank = self.param_bank;
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_maps_kinds_to_draw_types() {
        let mut list = DrawList::new();
        list.push(SdfInstance {
            kind: SdfKind::RoundedBox { radius: 8.0 },
            position: [10.0, 20.0],
            size: [100.0, 50.0],
            color: [1.0, 0.0, 0.0, 1.0],
            anim: 0,
        });
        list.push(SdfInstance {
            kind: SdfKind::Circle,
            position: [0.0, 0.0],
            size: [40.0, 60.0],
            color: [0.0, 1.0, 0.0, 1.0],
            anim: 2,
        });
        list.push_bezier(
            [0.0, 0.0],
            [10.0, 0.0],
            [20.0, 10.0],
            [30.0, 10.0],
            3.0,
            [1.0; 4],
        );

        let frame = list.lower();
        assert_eq!(frame.draws.len(), 3);
        assert_eq!(frame.draws[0].params[0], DRAW_TYPE_SLAB);
        assert_eq!(frame.draws[0].params[1], 8.0);
        assert_eq!(frame.draws[1].params[0], DRAW_TYPE_CIRCLE);
        assert_eq!(frame.draws[1].params[1], 20.0, "circle radius = min(w,h)/2");
        assert_eq!(frame.draws[1].params[2], 2.0, "anim index carried");
        assert_eq!(frame.draws[2].params[0], DRAW_TYPE_BEZIER);
        assert_eq!(frame.param_bank.len(), 1);
        assert_eq!(frame.param_bank[0], [10.0, 0.0, 20.0, 10.0]);
        assert_eq!(frame.draws[2].size, [30.0, 10.0], "size slot = P3");
    }

    #[test]
    fn per_corner_slab_lowers_through_param_bank() {
        let mut list = DrawList::new();
        list.push(SdfInstance {
            kind: SdfKind::RoundedBoxPerCorner {
                radii: [0.0, 16.0, 16.0, 0.0],
            },
            position: [4.0, 8.0],
            size: [200.0, 400.0],
            color: [0.5; 4],
            anim: 3,
        });
        let frame = list.lower();
        assert_eq!(frame.draws[0].params[0], DRAW_TYPE_SLAB_PC);
        assert_eq!(frame.draws[0].params[2], 3.0, "anim index carried");
        // params.w bitcasts to the aux-bank index holding the four radii.
        let idx = frame.draws[0].params[3].to_bits() as usize;
        assert_eq!(frame.param_bank[idx], [0.0, 16.0, 16.0, 0.0]);
    }

    /// **An instance casts a shadow only if it says so, and saying nothing is
    /// flat.**
    ///
    /// The default is asserted first and asserted on `push` itself, because
    /// that is the whole of the rule: a caller that never heard of [`Elevation`]
    /// gets no shadow. The flag rides `xform[1]`, so it is also asserted not to
    /// disturb `xform[0]`, which the rotate stack owns.
    #[test]
    fn an_instance_casts_a_shadow_only_when_it_declares_one() {
        let boxy = |y: f32| SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, y],
            size: [10.0, 10.0],
            color: [1.0; 4],
            anim: 0,
        };

        let mut list = DrawList::new();
        list.push(boxy(0.0));
        list.push_fill(boxy(10.0), Elevation::Flat);
        list.push_fill(boxy(20.0), Elevation::Raised);
        let frame = list.lower();

        assert_eq!(
            frame.draws[0].xform,
            [0.0, 0.0, 0.0, 0.0],
            "push says nothing, so it is flat"
        );
        assert_eq!(
            frame.draws[1].xform,
            [0.0, 0.0, 0.0, 0.0],
            "an explicit flat is the default"
        );
        assert_eq!(
            frame.draws[2].xform,
            [0.0, XFORM_RAISED, 0.0, 0.0],
            "raised is on the wire"
        );
        assert_eq!(
            Elevation::default(),
            Elevation::Flat,
            "and the default IS flat"
        );
        // Nothing but xform[1] moved: the three commands are otherwise the
        // same shape, and the rotate slot is untouched.
        for d in &frame.draws {
            assert_eq!(d.params[0], DRAW_TYPE_BOX);
            assert_eq!(d.xform[0], 0.0);
        }

        // ...and it travels with the instance through a rotate scope, whose
        // own slot it must not collide with.
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [5.0, 5.0]);
        list.push_fill(boxy(0.0), Elevation::Raised);
        list.push_rotate_end();
        let frame = list.lower();
        assert_eq!(
            frame.draws[0].xform[0], 1.0,
            "the rotate id still lands in xform[0]"
        );
        assert_eq!(frame.draws[0].xform[1], XFORM_RAISED);
    }

    /// A Bezier stroke reads the SAME `xform[1]` slot as every filled shape.
    ///
    /// It used to carry its own opt-in as the high bit of the param_bank index
    /// in `params[3]`, because strokes defaulted to no shadow while filled
    /// shapes defaulted to having one. Now that both default to none the two
    /// flags say one thing, so there is one flag — and the index is a whole
    /// u32 again, which this asserts by leaving the top bit free.
    #[test]
    fn a_bezier_declares_its_shadow_in_the_elevation_slot_like_everything_else() {
        let mut list = DrawList::new();
        list.push_bezier(
            [0.0, 0.0],
            [1.0, 0.0],
            [2.0, 0.0],
            [3.0, 0.0],
            2.0,
            [1.0; 4],
        );
        list.push_bezier_shadowed(
            [0.0, 9.0],
            [1.0, 9.0],
            [2.0, 9.0],
            [3.0, 9.0],
            2.0,
            [1.0; 4],
        );
        let frame = list.lower();

        assert_eq!(frame.draws[0].xform[1], 0.0, "a plain stroke casts nothing");
        assert_eq!(
            frame.draws[1].xform[1], XFORM_RAISED,
            "a shadowed one declares it"
        );
        // The param_bank index is unflagged in both: dense, and 0/1 rather
        // than 1 | 0x8000_0000.
        assert_eq!(frame.draws[0].params[3].to_bits(), 0);
        assert_eq!(frame.draws[1].params[3].to_bits(), 1);
    }

    /// `clear` resets the elevation channel with everything else — a reused
    /// list must not inherit the previous frame's flags, which is the failure
    /// mode a parallel `Vec` has and a struct field does not.
    #[test]
    fn clear_resets_the_elevation_channel() {
        let mut list = DrawList::new();
        list.push_fill(
            SdfInstance {
                kind: SdfKind::Box,
                position: [0.0, 0.0],
                size: [1.0, 1.0],
                color: [1.0; 4],
                anim: 0,
            },
            Elevation::Flat,
        );
        list.clear();
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        assert_eq!(list.lower().draws[0].xform[1], 0.0);
    }

    #[test]
    fn bezier_param_indices_are_dense() {
        let mut list = DrawList::new();
        for i in 0..3 {
            let y = i as f32 * 10.0;
            list.push_bezier([0.0, y], [5.0, y], [10.0, y], [15.0, y], 2.0, [1.0; 4]);
        }
        let frame = list.lower();
        for (i, d) in frame.draws.iter().enumerate() {
            assert_eq!(d.params[3].to_bits(), i as u32);
        }
        assert_eq!(frame.param_bank.len(), 3);
    }

    /// The clip a lowered command carries: its scope's clip intersected with
    /// its conservative bound (frame cost plan, section 4).
    fn folded(scope: [f32; 4], cmd: &SdfDrawCmd, params: &[[f32; 4]]) -> [f32; 4] {
        let b = conservative_bounds(cmd, params, None).expect("a bound");
        let scope = ClipRect {
            min: [scope[0], scope[1]],
            max: [scope[2], scope[3]],
        };
        scope
            .intersect(ClipRect {
                min: [b[0], b[1]],
                max: [b[2], b[3]],
            })
            .to_wire()
    }

    fn box_at(position: [f32; 2]) -> SdfInstance {
        SdfInstance {
            kind: SdfKind::Box,
            position,
            size: [5.0, 5.0],
            color: [1.0; 4],
            anim: 0,
        }
    }

    /// A clip costs no instruction: it rides on the instances it bounds.
    #[test]
    fn a_clip_scope_emits_no_command_of_its_own() {
        let mut list = DrawList::new();
        list.push_clip([10.0, 20.0], [100.0, 50.0]);
        list.push(box_at([12.0, 22.0]));
        list.push_clip_end();

        let frame = list.lower();
        assert_eq!(frame.draws.len(), 1, "one shape drawn, one command emitted");
        assert_eq!(frame.draws[0].params[0], DRAW_TYPE_BOX);
        assert_eq!(
            frame.draws[0].clip,
            folded(
                [10.0, 20.0, 110.0, 70.0],
                &frame.draws[0],
                &frame.param_bank
            ),
            "the shape carries the region as [min.x, min.y, max.x, max.y], \
             narrowed to its own bound",
        );
        let c = frame.draws[0].clip;
        assert_eq!(
            [c[0], c[1]],
            [10.0, 20.0],
            "the region's corner, inside the bound"
        );
        assert!(c[2] < 20.0 && c[3] < 30.0, "the bound's far corner: {c:?}");
    }

    /// An instance drawn under no clip must be bounded by nothing — and
    /// "nothing" has to be a rect that admits every pixel, NOT the all-zero
    /// rect a defaulted field would give, which would admit none.
    #[test]
    fn an_unclipped_instance_carries_a_bound_that_admits_everything() {
        let mut list = DrawList::new();
        list.push(box_at([12.0, 22.0]));
        let frame = list.lower();
        assert_eq!(
            frame.draws[0].clip,
            folded(SdfDrawCmd::NO_CLIP, &frame.draws[0], &frame.param_bank),
            "unclipped, the command carries its own bound alone",
        );
        assert!(ClipRect::UNBOUNDED.contains([0.0, 0.0]));
        assert!(ClipRect::UNBOUNDED.contains([-9.9e5, 9.9e5]));
        assert_eq!(list.instance_clip(0), None, "and it reads back as no clip");
    }

    /// **Clips nest, and leaving one returns to the one around it.**
    ///
    /// This is the invariant the old encoding could not hold: with a single
    /// scissor register in the shader, the inner clip REPLACED the outer, and
    /// the inner's end CLEARED the register, so `after` below would have
    /// painted with no bound at all.
    #[test]
    fn an_inner_clip_intersects_the_outer_one_and_ending_it_returns_there() {
        let mut list = DrawList::new();
        list.push_clip([0.0, 0.0], [100.0, 100.0]);
        list.push(box_at([1.0, 1.0])); // 0: outer only
        list.push_clip([50.0, 50.0], [100.0, 100.0]); // overhangs the outer
        list.push(box_at([60.0, 60.0])); // 1: intersection
        list.push_clip_end();
        list.push(box_at([2.0, 2.0])); // 2: back to the outer
        list.push_clip_end();
        list.push(box_at([3.0, 3.0])); // 3: unbounded again

        let outer = ClipRect {
            min: [0.0, 0.0],
            max: [100.0, 100.0],
        };
        let inner = ClipRect {
            min: [50.0, 50.0],
            max: [100.0, 100.0],
        };
        assert_eq!(list.instance_clip(0), Some(outer));
        assert_eq!(
            list.instance_clip(1),
            Some(inner),
            "the inner clip is its own rect INTERSECTED with the outer one, so \
             the overhang past x/y=100 is cut off",
        );
        assert_eq!(
            list.instance_clip(2),
            Some(outer),
            "leaving the inner clip returns to the outer one, it does not clear it",
        );
        assert_eq!(list.instance_clip(3), None);

        let frame = list.lower();
        assert_eq!(frame.draws.len(), 4, "still no control commands");
        for (i, scope) in [(1, inner), (2, outer)] {
            assert_eq!(
                frame.draws[i].clip,
                folded(scope.to_wire(), &frame.draws[i], &frame.param_bank)
            );
        }
    }

    /// Two clips that miss each other leave a real, empty region — the answer
    /// for a row scrolled fully out of its viewport.
    #[test]
    fn disjoint_clips_intersect_to_an_empty_region_not_an_inverted_one() {
        let mut list = DrawList::new();
        list.push_clip([0.0, 0.0], [10.0, 10.0]);
        list.push_clip([50.0, 50.0], [10.0, 10.0]);
        list.push(box_at([51.0, 51.0]));
        list.push_clip_end();
        list.push_clip_end();

        let clip = list.instance_clip(0).expect("clipped");
        assert!(clip.is_empty(), "no pixel is inside: {clip:?}");
        assert!(
            clip.size()[0] >= 0.0 && clip.size()[1] >= 0.0,
            "and it is not inverted"
        );
        assert!(!clip.contains([51.0, 51.0]));
    }

    /// The cells `sdf_render.wgsl` case 8u samples for a lowered run, laid
    /// out from the frame's own command, chars and the atlas's table exactly
    /// as the shader does: `(start, end)` of each cell in screen x.
    fn shader_cells(d: &SdfDrawCmd, chars: &[u32], atlas: &FontAtlas) -> Vec<(f32, f32)> {
        let packed = d.params[3].to_bits();
        let (start, count) = ((packed >> 16) as usize, (packed & 0xFFFF) as usize);
        let line_h = d.size[1];
        let line_x = d.pos[0] + d.params[2] * line_h;
        let mut cursor = 0.0f32;
        let mut out = Vec::new();
        for &entry in &chars[start..start + count] {
            let e = &atlas.glyphs[(entry >> 16) as usize];
            let delta = ((entry & 0xFFFF) as f32 - 2048.0) / 16.0;
            let scale = e.atlas_h as f32 / line_h;
            let gx = line_x + cursor;
            out.push((
                gx - e.x_margin / scale,
                gx + (e.atlas_w as f32 - e.x_margin) / scale,
            ));
            cursor += e.advance_x * (e.px_per_em / scale) + delta;
        }
        out
    }

    /// Frame cost plan, section 4: a shaped run's clip holds every cell the
    /// shader can sample, including cells that overhang the run's box on
    /// either side, and still does once the run is moved or appended.
    #[cfg(feature = "shaper")]
    #[test]
    fn a_shaped_run_is_clipped_to_its_cells() {
        let shaper =
            crate::font::TextShaper::new(crate::TEST_FACE.to_vec()).expect("fixture parses");
        let mut atlas = FontAtlas::empty(256, 64, 3);
        // 'W' overhangs far left (a large margin in a wide cell), 'i' far
        // right (a wide cell with almost no margin).
        for (ch, w, margin) in [('W', 60u16, 40.0f32), ('i', 64, 1.0), ('H', 48, 7.2)] {
            let gid = shaper.glyph_id_for_char(ch).unwrap();
            atlas.insert_entry(crate::font::GlyphEntry {
                glyph_id: gid,
                atlas_x: 1,
                atlas_y: 1,
                atlas_w: w,
                atlas_h: 48,
                layer: 0,
                advance_x: 0.3,
                baseline_row: 36.0,
                px_per_em: 36.9,
                x_margin: margin,
            });
        }
        let mut list = DrawList::new();
        list.push_shaped_text(
            &shaper.shape("WHiHi"),
            &atlas,
            [100.0, 50.0],
            16.0,
            4.0,
            [1.0; 4],
        );
        list.translate_from(0, 7.5, -3.0);
        let mut outer = DrawList::new();
        outer.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        outer.append_scoped(&list, [20.0, 10.0]);
        for (l, i) in [(&list, 0usize), (&outer, 1)] {
            let frame = l.lower();
            let d = &frame.draws[i];
            let cells = shader_cells(d, &frame.char_buffer, &atlas);
            assert_eq!(cells.len(), 5);
            let (lo, hi) = cells
                .iter()
                .fold((f32::MAX, f32::MIN), |(a, b), c| (a.min(c.0), b.max(c.1)));
            assert!(
                lo < d.pos[0] && hi > d.pos[0] + d.size[0],
                "the cells overhang the box"
            );
            assert!(
                d.clip[0] <= lo && d.clip[2] >= hi,
                "{:?} holds {lo}..{hi}",
                d.clip
            );
            assert!(
                d.clip[0] > lo - 7.0 && d.clip[2] < hi + 7.0,
                "and is tight: {:?}",
                d.clip
            );
            assert!(d.clip[1] <= d.pos[1] && d.clip[3] >= d.pos[1] + d.size[1]);
        }
    }

    #[cfg(feature = "shaper")]
    #[test]
    fn shaped_text_packs_chars() {
        let shaper =
            crate::font::TextShaper::new(crate::TEST_FACE.to_vec()).expect("fixture parses");
        // Atlas without real pixels: entries only, enough for packing.
        let mut atlas = FontAtlas::empty(64, 64, 3);
        for ch in ['H', 'i'] {
            let gid = shaper.glyph_id_for_char(ch).unwrap();
            atlas.insert_entry(crate::font::GlyphEntry {
                glyph_id: gid,
                atlas_x: 1,
                atlas_y: 1,
                atlas_w: 48,
                atlas_h: 48,
                layer: 0,
                advance_x: 0.5,
                baseline_row: 36.0,
                px_per_em: 36.9,
                x_margin: 7.2,
            });
        }

        let mut list = DrawList::new();
        let run = shaper.shape("Hi");
        let width = list.push_shaped_text(&run, &atlas, [100.0, 50.0], 16.0, 4.0, [1.0; 4]);
        assert!(width > 0.0);
        assert_eq!(list.chars().len(), 2);

        let frame = list.lower();
        assert_eq!(frame.draws.len(), 1);
        let d = &frame.draws[0];
        assert_eq!(d.params[0], DRAW_TYPE_MSDF_TEXT);
        // Packed slot: offset 0, count 2.
        assert_eq!(d.params[3].to_bits(), 2);
        // Line box height honors the ratio; x shifted left by the margin.
        assert_eq!(d.size[1], 16.0 * LINE_BOX_RATIO);
        assert!(d.pos[0] < 100.0);
        // Char entries reference valid table indices.
        for c in frame.char_buffer {
            assert!(((c >> 16) as usize) < atlas.glyphs.len());
        }
    }

    // ── append ───────────────────────────────────────────────────────────

    /// The shape a pane composer relies on: a list built on its own, then
    /// spliced, must lower to the SAME frame as one drawn straight through.
    ///
    /// Text is what makes this a real assertion rather than a `Vec` extend.
    /// A run names its glyphs by INDEX into the list's char buffer, so a
    /// second pane's text spliced without rebasing draws the FIRST pane's
    /// glyphs - a frame with the right number of instances in the right
    /// places and the wrong letters in them, which no count and no geometry
    /// check can see.
    #[cfg(feature = "shaper")]
    #[test]
    fn a_spliced_pane_lowers_to_what_drawing_it_in_place_would_have() {
        let (shaper, atlas) = text_fixture();
        let mut direct = DrawList::new();
        draw_two_panes(&mut direct, &shaper, &atlas);

        let mut composed = DrawList::new();
        let mut first = DrawList::new();
        pane_one(&mut first, &shaper, &atlas);
        let mut second = DrawList::new();
        pane_two(&mut second, &shaper, &atlas);
        composed.append_from(&first);
        composed.append_from(&second);

        assert_eq!(composed.instances, direct.instances);
        assert_eq!(composed.chars(), direct.chars());
        assert_eq!(composed.instance_clips, direct.instance_clips);
        assert_eq!(composed.instance_effects, direct.instance_effects);
        assert_eq!(composed.instance_elevation, direct.instance_elevation);
        let a = composed.lower();
        let b = direct.lower();
        assert_eq!(a.char_buffer, b.char_buffer);
        assert_eq!(a.param_bank, b.param_bank);
        assert_eq!(a.draws.len(), b.draws.len());
        for (x, y) in a.draws.iter().zip(&b.draws) {
            assert_eq!(
                x.params, y.params,
                "a spliced draw disagrees with the direct one"
            );
            assert_eq!(x.pos, y.pos);
            assert_eq!(x.size, y.size);
            assert_eq!(x.xform, y.xform);
        }
    }

    /// The rotation bank is the second index an instance carries, and a pane
    /// that rotated anything is the only way to see it: the spliced instance
    /// must point at the matrix ITS pane pushed, not at whatever entry sits at
    /// the same slot in the composed bank.
    #[test]
    fn a_spliced_rotation_still_names_its_own_matrix() {
        let mut first = DrawList::new();
        first.push_rotate(SdfRotate::Quarter(1), [10.0, 10.0]);
        first.push(boxy(0.0));
        first.push_rotate_end();

        let mut second = DrawList::new();
        second.push_rotate(SdfRotate::Quarter(2), [20.0, 20.0]);
        second.push(boxy(1.0));
        second.push_rotate_end();

        let mut composed = DrawList::new();
        composed.append_from(&first);
        composed.append_from(&second);

        assert_eq!(composed.instance_transforms, vec![1, 2]);
        assert_eq!(composed.transforms.len(), 2);
        assert_eq!(composed.transforms[0], first.transforms[0]);
        assert_eq!(composed.transforms[1], second.transforms[0]);
    }

    /// An untagged instance stays untagged. `0` means "no transform", not
    /// "bank entry zero", so rebasing it would point the second pane's
    /// unrotated ink at the first pane's matrix.
    #[test]
    fn an_untagged_instance_is_not_rebased_into_a_transform() {
        let mut first = DrawList::new();
        first.push_rotate(SdfRotate::Quarter(1), [10.0, 10.0]);
        first.push(boxy(0.0));
        first.push_rotate_end();
        let mut second = DrawList::new();
        second.push(boxy(1.0));

        let mut composed = DrawList::new();
        composed.append_from(&first);
        composed.append_from(&second);
        assert_eq!(composed.instance_transforms, vec![1, 0]);
    }

    // ── scoped append ────────────────────────────────────────────────────

    /// Every channel and the lowered frame are equal. With `text_tol`, an
    /// `MsdfText` instance's `position` (and its draw's `pos`) is compared
    /// within it instead of exactly: a run's position comes from the pen
    /// through metrics that are not dyadic, so `(pen + d) - k` and
    /// `(pen - k) + d` may differ in the last bit.
    fn assert_same_list(a: &DrawList, b: &DrawList, text_tol: Option<f32>) {
        assert_eq!(a.instances.len(), b.instances.len());
        for (i, (x, y)) in a.instances.iter().zip(&b.instances).enumerate() {
            match (text_tol, x.kind) {
                (Some(tol), SdfKind::MsdfText { .. }) => {
                    assert_eq!(
                        (x.kind, x.size, x.color, x.anim),
                        (y.kind, y.size, y.color, y.anim)
                    );
                    for k in 0..2 {
                        assert!(
                            (x.position[k] - y.position[k]).abs() <= tol,
                            "text {i}: {:?} vs {:?}",
                            x.position,
                            y.position,
                        );
                    }
                }
                _ => assert_eq!(x, y, "instance {i}"),
            }
        }
        assert_eq!(a.chars, b.chars);
        assert_eq!(a.path_segments, b.path_segments);
        assert_eq!(a.transforms, b.transforms);
        assert_eq!(a.instance_transforms, b.instance_transforms);
        assert_eq!(a.instance_elevation, b.instance_elevation);
        assert_eq!(a.instance_effects, b.instance_effects);
        assert_eq!(a.instance_clips, b.instance_clips);
        assert_eq!(a.instance_atlas, b.instance_atlas);
        let (fa, fb) = (a.lower(), b.lower());
        assert_eq!(fa.char_buffer, fb.char_buffer);
        assert_eq!(fa.param_bank, fb.param_bank);
        assert_eq!(fa.draws.len(), fb.draws.len());
        for (x, y) in fa.draws.iter().zip(&fb.draws) {
            assert_eq!(
                (x.size, x.color, x.params, x.xform, x.clip),
                (y.size, y.color, y.params, y.xform, y.clip)
            );
            match text_tol {
                Some(tol) if x.params[0] == DRAW_TYPE_MSDF_TEXT => {
                    for k in 0..2 {
                        assert!((x.pos[k] - y.pos[k]).abs() <= tol);
                    }
                }
                _ => assert_eq!(x.pos, y.pos),
            }
        }
        if text_tol.is_none() {
            assert_eq!(frame_digest(&fa), frame_digest(&fb));
        }
    }

    fn clip(min: [f32; 2], max: [f32; 2]) -> ClipRect {
        ClipRect { min, max }
    }

    const BLUR: DrawEffects = DrawEffects {
        blur_radius: 2.0,
        alpha_ombre: 0.0,
    };

    /// Plan test 1: At top level, with no offset, the scoped append IS `append_from`,
    /// for every kind under every scope a list can record.
    #[test]
    fn append_scoped_at_top_level_is_append_from() {
        let mut other = every_existing_kind();
        other
            .push_path_fill(&tri(3.0, 4.0), [1.0; 4], Elevation::Raised)
            .unwrap();
        let mut from = DrawList::new();
        from.append_from(&other);
        let mut scoped = DrawList::new();
        scoped.append_scoped(&other, [0.0, 0.0]);
        assert_same_list(&scoped, &from, None);
        // And into a list that already holds some of everything.
        let mut from = every_existing_kind();
        let mut scoped = from.clone();
        from.append_from(&other);
        scoped.append_scoped(&other, [0.0, 0.0]);
        assert_same_list(&scoped, &from, None);
    }

    /// Plan test 2: Ink the kept list did not clip takes the destination's open clip,
    /// wherever it lies; closing the clip afterwards still closes it.
    #[test]
    fn an_appended_list_is_clipped_by_the_open_clip() {
        let mut other = DrawList::new();
        other.push(box_at([0.0, 0.0]));
        other.push(box_at([100.0, 100.0]));
        let mut list = DrawList::new();
        list.push_clip([10.0, 10.0], [50.0, 50.0]);
        list.append_scoped(&other, [0.0, 0.0]);
        list.push_clip_end();
        list.push(box_at([1.0, 1.0]));
        let viewport = clip([10.0, 10.0], [60.0, 60.0]);
        assert_eq!(list.instance_clip(0), Some(viewport));
        assert_eq!(list.instance_clip(1), Some(viewport));
        assert_eq!(list.instance_clip(2), None, "the scope closed as usual");
        let frame = list.lower();
        // Both appended boxes miss the viewport (one ends at 5, the other
        // starts at 100): their clips admit nothing, so lowering culls them
        // (frame cost plan, section 5). The box after the scope is kept.
        assert_eq!(frame.culled, 2);
        assert_eq!(frame.draws.len(), 1);
        assert_eq!(frame.draws[0].pos, [1.0, 1.0]);
        assert_eq!(
            frame.draws[0].clip,
            folded(SdfDrawCmd::NO_CLIP, &frame.draws[0], &frame.param_bank)
        );
    }

    /// Frame cost plan, section 5: an instance whose bound misses its clip
    /// is dropped at lowering and counted; the others keep their order.
    #[test]
    fn instances_that_cannot_draw_are_culled_in_order() {
        let mut list = DrawList::new();
        list.push(box_at([0.0, 0.0]));
        list.push_clip([200.0, 200.0], [50.0, 50.0]);
        list.push(box_at([10.0, 10.0])); // outside the scope: culled
        list.push(box_at([210.0, 210.0])); // inside: kept
        list.push_clip_end();
        list.push_clip([30.0, 30.0], [0.0, 10.0]);
        list.push(box_at([30.0, 30.0])); // a zero-width scope: culled
        list.push_clip_end();
        list.push(box_at([40.0, 40.0]));
        let frame = list.lower();
        assert_eq!(frame.culled, 2);
        let kept: Vec<[f32; 2]> = frame.draws.iter().map(|d| d.pos).collect();
        assert_eq!(kept, vec![[0.0, 0.0], [210.0, 210.0], [40.0, 40.0]]);
        // Nothing culled when every instance can draw.
        let mut all = DrawList::new();
        all.push(box_at([0.0, 0.0]));
        all.push(box_at([500.0, 500.0]));
        let frame = all.lower();
        assert_eq!((frame.culled, frame.draws.len()), (0, 2));
    }

    /// A raised box has no bound (its shadow blends everywhere in its clip),
    /// so it is culled only when its clip itself admits nothing.
    #[test]
    fn a_raised_box_is_culled_only_by_an_empty_clip() {
        let mut list = DrawList::new();
        list.push_clip([200.0, 200.0], [50.0, 50.0]);
        list.push_fill(box_at([0.0, 0.0]), Elevation::Raised);
        list.push_clip_end();
        let frame = list.lower();
        assert_eq!((frame.culled, frame.draws.len()), (0, 1));
    }

    /// Plan test 3: The offset moves every point an instance has, wherever it is kept:
    /// the same result as `append_from` then `translate_from`.
    #[test]
    fn an_appended_list_moves_by_its_offset() {
        let mut other = DrawList::new();
        other.push(box_at([1.0, 2.0]));
        other.push_line([3.0, 4.0], [50.0, 6.0], 2.0, [1.0; 4]);
        other.push_bezier(
            [0.0, 0.0],
            [10.0, 30.0],
            [40.0, -10.0],
            [60.0, 20.0],
            2.0,
            [1.0; 4],
        );
        other.push_clip([0.0, 0.0], [80.0, 40.0]);
        other.push(SdfInstance {
            kind: SdfKind::Outline {
                radius: 3.0,
                thickness: 1.0,
            },
            position: [7.0, 8.0],
            size: [20.0, 10.0],
            color: [1.0; 4],
            anim: 0,
        });
        other
            .push_path_fill(&tri(10.0, 20.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        other.push(SdfInstance {
            kind: SdfKind::MsdfText {
                char_start: 0,
                char_count: 0,
                px_range: 4.0,
            },
            position: [13.0, 14.0],
            size: [80.0, 16.0],
            color: [1.0; 4],
            anim: 0,
        });
        other.push_clip_end();

        let mut scoped = DrawList::new();
        scoped.push(box_at([0.0, 0.0]));
        let mut expected = scoped.clone();
        scoped.append_scoped(&other, [30.0, -5.0]);
        expected.append_from(&other);
        expected.translate_from(1, 30.0, -5.0);
        assert_same_list(&scoped, &expected, None);

        assert_eq!(scoped.instances[1].position, [31.0, -3.0]);
        assert!(matches!(
            scoped.instances[2].kind,
            SdfKind::Line {
                end: [80.0, 1.0],
                ..
            }
        ));
        match scoped.instances[3].kind {
            SdfKind::BezierStroke { c1, c2, end, .. } => {
                assert_eq!(scoped.instances[3].position, [30.0, -5.0]);
                assert_eq!((c1, c2, end), ([40.0, 25.0], [70.0, -15.0], [90.0, 15.0]));
            }
            other => panic!("{other:?}"),
        }
        for (a, b) in scoped.path_segments.iter().zip(&other.path_segments) {
            let mut b = *b;
            b.translate(30.0, -5.0);
            assert_eq!(*a, b);
        }
        assert_eq!(scoped.instances[6].position, [43.0, 9.0]);
    }

    /// Plan test 4: A clip nested inside the kept list needs nothing beyond the one
    /// intersection with the open clip; a miss is empty, never inverted.
    #[test]
    fn a_nested_clip_intersects_the_open_one() {
        let mut other = DrawList::new();
        other.push_clip([0.0, 0.0], [40.0, 40.0]);
        other.push(box_at([1.0, 1.0])); // outer only
        other.push_clip([20.0, 20.0], [60.0, 60.0]);
        other.push(box_at([21.0, 21.0])); // resolved [20, 20]-[40, 40]
        other.push_clip_end();
        other.push_clip_end();
        assert_eq!(other.instance_clips[1], clip([20.0, 20.0], [40.0, 40.0]));

        let mut list = DrawList::new();
        list.push_clip([25.0, 0.0], [75.0, 100.0]);
        list.append_scoped(&other, [5.0, 5.0]);
        list.push_clip_end();
        assert_eq!(list.instance_clips[0], clip([25.0, 5.0], [45.0, 45.0]));
        assert_eq!(list.instance_clips[1], clip([25.0, 25.0], [45.0, 45.0]));

        let mut miss = DrawList::new();
        miss.push_clip([0.0, 0.0], [10.0, 10.0]);
        miss.push(box_at([1.0, 1.0]));
        miss.push_clip_end();
        let mut list = DrawList::new();
        list.push_clip([50.0, 50.0], [10.0, 10.0]);
        list.append_scoped(&miss, [0.0, 0.0]);
        list.push_clip_end();
        let got = list.instance_clips[0];
        assert!(got.is_empty(), "{got:?}");
        assert_eq!(got.max, got.min, "empty, not inverted");
    }

    /// Plan test 5: The kept list's own clips move with its ink through the open
    /// transform, which is what a router's `shift` does by hand for
    /// `push_clip`.
    #[test]
    fn a_kept_lists_clips_follow_the_open_translate() {
        let mut other = DrawList::new();
        other.push_clip([0.0, 40.0], [100.0, 20.0]);
        other.push(box_at([0.0, 45.0]));
        other.push_clip_end();

        let mut list = DrawList::new();
        list.push_clip([0.0, 0.0], [100.0, 100.0]);
        list.push_translate(0.0, -30.0);
        list.append_scoped(&other, [0.0, 0.0]);
        list.push_translate_end();
        list.push_clip_end();
        assert_eq!(list.instance_clips[0], clip([0.0, 10.0], [100.0, 30.0]));
        assert_eq!(list.instance_transforms[0], 1, "the open translate's id");
        assert_eq!(list.transforms.len(), 1, "and no entry of its own");

        // Under a quarter turn, the moved clip is rotate_rect'ed about the
        // pivot, bit for bit, then cut to the viewport.
        let pivot = [50.0, 50.0];
        let mut list = DrawList::new();
        list.push_clip([0.0, 0.0], [100.0, 100.0]);
        list.push_rotate(SdfRotate::Quarter(1), pivot);
        list.append_scoped(&other, [5.0, 0.0]);
        list.push_rotate_end();
        list.push_clip_end();
        let (pos, size) = rotate_rect([5.0, 40.0], [100.0, 20.0], SdfRotate::Quarter(1), pivot);
        let rotated = clip(pos, [pos[0] + size[0], pos[1] + size[1]]);
        assert_eq!(rotated, clip([40.0, 5.0], [60.0, 105.0]));
        assert_eq!(
            list.instance_clips[0],
            clip([0.0, 0.0], [100.0, 100.0]).intersect(rotated)
        );
        assert_eq!(list.instance_clips[0], clip([40.0, 5.0], [60.0, 100.0]));
    }

    /// Plan test 6: The kept list's rotations compose inside the open one: one bank
    /// entry per entry it had, and its unrotated ink takes the open id.
    #[test]
    fn rotations_nest_inside_the_open_one() {
        let build = |inner: SdfRotate| {
            let mut other = DrawList::new();
            other.push_rotate(inner, [10.0, 10.0]);
            other.push(box_at([5.0, 5.0]));
            other.push_rotate_end();
            other.push(box_at([30.0, 5.0]));
            other
        };
        let other = build(SdfRotate::Quarter(2));
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        let open = list.transforms[0];
        let base = list.transforms.len() as u32;
        list.append_scoped(&other, [20.0, 0.0]);
        list.push_rotate_end();
        assert_eq!(list.transforms.len(), 2, "exactly one entry more");
        assert_eq!(list.instance_transforms, vec![base + 1, 1]);
        let moved = RotationTransform::about(SdfRotate::Quarter(2), [30.0, 10.0]);
        assert_eq!(
            list.transforms[1],
            RotationTransform::compose(&open, &moved),
            "bit for bit"
        );

        // A free angle: within rounding of recording it in place.
        let other = build(SdfRotate::Radians(0.3));
        let mut scoped = DrawList::new();
        scoped.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        scoped.append_scoped(&other, [20.0, 0.0]);
        scoped.push_rotate_end();
        let mut direct = DrawList::new();
        direct.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        direct.push_rotate(SdfRotate::Radians(0.3), [30.0, 10.0]);
        direct.push(box_at([25.0, 5.0]));
        direct.push_rotate_end();
        direct.push(box_at([50.0, 5.0]));
        direct.push_rotate_end();
        assert_eq!(scoped.instances, direct.instances);
        assert_eq!(scoped.instance_transforms, direct.instance_transforms);
        let (a, b) = (scoped.lower(), direct.lower());
        assert_eq!(a.param_bank.len(), b.param_bank.len());
        for (x, y) in a.param_bank.iter().zip(&b.param_bank) {
            for k in 0..4 {
                assert!((x[k] - y[k]).abs() <= 1e-5, "{x:?} vs {y:?}");
            }
        }
    }

    /// Plan test 7: An inner effects scope replaces the open one; ink the kept list
    /// recorded with none inherits it.
    #[test]
    fn effects_are_inherited_only_where_the_list_had_none() {
        let ombre = DrawEffects {
            blur_radius: 0.0,
            alpha_ombre: 0.5,
        };
        let mut other = DrawList::new();
        other.push(box_at([0.0, 0.0]));
        other.begin_effects(ombre);
        other.push(box_at([10.0, 0.0]));
        other.end_effects();

        let mut list = DrawList::new();
        list.begin_effects(BLUR);
        list.append_scoped(&other, [0.0, 0.0]);
        list.end_effects();
        assert_eq!(list.instance_effects, vec![BLUR, ombre]);

        let mut list = DrawList::new();
        list.append_scoped(&other, [0.0, 0.0]);
        assert_eq!(list.instance_effects, vec![DrawEffects::default(), ombre]);
    }

    /// Plan test 8: Text and paths name their banks by index; appended into a list that
    /// already holds both, they still name their own.
    #[cfg(feature = "shaper")]
    #[test]
    fn text_and_paths_rebase_into_a_non_empty_list() {
        let (shaper, atlas) = text_fixture();
        let mut list = DrawList::new();
        list.push_shaped_text(&shaper.shape("Hi"), &atlas, [0.0, 0.0], 16.0, 4.0, [1.0; 4]);
        list.push_path_fill(&tri(0.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let (chars, segs) = (list.chars.len() as u32, list.path_segments.len() as u32);
        assert!(chars > 0 && segs > 0);

        let mut other = DrawList::new();
        other.push_shaped_text(&shaper.shape("ok"), &atlas, [5.0, 5.0], 16.0, 4.0, [1.0; 4]);
        other
            .push_path_fill(&tri(50.0, 60.0), [0.5; 4], Elevation::Raised)
            .unwrap();
        list.append_scoped(&other, [10.0, 20.0]);

        match (list.instances[2].kind, other.instances[0].kind) {
            (
                SdfKind::MsdfText { char_start, .. },
                SdfKind::MsdfText {
                    char_start: own, ..
                },
            ) => assert_eq!(char_start, own + chars),
            kinds => panic!("{kinds:?}"),
        }
        match (list.instances[3].kind, other.instances[1].kind) {
            (SdfKind::PathFill { seg_start, .. }, SdfKind::PathFill { seg_start: own, .. }) => {
                assert_eq!(seg_start, own + segs)
            }
            kinds => panic!("{kinds:?}"),
        }

        let (whole, alone) = (list.lower(), other.lower());
        assert_eq!(
            whole.char_buffer[chars as usize..],
            alone.char_buffer[..],
            "the appended run's glyphs are the ones it lowered alone"
        );
        let (path, own) = (whole.draws[3], alone.draws[1]);
        assert_eq!(path.params[1], own.params[1], "the same segment count");
        let rows = 2 * own.params[1] as usize;
        let (pi, oi) = (
            path.params[3].to_bits() as usize,
            own.params[3].to_bits() as usize,
        );
        let mut moved_rows = alone.param_bank[oi..oi + rows].to_vec();
        for row in moved_rows.iter_mut().step_by(2) {
            // Row 0 of a segment is `p0`, `ctrl`; row 1 is `p2`, kind, 0.
            *row = [row[0] + 10.0, row[1] + 20.0, row[2] + 10.0, row[3] + 20.0];
        }
        for row in moved_rows.iter_mut().skip(1).step_by(2) {
            row[0] += 10.0;
            row[1] += 20.0;
        }
        assert_eq!(
            whole.param_bank[pi..pi + rows],
            moved_rows[..],
            "the segment rows it lowered alone, moved by the offset"
        );
    }

    /// The kept pane of tests 9 and 10, in its own coordinates, or recorded
    /// in place moved by `d` with its clips moved by `d + shift`.
    #[cfg(feature = "shaper")]
    fn kept_pane(
        list: &mut DrawList,
        shaper: &crate::font::TextShaper,
        atlas: &FontAtlas,
        d: [f32; 2],
        shift: [f32; 2],
    ) {
        let p = |x: f32, y: f32| [x + d[0], y + d[1]];
        let c = |x: f32, y: f32| [x + d[0] + shift[0], y + d[1] + shift[1]];
        // `pane_one`, moved.
        list.push_clip(c(0.0, 0.0), [100.0, 100.0]);
        list.push(box_at(p(0.0, 0.0)));
        list.push_shaped_text(
            &shaper.shape("Hi"),
            atlas,
            p(10.0, 10.0),
            16.0,
            4.0,
            [1.0; 4],
        );
        list.push_clip_end();
        list.push_line(p(1.0, 2.0), p(90.0, 40.0), 3.0, [1.0, 0.0, 0.0, 1.0]);
        list.push_bezier(
            p(0.0, 0.0),
            p(10.0, 30.0),
            p(40.0, -10.0),
            p(60.0, 20.0),
            2.0,
            [1.0; 4],
        );
        list.push_path_fill(
            &tri(p(10.0, 20.0)[0], p(10.0, 20.0)[1]),
            [1.0; 4],
            Elevation::Flat,
        )
        .unwrap();
        list.push_rotate(SdfRotate::Quarter(1), p(50.0, 50.0));
        list.push(box_at(p(20.0, 30.0)));
        list.push_rotate_end();
    }

    /// Plan test 9: **The equivalence.** Appending the kept pane under an open clip and
    /// effects is recording it in place, moved.
    #[cfg(feature = "shaper")]
    #[test]
    fn a_scoped_append_lowers_to_what_recording_in_place_would_have() {
        let (shaper, atlas) = text_fixture();
        let mut pane = DrawList::new();
        kept_pane(&mut pane, &shaper, &atlas, [0.0, 0.0], [0.0, 0.0]);

        let open = |list: &mut DrawList| {
            list.push_clip([0.0, 0.0], [300.0, 200.0]);
            list.begin_effects(DrawEffects {
                blur_radius: 1.0,
                alpha_ombre: 0.0,
            });
        };
        let close = |list: &mut DrawList| {
            list.end_effects();
            list.push_clip_end();
        };
        let mut scoped = DrawList::new();
        open(&mut scoped);
        scoped.append_scoped(&pane, [40.0, 60.0]);
        close(&mut scoped);
        let mut direct = DrawList::new();
        open(&mut direct);
        kept_pane(&mut direct, &shaper, &atlas, [40.0, 60.0], [0.0, 0.0]);
        close(&mut direct);
        assert_same_list(&scoped, &direct, Some(1e-4));
    }

    /// Plan test 10: Under an open translate, the scoped append equals a router that
    /// records in place and shifts its `push_clip` rects by hand.
    #[cfg(feature = "shaper")]
    #[test]
    fn under_an_open_translate_it_matches_a_router_that_shifts_its_clips() {
        let (shaper, atlas) = text_fixture();
        let mut pane = DrawList::new();
        kept_pane(&mut pane, &shaper, &atlas, [0.0, 0.0], [0.0, 0.0]);

        let open = |list: &mut DrawList| {
            list.push_clip([0.0, 0.0], [300.0, 200.0]);
            list.begin_effects(DrawEffects {
                blur_radius: 1.0,
                alpha_ombre: 0.0,
            });
            list.push_translate(0.0, -120.0);
        };
        let close = |list: &mut DrawList| {
            list.push_translate_end();
            list.end_effects();
            list.push_clip_end();
        };
        let mut scoped = DrawList::new();
        open(&mut scoped);
        scoped.append_scoped(&pane, [40.0, 60.0]);
        close(&mut scoped);
        let mut direct = DrawList::new();
        open(&mut direct);
        kept_pane(&mut direct, &shaper, &atlas, [40.0, 60.0], [0.0, -120.0]);
        close(&mut direct);
        assert_same_list(&scoped, &direct, Some(1e-4));
    }

    /// Plan test 11: A kept list with a scope still open has not resolved it.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(
        expected = "append_scoped from a list with a clip/effect/rotate scope still open"
    )]
    fn appending_a_list_with_an_open_scope_asserts() {
        let mut other = DrawList::new();
        other.push_clip([0.0, 0.0], [10.0, 10.0]);
        other.push(box_at([1.0, 1.0]));
        DrawList::new().append_scoped(&other, [0.0, 0.0]);
    }

    fn boxy(x: f32) -> SdfInstance {
        SdfInstance {
            kind: SdfKind::Box,
            position: [x, 0.0],
            size: [4.0, 4.0],
            color: [1.0; 4],
            anim: 0,
        }
    }

    #[cfg(feature = "shaper")]
    fn text_fixture() -> (crate::font::TextShaper, FontAtlas) {
        let shaper =
            crate::font::TextShaper::new(crate::TEST_FACE.to_vec()).expect("fixture parses");
        let mut atlas = FontAtlas::empty(64, 64, 3);
        for ch in ['H', 'i', 'o', 'k'] {
            let gid = shaper.glyph_id_for_char(ch).unwrap();
            atlas.insert_entry(crate::font::GlyphEntry {
                glyph_id: gid,
                atlas_x: 1,
                atlas_y: 1,
                atlas_w: 48,
                atlas_h: 48,
                layer: 0,
                advance_x: 0.5,
                baseline_row: 36.0,
                px_per_em: 36.9,
                x_margin: 7.2,
            });
        }
        (shaper, atlas)
    }

    #[cfg(feature = "shaper")]
    fn pane_one(list: &mut DrawList, shaper: &crate::font::TextShaper, atlas: &FontAtlas) {
        list.push_clip([0.0, 0.0], [100.0, 100.0]);
        list.push(boxy(0.0));
        list.push_shaped_text(
            &shaper.shape("Hi"),
            atlas,
            [10.0, 10.0],
            16.0,
            4.0,
            [1.0; 4],
        );
        list.push_clip_end();
    }

    #[cfg(feature = "shaper")]
    fn pane_two(list: &mut DrawList, shaper: &crate::font::TextShaper, atlas: &FontAtlas) {
        list.begin_effects(DrawEffects {
            blur_radius: 2.0,
            alpha_ombre: 0.0,
        });
        list.push_fill(boxy(200.0), Elevation::Raised);
        list.push_shaped_text(
            &shaper.shape("ok"),
            atlas,
            [210.0, 10.0],
            16.0,
            4.0,
            [1.0; 4],
        );
        list.end_effects();
    }

    #[cfg(feature = "shaper")]
    fn draw_two_panes(list: &mut DrawList, shaper: &crate::font::TextShaper, atlas: &FontAtlas) {
        pane_one(list, shaper, atlas);
        pane_two(list, shaper, atlas);
    }

    // ── SdfRotate ────────────────────────────────────────────────────────

    #[test]
    fn quarter_turn_matrices_are_bit_exact_integers_never_trig() {
        // The whole point: NO sin/cos call anywhere on this path, so these
        // must be the LITERAL 0.0/1.0/-1.0 values, not "very close to".
        assert_eq!(SdfRotate::Quarter(0).matrix2(), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(SdfRotate::Quarter(1).matrix2(), [0.0, -1.0, 1.0, 0.0]);
        assert_eq!(SdfRotate::Quarter(2).matrix2(), [-1.0, 0.0, 0.0, -1.0]);
        assert_eq!(SdfRotate::Quarter(3).matrix2(), [0.0, 1.0, -1.0, 0.0]);
        // Normalized mod 4, both directions.
        assert_eq!(
            SdfRotate::Quarter(4).matrix2(),
            SdfRotate::Quarter(0).matrix2()
        );
        assert_eq!(
            SdfRotate::Quarter(-1).matrix2(),
            SdfRotate::Quarter(3).matrix2()
        );
        assert_eq!(
            SdfRotate::Quarter(-4).matrix2(),
            SdfRotate::Quarter(0).matrix2()
        );
    }

    #[test]
    fn rotate_rect_maps_a_known_rect_to_the_exact_expected_aabb() {
        // A 40x10 rect at (100,50), rotated 90 degrees about its own center
        // (120,55), becomes a 10x40 rect centered on the same point:
        // top-left (115,35). `assert_eq!` on the floats, not an epsilon —
        // this is exactly the assertion a regression back to trig would
        // fail (cos(PI/2) in f32 is off by ~4.37e-8, which would leak into
        // every one of these coordinates).
        let (pos, size) = rotate_rect(
            [100.0, 50.0],
            [40.0, 10.0],
            SdfRotate::Quarter(1),
            [120.0, 55.0],
        );
        assert_eq!(pos, [115.0, 35.0]);
        assert_eq!(size, [10.0, 40.0]);

        // A full 180 about an off-center pivot (the origin): every corner
        // reflects through it (w/h unchanged — 180 degrees never swaps
        // width/height).
        let (pos, size) = rotate_rect(
            [100.0, 50.0],
            [40.0, 10.0],
            SdfRotate::Quarter(2),
            [0.0, 0.0],
        );
        assert_eq!(pos, [-140.0, -60.0]);
        assert_eq!(size, [40.0, 10.0]);

        // Quarter(0) is a true no-op, bit for bit.
        let (pos, size) = rotate_rect(
            [100.0, 50.0],
            [40.0, 10.0],
            SdfRotate::Quarter(0),
            [120.0, 55.0],
        );
        assert_eq!(pos, [100.0, 50.0]);
        assert_eq!(size, [40.0, 10.0]);
    }

    #[test]
    fn nested_push_rotate_composes_like_gl_push_matrix() {
        // Two nested 90-degree turns about the SAME pivot compose to
        // exactly Quarter(2)'s matrix — still bit-exact, since composing
        // two integer-valued matrices introduces no rounding.
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [40.0, 40.0],
            size: [20.0, 20.0],
            color: [1.0; 4],
            anim: 0,
        });
        list.push_rotate_end();
        // Back to the single outer 90-degree scope.
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        list.push_rotate_end();
        // Stack empty: unrotated.
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });

        let frame = list.lower();
        assert_eq!(frame.draws.len(), 3);

        // Innermost (180 total): xform id 2, param_bank[2..4]. NOTE: xform.x
        // is a plain small integer VALUE (like anim_idx), not a bitcast
        // payload like the Bézier/SlabPC `params[3]` slot — `as u32`, never
        // `.to_bits()`.
        let nested_id = frame.draws[0].xform[0] as u32;
        assert_ne!(nested_id, 0);
        let base = ((nested_id - 1) * 2) as usize;
        let expect180 = SdfRotate::Quarter(2).matrix2();
        assert_eq!(
            frame.param_bank[base], expect180,
            "two nested 90s == one 180, bit-exact"
        );

        // Middle instance: back to the outer 90-degree scope, a DIFFERENT
        // (smaller) transform id than the nested one, and NOT zero.
        let outer_id = frame.draws[1].xform[0] as u32;
        assert_ne!(
            outer_id, 0,
            "still inside the outer push_rotate after the inner pop"
        );
        assert_ne!(
            outer_id, nested_id,
            "popped back to a different scope than the nested one"
        );
        let outer_base = ((outer_id - 1) * 2) as usize;
        assert_eq!(
            frame.param_bank[outer_base],
            SdfRotate::Quarter(1).matrix2()
        );

        // Last instance: both scopes popped, stack empty, no leak.
        assert_eq!(
            frame.draws[2].xform[0], 0.0,
            "transform stack must not leak past its pop"
        );
    }

    /// **A translate scope translates, and does nothing else.**
    ///
    /// Tim, 2026-09-19: *"the transform math should handle a translate only
    /// matrix without skewing."* The concern is exact: [`RotationTransform`] is
    /// a general affine and `sdf_render.wgsl` inverts one by TRANSPOSING its
    /// linear part, which is the inverse only while that part is orthogonal.
    ///
    /// So this asserts the linear part is the identity EXACTLY - not
    /// approximately - which makes the transpose the inverse, makes the shader's
    /// multiply a no-op, and leaves `rel = pixel - [tx, ty]` as the whole of the
    /// transform. Zero skew is then arithmetic rather than tolerance.
    #[test]
    fn a_translate_scope_never_skews() {
        let mut list = DrawList::new();
        list.push_translate(12.5, -40.0);
        let entry = *list.transforms.last().expect("a bank entry");
        list.push_translate_end();

        assert_eq!(
            (entry.a, entry.b, entry.c, entry.d),
            (1.0, 0.0, 0.0, 1.0),
            "the linear part must be EXACTLY the identity: the shader inverts \
             by transposing it, and anything else here is a skew",
        );
        assert_eq!((entry.tx, entry.ty), (12.5, -40.0));
        // The forward transform, which is what the CPU side means by it.
        assert_eq!(entry.apply([100.0, 200.0]), [112.5, 160.0]);
    }

    /// **Nesting cannot introduce a skew either**, which is the half that is not
    /// obvious.
    ///
    /// A translate composed under a rotation leaves the rotation's linear part
    /// untouched - `a' = outer.a * 1 + outer.b * 0` - and moves only `tx`/`ty`.
    /// So the orthogonality the shader relies on survives every arrangement of
    /// the two, which is what makes a scroller inside a rotated pane safe.
    ///
    /// Asserted as `M * transpose(M) == I` exactly, because that IS the property
    /// the shader's inverse rests on, rather than as a list of expected entries
    /// that would only cover the cases someone thought of.
    #[test]
    fn nesting_a_translate_keeps_the_linear_part_orthogonal() {
        let orthogonal = |t: &RotationTransform, what: &str| {
            // M * transpose(M), which must be the identity.
            assert_eq!(
                (
                    t.a * t.a + t.b * t.b,
                    t.a * t.c + t.b * t.d,
                    t.c * t.a + t.d * t.b,
                    t.c * t.c + t.d * t.d,
                ),
                (1.0, 0.0, 0.0, 1.0),
                "{what}: the linear part is no longer orthogonal, so the \
                 shader's transpose is no longer its inverse - see \
                 `sdf_render.wgsl` and `DrawList::push_translate`",
            );
        };

        // translate inside a quarter turn
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        list.push_translate(8.0, -16.0);
        orthogonal(list.transforms.last().unwrap(), "translate inside a rotate");
        list.push_translate_end();
        list.push_rotate_end();

        // a quarter turn inside a translate
        let mut list = DrawList::new();
        list.push_translate(8.0, -16.0);
        list.push_rotate(SdfRotate::Quarter(3), [10.0, 10.0]);
        orthogonal(list.transforms.last().unwrap(), "rotate inside a translate");
        list.push_rotate_end();
        list.push_translate_end();

        // two translates, which must simply add
        let mut list = DrawList::new();
        list.push_translate(8.0, -16.0);
        list.push_translate(2.0, 6.0);
        let entry = *list.transforms.last().unwrap();
        orthogonal(&entry, "translate inside a translate");
        assert_eq!(
            (entry.tx, entry.ty),
            (10.0, -10.0),
            "nested translates add and nothing else happens",
        );
        list.push_translate_end();
        list.push_translate_end();
    }

    /// **The scope tags the instances inside it and nothing outside it** - the
    /// same contract `push_rotate` has, asserted for the new door rather than
    /// assumed from the shared implementation.
    #[test]
    fn a_translate_scope_tags_only_what_is_inside_it() {
        let mut list = DrawList::new();
        list.push(box_at([0.0, 0.0]));
        list.push_translate(0.0, -24.0);
        list.push(box_at([1.0, 1.0]));
        list.push(box_at([2.0, 2.0]));
        list.push_translate_end();
        list.push(box_at([3.0, 3.0]));

        assert_eq!(list.instance_transforms, vec![0, 1, 1, 0]);
    }

    #[test]
    #[should_panic(expected = "unclosed push_rotate")]
    fn lower_asserts_the_rotate_stack_is_empty() {
        // An unmatched push_rotate (missing its push_rotate_end) is exactly
        // the "transform stack leaks" failure mode call out as the classic
        // bug here — catch it at the source instead of silently rotating
        // every subsequent instance in the frame.
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [0.0, 0.0]);
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        let _ = list.lower();
    }

    #[test]
    fn instances_outside_any_push_rotate_scope_carry_no_transform() {
        let mut list = DrawList::new();
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        let frame = list.lower();
        assert_eq!(frame.draws[0].xform, [0.0, 0.0, 0.0, 0.0]);
        assert!(
            frame.param_bank.is_empty(),
            "no push_rotate ever happened -> nothing baked"
        );
    }

    #[test]
    fn node_effect_scope_is_snapshotted_by_children_and_restored_after_pop() {
        let mut list = DrawList::new();
        list.begin_effects(DrawEffects {
            blur_radius: 4.0,
            alpha_ombre: 0.5,
        });
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        list.end_effects();
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [1.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        let frame = list.lower();
        assert_eq!(frame.draws[0].xform, [0.0, 0.0, 4.0, 0.5]);
        assert_eq!(frame.draws[1].xform, [0.0, 0.0, 0.0, 0.0]);
    }
    /// **`translate_from` moves the scissor with the ink.**
    ///
    /// The regression it exists to make unrepresentable: translating a
    /// sub-scene by walking `instances` and adding to `position` leaves each
    /// instance's clip at the sub-scene's own origin, so the ink lands outside
    /// its own bound and vanishes. Nothing downstream reports it - the list is
    /// well formed and the draw call succeeds - so the assertion has to be
    /// here, on the clip, and not on "did it draw".
    #[test]
    fn translating_a_range_moves_each_instances_clip_with_it() {
        let boxy = |x: f32| SdfInstance {
            kind: SdfKind::Box,
            position: [x, 0.0],
            size: [10.0, 10.0],
            color: [1.0; 4],
            anim: 0,
        };

        let mut list = DrawList::new();
        // An UNCLIPPED instance before the range, which must not move at all.
        list.push(boxy(0.0));
        let start = list.instances.len();
        list.push_clip([0.0, 0.0], [100.0, 50.0]);
        list.push(boxy(5.0));
        list.push_clip_end();
        // ...and a clipless one inside the range: it moves, its bound stays
        // unbounded rather than becoming a rect centred on nothing.
        list.push(boxy(7.0));

        list.translate_from(start, 674.0, 114.0);

        assert_eq!(
            list.instances[0].position,
            [0.0, 0.0],
            "before the range, untouched"
        );
        assert!(list.instance_clip(0).is_none(), "and still unbounded");

        assert_eq!(list.instances[start].position, [679.0, 114.0], "ink moved");
        let clip = list.instance_clip(start).expect("it was clipped");
        assert_eq!(clip.min, [674.0, 114.0], "and its scissor moved WITH it");
        assert_eq!(clip.max, [774.0, 164.0]);
        // The instance is inside its own bound after the move - the whole
        // point, and the thing that was false before.
        let i = list.instances[start];
        assert!(
            i.position[0] >= clip.min[0]
                && i.position[1] >= clip.min[1]
                && i.position[0] + i.size[0] <= clip.max[0],
            "the ink must still be inside its scissor: {:?} in {clip:?}",
            i.position
        );

        assert_eq!(list.instances[start + 1].position, [681.0, 114.0]);
        assert!(
            list.instance_clip(start + 1).is_none(),
            "an unbounded clip stays unbounded - translating 1e30 would overflow it into nonsense"
        );
    }

    /// **`translate_from` moves a stroke's control points with its origin.**
    ///
    /// A `BezierStroke` is the one kind whose geometry is not all in
    /// `position`: `c1`, `c2` and `end` are absolute points beside it. Moving
    /// `position` alone left them at the sub-scene's own origin, turning a 6px
    /// dashed corner in the IDE's hi-fi pane into a 674px cubic reaching back
    /// across the window - four slanted streaks per box.
    ///
    /// Asserted on the LOWERED frame as well as the instance, because `lower`
    /// is where `c1`/`c2` go into the param bank and `end` becomes the `size`
    /// slot: a translate that fixed only the instance's own copy would still
    /// hand the shader the old points.
    #[test]
    fn translating_a_range_moves_a_strokes_control_points_with_it() {
        let mut list = DrawList::new();
        let start = list.instances.len();
        list.push_bezier(
            [10.0, 20.0],
            [12.0, 20.0],
            [16.0, 24.0],
            [16.0, 26.0],
            1.0,
            [1.0; 4],
        );

        list.translate_from(start, 674.0, 114.0);

        let SdfKind::BezierStroke { c1, c2, end, .. } = list.instances[start].kind else {
            panic!("the stroke is still a stroke");
        };
        assert_eq!(list.instances[start].position, [684.0, 134.0], "P0 moved");
        assert_eq!(c1, [686.0, 134.0], "C1 moved with it");
        assert_eq!(c2, [690.0, 138.0], "C2 moved with it");
        assert_eq!(end, [690.0, 140.0], "P3 moved with it");

        // The curve's own extent is unchanged - a translate moves a shape, it
        // does not stretch one. This is the property the streak violated: the
        // stroke spanned 674px after a move that should have kept it at 6.
        let span = |points: [[f32; 2]; 4]| {
            let xs = points.map(|p| p[0]);
            let ys = points.map(|p| p[1]);
            [
                xs.iter().copied().fold(f32::MIN, f32::max)
                    - xs.iter().copied().fold(f32::MAX, f32::min),
                ys.iter().copied().fold(f32::MIN, f32::max)
                    - ys.iter().copied().fold(f32::MAX, f32::min),
            ]
        };
        assert_eq!(
            span([list.instances[start].position, c1, c2, end]),
            [6.0, 6.0],
            "a translated stroke is the same size it was"
        );

        let frame = list.lower();
        assert_eq!(frame.draws[0].pos, [684.0, 134.0], "P0 as lowered");
        assert_eq!(
            frame.draws[0].size,
            [690.0, 140.0],
            "P3 rides the size slot"
        );
        let idx = frame.draws[0].params[3].to_bits() as usize;
        assert_eq!(
            frame.param_bank[idx],
            [686.0, 134.0, 690.0, 138.0],
            "C1/C2 as lowered"
        );
    }

    // -- SdfKind::Line - two absolute endpoints, not a bar across the rect --

    /// The `case 3u` body as it stood while a Line was "horizontal across the
    /// rect": centre the pixel on the rect, put A and B at +/- half the width
    /// on the centre line, and subtract HALF the rect's height (the old WGSL
    /// `sd_segment` subtracted its `thickness` argument whole, and its one
    /// caller passed `cmd.size.y * 0.5`).
    ///
    /// Written out here rather than referenced because the point of the test
    /// below is that the two formulas agree; the moment this one is expressed
    /// in terms of the new code it stops being evidence of anything.
    fn legacy_horizontal_line_distance(pos: [f32; 2], size: [f32; 2], px: f32, py: f32) -> f32 {
        let local_x = px - (pos[0] + size[0] * 0.5);
        let local_y = py - (pos[1] + size[1] * 0.5);
        let half_len = size[0] * 0.5;
        // `core::sdf::sd_segment` takes the FULL width and halves it, so
        // passing size.y here subtracts size.y * 0.5 - the old quantity.
        crate::core::sdf::sd_segment(local_x, local_y, -half_len, 0.0, half_len, 0.0, size[1])
    }

    /// **The rect a Line used to be draws the same pixels as the segment it
    /// now is.** A horizontal bar `pos`/`size` is the segment from
    /// `(pos.x, pos.y + h/2)` to `(pos.x + w, pos.y + h/2)` at thickness `h`,
    /// so this samples a grid covering the bar and well past both ends and
    /// requires the two distance fields to agree everywhere - not merely to
    /// agree about which pixels are inside, since the alpha ramp is a
    /// smoothstep over the distance and an edge half a pixel out would still
    /// pass an inside/outside check.
    #[test]
    fn a_line_across_a_rect_is_the_same_field_the_horizontal_bar_was() {
        let pos = [70.0, 170.0];
        let size = [660.0, 2.0];

        let mut list = DrawList::new();
        list.push_line(
            [pos[0], pos[1] + size[1] * 0.5],
            [pos[0] + size[0], pos[1] + size[1] * 0.5],
            size[1],
            [0.8, 0.8, 0.85, 1.0],
        );
        let frame = list.lower();
        let cmd = &frame.draws[0];

        let mut inside = 0;
        let mut samples = 0;
        // Past both ends (x), and past the 1px half-thickness (y), so the cap
        // ends and the falloff are both covered rather than just the middle.
        let mut y = pos[1] - 4.0;
        while y <= pos[1] + size[1] + 4.0 {
            let mut x = pos[0] - 20.0;
            while x <= pos[0] + size[0] + 20.0 {
                let legacy = legacy_horizontal_line_distance(pos, size, x, y);
                let (now, _) = crate::core::sdf::sdf_eval_with_params(cmd, x, y, &frame.param_bank);
                assert!(
                    (now - legacy).abs() < 1e-3,
                    "distance at ({x}, {y}) changed: was {legacy}, now {now}"
                );
                if now < 0.0 {
                    inside += 1;
                }
                samples += 1;
                x += 3.0;
            }
            y += 0.5;
        }
        // The grid has to have actually straddled the shape, or "they agree"
        // would be a statement about two functions that both said "far away".
        assert!(samples > 1000, "{samples} samples");
        assert!(
            inside > 100,
            "only {inside} of {samples} samples landed in the bar"
        );
    }

    /// **A Line lowers like a Bezier minus the control points**: `pos` is A,
    /// `params[1]` the thickness, and the far endpoint rides the aux param
    /// bank because `params` has no room for a second point.
    #[test]
    fn a_lowered_line_puts_its_far_endpoint_in_the_aux_param_bank() {
        let mut list = DrawList::new();
        list.push_line([10.0, 20.0], [90.0, 60.0], 3.0, [1.0; 4]);
        let frame = list.lower();

        assert_eq!(frame.draws.len(), 1);
        assert_eq!(
            frame.draws[0].params[0], DRAW_TYPE_LINE,
            "still case 3, no new draw type"
        );
        assert_eq!(
            frame.draws[0].params[1], 3.0,
            "thickness rides the radius slot"
        );
        assert_eq!(frame.draws[0].pos, [10.0, 20.0], "A is the pos slot");
        let idx = frame.draws[0].params[3].to_bits() as usize;
        assert_eq!(
            frame.param_bank[idx],
            [90.0, 60.0, 0.0, 0.0],
            "B.xy, zw reserved"
        );
    }

    /// **A diagonal is a diagonal.** The endpoints are honoured in both axes,
    /// which the rect encoding could not express at all: under it, `size` was
    /// (length, thickness) and every line came out horizontal.
    #[test]
    fn a_line_between_two_points_is_ink_along_that_line_and_nowhere_else() {
        let (a, b) = ([10.0f32, 10.0], [90.0f32, 90.0]);
        let mut list = DrawList::new();
        list.push_line(a, b, 4.0, [1.0; 4]);
        let frame = list.lower();
        let cmd = &frame.draws[0];
        let d =
            |x: f32, y: f32| crate::core::sdf::sdf_eval_with_params(cmd, x, y, &frame.param_bank).0;

        for t in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let (x, y) = (a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t);
            assert!(d(x, y) < 0.0, "t={t} is on the line: {}", d(x, y));
        }
        // The two corners of the bounding box the diagonal does NOT touch -
        // exactly the pixels a horizontal-bar encoding would have filled.
        assert!(
            d(90.0, 10.0) > 10.0,
            "off-diagonal corner: {}",
            d(90.0, 10.0)
        );
        assert!(
            d(10.0, 90.0) > 10.0,
            "off-diagonal corner: {}",
            d(10.0, 90.0)
        );
        // And past an endpoint, where the segment's cap is.
        assert!(d(0.0, 0.0) > 0.0, "beyond A: {}", d(0.0, 0.0));
        assert!(d(100.0, 100.0) > 0.0, "beyond B: {}", d(100.0, 100.0));
    }

    /// **The diagonal a Line draws is the one a degenerate Bezier drew** - to
    /// within float noise, at 1/24th the per-fragment work. This is the
    /// measurement the encoding change rests on: collinear control points
    /// flatten to collinear sub-segments, so the two agree, and the Bezier
    /// path is spending BEZIER_FLATTEN_STEPS segment evaluations to reach the
    /// answer one closed-form call already gives.
    #[test]
    fn a_line_and_the_collinear_bezier_it_replaces_are_the_same_field() {
        let (a, b) = ([10.0f32, 10.0], [90.0f32, 90.0]);
        let lerp = |t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
        let thickness = 4.0;

        let mut list = DrawList::new();
        list.push_line(a, b, thickness, [1.0; 4]);
        let frame = list.lower();
        let cmd = &frame.draws[0];

        for (x, y) in [
            (50.0, 50.0),
            (45.0, 55.0),
            (30.0, 70.0),
            (20.0, 22.0),
            (88.0, 84.0),
        ] {
            let seg = crate::core::sdf::sdf_eval_with_params(cmd, x, y, &frame.param_bank).0;
            let cubic = crate::core::sdf::sd_cubic_stroke(
                x,
                y,
                a,
                lerp(1.0 / 3.0),
                lerp(2.0 / 3.0),
                b,
                thickness,
            );
            assert!(
                (seg - cubic).abs() < 1e-3,
                "({x}, {y}): segment {seg} vs flattened cubic {cubic}"
            );
        }
    }

    /// **`translate_from` moves a line's far endpoint with its origin** - the
    /// same failure `BezierStroke` had, which is why `SdfKind::translate`'s
    /// match is exhaustive. Asserted on the lowered frame too, because that is
    /// where the endpoint goes into the param bank: a translate that fixed
    /// only the instance's copy would still hand the shader the old point.
    #[test]
    fn translating_a_range_moves_a_lines_far_endpoint_with_it() {
        let mut list = DrawList::new();
        let start = list.instances.len();
        list.push_line([10.0, 20.0], [16.0, 26.0], 1.0, [1.0; 4]);

        list.translate_from(start, 674.0, 114.0);

        let SdfKind::Line { end, thickness } = list.instances[start].kind else {
            panic!("the line is still a line");
        };
        assert_eq!(list.instances[start].position, [684.0, 134.0], "A moved");
        assert_eq!(end, [690.0, 140.0], "B moved with it");
        assert_eq!(
            thickness, 1.0,
            "a translate moves a shape, it does not stretch one"
        );

        let frame = list.lower();
        assert_eq!(frame.draws[0].pos, [684.0, 134.0], "A as lowered");
        let idx = frame.draws[0].params[3].to_bits() as usize;
        assert_eq!(
            frame.param_bank[idx],
            [690.0, 140.0, 0.0, 0.0],
            "B as lowered"
        );
    }

    /// **A rotated instance in a translated range moves by `d`, not by `M*d`.**
    ///
    /// `position` is in the pre-rotation space the instance's transform maps to
    /// the screen, so adding `d` there and leaving the transform alone moves
    /// the ink sideways (`M*d`) about a pivot still standing at the sub-scene's
    /// origin. The corrected transform has to put the SCREEN point exactly `d`
    /// from where it was, which is what this asserts - through
    /// `RotationTransform::apply`, the same forward map the shader inverts.
    ///
    /// Also asserts the copy: an instance BEFORE the range under the same
    /// transform must be unaffected, since a transform is a shared bank entry.
    #[test]
    fn translating_a_range_moves_a_rotated_instances_pivot_with_it() {
        let boxy = |x: f32| SdfInstance {
            kind: SdfKind::Box,
            position: [x, 40.0],
            size: [10.0, 10.0],
            color: [1.0; 4],
            anim: 0,
        };
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        list.push(boxy(20.0));
        let start = list.instances.len();
        list.push(boxy(20.0));
        list.push_rotate_end();

        let before = {
            let id = list.instance_transforms[start];
            list.transforms[(id - 1) as usize].apply(list.instances[start].position)
        };
        list.translate_from(start, 674.0, 114.0);
        let after = {
            let id = list.instance_transforms[start];
            list.transforms[(id - 1) as usize].apply(list.instances[start].position)
        };
        assert_eq!(
            [after[0] - before[0], after[1] - before[1]],
            [674.0, 114.0],
            "on screen, a rotated instance moves by exactly the translation"
        );

        let outside = list.instance_transforms[start - 1];
        assert_ne!(
            outside, list.instance_transforms[start],
            "the range got its own copy"
        );
        assert_eq!(
            list.transforms[(outside - 1) as usize].apply(list.instances[start - 1].position),
            before,
            "the instance before the range, under the same transform, did not move"
        );
    }

    /// Translating past the end is a no-op, not a panic: a host that drew
    /// nothing (an empty sub-scene) still calls this with `start ==  len`.
    #[test]
    fn translating_an_empty_range_is_a_no_op() {
        let mut list = DrawList::new();
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [1.0, 2.0],
            size: [3.0, 4.0],
            color: [1.0; 4],
            anim: 0,
        });
        let start = list.instances.len();
        list.translate_from(start, 50.0, 50.0);
        assert_eq!(list.instances[0].position, [1.0, 2.0]);
    }

    // ── edge markers ─────────────────────────────────────────────────────

    /// A one-cell atlas carrying the numbers the real 48px/6.0 bake produces
    /// for `MARKER_ARROW`, so these tests exercise the arithmetic without a
    /// megabyte of pixels. `tests/marker.rs` asserts the same numbers come out
    /// of the shipped bytes, which is what keeps this stand-in honest.
    fn marker_atlas() -> (FontAtlas, crate::font::ShapedRun) {
        let mut atlas = FontAtlas::empty(400, 1300, 3);
        atlas.insert_entry(crate::font::GlyphEntry {
            glyph_id: 7,
            atlas_x: 251,
            atlas_y: 651,
            atlas_w: 48,
            atlas_h: 48,
            layer: 0,
            advance_x: 0.625,
            baseline_row: 33.45,
            px_per_em: 36.923077,
            x_margin: 12.461538,
        });
        let run = crate::font::ShapedRun {
            glyphs: vec![crate::font::ShapedGlyph {
                glyph_id: 7,
                x_advance: 1280,
                x_offset: 0,
                y_offset: 0,
                cluster: 0,
            }],
            total_advance: 1280,
            units_per_em: 2048,
        };
        (atlas, run)
    }

    /// **The marker's point lands on the anchor**, in the frame the shader
    /// reads — which is the whole claim `push_marker` makes.
    ///
    /// Written as the shader's own mapping (`sdf_render.wgsl` case 8u: the
    /// glyph origin is the pen, the baseline is `baseline_row` down the cell,
    /// and the cell spans the line box) rather than as the method's arithmetic
    /// read back, so the two derivations have to agree rather than one echoing
    /// the other.
    #[test]
    fn a_markers_point_lands_on_its_anchor() {
        let (atlas, run) = marker_atlas();
        let entry = *atlas.get_glyph(7).unwrap();
        for &size in &[6.0f32, 14.0, 48.0] {
            let anchor = [321.0f32, 207.0];
            let mut list = DrawList::new();
            list.push_marker(&run, &atlas, anchor, 0.0, size, 6.0, [1.0; 4])
                .unwrap();
            let inst = list.instances[0];

            // Undo `push_shaped_text`'s left-margin shift to recover the pen.
            let line_h = inst.size[1];
            let pen_x = inst.position[0] + X_MARGIN_FRAC * line_h;
            let baseline_y = inst.position[1] + entry.baseline_row * line_h / entry.atlas_h as f32;
            // The glyph's ink runs x in [0, advance] font units from the pen,
            // and `advance` is what `size` was scaled to mean.
            assert!(
                (pen_x + size - anchor[0]).abs() < 1e-3,
                "size {size}: point x off"
            );
            assert!(
                (baseline_y - anchor[1]).abs() < 1e-3,
                "size {size}: point y off"
            );
            // ...and the ink is inside the rect the shader will shade.
            assert!(
                inst.position[0] <= pen_x,
                "size {size}: ink starts left of the instance"
            );
            assert!(
                inst.position[0] + inst.size[0] >= anchor[0],
                "size {size}: the point is outside the instance rect"
            );
        }
    }

    /// **Hit and draw come from ONE formula** (CLAUDE.md item 5): the rect
    /// `push_marker` returns is [`rotate_rect`] over the instance it pushed, at
    /// the rotation it pushed it under. Recomputed here from the list's own
    /// instance, so a future `push_marker` that estimated its bound instead of
    /// reading it back would fail.
    #[test]
    fn the_returned_rect_is_rotate_rect_over_the_instance_that_was_drawn() {
        let (atlas, run) = marker_atlas();
        let anchor = [140.0f32, 90.0];
        for &angle in &[0.0f32, 0.37, 1.9, -2.6, std::f32::consts::PI, 6.0] {
            let mut list = DrawList::new();
            let got = list
                .push_marker(&run, &atlas, anchor, angle, 20.0, 6.0, [1.0; 4])
                .unwrap();
            let inst = list.instances[0];
            let want = rotate_rect(inst.position, inst.size, SdfRotate::Radians(angle), anchor);
            assert_eq!(got, want, "angle {angle}");
            // The pivot is invariant under its own rotation, so the anchor is
            // inside the bound at every angle — including the ones where the
            // AABB is loosest.
            assert!(
                got.0[0] <= anchor[0] && anchor[0] <= got.0[0] + got.1[0],
                "angle {angle}"
            );
            assert!(
                got.0[1] <= anchor[1] && anchor[1] <= got.0[1] + got.1[1],
                "angle {angle}"
            );
        }
        // Vacuity pin: the bound really does move with the angle, so the
        // equality above is not holding because everything is the same rect.
        let mut a = DrawList::new();
        let mut b = DrawList::new();
        let r0 = a
            .push_marker(&run, &atlas, anchor, 0.0, 20.0, 6.0, [1.0; 4])
            .unwrap();
        let r1 = b
            .push_marker(&run, &atlas, anchor, 1.0, 20.0, 6.0, [1.0; 4])
            .unwrap();
        assert_ne!(r0, r1);
    }

    /// **The transform stack is empty at end of frame**, which is the failure
    /// `lower`'s debug assertion is written against: a `push_marker` that
    /// forgot its `push_rotate_end` would silently rotate everything drawn
    /// after it.
    #[test]
    fn a_marker_leaves_the_transform_stack_as_it_found_it() {
        let (atlas, run) = marker_atlas();
        let mut list = DrawList::new();
        list.push_marker(&run, &atlas, [10.0, 10.0], 0.8, 16.0, 6.0, [1.0; 4])
            .unwrap();
        list.push_marker(&run, &atlas, [40.0, 10.0], -0.8, 16.0, 6.0, [1.0; 4])
            .unwrap();
        // The instance drawn AFTER the markers carries no transform...
        list.push(box_at([0.0, 0.0]));
        let frame = list.lower(); // ...and this does not trip its own assertion.
        assert_eq!(
            frame.draws[0].xform[0], 1.0,
            "first marker under its own scope"
        );
        assert_eq!(
            frame.draws[1].xform[0], 2.0,
            "second marker under its own scope"
        );
        assert_eq!(
            frame.draws[2].xform[0], 0.0,
            "the rotate scope did not leak past the marker"
        );

        // Nested inside someone else's rotation, the marker composes onto it
        // and still restores exactly one level.
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [0.0, 0.0]);
        list.push_marker(&run, &atlas, [10.0, 10.0], 0.5, 16.0, 6.0, [1.0; 4])
            .unwrap();
        list.push(box_at([0.0, 0.0]));
        list.push_rotate_end();
        let frame = list.lower();
        assert_eq!(
            frame.draws[1].xform[0], 1.0,
            "back to the enclosing scope, not to none"
        );
    }

    /// A marker the face or the bake does not carry draws NOTHING and says so.
    /// The placeholder box would be a substitution: this glyph was reached for
    /// by codepoint, not typed by a user.
    #[test]
    fn a_missing_marker_draws_nothing_rather_than_a_box() {
        let (atlas, run) = marker_atlas();
        let one = |glyph_id, x_advance| crate::font::ShapedRun {
            glyphs: vec![crate::font::ShapedGlyph {
                glyph_id,
                x_advance,
                x_offset: 0,
                y_offset: 0,
                cluster: 0,
            }],
            total_advance: x_advance,
            units_per_em: 2048,
        };
        for (label, r, size) in [
            ("the face has no such glyph", one(0, 1280), 16.0),
            ("the bake has no cell for it", one(9, 1280), 16.0),
            ("degenerate size", run.clone(), 0.0),
        ] {
            let mut list = DrawList::new();
            assert_eq!(
                list.push_marker(&r, &atlas, [0.0, 0.0], 0.0, size, 6.0, [1.0; 4]),
                None,
                "{label}"
            );
            assert!(list.is_empty(), "{label}: something was drawn anyway");
            let _ = list.lower(); // and no rotate scope was left open
        }
    }

    #[test]
    #[should_panic(expected = "a marker is ONE glyph")]
    fn a_multi_glyph_run_is_not_a_marker() {
        let (atlas, run) = marker_atlas();
        let mut two = run.clone();
        two.glyphs.push(run.glyphs[0]);
        let mut list = DrawList::new();
        let _ = list.push_marker(&two, &atlas, [0.0, 0.0], 0.0, 16.0, 6.0, [1.0; 4]);
    }

    // ── Filled paths (plan step 5) ───────────────────────────────────────

    /// One instance of every kind that existed before `PathFill`, under a
    /// rotation, a translation, a clip and an effects scope, raised and flat.
    fn every_existing_kind() -> DrawList {
        let mut list = DrawList::new();
        let inst = |kind: SdfKind, position: [f32; 2], size: [f32; 2]| SdfInstance {
            kind,
            position,
            size,
            color: [0.1, 0.2, 0.3, 0.9],
            anim: 2,
        };
        list.push(inst(SdfKind::Box, [1.0, 2.0], [30.0, 40.0]));
        list.push_fill(
            inst(
                SdfKind::RoundedBox { radius: 4.0 },
                [5.0, 6.0],
                [20.0, 10.0],
            ),
            Elevation::Raised,
        );
        list.push_clip([0.0, 0.0], [200.0, 150.0]);
        list.push(inst(
            SdfKind::RoundedBoxPerCorner {
                radii: [1.0, 2.0, 3.0, 4.0],
            },
            [7.0, 8.0],
            [50.0, 60.0],
        ));
        list.push_rotate(SdfRotate::Quarter(1), [50.0, 50.0]);
        list.push(inst(SdfKind::Circle, [9.0, 10.0], [12.0, 14.0]));
        list.push_line([1.0, 1.0], [90.0, 40.0], 3.0, [1.0, 0.0, 0.0, 1.0]);
        list.push_rotate_end();
        list.push_clip_end();
        list.begin_effects(DrawEffects {
            blur_radius: 2.0,
            alpha_ombre: 0.5,
        });
        list.push(inst(
            SdfKind::Outline {
                radius: 3.0,
                thickness: 1.5,
            },
            [11.0, 12.0],
            [40.0, 20.0],
        ));
        list.push_translate(5.0, -3.0);
        list.push_bezier_shadowed(
            [0.0, 0.0],
            [10.0, 30.0],
            [40.0, -10.0],
            [60.0, 20.0],
            2.0,
            [0.0, 1.0, 0.0, 1.0],
        );
        list.push(inst(
            SdfKind::MsdfText {
                char_start: 0,
                char_count: 0,
                px_range: 4.0,
            },
            [13.0, 14.0],
            [80.0, 16.0],
        ));
        list.push_translate_end();
        list.end_effects();
        list
    }

    /// FNV-1a over every byte of a lowered frame.
    fn frame_digest(frame: &SdfFrame) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |bits: u32| {
            for b in bits.to_le_bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        for d in &frame.draws {
            for v in d
                .pos
                .iter()
                .chain(&d.size)
                .chain(&d.color)
                .chain(&d.params)
                .chain(&d.xform)
                .chain(&d.clip)
            {
                eat(v.to_bits());
            }
        }
        for &c in &frame.char_buffer {
            eat(c);
        }
        for row in &frame.param_bank {
            for v in row {
                eat(v.to_bits());
            }
        }
        h
    }

    #[test]
    fn a_list_without_paths_lowers_to_the_same_bytes_as_before_paths() {
        let list = every_existing_kind();
        let mut frame = list.lower();
        assert_eq!(frame.draws.len(), 8);
        // Since the frame cost plan's section 4 each clip also holds the
        // command's bound; the digest is of the frame with the scopes' own
        // clips, which is every byte the digest was recorded over.
        for (d, c) in frame.draws.iter_mut().zip(list.instance_clips()) {
            d.clip = c.to_wire();
        }
        // Recorded at 1ca7dfb, before SdfKind::PathFill existed.
        assert_eq!(
            frame_digest(&frame),
            0xe108_bf90_de64_ed8b,
            "{:#x}",
            frame_digest(&frame)
        );
    }

    /// Linear gradient fills plan, test 5: a list with no gradient lowers
    /// to the bytes it did at e75b676, before gradients existed (the same
    /// digest as the test above).
    #[test]
    fn a_list_without_gradients_lowers_to_the_same_bytes_as_before_gradients() {
        let list = every_existing_kind();
        let mut frame = list.lower();
        for (d, c) in frame.draws.iter_mut().zip(list.instance_clips()) {
            d.clip = c.to_wire();
        }
        assert_eq!(frame_digest(&frame), 0xe108_bf90_de64_ed8b);
        assert!(list.instance_gradients.iter().all(|&g| g == 0));
    }

    fn gradient_box(x: f32, y: f32) -> (SdfInstance, LinearGradient) {
        let inst = SdfInstance {
            kind: SdfKind::RoundedBox { radius: 6.0 },
            position: [x, y],
            size: [80.0, 40.0],
            color: [1.0, 1.0, 1.0, 1.0],
            anim: 0,
        };
        let g = LinearGradient::vertical(
            [x, y],
            [80.0, 40.0],
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        );
        (inst, g)
    }

    /// Two panes, each a plain box and a gradient box, drawn at `at`.
    fn gradient_pane(list: &mut DrawList, at: [f32; 2]) {
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: at,
            size: [10.0, 10.0],
            color: [0.0, 1.0, 0.0, 1.0],
            anim: 0,
        });
        let (inst, g) = gradient_box(at[0] + 20.0, at[1]);
        list.push_fill_gradient(inst, g, Elevation::Flat);
    }

    /// Test 6: splices carry gradients, rebased and moved with their
    /// instances.
    #[test]
    fn spliced_and_moved_gradients_match_drawing_them_in_place() {
        let mut direct = DrawList::new();
        gradient_pane(&mut direct, [0.0, 0.0]);
        gradient_pane(&mut direct, [0.0, 100.0]);

        // append_from of two lists drawn in place.
        let mut a = DrawList::new();
        gradient_pane(&mut a, [0.0, 0.0]);
        let mut b = DrawList::new();
        gradient_pane(&mut b, [0.0, 100.0]);
        let mut composed = DrawList::new();
        composed.append_from(&a);
        composed.append_from(&b);
        assert_eq!(composed.instances, direct.instances);
        assert_eq!(composed.gradients, direct.gradients);
        assert_eq!(composed.instance_gradients, direct.instance_gradients);
        assert_eq!(composed.instance_gradients, vec![0, 1, 0, 2]);

        // append_scoped of one list drawn at the origin, offset.
        let mut scoped = DrawList::new();
        scoped.append_scoped(&a, [0.0, 0.0]);
        scoped.append_scoped(&a, [0.0, 100.0]);
        assert_eq!(scoped.instances, direct.instances);
        assert_eq!(scoped.gradients, direct.gradients);
        assert_eq!(scoped.instance_gradients, direct.instance_gradients);

        // translate_from of the second pane drawn at the origin.
        let mut moved = DrawList::new();
        gradient_pane(&mut moved, [0.0, 0.0]);
        gradient_pane(&mut moved, [0.0, 0.0]);
        moved.translate_from(2, 0.0, 100.0);
        assert_eq!(moved.instances, direct.instances);
        assert_eq!(moved.gradients, direct.gradients);

        // clear empties the bank.
        moved.clear();
        assert!(moved.gradients.is_empty() && moved.instance_gradients.is_empty());
    }

    /// Test 7: a kind that takes no gradient is refused in debug builds.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "takes no gradient"))]
    fn a_gradient_on_an_outline_is_refused() {
        let mut list = DrawList::new();
        let (_, g) = gradient_box(0.0, 0.0);
        list.push_fill_gradient(
            SdfInstance {
                kind: SdfKind::Outline {
                    radius: 4.0,
                    thickness: 2.0,
                },
                position: [0.0, 0.0],
                size: [80.0, 40.0],
                color: [1.0; 4],
                anim: 0,
            },
            g,
            Elevation::Flat,
        );
        // Release builds draw the plain fill and keep no gradient.
        assert_eq!(list.instance_gradients, vec![0]);
    }

    fn tri(x: f32, y: f32) -> Path {
        PathBuilder::new()
            .move_to([x, y])
            .quad_to([x + 20.0, y - 10.0], [x + 40.0, y])
            .line_to([x + 20.0, y + 30.0])
            .build()
            .unwrap()
    }

    #[test]
    fn a_path_lowers_its_segments_after_the_transform_bank() {
        let mut list = DrawList::new();
        list.push_rotate(SdfRotate::Quarter(1), [0.0, 0.0]);
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        list.push_rotate_end();
        list.push_path_fill(&tri(10.0, 20.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let segs = list.path_segments().to_vec();
        let n = segs.len();
        assert!(n >= 3);
        let frame = list.lower();
        let cmd = frame.draws[1];
        assert_eq!(cmd.params[0], DRAW_TYPE_PATH_FILL);
        assert_eq!(cmd.params[1], n as f32);
        assert_eq!(cmd.params[2], 0.0);
        let idx = cmd.params[3].to_bits() as usize;
        assert_eq!(idx, 2, "after the one transform's two rows");
        assert_eq!(frame.param_bank.len(), 2 + 2 * n);
        for (i, s) in segs.iter().enumerate() {
            assert_eq!(frame.param_bank[idx + 2 * i], s.to_rows()[0]);
            assert_eq!(frame.param_bank[idx + 2 * i + 1], s.to_rows()[1]);
        }
        // The control-hull bound of the LOWERED segments: the quad is split
        // at its extremum (y = 15), so its controls no longer reach y = 10.
        assert_eq!(cmd.pos, [10.0, 15.0]);
        assert_eq!(cmd.size, [40.0, 35.0]);
    }

    #[test]
    fn a_path_carries_the_scopes_a_box_would() {
        let mut list = DrawList::new();
        list.push_clip([5.0, 5.0], [100.0, 80.0]);
        list.begin_effects(DrawEffects {
            blur_radius: 2.0,
            alpha_ombre: 0.25,
        });
        list.push_rotate(SdfRotate::Radians(0.3), [40.0, 40.0]);
        list.push_translate(3.0, 4.0);
        list.push(SdfInstance {
            kind: SdfKind::Box,
            position: [0.0, 0.0],
            size: [1.0, 1.0],
            color: [1.0; 4],
            anim: 0,
        });
        list.push_path_fill(&tri(10.0, 20.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        list.push_translate_end();
        list.push_rotate_end();
        list.end_effects();
        list.push_clip_end();
        list.push_path_fill(&tri(10.0, 20.0), [1.0; 4], Elevation::Raised)
            .unwrap();
        let frame = list.lower();
        let (boxed, path, raised) = (frame.draws[0], frame.draws[1], frame.draws[2]);
        assert_eq!(path.xform, boxed.xform);
        assert_eq!(list.instance_clip(1), list.instance_clip(0));
        assert_ne!(path.xform[0], 0.0);
        assert_eq!(path.xform[1], 0.0);
        assert_eq!(raised.xform[1], XFORM_RAISED);
        assert_eq!(list.instance_clip(2), None);
        assert_eq!(
            raised.clip,
            folded(SdfDrawCmd::NO_CLIP, &raised, &frame.param_bank)
        );
    }

    #[test]
    fn translate_from_moves_path_segments_and_bound_once() {
        let mut list = DrawList::new();
        list.push_path_fill(&tri(0.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let first = list.path_segments().len();
        list.push_path_fill(&tri(100.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        list.push_path_fill(&tri(200.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let before = list.path_segments().to_vec();
        list.translate_from(1, 7.0, -2.0);
        let after = list.path_segments();
        assert_eq!(after[..first], before[..first], "the first path stays");
        for (a, b) in after[first..].iter().zip(&before[first..]) {
            let mut moved = *b;
            moved.translate(7.0, -2.0);
            assert_eq!(*a, moved);
        }
        assert_eq!(list.instances[0].position, [0.0, 5.0]);
        assert_eq!(list.instances[1].position, [107.0, 3.0]);
        assert_eq!(list.instances[2].position, [207.0, 3.0]);
        // Lowered: the moved list equals one built at the moved spot.
        let mut direct = DrawList::new();
        direct
            .push_path_fill(&tri(107.0, 8.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let (moved, direct) = (list.lower(), direct.lower());
        let (m, d) = (moved.draws[1], direct.draws[0]);
        assert_eq!((m.pos, m.size, m.params[1]), (d.pos, d.size, d.params[1]));
        let (mi, di) = (
            m.params[3].to_bits() as usize,
            d.params[3].to_bits() as usize,
        );
        let rows = 2 * d.params[1] as usize;
        assert_eq!(
            moved.param_bank[mi..mi + rows],
            direct.param_bank[di..di + rows]
        );
    }

    #[test]
    fn append_from_rebases_seg_start() {
        let mut a = DrawList::new();
        a.push_path_fill(&tri(0.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let mut b = DrawList::new();
        b.push_path_fill(&tri(50.0, 60.0), [0.5; 4], Elevation::Raised)
            .unwrap();
        let mut composed = a.clone();
        composed.append_from(&b);
        let mut direct = DrawList::new();
        direct
            .push_path_fill(&tri(0.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        direct
            .push_path_fill(&tri(50.0, 60.0), [0.5; 4], Elevation::Raised)
            .unwrap();
        assert_eq!(composed.instances, direct.instances);
        let (x, y) = (composed.lower(), direct.lower());
        assert_eq!(x.draws, y.draws);
        assert_eq!(x.param_bank, y.param_bank);
    }

    #[test]
    fn a_refused_path_leaves_the_list_unchanged() {
        let mut big = PathBuilder::new();
        big.move_to([0.0, 0.0]);
        for i in 1..300 {
            big.line_to([i as f32, (i % 2) as f32 * 10.0]);
        }
        let big = big.build().unwrap();
        let mut list = DrawList::new();
        list.push_path_fill(&tri(0.0, 10.0), [1.0; 4], Elevation::Flat)
            .unwrap();
        let (instances, segments) = (list.instances.len(), list.path_segments().len());
        let err = list.push_path_fill(&big, [1.0; 4], Elevation::Flat);
        assert!(matches!(
            err,
            Err(PathError::TooManySegments { max: 256, .. })
        ));
        assert_eq!(list.instances.len(), instances);
        assert_eq!(list.path_segments().len(), segments);
        assert_eq!(list.instance_clips().len(), instances);
        list.clear();
        assert!(list.path_segments().is_empty());
    }

    #[test]
    fn paths_past_the_bank_capacity_lower_with_no_segments() {
        // A 200-segment polygon: 400 rows each, so ten fit in 4096 rows and
        // the eleventh and twelfth do not.
        let mut b = PathBuilder::new();
        for i in 0..200 {
            let a = i as f32 / 200.0 * std::f32::consts::TAU;
            let p = [50.0 + 40.0 * a.cos(), 50.0 + 40.0 * a.sin()];
            if i == 0 {
                b.move_to(p);
            } else {
                b.line_to(p);
            }
        }
        let poly = b.build().unwrap();
        let mut list = DrawList::new();
        for _ in 0..12 {
            list.push_path_fill(&poly, [1.0; 4], Elevation::Flat)
                .unwrap();
        }
        list.push_line([0.0, 0.0], [5.0, 5.0], 1.0, [1.0; 4]);
        let frame = list.lower();
        for (i, cmd) in frame.draws[..12].iter().enumerate() {
            let want = if i < 10 { 200.0 } else { 0.0 };
            assert_eq!(cmd.params[1], want, "path {i}");
        }
        assert_eq!(frame.draws[9].params[3].to_bits(), 9 * 400);
        // The line after them keeps today's behaviour: its endpoint is
        // appended (past capacity, so the upload truncates it).
        assert_eq!(frame.param_bank.len(), 4000 + 1);
        let first = list.path_segments()[0].to_rows();
        assert_eq!(frame.param_bank[0], first[0]);
    }
}
