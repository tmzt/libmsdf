//! Linear gradient fills plan, section 5, tests 1 to 4: gradient fills
//! rendered headless (`DrawList` → `GpuSdfRenderer` → readback), as
//! `golden_render.rs` does. Run with
//! `cargo test -p libmsdf --features gpu-tests --test gradient_fill`.
#![cfg(feature = "gpu-tests")]

use libmsdf::drawlist::{DrawList, Elevation, LinearGradient, SdfInstance, SdfKind, SdfRotate};
use libmsdf::gpu::GpuSdfRenderer;

const W: u32 = 256;
const H: u32 = 128;
const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
/// The box the tests fill: 200 × 100 at (20, 14).
const POS: [f32; 2] = [20.0, 14.0];
const SIZE: [f32; 2] = [200.0, 100.0];

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        ..Default::default()
    }))
    .ok()?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

/// `list` drawn into a cleared W × H Rgba8Unorm target, read back as RGBA
/// rows; `None` without a GPU adapter.
fn render(list: &DrawList) -> Option<Vec<u8>> {
    let (device, queue) = gpu()?;
    let renderer = GpuSdfRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    renderer.render_draw_list(&device, &queue, &view, W, H, 1.0, list, 0.0);

    let padded_row = (W * 4).next_multiple_of(256);
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rb"),
        size: (padded_row * H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(enc.finish()));
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    rx.recv().unwrap().unwrap();
    let data = slice.get_mapped_range().unwrap();
    let mut img = Vec::with_capacity((W * H * 4) as usize);
    for row in 0..H {
        let start = (row * padded_row) as usize;
        img.extend_from_slice(&data[start..start + (W * 4) as usize]);
    }
    drop(data);
    readback.unmap();
    Some(img)
}

fn px(img: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [img[i], img[i + 1], img[i + 2], img[i + 3]]
}

fn shape(kind: SdfKind) -> SdfInstance {
    SdfInstance {
        kind,
        position: POS,
        size: SIZE,
        color: [1.0; 4],
        anim: 0,
    }
}

fn red_to_blue() -> LinearGradient {
    LinearGradient::vertical(POS, SIZE, RED, BLUE)
}

/// The red and blue a pixel row's centre should read, 0 to 255.
fn expected(y: u32) -> [f32; 2] {
    let t = ((y as f32 + 0.5 - POS[1]) / SIZE[1]).clamp(0.0, 1.0);
    [(1.0 - t) * 255.0, t * 255.0]
}

fn gradient_box() -> Option<Vec<u8>> {
    let mut list = DrawList::new();
    list.push_fill_gradient(shape(SdfKind::Box), red_to_blue(), Elevation::Flat);
    render(&list)
}

/// Test 1: the top, middle and bottom rows read the gradient's colour there.
#[test]
fn a_gradient_reads_its_stops_and_its_middle() {
    let Some(img) = gradient_box() else {
        eprintln!("no GPU adapter; skipped");
        return;
    };
    let x = (POS[0] + SIZE[0] / 2.0) as u32;
    for y in [14, 64, 113] {
        let p = px(&img, x, y);
        let [r, b] = expected(y);
        // Half an 8-bit step of dither, plus rounding.
        assert!(
            (p[0] as f32 - r).abs() <= 2.0 && (p[2] as f32 - b).abs() <= 2.0 && p[1] <= 2,
            "row {y}: {p:?}, expected red {r:.1} blue {b:.1}"
        );
        assert_eq!(p[3], 255, "row {y} is opaque");
    }
}

/// Test 2: no steps. Every row of the middle column is within 2/255 of
/// the ideal ramp, and adjacent rows differ by no more than the ramp's own
/// slope (255 / 100 per row here) plus 2/255 (CHANGES.md, 2026-12-23: the
/// plan's 3/255 is less than that slope). A gradient drawn as 24 strips
/// jumps about 10/255 at each strip's edge.
#[test]
fn a_gradient_has_no_steps() {
    let Some(img) = gradient_box() else {
        eprintln!("no GPU adapter; skipped");
        return;
    };
    let x = (POS[0] + SIZE[0] / 2.0) as u32;
    let slope = 255.0 / SIZE[1];
    for y in 14..114 {
        let p = px(&img, x, y);
        let [r, b] = expected(y);
        assert!(
            (p[0] as f32 - r).abs() <= 2.0 && (p[2] as f32 - b).abs() <= 2.0,
            "row {y}: {p:?}, expected red {r:.1} blue {b:.1}"
        );
        if y > 14 {
            let a = px(&img, x, y - 1);
            for c in [0, 2] {
                assert!(
                    (a[c] as f32 - p[c] as f32).abs() <= slope + 2.0,
                    "rows {} and {y}: {a:?} then {p:?}",
                    y - 1
                );
            }
        }
    }
}

