//! Print the frame cost plan's model (`docs/design/20261212_01_FRAME_COST_PLAN.md`,
//! section 2) for one or more frame dumps ([`libmsdf::drawlist::FrameDump`]).
//!
//! `cargo run --release --example frame_cost -- <dump>...`
//!
//! For each dump, in units of fragment work over the whole target:
//!
//! - **visits**: commands looked at per pixel, summed over the target (today
//!   every pixel looks at every command: `commands x W x H`);
//! - **evals**: shape evaluations, one per command per pixel inside its clip,
//!   times its loop length (path fill: segments; cubic stroke: 24; text run:
//!   glyphs, inside its vertical band only);
//! - **in bounds**: the same, inside each command's conservative bounds as
//!   well (estimated here from its position, size and margins; once lowering
//!   folds the bounds into the clip, `evals` is this figure);
//! - **tiles T**: the evaluations and visits if every pixel of every T x T
//!   tile a command's bounds touch evaluated it (plan section 6).
//!
//! Times are at the plan's 1.17 G evaluations a second (the Galaxy S23's
//! figure from section 2), before visits.

use libmsdf::core::sdf::SdfDrawCmd;
use libmsdf::drawlist::FrameDump;

const S23_EVALS_PER_S: f64 = 1.17e9;

#[derive(Default, Clone, Copy)]
struct Cost {
    cmds: usize,
    empty: usize,
    texts: usize,
    glyphs: usize,
    paths: usize,
    segments: usize,
    visits: f64,
    evals: f64,
    bounds: f64,
    tile_evals: [f64; 2],
    tile_visits: [f64; 2],
}

const TILES: [f32; 2] = [16.0, 32.0];

/// The command's loop length: what one evaluation at one pixel costs.
fn factor(d: &SdfDrawCmd) -> f64 {
    match d.params[0] as u32 {
        4 | 8 => (d.params[3].to_bits() & 0xFFFF) as f64,
        10 => 24.0,
        12 => d.params[1].max(0.0) as f64,
        _ => 1.0,
    }
}

/// A conservative bound in draw-list units, `[x0, y0, x1, y1]`, estimated
/// from the command alone (the param bank gives a line's far end and a
/// cubic's controls).
fn estimate_bounds(d: &SdfDrawCmd, params: &[[f32; 4]]) -> [f32; 4] {
    let ty = d.params[0] as u32;
    let idx = d.params[3].to_bits() as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (
        d.pos[0],
        d.pos[1],
        d.pos[0] + d.size[0],
        d.pos[1] + d.size[1],
    );
    let mut grow = 1.0 + 3.0 * d.xform[2].max(0.0);
    match ty {
        3 => {
            let b = params.get(idx).map(|r| [r[0], r[1]]).unwrap_or(d.pos);
            x0 = d.pos[0].min(b[0]);
            x1 = d.pos[0].max(b[0]);
            y0 = d.pos[1].min(b[1]);
            y1 = d.pos[1].max(b[1]);
            grow += d.params[1] * 0.5;
        }
        9 => grow += d.params[2] * 0.5,
        10 => {
            let c = params
                .get(idx)
                .copied()
                .unwrap_or([d.pos[0], d.pos[1], d.size[0], d.size[1]]);
            x0 = d.pos[0].min(d.size[0]).min(c[0]).min(c[2]);
            x1 = d.pos[0].max(d.size[0]).max(c[0]).max(c[2]);
            y0 = d.pos[1].min(d.size[1]).min(c[1]).min(c[3]);
            y1 = d.pos[1].max(d.size[1]).max(c[1]).max(c[3]);
            grow += d.params[1].max(1.0);
        }
        4 | 8 => grow += 4.0,
        _ => {}
    }
    if d.xform[1] >= 0.5 {
        grow += 8.0;
    }
    if d.xform[0] != 0.0 {
        // Rotated: the box of the bound's circumscribed circle.
        let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
        let r = ((x1 - x0).hypot(y1 - y0)) * 0.5;
        let k = d.xform[0] as usize;
        let t = params.get(k * 2 - 1).copied().unwrap_or([0.0; 4]);
        let m = params
            .get(k * 2 - 2)
            .copied()
            .unwrap_or([1.0, 0.0, 0.0, 1.0]);
        let (sx, sy) = (m[0] * cx + m[1] * cy + t[0], m[2] * cx + m[3] * cy + t[1]);
        return [sx - r - grow, sy - r - grow, sx + r + grow, sy + r + grow];
    }
    [x0 - grow, y0 - grow, x1 + grow, y1 + grow]
}

