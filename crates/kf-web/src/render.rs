use std::cell::Cell;
use std::fmt::Display;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use js_sys::Promise;
use kf_core::{Radians, SceneTarget, SceneView};
use kf_render::{Renderer, crosshair_offset_px};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise};
use web_sys::HtmlCanvasElement;
use wgpu::{Backend, CurrentSurfaceTexture, Device, Queue, Surface, SurfaceConfiguration};

#[wasm_bindgen]
pub struct WebRenderer {
    canvas: HtmlCanvasElement,
    surface: Surface<'static>,
    device: Device,
    queue: Queue,
    config: SurfaceConfiguration,
    renderer: Renderer,
    backend: String,
    adapter_name: String,
    software_adapter: bool,
    lost: Arc<AtomicBool>,
}

#[wasm_bindgen]
impl WebRenderer {
    /// Tries the requested backend only. A fallback needs a fresh canvas,
    /// since the browser binds each canvas to one kind of context.
    pub async fn init(canvas: HtmlCanvasElement, backend: String) -> Result<WebRenderer, JsValue> {
        let expected = match backend.as_str() {
            "webgpu" => Backend::BrowserWebGpu,
            "webgl2" => Backend::Gl,
            _ => return Err(js_error("Unknown browser GPU backend")),
        };
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = expected.into();
        if !wgpu::Instance::enabled_backend_features().contains(descriptor.backends) {
            return Err(js_error(format!("{backend} is unavailable in this build")));
        }
        let instance = wgpu::Instance::new(descriptor);
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            .map_err(js_error)?;
        let mut options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        };
        let adapter = match instance.request_adapter(&options).await {
            result @ Ok(_) => result,
            Err(_) if expected == Backend::BrowserWebGpu => {
                options.power_preference = wgpu::PowerPreference::None;
                instance.request_adapter(&options).await
            }
            failure => failure,
        }
        .map_err(js_error)?;
        let info = adapter.get_info();
        if info.backend != expected {
            return Err(js_error(format!("{backend} did not provide an adapter")));
        }
        let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_limits: limits,
                ..Default::default()
            })
            .await
            .map_err(js_error)?;
        let lost = Arc::new(AtomicBool::new(false));
        let mark_lost = lost.clone();
        device.set_device_lost_callback(move |reason, message| {
            mark_lost.store(true, Ordering::Relaxed);
            web_sys::console::warn_1(&format!("GPU device lost ({reason:?}): {message}").into());
        });

        let max_size = device.limits().max_texture_dimension_2d;
        let width = canvas.width().clamp(1, max_size);
        let height = canvas.height().clamp(1, max_size);
        let mut config = surface
            .get_default_config(&adapter, width, height)
            .ok_or_else(|| js_error(format!("{backend} could not present to the canvas")))?;
        config.present_mode = wgpu::PresentMode::Fifo;
        config.desired_maximum_frame_latency = 1;
        canvas.set_width(width);
        canvas.set_height(height);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(&device, &config);
        let renderer = Renderer::new(
            &device,
            config.format,
            [width, height],
            kf_sim::flick::MAX_CONCURRENT as usize,
        );
        if let Some(error) = validation.pop().await {
            return Err(js_error(error));
        }

        Ok(WebRenderer {
            canvas,
            surface,
            device,
            queue,
            config,
            renderer,
            backend,
            adapter_name: info.name,
            software_adapter: info.device_type == wgpu::DeviceType::Cpu,
            lost,
        })
    }

    pub fn backend(&self) -> String {
        self.backend.clone()
    }

    pub fn adapter_name(&self) -> String {
        self.adapter_name.clone()
    }

    pub fn software_adapter(&self) -> bool {
        self.software_adapter
    }

    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    pub fn set_accent_crosshair(&mut self, accent: bool) {
        self.renderer.set_accent_crosshair(accent);
    }

    /// Changes the backing resolution. The canvas width and height report the
    /// clamped physical size used for rendering and telemetry.
    pub fn resize(&mut self, width: u32, height: u32) {
        let max = self.device.limits().max_texture_dimension_2d;
        let [width, height] = [width, height].map(|size| size.clamp(1, max));
        if [width, height] == [self.config.width, self.config.height] || self.lost() {
            return;
        }
        self.canvas.set_width(width);
        self.canvas.set_height(height);
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.renderer.resize(&self.device, [width, height]);
    }

    /// Renders the E11 projection fixture on this renderer's device, checks
    /// every case, and hashes the unpadded RGBA readback.
    pub fn run_e11(&self, dpr: f64) -> Promise {
        let device = self.device.clone();
        let queue = self.queue.clone();
        let poll = self.backend == "webgl2";
        future_to_promise(async move { e11(&device, &queue, dpr, poll).await.map(JsValue::from) })
    }
}

impl WebRenderer {
    pub(crate) fn draw(&mut self, scene: SceneView<'_>) -> Result<bool, JsValue> {
        if self.lost() {
            return Err(js_error("GPU device lost"));
        }
        let texture = match self.surface.get_current_texture() {
            CurrentSurfaceTexture::Success(texture)
            | CurrentSurfaceTexture::Suboptimal(texture) => texture,
            CurrentSurfaceTexture::Timeout | CurrentSurfaceTexture::Occluded => return Ok(false),
            CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            CurrentSurfaceTexture::Lost => {
                self.lost.store(true, Ordering::Relaxed);
                return Err(js_error("GPU canvas lost"));
            }
            CurrentSurfaceTexture::Validation => {
                return Err(js_error("GPU canvas validation error"));
            }
        };
        let color = texture.texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        drop(self.renderer.draw(&self.queue, &mut encoder, &color, scene));
        self.queue.submit([encoder.finish()]);
        self.queue.present(texture);
        Ok(true)
    }
}

