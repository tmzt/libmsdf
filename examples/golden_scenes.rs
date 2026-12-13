//! Render libmsdf's golden scenes to PNGs, for the frame cost plan's
//! pixel checks (`docs/design/20261212_01_FRAME_COST_PLAN.md`, step 2): every
//! draw kind, raised shadows, blur and ombre, rotations, nested clips, text,
//! translucent overlaps, shapes partly or wholly off the target, and seeded
//! random scenes of all of them together.
//!
//! `cargo run --release --example golden_scenes -- <out dir>`
//!
//! Each scene is drawn at scale 1 (800 x 600) and at scale 2.8125
//! (2250 x 1688), over an opaque grey background (the load path, as Felt
//! draws), and written as `<scene>_s1.png` and `<scene>_s2.8125.png`.

use libmsdf::drawlist::{
    DrawEffects, DrawList, Elevation, PathBuilder, SdfInstance, SdfKind, SdfRotate,
};
use libmsdf::font::{FontAtlas, TextShaper};
use libmsdf::gpu::GpuSdfRenderer;

const ATLAS: &[u8] = include_bytes!("../tests/fixtures/roboto-ascii-48.atlas");
const FACE: &[u8] = include_bytes!("../fonts/Roboto-Regular-ascii.ttf");
const PX_RANGE: f32 = 6.0;
const W: f32 = 800.0;
const H: f32 = 600.0;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A small deterministic generator, so a scene is the same on every run.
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
    fn pick(&mut self, n: usize) -> usize {
        ((self.next() * n as f32) as usize).min(n - 1)
    }
    fn color(&mut self, min_alpha: f32) -> [f32; 4] {
        [
            self.next(),
            self.next(),
            self.next(),
            self.range(min_alpha, 1.0),
        ]
    }
}

struct Fonts {
    atlas: FontAtlas,
    shaper: TextShaper,
}

fn inst(kind: SdfKind, position: [f32; 2], size: [f32; 2], color: [f32; 4]) -> SdfInstance {
    SdfInstance {
        kind,
        position,
        size,
        color,
        anim: 0,
    }
}

fn text(list: &mut DrawList, f: &Fonts, s: &str, pos: [f32; 2], size: f32, color: [f32; 4]) {
    let run = f.shaper.shape(s);
    list.push_shaped_text(&run, &f.atlas, pos, size, PX_RANGE, color);
}

fn star(cx: f32, cy: f32, r: f32) -> libmsdf::drawlist::Path {
    let mut b = PathBuilder::new();
    for k in 0..10 {
        let a = k as f32 * std::f32::consts::PI / 5.0;
        let rr = if k % 2 == 0 { r } else { r * 0.45 };
        let p = [cx + rr * a.sin(), cy - rr * a.cos()];
        if k == 0 {
            b.move_to(p);
        } else {
            b.line_to(p);
        }
    }
    b.close();
    b.build().unwrap()
}

fn blob(cx: f32, cy: f32, r: f32) -> libmsdf::drawlist::Path {
    let mut b = PathBuilder::new();
    b.move_to([cx - r, cy]);
    b.cubic_to([cx - r, cy - r * 1.3], [cx + r, cy - r * 1.3], [cx + r, cy]);
    b.quad_to([cx + r * 0.2, cy + r * 1.4], [cx - r, cy]);
    b.close();
    b.build().unwrap()
}