fn intersect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

fn area(r: [f32; 4]) -> f64 {
    ((r[2] - r[0]).max(0.0) as f64) * ((r[3] - r[1]).max(0.0) as f64)
}

fn cost(dump: &FrameDump) -> Cost {
    let s = dump.scale.max(1e-6);
    let (w, h) = (dump.width as f32, dump.height as f32);
    let target = [0.0, 0.0, w, h];
    let px = |r: [f32; 4]| [r[0] * s, r[1] * s, r[2] * s, r[3] * s];
    let mut c = Cost::default();
    for d in &dump.frame.draws {
        let f = factor(d);
        let ty = d.params[0] as u32;
        c.cmds += 1;
        if ty == 4 || ty == 8 {
            c.texts += 1;
            c.glyphs += f as usize;
        }
        if ty == 12 {
            c.paths += 1;
            c.segments += f as usize;
        }
        c.visits += (w as f64) * (h as f64);
        let clip = intersect(px(d.clip), target);
        let today = if ty == 4 || ty == 8 {
            let band = [
                clip[0],
                (d.pos[1] - 4.0) * s,
                clip[2],
                (d.pos[1] + d.size[1] + 4.0) * s,
            ];
            area(intersect(clip, band))
        } else {
            area(clip)
        };
        c.evals += today * f;
        let inb = intersect(clip, px(estimate_bounds(d, &dump.frame.param_bank)));
        let a = area(inb);
        if a == 0.0 {
            c.empty += 1;
            continue;
        }
        c.bounds += a * f;
        for (k, t) in TILES.iter().enumerate() {
            let tx = ((inb[2] / t).ceil() - (inb[0] / t).floor()).max(0.0) as f64;
            let ty = ((inb[3] / t).ceil() - (inb[1] / t).floor()).max(0.0) as f64;
            let tiled = tx * ty * (*t as f64) * (*t as f64);
            c.tile_evals[k] += tiled * f;
            c.tile_visits[k] += tiled;
        }
    }
    c
}

fn ms(evals: f64) -> f64 {
    evals / S23_EVALS_PER_S * 1e3
}

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: frame_cost <dump>...");
        std::process::exit(2);
    }
    println!(
        "| Dump | Size | Commands | Empty in bounds | Text runs / glyphs | Paths / segments | Visits (G) | Evals (G) | In bounds (G) | Tiles 16: evals / visits (G) | Tiles 32: evals / visits (G) | S23 model ms: today / in bounds / T16 / T32 |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for path in &paths {
        let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let dump = FrameDump::from_bytes(&bytes).unwrap_or_else(|e| panic!("{path}: {e}"));
        let c = cost(&dump);
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!(
            "| {name} | {} x {} @ {} | {} | {} | {} / {} | {} / {} | {:.3} | {:.3} | {:.4} | {:.4} / {:.4} | {:.4} / {:.4} | {:.0} / {:.1} / {:.1} / {:.1} |",
            dump.width,
            dump.height,
            dump.scale,
            c.cmds,
            c.empty,
            c.texts,
            c.glyphs,
            c.paths,
            c.segments,
            c.visits / 1e9,
            c.evals / 1e9,
            c.bounds / 1e9,
            c.tile_evals[0] / 1e9,
            c.tile_visits[0] / 1e9,
            c.tile_evals[1] / 1e9,
            c.tile_visits[1] / 1e9,
            ms(c.evals),
            ms(c.bounds),
            ms(c.tile_evals[0]),
            ms(c.tile_evals[1]),
        );
    }
}
