//! E11 native GPU readback. Run explicitly on a Vulkan, DX12 or Metal host.

use kf_core::{Radians, SceneTarget, SceneView};
use kf_render::{Renderer, crosshair_offset_px};

#[test]
#[ignore = "requires a native wgpu adapter"]
fn e11_static_flick_projection() {
    let backend = if cfg!(target_os = "windows") {
        wgpu::Backend::Dx12
    } else if cfg!(target_os = "macos") {
        wgpu::Backend::Metal
    } else {
        wgpu::Backend::Vulkan
    };
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = backend.into();
    let instance = wgpu::Instance::new(desc);
    let use_warp =
        cfg!(target_os = "windows") && std::env::var("KF_E11_WARP").as_deref() == Ok("1");
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: use_warp,
        ..Default::default()
    }))
    .unwrap_or_else(|error| panic!("E11 could not find a {backend:?} adapter: {error}"));
    let info = adapter.get_info();
    assert_eq!(info.backend, backend, "E11 selected {info:?}");
    if use_warp {
        assert_eq!(
            info.device_type,
            wgpu::DeviceType::Cpu,
            "E11 selected {info:?}"
        );
    }
    eprintln!("E11 adapter: {info:?}");
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let cases = [
        [640, 360],
        [641, 361], // 16:9
        [640, 400],
        [641, 401], // 16:10
        [480, 360],
        [481, 361], // 4:3
        [840, 360],
        [841, 361], // 21:9
    ];
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut renderer = Renderer::new(&device, format, cases[0], 1);
    for size in cases {
        renderer.resize(&device, size);
        let [width, height] = size;
        let fov_y = 55.0_f64.to_radians();
        let yaw = 0.3_f64;
        let pitch = -0.15_f64;
        let offset = 0.18_f64;
        let (sy, cy) = yaw.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let depth_m = 10.0;
        let radius_m = 0.22;
        let x = depth_m * offset.tan();
        // In the camera plane the centre has a known horizontal angular
        // offset and zero vertical offset, even with a rotated camera.
        let target = SceneTarget {
            center_m: [
                x * cy + depth_m * sy * cp,
                depth_m * sp,
                x * sy - depth_m * cy * cp,
            ],
            radius_m,
        };
        let scene = SceneView {
            yaw: Radians(yaw),
            pitch: Radians(pitch),
            vertical_fov: Radians(fov_y),
            targets: &[target],
        };
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("E11 color"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("E11 readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.draw(
            &queue,
            &mut encoder,
            &texture.create_view(&Default::default()),
            scene,
        );
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            extent,
        );
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        rx.recv().unwrap().unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap();
        let mut target_pixels = Pixels::default();
        let mut crosshair = Pixels::default();
        for (y, row) in data.chunks_exact(stride as usize).enumerate() {
            for (x, &[r, g, b, _]) in row
                .as_chunks::<4>()
                .0
                .iter()
                .take(width as usize)
                .enumerate()
            {
                if b > 100 && b > g && g > r.saturating_add(40) {
                    target_pixels.push(x, y);
                }
                if r > 200 && g > 200 && b > 200 {
                    crosshair.push(x, y);
                }
            }
        }
        let mid = [width, height].map(|n| f64::from(n) * 0.5);
        let focal = mid[1] / (fov_y * 0.5).tan();
        let target_xy = target_pixels.centroid();
        let expected_target = [mid[0] + focal * offset.tan(), mid[1]];
        for i in 0..2 {
            assert!(
                (target_xy[i] - expected_target[i]).abs() <= 0.5,
                "{size:?} target center: {target_xy:?}, expected {expected_target:?}"
            );
        }
        // Area-derived radius. The small off-axis ellipse differs slightly
        // from the on-axis circle with the same frontal-plane radius.
        let expected_radius = focal * radius_m / depth_m;
        let area_radius = (target_pixels.count as f64 / std::f64::consts::PI).sqrt();
        assert!(
            (area_radius - expected_radius).abs() <= 0.5,
            "{size:?} area radius: {area_radius}, expected {expected_radius}"
        );
        let crosshair_xy = crosshair.centroid();
        for (i, snap) in crosshair_offset_px(size).into_iter().enumerate() {
            assert_eq!(
                crosshair_xy[i],
                mid[i] + f64::from(snap),
                "{size:?} crosshair shadow-free centroid"
            );
            assert!((crosshair_xy[i] - mid[i]).abs() <= 0.5);
        }
    }
}

#[derive(Default)]
struct Pixels {
    sum: [f64; 2],
    count: u32,
}

impl Pixels {
    fn push(&mut self, x: usize, y: usize) {
        self.sum[0] += x as f64 + 0.5;
        self.sum[1] += y as f64 + 0.5;
        self.count += 1;
    }

    fn centroid(&self) -> [f64; 2] {
        assert!(self.count > 0);
        self.sum.map(|sum| sum / f64::from(self.count))
    }
}