/// One shape of a random kind at a random place.
fn random_shape(list: &mut DrawList, f: &Fonts, g: &mut Lcg, x: f32, y: f32) {
    let c = g.color(0.25);
    let w = g.range(2.0, 160.0);
    let h = g.range(2.0, 120.0);
    let raised = if g.next() < 0.25 {
        Elevation::Raised
    } else {
        Elevation::Flat
    };
    match g.pick(10) {
        0 => list.push_fill(inst(SdfKind::Box, [x, y], [w, h], c), raised),
        1 => list.push_fill(
            inst(
                SdfKind::RoundedBox {
                    radius: g.range(0.0, 40.0),
                },
                [x, y],
                [w, h],
                c,
            ),
            raised,
        ),
        2 => list.push_fill(
            inst(
                SdfKind::RoundedBoxPerCorner {
                    radii: [
                        g.range(0.0, 30.0),
                        g.range(0.0, 30.0),
                        g.range(0.0, 30.0),
                        g.range(0.0, 30.0),
                    ],
                },
                [x, y],
                [w, h],
                c,
            ),
            raised,
        ),
        3 => list.push_fill(inst(SdfKind::Circle, [x, y], [w, h], c), raised),
        4 => list.push(inst(
            SdfKind::Outline {
                radius: g.range(0.0, 20.0),
                thickness: g.range(0.5, 12.0),
            },
            [x, y],
            [w, h],
            c,
        )),
        5 => list.push_line(
            [x, y],
            [x + g.range(-150.0, 150.0), y + g.range(-150.0, 150.0)],
            g.range(0.5, 14.0),
            c,
        ),
        6 => {
            let p3 = [x + g.range(-200.0, 200.0), y + g.range(-200.0, 200.0)];
            let c1 = [x + g.range(-150.0, 150.0), y + g.range(-150.0, 150.0)];
            let c2 = [x + g.range(-150.0, 150.0), y + g.range(-150.0, 150.0)];
            let t = g.range(0.5, 10.0);
            if raised == Elevation::Raised {
                list.push_bezier_shadowed([x, y], c1, c2, p3, t, c);
            } else {
                list.push_bezier([x, y], c1, c2, p3, t, c);
            }
        }
        7 => {
            let p = if g.next() < 0.5 {
                star(x, y, w * 0.5)
            } else {
                blob(x, y, w * 0.5)
            };
            list.push_path_fill(&p, c, raised).unwrap();
        }
        _ => {
            const WORDS: [&str; 8] = [
                "Felt",
                "frame cost",
                "Wavy jigs!",
                "AVAToday 0123",
                "fjord g/y",
                "The quick brown fox",
                "iii WWW",
                "Ty,Ta.Yo",
            ];
            let s = WORDS[g.pick(WORDS.len())];
            text(list, f, s, [x, y], g.range(12.0, 48.0), c);
        }
    }
}

fn scene_kinds(list: &mut DrawList, f: &Fonts) {
    let c = |r, g, b, a| [r, g, b, a];
    list.push(inst(
        SdfKind::Box,
        [20.0, 20.0],
        [120.0, 60.0],
        c(0.9, 0.2, 0.2, 1.0),
    ));
    list.push(inst(
        SdfKind::RoundedBox { radius: 14.0 },
        [160.0, 20.0],
        [120.0, 60.0],
        c(0.2, 0.7, 0.3, 1.0),
    ));
    list.push(inst(
        SdfKind::RoundedBoxPerCorner {
            radii: [0.0, 20.0, 6.0, 30.0],
        },
        [300.0, 20.0],
        [140.0, 70.0],
        c(0.2, 0.4, 0.9, 0.8),
    ));
    list.push(inst(
        SdfKind::Circle,
        [460.0, 20.0],
        [70.0, 90.0],
        c(0.95, 0.6, 0.1, 1.0),
    ));
    list.push(inst(
        SdfKind::Outline {
            radius: 10.0,
            thickness: 6.0,
        },
        [560.0, 20.0],
        [200.0, 80.0],
        c(1.0, 1.0, 1.0, 0.9),
    ));
    list.push_line([20.0, 120.0], [260.0, 200.0], 3.0, c(1.0, 1.0, 0.0, 1.0));
    list.push_line([40.0, 220.0], [40.0, 220.0], 9.0, c(0.0, 1.0, 1.0, 1.0));
    list.push_line([300.0, 110.0], [300.4, 260.0], 0.6, c(1.0, 0.5, 1.0, 1.0));
    list.push_bezier(
        [340.0, 240.0],
        [380.0, 100.0],
        [520.0, 300.0],
        [560.0, 130.0],
        4.0,
        c(0.6, 0.9, 1.0, 1.0),
    );
    list.push_bezier_shadowed(
        [580.0, 250.0],
        [600.0, 120.0],
        [760.0, 120.0],
        [780.0, 250.0],
        7.0,
        c(0.9, 0.9, 0.9, 1.0),
    );
    list.push_path_fill(
        &star(100.0, 330.0, 60.0),
        c(1.0, 0.85, 0.2, 1.0),
        Elevation::Flat,
    )
    .unwrap();
    list.push_path_fill(
        &blob(250.0, 330.0, 60.0),
        c(0.5, 0.2, 0.8, 0.7),
        Elevation::Raised,
    )
    .unwrap();
    text(
        list,
        f,
        "Kinds: The quick brown fox",
        [340.0, 300.0],
        28.0,
        c(1.0, 1.0, 1.0, 1.0),
    );
    text(
        list,
        f,
        "small 12px text, AVAWAY",
        [340.0, 340.0],
        12.0,
        c(0.9, 0.9, 0.6, 1.0),
    );
    text(
        list,
        f,
        "48px Wfj",
        [340.0, 370.0],
        48.0,
        c(0.4, 1.0, 0.6, 0.6),
    );
    for (i, e) in [Elevation::Raised, Elevation::Raised, Elevation::Raised]
        .iter()
        .enumerate()
    {
        let x = 30.0 + i as f32 * 120.0;
        let kind = [
            SdfKind::Box,
            SdfKind::RoundedBox { radius: 16.0 },
            SdfKind::Circle,
        ][i];
        list.push_fill(
            inst(kind, [x, 440.0], [90.0, 90.0], c(0.95, 0.95, 0.9, 1.0)),
            *e,
        );
    }
    list.push_fill(
        inst(
            SdfKind::RoundedBoxPerCorner {
                radii: [30.0, 0.0, 30.0, 0.0],
            },
            [400.0, 440.0],
            [100.0, 90.0],
            c(0.8, 0.3, 0.3, 1.0),
        ),
        Elevation::Raised,
    );
}

