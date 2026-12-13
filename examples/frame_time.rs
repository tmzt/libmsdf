//! Render a frame dump ([`libmsdf::drawlist::FrameDump`]) and measure the GPU
//! time of its render pass (frame cost plan,
//! `docs/design/20261212_01_FRAME_COST_PLAN.md`, step 1).
//!
//! `cargo run --release --example frame_time -- [--frames N] [--tile T] [--png DIR] <dump>...`
//!
//! Each dump is rendered `N` times (default 30) into an `Rgba8Unorm` target
//! of its size, cleared to transparent, with GPU timestamps around the pass
//! when the adapter has `TIMESTAMP_QUERY`. It prints the median and minimum
//! GPU time, the median wall time from submit to completion, and the median
//! CPU time of the render call (binning and buffer writes included). With
//! `--png DIR`, the last render of each dump is written to
//! `DIR/<dump name>.png`. `--tile T` sets the renderer's screen tile edge
//! (`GpuSdfRenderer::set_tile_px`; 0 draws untiled); without it the
//! renderer's default is used.
//!
//! The dump's glyph table and atlas pixels are uploaded when it has them, so
//! text samples the same atlas the app drew from.

use libmsdf::drawlist::FrameDump;
use libmsdf::gpu::GpuSdfRenderer;
use std::time::Instant;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn gpu() -> (wgpu::Device, wgpu::Queue, String) {
    // WGPU_BACKEND picks the backend (vulkan needs wgpu's
    // vulkan-portability feature on macOS); unset, the default.
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        ..Default::default()
    }))
    .expect("no GPU adapter");
    let info = adapter.get_info();
    let features = adapter.features() & wgpu::Features::TIMESTAMP_QUERY;
    let mut limits = adapter.limits();
    limits.max_storage_buffers_per_shader_stage =
        limits.max_storage_buffers_per_shader_stage.max(8);
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("frame_time"),
        required_features: features,
        required_limits: limits,
        ..Default::default()
    }))
    .expect("no GPU device");
    (device, queue, format!("{} ({:?})", info.name, info.backend))
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if v.is_empty() { 0.0 } else { v[v.len() / 2] }
}

fn readback(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> Vec<u8> {
    let (w, h) = (tex.width(), tex.height());
    let row = (w * 4).div_ceil(256) * 256;
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("frame_time_readback"),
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

fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) {
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
}

fn main() {
    let mut frames = 30usize;
    let mut png_dir: Option<std::path::PathBuf> = None;
    let mut tile: Option<u32> = None;
    let mut dumps = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--frames" => {
                frames = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--frames N")
            }
            "--tile" => tile = Some(args.next().and_then(|v| v.parse().ok()).expect("--tile T")),
            "--png" => png_dir = Some(args.next().expect("--png DIR").into()),
            _ => dumps.push(a),
        }
    }
    if dumps.is_empty() {
        eprintln!("usage: frame_time [--frames N] [--tile T] [--png DIR] <dump>...");
        std::process::exit(2);
    }
    let (device, queue, adapter) = gpu();
    let tile_note = match tile {
        Some(t) => format!("tile {t}"),
        None => "default tile".to_string(),
    };
    println!("adapter: {adapter}; {frames} frames per dump; {tile_note}");
    println!(
        "| Dump | Size | Commands | GPU median (ms) | GPU min (ms) | Wall median (ms) | CPU encode median (us) |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: |");
    for path in &dumps {
        let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let dump = FrameDump::from_bytes(&bytes).unwrap_or_else(|e| panic!("{path}: {e}"));
        let [aw, ah, layers] = dump.atlas_extent;
        let mut sdf = if aw > 0 && ah > 0 && layers > 0 {
            let r = GpuSdfRenderer::new_with_msdf_layers(&device, FORMAT, aw, ah, layers);
            r.upload_msdf_atlas(&queue, aw, ah, &dump.atlas_rgba);
            r
        } else {
            GpuSdfRenderer::new(&device, FORMAT)
        };
        if !dump.glyph_table.is_empty() {
            sdf.upload_glyph_table(&queue, &dump.glyph_table);
        }
        if let Some(t) = tile {
            sdf.set_tile_px(t);
        }
        let timed = sdf.enable_gpu_timing(&device, &queue);
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("frame_time_target"),
            size: wgpu::Extent3d {
                width: dump.width,
                height: dump.height,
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
        let mut gpu_ms = Vec::new();
        let mut wall_ms = Vec::new();
        let mut cpu_us = Vec::new();
        for _ in 0..frames.max(1) {
            sdf.upload_chars(&queue, &dump.frame.char_buffer);
            sdf.upload_params(&queue, &dump.frame.param_bank);
            let mut enc = device.create_command_encoder(&Default::default());
            let c0 = Instant::now();
            sdf.render_full_scaled_clear_into(
                &mut enc,
                &queue,
                &view,
                dump.width,
                dump.height,
                dump.scale,
                &dump.frame.draws,
                0.0,
                &[0; 16],
                &[],
                None,
            );
            cpu_us.push(c0.elapsed().as_secs_f64() * 1e6);
            let t0 = Instant::now();
            queue.submit(Some(enc.finish()));
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            wall_ms.push(t0.elapsed().as_secs_f64() * 1e3);
            if timed && let Some(ms) = sdf.read_gpu_time_ms(&device, &queue) {
                gpu_ms.push(ms);
            }
        }
        let name = std::path::Path::new(path)
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (gmed, gmin) = if gpu_ms.is_empty() {
            (f64::NAN, f64::NAN)
        } else {
            let min = gpu_ms.iter().cloned().fold(f64::INFINITY, f64::min);
            (median(&mut gpu_ms), min)
        };
        println!(
            "| {name} | {} x {} @ {} | {} | {gmed:.2} | {gmin:.2} | {:.2} | {:.0} |",
            dump.width,
            dump.height,
            dump.scale,
            dump.frame.draws.len(),
            median(&mut wall_ms),
            median(&mut cpu_us),
        );
        if let Some(dir) = &png_dir {
            std::fs::create_dir_all(dir).unwrap();
            let rgba = readback(&device, &queue, &tex);
            write_png(
                &dir.join(format!("{name}.png")),
                dump.width,
                dump.height,
                &rgba,
            );
        }
    }
}