fn js_error(error: impl Display) -> JsValue {
    js_sys::Error::new(&error.to_string()).into()
}

const E11_SIZES: [[u32; 2]; 8] = [
    [640, 360],
    [641, 361],
    [640, 400],
    [641, 401],
    [480, 360],
    [481, 361],
    [840, 360],
    [841, 361],
];

async fn e11(device: &Device, queue: &Queue, dpr: f64, poll: bool) -> Result<String, JsValue> {
    if dpr != 1.0 && dpr != 1.25 {
        return Err(js_error("E11 requires DPR 1 or 1.25"));
    }
    let fov_y = 55.0_f64.to_radians();
    let yaw = 0.3_f64;
    let pitch = -0.15_f64;
    let offset = 0.18_f64;
    let (sy, cy) = libm::sincos(yaw);
    let (sp, cp) = libm::sincos(pitch);
    let depth_m = 10.0;
    let radius_m = 0.22;
    let x = depth_m * libm::tan(offset);
    // Matches the rotated-camera fixture in the native E11 experiment.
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
    let color_format = wgpu::TextureFormat::Rgba8Unorm;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut renderer = Renderer::new(device, color_format, E11_SIZES[0], 1);
    for css_size in E11_SIZES {
        let size = css_size.map(|size| (f64::from(size) * dpr).round() as u32);
        let [width, height] = size;
        renderer.resize(device, size);
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("E11 color"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: color_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("E11 readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        drop(renderer.draw(
            queue,
            &mut encoder,
            &texture.create_view(&Default::default()),
            scene,
        ));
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
        let slice = buffer.slice(..);
        wait_for_readback(device, &slice, poll).await?;
        let data = slice.get_mapped_range().map_err(js_error)?;
        let mut target_pixels = Pixels::default();
        let mut crosshair = Pixels::default();
        for (y, row) in data.chunks_exact(stride as usize).enumerate() {
            let row = &row[..width as usize * 4];
            for byte in row {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            for (x, &[r, g, b, _]) in row.as_chunks::<4>().0.iter().enumerate() {
                if b > 100 && b > g && g > r.saturating_add(40) {
                    target_pixels.push(x, y);
                }
                if r > 200 && g > 200 && b > 200 {
                    crosshair.push(x, y);
                }
            }
        }
        drop(data);
        buffer.unmap();

        let mid = size.map(|n| f64::from(n) * 0.5);
        let focal = mid[1] / libm::tan(fov_y * 0.5);
        let expected = [mid[0] + focal * libm::tan(offset), mid[1]];
        let target_xy = target_pixels.centroid()?;
        let expected_radius = focal * radius_m / depth_m;
        let area_radius = (f64::from(target_pixels.count) / std::f64::consts::PI).sqrt();
        let crosshair_xy = crosshair.centroid()?;
        let snap = crosshair_offset_px(size);
        for axis in 0..2 {
            if (target_xy[axis] - expected[axis]).abs() > 0.5
                || crosshair_xy[axis] != mid[axis] + f64::from(snap[axis])
            {
                return Err(js_error(format!(
                    "E11 {size:?}: target {target_xy:?}, expected {expected:?}; crosshair {crosshair_xy:?}"
                )));
            }
        }
        if (area_radius - expected_radius).abs() > 0.5 {
            return Err(js_error(format!(
                "E11 {size:?}: target radius {area_radius}, expected {expected_radius}"
            )));
        }
    }
    Ok(format!("{hash:016x}"))
}

async fn wait_for_readback(
    device: &Device,
    slice: &wgpu::BufferSlice<'_>,
    poll: bool,
) -> Result<(), JsValue> {
    if poll {
        // The GL backend requires Rust-side polling; WebGPU is driven by
        // the browser promise. Yield between GL fence polls.
        let result = Rc::new(Cell::new(None));
        let ready = result.clone();
        slice.map_async(wgpu::MapMode::Read, move |status| ready.set(Some(status)));
        let window = web_sys::window().ok_or_else(|| js_error("No browser window"))?;
        for _ in 0..250 {
            device.poll(wgpu::PollType::Poll).map_err(js_error)?;
            if let Some(status) = result.take() {
                return status.map_err(js_error);
            }
            let tick = Promise::new(&mut |resolve, reject| {
                if let Err(error) =
                    window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 4)
                {
                    let _ = reject.call1(&JsValue::UNDEFINED, &error);
                }
            });
            JsFuture::from(tick).await?;
        }
        return Err(js_error("E11 GPU readback timed out"));
    }
    let mapped = Promise::new(&mut |resolve, reject| {
        slice.map_async(wgpu::MapMode::Read, move |status| match status {
            Ok(()) => {
                let _ = resolve.call0(&JsValue::UNDEFINED);
            }
            Err(error) => {
                let _ = reject.call1(&JsValue::UNDEFINED, &js_error(error));
            }
        });
    });
    JsFuture::from(mapped).await?;
    Ok(())
}

#[derive(Default)]
struct Pixels {
    count: u32,
    sum: [f64; 2],
}

impl Pixels {
    fn push(&mut self, x: usize, y: usize) {
        self.sum[0] += x as f64 + 0.5;
        self.sum[1] += y as f64 + 0.5;
        self.count += 1;
    }

    fn centroid(&self) -> Result<[f64; 2], JsValue> {
        if self.count == 0 {
            return Err(js_error(
                "E11 target or crosshair was missing from readback",
            ));
        }
        Ok(self.sum.map(|sum| sum / f64::from(self.count)))
    }
}