fn scene_effects(list: &mut DrawList, f: &Fonts) {
    for (i, blur) in [0.0f32, 1.0, 3.0, 8.0].iter().enumerate() {
        for (j, ombre) in [0.0f32, 0.5, 1.0].iter().enumerate() {
            list.begin_effects(DrawEffects {
                blur_radius: *blur,
                alpha_ombre: *ombre,
            });
            let x = 30.0 + i as f32 * 190.0;
            let y = 30.0 + j as f32 * 190.0;
            list.push_fill(
                inst(
                    SdfKind::RoundedBox { radius: 12.0 },
                    [x, y],
                    [110.0, 70.0],
                    [0.9, 0.4, 0.2, 1.0],
                ),
                if j == 1 {
                    Elevation::Raised
                } else {
                    Elevation::Flat
                },
            );
            list.push(inst(
                SdfKind::Circle,
                [x + 90.0, y + 40.0],
                [60.0, 60.0],
                [0.2, 0.6, 1.0, 0.8],
            ));
            list.push_line(
                [x, y + 120.0],
                [x + 150.0, y + 100.0],
                4.0,
                [1.0, 1.0, 1.0, 1.0],
            );
            list.push_path_fill(
                &star(x + 40.0, y + 140.0, 30.0),
                [1.0, 0.9, 0.1, 1.0],
                Elevation::Flat,
            )
            .unwrap();
            text(
                list,
                f,
                "blur",
                [x + 70.0, y + 120.0],
                20.0,
                [1.0, 1.0, 1.0, 1.0],
            );
            list.end_effects();
        }
    }
}

fn scene_rotated(list: &mut DrawList, f: &Fonts) {
    let rotations = [
        SdfRotate::Quarter(1),
        SdfRotate::Quarter(2),
        SdfRotate::Quarter(3),
        SdfRotate::Radians(0.3),
        SdfRotate::Radians(-1.1),
        SdfRotate::Radians(2.5),
    ];
    for (i, r) in rotations.iter().enumerate() {
        let x = 70.0 + (i % 3) as f32 * 250.0;
        let y = 90.0 + (i / 3) as f32 * 260.0;
        list.push_rotate(*r, [x + 60.0, y + 40.0]);
        list.push_fill(
            inst(
                SdfKind::RoundedBox { radius: 10.0 },
                [x, y],
                [140.0, 80.0],
                [0.3, 0.8, 0.5, 0.9],
            ),
            Elevation::Raised,
        );
        list.push(inst(
            SdfKind::Outline {
                radius: 4.0,
                thickness: 3.0,
            },
            [x - 10.0, y - 10.0],
            [160.0, 100.0],
            [1.0, 1.0, 1.0, 1.0],
        ));
        list.push_line(
            [x, y + 100.0],
            [x + 140.0, y + 130.0],
            3.0,
            [1.0, 0.3, 0.3, 1.0],
        );
        list.push_bezier(
            [x, y + 150.0],
            [x + 40.0, y + 100.0],
            [x + 100.0, y + 200.0],
            [x + 140.0, y + 150.0],
            3.0,
            [0.9, 0.9, 0.2, 1.0],
        );
        list.push_path_fill(
            &blob(x + 70.0, y + 40.0, 25.0),
            [0.2, 0.2, 0.9, 1.0],
            Elevation::Flat,
        )
        .unwrap();
        text(
            list,
            f,
            "Rotated Text",
            [x + 4.0, y + 20.0],
            22.0,
            [0.0, 0.0, 0.0, 1.0],
        );
        if i == 4 {
            // A nested rotation.
            list.push_rotate(SdfRotate::Quarter(1), [x + 70.0, y + 70.0]);
            list.push(inst(
                SdfKind::Box,
                [x + 50.0, y + 50.0],
                [60.0, 20.0],
                [1.0, 0.0, 1.0, 0.8],
            ));
            list.push_rotate_end();
        }
        list.push_rotate_end();
    }
}

