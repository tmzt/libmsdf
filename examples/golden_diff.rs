//! Compare two directories of PNG renders pixel for pixel, for the frame
//! cost plan's checks (`docs/design/20261212_01_FRAME_COST_PLAN.md`, steps 2
//! to 5): every `*.png` under `<baseline>` against the file at the same
//! relative path under `<candidate>`.
//!
//! `cargo run --release --example golden_diff -- <baseline dir> <candidate dir>`
//!
//! Prints one line per image (differing pixels and the largest difference in
//! any channel, out of 255) and a total, and exits with status 1 if any
//! pixel differs or any image is missing or a different size.

use std::path::{Path, PathBuf};

fn pngs(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            pngs(root, &p, out);
        } else if p.extension().is_some_and(|e| e == "png") {
            out.push(p.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

fn read(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).ok()?));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .chunks(3)
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        _ => return None,
    };
    Some((info.width, info.height, rgba))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [a, b] = args.as_slice() else {
        eprintln!("usage: golden_diff <baseline dir> <candidate dir>");
        std::process::exit(2);
    };
    let (a, b) = (Path::new(a), Path::new(b));
    let mut files = Vec::new();
    pngs(a, a, &mut files);
    if files.is_empty() {
        eprintln!("no PNGs under {}", a.display());
        std::process::exit(2);
    }
    let (mut bad, mut total_px) = (0usize, 0u64);
    for rel in &files {
        let Some((w0, h0, p0)) = read(&a.join(rel)) else {
            println!("UNREADABLE {}", rel.display());
            bad += 1;
            continue;
        };
        let Some((w1, h1, p1)) = read(&b.join(rel)) else {
            println!("MISSING    {}", rel.display());
            bad += 1;
            continue;
        };
        if (w0, h0) != (w1, h1) {
            println!("SIZE       {} ({w0}x{h0} vs {w1}x{h1})", rel.display());
            bad += 1;
            continue;
        }
        let mut differing = 0u64;
        let mut max = 0u8;
        for (x, y) in p0.chunks(4).zip(p1.chunks(4)) {
            if x != y {
                differing += 1;
                for k in 0..4 {
                    max = max.max(x[k].abs_diff(y[k]));
                }
            }
        }
        total_px += (w0 as u64) * (h0 as u64);
        if differing > 0 {
            bad += 1;
            println!(
                "DIFFER     {} ({differing} pixels, max {max}/255)",
                rel.display()
            );
        } else {
            println!("same       {}", rel.display());
        }
    }
    println!(
        "{} images, {:.1} M pixels compared, {bad} differ or are missing",
        files.len(),
        total_px as f64 / 1e6
    );
    if bad > 0 {
        std::process::exit(1);
    }
}
