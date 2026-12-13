//! **Screen tiles** (frame cost plan, `docs/design/20261212_01_FRAME_COST_PLAN.md`,
//! section 6): each frame's commands binned into square tiles of `T` pixels,
//! so the fragment shader loops only over the commands that can reach its
//! tile, in their order, and does for each exactly what it did before.
//!
//! The bins are one array of words, appended to the param bank's storage
//! after its [`PARAM_BANK_CAPACITY`] rows (so the shader binds no new
//! buffer). Each word is a whole number stored as an `f32` (exact below
//! 2^24; every word here is below 2^21), read back with `u32(f)`: a bitcast
//! would store small integers as denormal floats, which a GPU may flush.
//! Word layout, from the array's first word:
//!
//! ```text
//! [0] grid_w   tiles across
//! [1] grid_h   tiles down
//! [2 + 2t]     where tile t's list starts, in words from the array's start
//! [3 + 2t]     how many commands tile t's list holds
//! ...          the lists: command indices, each list in draw order
//! ```
//!
//! A command lands in every tile its clip can reach. Its clip is tested
//! against the pixel after the lo-fi distortion, which moves a pixel by at
//! most the distortion amount on each axis, and the shader finds its tile
//! from the undistorted pixel; so the clip is grown by that amount and by
//! one pixel for rounding before it is binned.

use crate::core::sdf::{PARAM_BANK_CAPACITY, SdfDrawCmd};

/// The tile edge a renderer starts with (`GpuSdfRenderer::set_tile_px`).
pub(crate) const DEFAULT_TILE_PX: u32 = 32;

/// The largest tile edge tried when a frame's bins do not fit at the one
/// asked for (each try doubles it). Past it, the frame is drawn untiled.
pub(crate) const MAX_TILE_PX: u32 = 256;

/// The words the bins may take (4 MiB of `f32`): the param bank buffer's
/// tail.
pub(crate) const TILE_WORDS: usize = 1 << 20;

/// The param bank row the bins start at.
pub(crate) const TILE_ROW: u32 = PARAM_BANK_CAPACITY as u32;

/// A frame's bins: the tile edge used and the words to upload.
#[derive(Debug)]
pub(crate) struct Bins {
    pub tile_px: u32,
    pub words: Vec<f32>,
}

/// Bin `draws` for a `width` x `height` target at `scale` pixels per unit
/// (the shader uses `max(scale, 1)`), with lo-fi distortion of up to `lofi`
/// units, trying `tile_px` and then each doubling up to [`MAX_TILE_PX`].
/// `None` when `tile_px` is 0 or no tile edge fits (the frame is drawn
/// untiled).
pub(crate) fn bin(
    draws: &[SdfDrawCmd],
    width: u32,
    height: u32,
    scale: f32,
    lofi: f32,
    tile_px: u32,
) -> Option<Bins> {
    if tile_px == 0 || width == 0 || height == 0 {
        return None;
    }
    let s = scale.max(1.0);
    let grow = lofi.max(0.0);
    // Each command's clip in pixels, grown: [x0, y0, x1, y1].
    let rects: Vec<Option<[f32; 4]>> = draws
        .iter()
        .map(|d| {
            let c = d.clip;
            if c.iter().any(|v| v.is_nan()) {
                // The shader's reject compares false against NaN, so such a
                // clip may reject nothing: every tile.
                return Some([f32::MIN, f32::MIN, f32::MAX, f32::MAX]);
            }
            if !(c[0] < c[2] && c[1] < c[3]) {
                return None; // empty: no pixel passes its test
            }
            Some([
                (c[0] - grow) * s - 1.0,
                (c[1] - grow) * s - 1.0,
                (c[2] + grow) * s + 1.0,
                (c[3] + grow) * s + 1.0,
            ])
        })
        .collect();
    let mut t = tile_px;
    while t <= MAX_TILE_PX {
        if let Some(words) = bin_at(&rects, width, height, t) {
            return Some(Bins { tile_px: t, words });
        }
        t *= 2;
    }
    None
}