fn scene_clipped(list: &mut DrawList, f: &Fonts) {
    let mut g = Lcg(7);
    list.push_clip([50.0, 50.0], [700.0, 500.0]);
    list.push_clip([100.0, 80.0], [300.0, 200.0]);
    for _ in 0..40 {
        let (x, y) = (g.range(60.0, 420.0), g.range(40.0, 300.0));
        random_shape(list, f, &mut g, x, y);
    }
    list.push_clip_end();
    list.push_clip([420.0, 300.0], [400.0, 400.0]);
    for _ in 0..40 {
        let (x, y) = (g.range(380.0, 760.0), g.range(260.0, 580.0));
        random_shape(list, f, &mut g, x, y);
    }
    // An empty clip: nothing in it draws.
    list.push_clip([2000.0, 2000.0], [10.0, 10.0]);
    list.push(inst(
        SdfKind::Box,
        [0.0, 0.0],
        [800.0, 600.0],
        [1.0, 0.0, 0.0, 1.0],
    ));
    list.push_clip_end();
    list.push_clip_end();
    text(
        list,
        f,
        "clipped text runs past its clip edge",
        [30.0, 520.0],
        30.0,
        [1.0, 1.0, 1.0, 1.0],
    );
    list.push_clip_end();
}

fn scene_text(list: &mut DrawList, f: &Fonts) {
    let lines = [
        ("The quick brown fox jumps over the lazy dog", 12.0),
        ("Sphinx of black quartz, judge my vow", 16.0),
        ("AV Ta To Yo LT WAVE kerning", 20.0),
        ("0123456789 !@#$%^&*()[]{}", 26.0),
        ("Glyph cells overhang: fjord ff fi", 34.0),
        ("Big 48 WMQ@", 48.0),
    ];
    let mut y = 10.0;
    for (i, (s, size)) in lines.iter().enumerate() {
        let a = if i % 2 == 0 { 1.0 } else { 0.55 };
        text(list, f, s, [12.0, y], *size, [1.0, 1.0, 1.0, a]);
        y += size * 1.5;
    }
    // Overlapping runs and runs off the target's edges.
    text(
        list,
        f,
        "overlap overlap",
        [100.0, 420.0],
        40.0,
        [1.0, 0.2, 0.2, 0.7],
    );
    text(
        list,
        f,
        "overlap overlap",
        [110.0, 428.0],
        40.0,
        [0.2, 0.4, 1.0, 0.7],
    );
    text(
        list,
        f,
        "left edge",
        [-40.0, 500.0],
        30.0,
        [1.0, 1.0, 0.0, 1.0],
    );
    text(
        list,
        f,
        "right edge of it",
        [640.0, 520.0],
        30.0,
        [0.0, 1.0, 1.0, 1.0],
    );
    text(list, f, "top", [400.0, -12.0], 30.0, [1.0, 1.0, 1.0, 1.0]);
    text(
        list,
        f,
        "bottom",
        [400.0, 585.0],
        30.0,
        [1.0, 1.0, 1.0, 1.0],
    );
}

fn scene_overlap(list: &mut DrawList, _f: &Fonts) {
    let mut g = Lcg(99);
    for _ in 0..200 {
        let c = [g.next(), g.next(), g.next(), g.range(0.05, 0.5)];
        let (x, y) = (g.range(-50.0, 800.0), g.range(-50.0, 600.0));
        let s = g.range(20.0, 300.0);
        let kind = if g.next() < 0.5 {
            SdfKind::Circle
        } else {
            SdfKind::RoundedBox {
                radius: g.range(0.0, 50.0),
            }
        };
        list.push(inst(kind, [x, y], [s, s * g.range(0.3, 1.5)], c));
    }
}

fn scene_offscreen(list: &mut DrawList, f: &Fonts) {
    let mut g = Lcg(3);
    for _ in 0..150 {
        let x = if g.next() < 0.5 {
            g.range(-400.0, 0.0)
        } else {
            g.range(800.0, 1200.0)
        };
        let y = g.range(-400.0, 1000.0);
        random_shape(list, f, &mut g, x, y);
    }
    for _ in 0..60 {
        let (x, y) = (g.range(-100.0, 850.0), g.range(-100.0, 650.0));
        random_shape(list, f, &mut g, x, y);
    }
}