/// Test 3: a rounded box and a circle keep their plain fills' coverage.
#[test]
fn rounded_and_round_gradients_cover_what_plain_fills_do() {
    for kind in [SdfKind::RoundedBox { radius: 20.0 }, SdfKind::Circle] {
        let mut plain = DrawList::new();
        plain.push_fill(shape(kind), Elevation::Flat);
        let mut grad = DrawList::new();
        grad.push_fill_gradient(shape(kind), red_to_blue(), Elevation::Flat);
        let (Some(a), Some(b)) = (render(&plain), render(&grad)) else {
            eprintln!("no GPU adapter; skipped");
            return;
        };
        for y in 0..H {
            for x in 0..W {
                let (pa, pb) = (px(&a, x, y)[3], px(&b, x, y)[3]);
                assert!(
                    (pa as i32 - pb as i32).abs() <= 1,
                    "{kind:?} at ({x}, {y}): alpha {pa} plain, {pb} gradient"
                );
            }
        }
    }
}

/// Test 4: a gradient turns with its shape. A 100 × 100 box with a
/// vertical gradient, turned a quarter about its centre, varies across x
/// and not down y.
#[test]
fn a_gradient_turns_with_its_shape() {
    let pos = [78.0, 14.0];
    let size = [100.0, 100.0];
    let centre = [pos[0] + 50.0, pos[1] + 50.0];
    let mut list = DrawList::new();
    list.push_rotate(SdfRotate::Quarter(1), centre);
    list.push_fill_gradient(
        SdfInstance {
            kind: SdfKind::Box,
            position: pos,
            size,
            color: [1.0; 4],
            anim: 0,
        },
        LinearGradient::vertical(pos, size, RED, BLUE),
        Elevation::Flat,
    );
    list.push_rotate_end();
    let Some(img) = render(&list) else {
        eprintln!("no GPU adapter; skipped");
        return;
    };
    let (cx, cy) = (centre[0] as u32, centre[1] as u32);
    // Down the middle column the colour holds.
    let top = px(&img, cx, cy - 40);
    let bottom = px(&img, cx, cy + 40);
    for c in 0..3 {
        assert!(
            (top[c] as i32 - bottom[c] as i32).abs() <= 3,
            "down the column: {top:?} then {bottom:?}"
        );
    }
    // Across the middle row it runs between the stops.
    let left = px(&img, cx - 40, cy);
    let right = px(&img, cx + 40, cy);
    assert!(
        (left[0] as i32 - right[0] as i32).abs() > 150
            && (left[2] as i32 - right[2] as i32).abs() > 150,
        "across the row: {left:?} then {right:?}"
    );
}

/// Step 3's evidence: a gradient box beside the same box drawn as 24
/// clipped strips, the way callers drew gradients before. Written as a PNG
/// to the folder in `LIBMSDF_GRADIENT_OUT` when it is set; otherwise only
/// the instance counts are checked.
#[test]
fn a_gradient_beside_the_same_box_drawn_as_strips() {
    let (top, bottom) = ([0.48, 0.29, 0.13, 1.0], [0.24, 0.14, 0.06, 1.0]);
    let size = [110.0, 100.0];
    let mut list = DrawList::new();
    let a = [12.0, 14.0];
    list.push_fill_gradient(
        SdfInstance {
            kind: SdfKind::RoundedBox { radius: 10.0 },
            position: a,
            size,
            color: [1.0; 4],
            anim: 0,
        },
        LinearGradient::vertical(a, size, top, bottom),
        Elevation::Flat,
    );
    let gradient_instances = list.instances.len();
    let b = [134.0, 14.0];
    let n = 24;
    for i in 0..n {
        let y0 = (b[1] + size[1] * i as f32 / n as f32).round();
        let y1 = (b[1] + size[1] * (i + 1) as f32 / n as f32).round();
        let t = (i as f32 + 0.5) / n as f32;
        let c: [f32; 4] = std::array::from_fn(|k| top[k] + (bottom[k] - top[k]) * t);
        list.push_clip([b[0] - 2.0, y0], [size[0] + 4.0, y1 - y0]);
        list.push(SdfInstance {
            kind: SdfKind::RoundedBox { radius: 10.0 },
            position: b,
            size,
            color: c,
            anim: 0,
        });
        list.push_clip_end();
    }
    assert_eq!(gradient_instances, 1);
    assert_eq!(list.instances.len() - gradient_instances, n);
    let Ok(dir) = std::env::var("LIBMSDF_GRADIENT_OUT") else {
        return;
    };
    let Some(img) = render(&list) else {
        eprintln!("no GPU adapter; skipped");
        return;
    };
    let file = std::fs::File::create(format!("{dir}/gradient_vs_strips.png")).unwrap();
    let mut enc = png::Encoder::new(file, W, H);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&img).unwrap();
}