/// The tile range `[lo, hi]` a pixel span reaches on a grid of `n` tiles of
/// `t` pixels, or `None` when it misses the grid.
fn span(lo: f32, hi: f32, t: f32, n: u32) -> Option<(u32, u32)> {
    let a = (lo / t).floor();
    let b = (hi / t).floor();
    if b < 0.0 || a >= n as f32 {
        return None;
    }
    Some((a.max(0.0) as u32, b.min((n - 1) as f32) as u32))
}

type Span = Option<((u32, u32), (u32, u32))>;

fn bin_at(rects: &[Option<[f32; 4]>], width: u32, height: u32, t: u32) -> Option<Vec<f32>> {
    let gw = width.div_ceil(t);
    let gh = height.div_ceil(t);
    let tiles = (gw * gh) as usize;
    let head = 2 + 2 * tiles;
    if head > TILE_WORDS {
        return None;
    }
    let tf = t as f32;
    // Count, then place: two passes keep each list in draw order.
    let mut counts = vec![0u32; tiles];
    let mut spans: Vec<Span> = Vec::with_capacity(rects.len());
    let mut total = 0usize;
    for r in rects {
        let s = r.and_then(|r| Some((span(r[0], r[2], tf, gw)?, span(r[1], r[3], tf, gh)?)));
        if let Some(((x0, x1), (y0, y1))) = s {
            total += ((x1 - x0 + 1) * (y1 - y0 + 1)) as usize;
            if head + total > TILE_WORDS {
                return None;
            }
            for y in y0..=y1 {
                for x in x0..=x1 {
                    counts[(y * gw + x) as usize] += 1;
                }
            }
        }
        spans.push(s);
    }
    let mut words = vec![0f32; head + total];
    words[0] = gw as f32;
    words[1] = gh as f32;
    let mut next = vec![0usize; tiles];
    let mut at = head;
    for (k, &c) in counts.iter().enumerate() {
        words[2 + 2 * k] = at as f32;
        words[3 + 2 * k] = c as f32;
        next[k] = at;
        at += c as usize;
    }
    for (i, s) in spans.iter().enumerate() {
        if let Some(((x0, x1), (y0, y1))) = *s {
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let k = (y * gw + x) as usize;
                    words[next[k]] = i as f32;
                    next[k] += 1;
                }
            }
        }
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(clip: [f32; 4]) -> SdfDrawCmd {
        SdfDrawCmd {
            pos: [0.0; 2],
            size: [0.0; 2],
            color: [1.0; 4],
            params: [0.0; 4],
            xform: [0.0; 4],
            clip,
        }
    }

    /// Tile `(x, y)`'s list, read the way the shader reads it.
    fn list(b: &Bins, x: u32, y: u32) -> Vec<u32> {
        let w = &b.words;
        let gw = w[0] as u32;
        let t = (y * gw + x) as usize;
        let at = w[2 + 2 * t] as usize;
        let n = w[3 + 2 * t] as usize;
        w[at..at + n].iter().map(|&v| v as u32).collect()
    }

    /// The shader's tile for the pixel whose centre is `(px, py)`.
    fn tile_of(px: u32, py: u32, s: f32, t: u32) -> (u32, u32) {
        let uv = [(px as f32 + 0.5) / s, (py as f32 + 0.5) / s];
        (
            (uv[0] * s / t as f32).floor() as u32,
            (uv[1] * s / t as f32).floor() as u32,
        )
    }

    #[test]
    fn the_header_and_lists_are_laid_out_as_documented() {
        let draws = [
            cmd([0.0, 0.0, 10.0, 10.0]),
            cmd([20.0, 0.0, 40.0, 10.0]),
            cmd([0.0, 0.0, 40.0, 40.0]),
        ];
        let b = bin(&draws, 40, 40, 1.0, 0.0, 16).unwrap();
        assert_eq!(b.tile_px, 16);
        assert_eq!((b.words[0], b.words[1]), (3.0, 3.0));
        assert_eq!(list(&b, 0, 0), vec![0, 2]);
        assert_eq!(list(&b, 1, 0), vec![1, 2]);
        assert_eq!(list(&b, 2, 2), vec![2]);
        // The lists start right after the header, in tile order.
        assert_eq!(b.words[2], (2 + 2 * 9) as f32);
    }

    #[test]
    fn untiled_when_asked_for_none_or_the_target_is_empty() {
        let draws = [cmd([0.0, 0.0, 10.0, 10.0])];
        assert!(bin(&draws, 40, 40, 1.0, 0.0, 0).is_none());
        assert!(bin(&draws, 0, 40, 1.0, 0.0, 16).is_none());
    }

    #[test]
    fn a_nan_clip_is_in_every_tile_and_an_empty_one_in_none() {
        let draws = [
            cmd([f32::NAN, 0.0, 10.0, 10.0]),
            cmd([5.0, 5.0, 5.0, 9.0]),
            cmd([-50.0, -50.0, -10.0, -10.0]),
        ];
        let b = bin(&draws, 64, 48, 1.0, 0.0, 16).unwrap();
        for y in 0..3 {
            for x in 0..4 {
                assert_eq!(list(&b, x, y), vec![0], "tile {x},{y}");
            }
        }
    }

    #[test]
    fn a_tile_that_does_not_fit_doubles_until_it_does() {
        // 2^20 words do not hold a 4096 x 4096 grid of 1-pixel tiles' header,
        // nor 2-pixel tiles' with one full-screen command in each.
        let draws = [cmd([0.0, 0.0, 1e6, 1e6])];
        let b = bin(&draws, 4096, 4096, 1.0, 0.0, 1).unwrap();
        assert_eq!(b.tile_px, 8);
        assert!(b.words.len() <= TILE_WORDS);
        // Past MAX_TILE_PX nothing is tried.
        assert!(bin(&draws, 1 << 20, 1 << 20, 1.0, 0.0, 256).is_none());
    }

    #[test]
    fn lofi_and_scale_grow_the_binned_rect() {
        let draws = [cmd([10.0, 10.0, 11.0, 11.0])];
        // At scale 2 the clip covers pixels 20..22; grown by 1 px: 19..23.
        let b = bin(&draws, 64, 64, 2.0, 0.0, 16).unwrap();
        assert_eq!(list(&b, 1, 1), vec![0]);
        assert_eq!(list(&b, 0, 0), Vec::<u32>::new());
        // Lo-fi of 3 units moves it by 6 px more each way: 13..29.
        let b = bin(&draws, 64, 64, 2.0, 3.0, 16).unwrap();
        assert_eq!(list(&b, 0, 0), vec![0]);
        assert_eq!(list(&b, 1, 1), vec![0]);
    }

    /// For random commands and scales, every command whose clip test passes
    /// at a pixel (no lo-fi) is in that pixel's tile list, and the list
    /// keeps draw order, so the shader visits the same commands in the same
    /// order as the untiled loop, minus ones whose test fails anyway.
    #[test]
    fn every_command_that_passes_at_a_pixel_is_in_its_tile_in_order() {
        let mut seed = 0x2545_f491_u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        for case in 0..12 {
            let (w, h) = (97 + case * 13, 61 + case * 7);
            let s = [1.0, 1.5, 2.0, 2.8125][case as usize % 4];
            let t = [16, 32][case as usize % 2];
            let dw = w as f32 / s;
            let dh = h as f32 / s;
            let draws: Vec<SdfDrawCmd> = (0..40)
                .map(|_| {
                    let x0 = rnd() * dw * 1.2 - dw * 0.1;
                    let y0 = rnd() * dh * 1.2 - dh * 0.1;
                    let x1 = x0 + rnd() * dw * 0.5;
                    let y1 = y0 + rnd() * dh * 0.5;
                    cmd([x0, y0, x1, y1])
                })
                .collect();
            let b = bin(&draws, w, h, s, 0.0, t).unwrap();
            for py in 0..h {
                for px in 0..w {
                    let p = [(px as f32 + 0.5) / s, (py as f32 + 0.5) / s];
                    let pass: Vec<u32> = draws
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| {
                            let c = d.clip;
                            !(p[0] < c[0] || p[0] >= c[2] || p[1] < c[1] || p[1] >= c[3])
                        })
                        .map(|(i, _)| i as u32)
                        .collect();
                    let (tx, ty) = tile_of(px, py, s, b.tile_px);
                    let l = list(&b, tx, ty);
                    assert!(l.windows(2).all(|p| p[0] < p[1]), "case {case}: order");
                    for i in pass {
                        assert!(l.contains(&i), "case {case}: pixel {px},{py} misses {i}");
                    }
                }
            }
        }
    }
}