fn scene_random(seed: u64) -> impl Fn(&mut DrawList, &Fonts) {
    move |list, f| {
        let mut g = Lcg(seed);
        for _ in 0..400 {
            let (x, y) = (g.range(-60.0, 840.0), g.range(-60.0, 640.0));
            let effects = g.next() < 0.2;
            if effects {
                list.begin_effects(DrawEffects {
                    blur_radius: g.range(0.0, 5.0),
                    alpha_ombre: g.range(0.0, 1.0),
                });
            }
            let clip = g.next() < 0.2;
            if clip {
                list.push_clip(
                    [x + g.range(-60.0, 60.0), y + g.range(-60.0, 60.0)],
                    [g.range(0.0, 200.0), g.range(0.0, 200.0)],
                );
            }
            let rot = g.next() < 0.15;
            if rot {
                let r = if g.next() < 0.5 {
                    SdfRotate::Quarter(1 + g.pick(3) as i32)
                } else {
                    SdfRotate::Radians(g.range(-3.0, 3.0))
                };
                list.push_rotate(r, [x + g.range(-50.0, 50.0), y + g.range(-50.0, 50.0)]);
            }
            random_shape(list, f, &mut g, x, y);
            if rot {
                list.push_rotate_end();
            }
            if clip {
                list.push_clip_end();
            }
            if effects {
                list.end_effects();
            }
        }
    }
}

fn readback(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> Vec<u8> {
    let (w, h) = (tex.width(), tex.height());
    let row = (w * 4).div_ceil(256) * 256;
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("golden_scenes_readback"),
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(enc.finish()));
    let slice = buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    rx.recv().unwrap().unwrap();
    let data = slice.get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let start = (y * row) as usize;
        out.extend_from_slice(&data[start..start + (w * 4) as usize]);
    }
    out
}

fn main() {
    let dir = std::path::PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: golden_scenes <out dir>"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(instance.request_adapter(&Default::default())).expect("no GPU adapter");
    let mut limits = adapter.limits();
    limits.max_storage_buffers_per_shader_stage =
        limits.max_storage_buffers_per_shader_stage.max(8);
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: limits,
        ..Default::default()
    }))
    .expect("no GPU device");
    let fonts = Fonts {
        atlas: FontAtlas::from_bytes(ATLAS).expect("fixture atlas"),
        shaper: TextShaper::new(FACE.to_vec()).expect("face"),
    };
    let sdf = GpuSdfRenderer::new_with_msdf(&device, FORMAT, fonts.atlas.width, fonts.atlas.height);
    sdf.upload_msdf_atlas(
        &queue,
        fonts.atlas.width,
        fonts.atlas.height,
        &fonts.atlas.to_rgba_bytes(),
    );
    sdf.upload_glyph_table(&queue, &fonts.atlas.glyph_table_u32s());

    type Scene = Box<dyn Fn(&mut DrawList, &Fonts)>;
    let scenes: Vec<(&str, Scene)> = vec![
        ("kinds", Box::new(scene_kinds)),
        ("effects", Box::new(scene_effects)),
        ("rotated", Box::new(scene_rotated)),
        ("clipped", Box::new(scene_clipped)),
        ("text", Box::new(scene_text)),
        ("overlap", Box::new(scene_overlap)),
        ("offscreen", Box::new(scene_offscreen)),
        ("random1", Box::new(scene_random(1))),
        ("random2", Box::new(scene_random(2))),
        ("random3", Box::new(scene_random(3))),
    ];
    for (name, build) in &scenes {
        let mut list = DrawList::new();
        build(&mut list, &fonts);
        let frame = list.lower();
        for scale in [1.0f32, 2.8125] {
            let (w, h) = ((W * scale).round() as u32, (H * scale).round() as u32);
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("golden_scenes_target"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&Default::default());
            let mut enc = device.create_command_encoder(&Default::default());
            enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("golden_scenes_background"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.18,
                            g: 0.2,
                            b: 0.22,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            sdf.upload_chars(&queue, &frame.char_buffer);
            sdf.upload_params(&queue, &frame.param_bank);
            sdf.render_full_scaled_load_into(
                &mut enc,
                &queue,
                &view,
                w,
                h,
                scale,
                &frame.draws,
                0.0,
                &[0; 16],
                &[],
                None,
            );
            queue.submit(Some(enc.finish()));
            let rgba = readback(&device, &queue, &tex);
            let path = dir.join(format!("{name}_s{scale}.png"));
            let file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            let mut png = png::Encoder::new(file, w, h);
            png.set_color(png::ColorType::Rgba);
            png.set_depth(png::BitDepth::Eight);
            png.write_header().unwrap().write_image_data(&rgba).unwrap();
            println!("{} ({} commands)", path.display(), frame.draws.len());
        }
    }
}
