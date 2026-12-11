//! winit owns the window and cursor. Only the explicit live-session action
//! opens a capture backend. The preview has no capture or file output.

use crate::live::{self, Live};
use crate::session::Settings;
use crate::timing::{FrameAllocations, FrameSample, Measurement};
use egui::{Align2, Color32, RichText};
use kf_core::records::control_reason;
use kf_core::{FrameTiming, Radians, SceneTarget, SceneView};
use kf_sim::flick::{DEFAULT_SEED, FlickGen};
use kf_sim::{FlickConfig, TrialState};
use serde_json::{Value, json};
use std::{
    io,
    path::PathBuf,
    process::{self, Command},
    sync::Arc,
    time::{Duration, Instant},
};
use wgpu::{CurrentSurfaceTexture, PresentMode};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{DeviceId, ElementState, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorGrabMode, Window, WindowId};

const BG: Color32 = Color32::from_rgb(15, 25, 34);
const PANEL: Color32 = Color32::from_rgb(22, 36, 47);
const BORDER: Color32 = Color32::from_rgb(55, 75, 87);
const INK: Color32 = Color32::from_rgb(231, 242, 245);
const MUTED: Color32 = Color32::from_rgb(155, 181, 190);
const MINT: Color32 = Color32::from_rgb(140, 230, 191);
const ATTENTION: Color32 = Color32::from_rgb(255, 190, 141);
const STATS_REFRESH: Duration = Duration::from_millis(250);
const REALTIME_RENDER_PRIORITY: u32 = 1;
const REALTIME_RENDER_CPU_LIMIT_US: u64 = 100_000;

pub enum Launch {
    Preview,
    X11(u16),
    PreviewTiming(usize),
    Benchmark(Benchmark),
}

pub struct Benchmark {
    pub duration: Duration,
    pub root: PathBuf,
    pub foreground: bool,
    pub realtime_render: bool,
}

pub fn run(launch: Launch) -> Result<(), Box<dyn std::error::Error>> {
    let loop_ = EventLoop::new()?;
    let (device, measurement, benchmark) = match launch {
        Launch::Preview => (None, None, None),
        Launch::X11(id) => (Some(id), None, None),
        Launch::PreviewTiming(frames) => (None, Some(Measurement::preview(frames)), None),
        Launch::Benchmark(options) => (
            None,
            Some(Measurement::benchmark(options.duration)),
            Some(options),
        ),
    };
    let capture_help = match device {
        Some(id) => live::backend(id).err().map(|error| error.to_string()),
        None => Some("Launch with --x11-device ID to enable local recording.".into()),
    };
    let config = FlickConfig::default();
    let preview = FlickGen::new(DEFAULT_SEED, 0, &config).next(&config);
    let mut app = Trainer {
        device,
        capture_help,
        gfx: None,
        live: None,
        settings: Settings::default(),
        preview: [SceneTarget {
            center_m: preview.pos,
            radius_m: preview.radius_m,
        }],
        notice: None,
        last_cpu_ms: None,
        last_frame_at: None,
        last_cpu_at: None,
        last_present_end: None,
        last_interval_ms: None,
        next_stats_refresh: Instant::now(),
        hud_status: None,
        pending_timing: None,
        rendered_state: None,
        measurement,
        benchmark,
        fatal: None,
        occluded: false,
    };
    loop_.run_app(&mut app)?;
    if let Some(error) = app.fatal {
        return Err(error.into());
    }
    Ok(())
}

struct Trainer {
    device: Option<u16>,
    capture_help: Option<String>,
    gfx: Option<Graphics>,
    live: Option<Live>,
    settings: Settings,
    preview: [SceneTarget; 1],
    notice: Option<(String, bool)>,
    last_cpu_ms: Option<f64>,
    last_frame_at: Option<Instant>,
    last_cpu_at: Option<Instant>,
    last_present_end: Option<Instant>,
    last_interval_ms: Option<f64>,
    next_stats_refresh: Instant,
    hud_status: Option<(&'static str, u64, u64)>,
    pending_timing: Option<FrameTiming>,
    rendered_state: Option<([u32; 2], f64, PresentMode)>,
    measurement: Option<Measurement>,
    benchmark: Option<Benchmark>,
    fatal: Option<io::Error>,
    occluded: bool,
}

impl ApplicationHandler for Trainer {
    fn new_events(&mut self, _events: &ActiveEventLoop, _cause: StartCause) {
        if let Some(gfx) = &self.gfx
            && gfx
                .next_redraw
                .is_some_and(|(_, due)| Instant::now() >= due)
        {
            // X11 dispatches redraw requests in this iteration, after native events.
            gfx.window.request_redraw();
        }
    }

    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        events.listen_device_events(DeviceEvents::Never);
        let attributes = Window::default_attributes()
            .with_title("KineForge — Static flick")
            .with_inner_size(LogicalSize::new(1080, 680))
            .with_min_inner_size(LogicalSize::new(480, 360))
            .with_active(
                self.measurement.is_none() || self.benchmark.as_ref().is_some_and(|b| b.foreground),
            );
        match events
            .create_window(attributes)
            .map_err(io::Error::other)
            .and_then(|window| Graphics::new(Arc::new(window), events))
        {
            Ok(graphics) => {
                if let Some(benchmark) = &self.benchmark {
                    let mut render_header = graphics.render_header();
                    if benchmark.realtime_render {
                        if let Err(error) = graphics.request_realtime_render() {
                            self.fatal = Some(error);
                            events.exit();
                            return;
                        }
                        render_header["render_thread_scheduling"] = json!({
                            "policy": "SCHED_RR",
                            "priority": REALTIME_RENDER_PRIORITY,
                            "continuous_cpu_limit_us": REALTIME_RENDER_CPU_LIMIT_US,
                        });
                    }
                    match Live::start_benchmark(
                        benchmark.root.clone(),
                        self.settings,
                        render_header,
                    ) {
                        Ok(live) => self.live = Some(live),
                        Err(error) => {
                            self.fatal = Some(error);
                            events.exit();
                            return;
                        }
                    }
                    if benchmark.foreground {
                        graphics.window.focus_window();
                    }
                }
                graphics.window.request_redraw();
                self.gfx = Some(graphics);
            }
            Err(error) => {
                self.fatal = Some(error);
                events.exit();
            }
        }
    }

    fn suspended(&mut self, events: &ActiveEventLoop) {
        self.end(control_reason::VISIBILITY_HIDDEN, None);
        self.gfx = None;
        if self.benchmark.is_some() {
            self.fatal = Some(io::Error::other("The benchmark window was suspended."));
            events.exit();
        }
    }

    fn exiting(&mut self, _events: &ActiveEventLoop) {
        self.end(control_reason::USER, None);
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(gfx) = &mut self.gfx else { return };
        if gfx.window.id() != id {
            return;
        }
        // Trial input belongs to the capture backend. Keep the last pointer
        // position for the settings menu without queuing trial clicks in egui.
        let skip_ui_input = match &event {
            WindowEvent::RedrawRequested => true,
            WindowEvent::CursorMoved {
                device_id,
                position,
            } if self.live.is_some() => {
                gfx.trial_pointer = Some((*device_id, *position));
                true
            }
            WindowEvent::CursorLeft { .. } => {
                gfx.trial_pointer = None;
                false
            }
            WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::KeyboardInput { .. } => self.live.is_some(),
            _ => false,
        };
        if !skip_ui_input {
            gfx.hud_dirty |= gfx.egui_state.on_window_event(&gfx.window, &event).repaint;
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.end(control_reason::USER, None);
                if self.benchmark.is_some() {
                    self.fatal = Some(io::Error::other("The benchmark window was closed."));
                }
                events.exit();
            }
            WindowEvent::Focused(false) if self.benchmark.is_none() => {
                self.end(control_reason::FOCUS_LOST, None)
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                gfx.next_redraw = None;
                if occluded {
                    self.end(control_reason::VISIBILITY_HIDDEN, None);
                    if self.benchmark.is_some() {
                        self.fatal = Some(io::Error::other("The benchmark window was hidden."));
                        events.exit();
                    }
                } else if let Some(gfx) = &self.gfx {
                    gfx.window.request_redraw();
                }
            }
            WindowEvent::Resized(size) => gfx.resize([size.width, size.height]),
            WindowEvent::ScaleFactorChanged { .. } => gfx.hud_dirty = true,
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                self.end(control_reason::USER, None);
                if self.benchmark.is_some() {
                    self.fatal = Some(io::Error::other("The benchmark was stopped."));
                    events.exit();
                }
            }
            WindowEvent::RedrawRequested => {
                let started = Instant::now();
                if gfx.next_redraw.is_some_and(|(_, due)| started < due)
                    || (gfx.pace_fifo && (self.occluded || !gfx.drawable || events.exiting()))
                {
                    return;
                }
                if let Err(error) = self.redraw(events) {
                    self.end(control_reason::CONTEXT_LOST, Some(&error.to_string()));
                    self.fatal = Some(error);
                    events.exit();
                }
                if let Some(gfx) = &mut self.gfx
                    && !self.occluded
                    && gfx.drawable
                    && !events.exiting()
                {
                    gfx.schedule_redraw(started);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        let next_redraw = self.gfx.as_ref().and_then(|gfx| gfx.next_redraw);
        events.set_control_flow(match next_redraw {
            Some((_, due)) => ControlFlow::WaitUntil(due),
            None => ControlFlow::Wait,
        });
    }
}

impl Trainer {
    fn redraw(&mut self, events: &ActiveEventLoop) -> io::Result<()> {
        if let Some((reason, detail)) = self.live.as_ref().and_then(Live::problem) {
            self.end(reason, Some(detail));
            if self.benchmark.is_some() {
                return Err(io::Error::other(detail));
            }
        }
        let window_start = Instant::now();
        let Some(gfx) = &mut self.gfx else {
            return Ok(());
        };
        let mut allocations = FrameAllocations::new(self.measurement.is_some());
        let start = self.live.as_ref().map(|live| live.clock.now());
        let Some(texture) = allocations.renderer(|| gfx.acquire())? else {
            return Ok(());
        };
        let cpu_start = Instant::now();
        let mut frame_message = self
            .live
            .as_mut()
            .zip(start)
            .map(|(live, start)| live.frame(start, None))
            .transpose()?
            .flatten();
        let captured = self.live.is_some();
        let attempt = self
            .live
            .as_ref()
            .and_then(|live| live.run.sim.current_attempt());
        let hits = attempt.map_or(0, |a| a.hits);
        let shots = attempt.map_or(0, |a| a.shots);
        let status_text = match self.live.as_ref() {
            Some(_) if self.benchmark.is_some() => "Synthetic benchmark",
            Some(live) if live.run.sim.trial_state() == TrialState::Idle => {
                "Opening selected X11 source…"
            }
            Some(_) => "Recording locally",
            None => "Preview",
        };
        let mut action = HudAction {
            start: false,
            mode: gfx.mode,
        };
        let hud_start = Instant::now();
        let metrics_due = window_start >= self.next_stats_refresh;
        if metrics_due || self.hud_status.is_none_or(|shown| shown.0 != status_text) {
            self.hud_status = Some((status_text, hits, shots));
            self.next_stats_refresh = window_start + STATS_REFRESH;
            gfx.hud_dirty = true;
        }
        let (_, hits, shots) = self.hud_status.expect("HUD status initialized");
        let refresh_hud = gfx.hud_dirty || gfx.hud_repaint_at.is_some_and(|at| at <= hud_start);
        let output = refresh_hud.then(|| {
            allocations.hud(|| {
                let raw = gfx.egui_state.take_egui_input(&gfx.window);
                gfx.egui.run_ui(raw, |ui| {
                    let response = hud(
                        ui.ctx(),
                        Hud {
                            status: status_text,
                            captured,
                            hits,
                            shots,
                            cpu_ms: self.last_cpu_ms,
                            interval_ms: self.last_interval_ms,
                            present_modes: &gfx.modes,
                            mode: gfx.mode,
                            settings: &mut self.settings,
                            capture_help: self.capture_help.as_deref(),
                            notice: self.notice.as_ref(),
                        },
                    );
                    action.start |= response.start;
                    if response.mode != gfx.mode {
                        action.mode = response.mode;
                    }
                })
            })
        });
        let hud_logic = hud_start.elapsed();
        let scene = match &mut self.live {
            Some(live) => live.run.scene(self.settings),
            None => SceneView {
                yaw: Radians(0.0),
                pitch: Radians(0.0),
                vertical_fov: Radians(self.settings.vertical_fov_deg.to_radians()),
                targets: &self.preview,
            },
        };
        let (view, mut encoder) = allocations.renderer(|| {
            (
                texture.texture.create_view(&Default::default()),
                gfx.device.create_command_encoder(&Default::default()),
            )
        });
        let hud_upload = Instant::now();
        let (extra, free_textures) =
            allocations.hud(|| gfx.prepare_egui(events, &mut encoder, output));
        let hud_upload_time = hud_upload.elapsed();
        let mut pass = allocations.renderer(|| {
            gfx.renderer
                .draw(&gfx.queue, &mut encoder, &view, scene)
                .forget_lifetime()
        });
        let hud_draw = Instant::now();
        if let Some(paint) = &gfx.hud_paint {
            allocations.hud(|| {
                gfx.egui_renderer
                    .render(&mut pass, &paint.jobs, &paint.screen);
            });
        }
        let hud_time = hud_logic + hud_upload_time + hud_draw.elapsed();
        let commands = allocations.renderer(|| {
            drop(pass);
            encoder.finish()
        });
        let submit_time = self.live.as_ref().map(|live| live.clock.now());
        allocations.renderer(|| gfx.queue.submit(extra.into_iter().chain([commands])));
        if !free_textures.is_empty() {
            allocations.hud(|| {
                for id in free_textures {
                    gfx.egui_renderer.free_texture(&id);
                }
            });
        }
        if let (Some(live), Some(mut msg), Some(t_submit_ns)) =
            (&mut self.live, frame_message.take(), submit_time)
        {
            // Timing resolves after this frame is handed off. Record it in
            // the next message, including the final message on stop.
            msg.timing = self.pending_timing.take();
            let signature = (
                gfx.size(),
                gfx.window.scale_factor(),
                gfx.config.present_mode,
            );
            if self.rendered_state != Some(signature) {
                msg.render_state = Some(gfx.render_state());
                self.rendered_state = Some(signature);
            }
            live.submit(msg)?;
            self.pending_timing = Some(FrameTiming {
                frame: live.run.next_frame - 1,
                t_submit_ns,
                t_present_ns: None,
                cpu_ns: cpu_start.elapsed().as_nanos().min(u128::from(u32::MAX - 1)) as u32,
                gpu_ns: None,
            });
        }
        let cpu_time = cpu_start.elapsed();
        let present_start = Instant::now();
        allocations.renderer(|| {
            gfx.window.pre_present_notify();
            gfx.queue.present(texture);
        });
        let present_end = Instant::now();
        #[cfg(feature = "alloc-probe")]
        allocations.renderer(|| drop(view));
        let interval = self
            .last_frame_at
            .replace(window_start)
            .map(|prev| window_start - prev);
        self.last_cpu_ms = Some(cpu_time.as_secs_f64() * 1000.0);
        self.last_interval_ms = interval.map(|d| d.as_secs_f64() * 1000.0);
        if let Some(probe) = &mut self.measurement
            && (self.benchmark.is_none()
                || self
                    .live
                    .as_ref()
                    .is_some_and(|live| live.run.next_frame > 0))
        {
            let cpu_interval = self
                .last_cpu_at
                .replace(cpu_start)
                .map(|prev| cpu_start - prev);
            let dispatch = self
                .last_present_end
                .replace(present_end)
                .map(|prev| window_start - prev);
            if probe.add(
                FrameSample {
                    cpu: cpu_time,
                    hud: hud_time,
                    interval,
                    cpu_interval,
                    acquire: cpu_start - window_start,
                    present: present_end - present_start,
                    dispatch,
                    hud_rebuilt: refresh_hud,
                    focused: gfx.window.has_focus(),
                    #[cfg(feature = "alloc-probe")]
                    allocations,
                },
                present_end,
            ) {
                let refresh = gfx
                    .window
                    .current_monitor()
                    .and_then(|monitor| monitor.refresh_rate_millihertz());
                probe.report(gfx.size(), refresh);
                if self.benchmark.is_some() {
                    self.end(control_reason::EXPERIMENT_SCHEDULE, None);
                }
                events.exit();
                return Ok(());
            }
        }
        if gfx.mode != action.mode && self.benchmark.as_ref().is_none_or(|b| !b.realtime_render) {
            gfx.set_mode(action.mode);
        }
        if self.benchmark.is_none() && self.live.as_ref().is_some_and(Live::done) {
            self.end(control_reason::SCENARIO_COMPLETE, None);
        } else if action.start {
            self.start();
        }
        Ok(())
    }

    fn start(&mut self) {
        let (Some(device), Some(gfx)) = (self.device, &mut self.gfx) else {
            return;
        };
        if !gfx.window.has_focus() || self.live.is_some() {
            return;
        }
        let grab = gfx
            .window
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| gfx.window.set_cursor_grab(CursorGrabMode::Confined));
        let started = grab
            .map_err(io::Error::other)
            .and_then(|()| Live::start(device, self.settings, gfx.render_header()));
        match started {
            Ok(live) => {
                gfx.window.set_cursor_visible(false);
                self.live = Some(live);
                self.rendered_state = None;
                gfx.hud_dirty = true;
                self.notice = None;
            }
            Err(error) => {
                release(&gfx.window);
                eprintln!("kf-trainer: could not start recording: {error}");
                self.notice = Some((error.to_string(), true));
                gfx.hud_dirty = true;
            }
        }
    }

    fn end(&mut self, reason: u16, detail: Option<&str>) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        live.seal_input();
        if let Some(gfx) = &mut self.gfx {
            if let Some((device_id, position)) = gfx.trial_pointer.take() {
                let _ = gfx.egui_state.on_window_event(
                    &gfx.window,
                    &WindowEvent::CursorMoved {
                        device_id,
                        position,
                    },
                );
            }
            release(&gfx.window);
            gfx.hud_dirty = true;
        }
        let score = (reason == control_reason::SCENARIO_COMPLETE)
            .then(|| {
                live.run
                    .sim
                    .attempts()
                    .last()
                    .and_then(|attempt| attempt.score())
            })
            .flatten();
        let timing = self.pending_timing.take();
        let final_frame = live
            .frame(live.clock.now(), Some(reason))
            .and_then(|frame| {
                frame.map_or(Ok(()), |mut frame| {
                    frame.timing = timing;
                    live.submit(frame)
                })
            });
        let result = live.finish(reason);
        match (result, final_frame, detail) {
            (Err(error), _, _) | (_, Err(error), _) => {
                if self.benchmark.is_some() {
                    self.fatal = Some(error);
                } else {
                    eprintln!("kf-trainer: recording failed: {error}");
                    self.notice = Some((error.to_string(), true));
                }
            }
            (Ok(path), Ok(()), detail) => {
                let saved = path.is_some();
                if let Some(path) = path {
                    println!("{}", path.display());
                }
                let info = match (detail, saved, score) {
                    (Some(detail), _, _) => detail.into(),
                    (None, false, _) => "Recording stopped before a source opened.".into(),
                    (None, true, Some(score)) => format!("Score {score}. Local session saved."),
                    (None, true, None) => "Recording ended. Local session saved.".into(),
                };
                self.notice = Some((info, detail.is_some()));
            }
        }
    }
}

fn release(window: &Window) {
    let _ = window.set_cursor_grab(CursorGrabMode::None);
    window.set_cursor_visible(true);
}

struct Graphics {
    window: Arc<Window>,
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    mode: PresentMode,
    modes: Vec<PresentMode>,
    renderer: kf_render::Renderer,
    egui: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    hud_paint: Option<HudPaint>,
    hud_dirty: bool,
    hud_repaint_at: Option<Instant>,
    trial_pointer: Option<(DeviceId, PhysicalPosition<f64>)>,
    drawable: bool,
    pace_fifo: bool,
    next_redraw: Option<(Duration, Instant)>,
}

struct HudPaint {
    jobs: Vec<egui::ClippedPrimitive>,
    screen: egui_wgpu::ScreenDescriptor,
}

impl Graphics {
    fn new(window: Arc<Window>, events: &ActiveEventLoop) -> io::Result<Self> {
        let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
            events.owned_display_handle(),
        ));
        desc.backends = if cfg!(target_os = "windows") {
            wgpu::Backends::DX12
        } else if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        };
        let instance = wgpu::Instance::new(desc.with_env());
        let surface = instance
            .create_surface(window.clone())
            .map_err(io::Error::other)?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(io::Error::other)?;
        #[cfg(target_os = "linux")]
        let pace_fifo = {
            use winit::platform::x11::ActiveEventLoopExtX11;

            events.is_x11() && adapter.get_info().backend == wgpu::Backend::Vulkan
        };
        #[cfg(not(target_os = "linux"))]
        let pace_fifo = false;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(io::Error::other)?;
        let inner = window.inner_size();
        let size = [inner.width.max(1), inner.height.max(1)];
        let mut config = surface
            .get_default_config(&adapter, size[0], size[1])
            .ok_or_else(|| io::Error::other("The selected GPU cannot present to this window."))?;
        let features = surface.get_capabilities(&adapter);
        if let Some(format) = features.formats.iter().find(|f| f.is_srgb()) {
            config.format = *format;
        }
        config.present_mode = PresentMode::Fifo;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        let renderer = kf_render::Renderer::new(
            &device,
            config.format,
            size,
            FlickConfig::default().concurrent as usize,
        );
        let egui = egui::Context::default();
        style(&egui);
        let egui_renderer = egui_wgpu::Renderer::new(
            &device,
            config.format,
            egui_wgpu::RendererOptions {
                depth_stencil_format: Some(kf_render::DEPTH_FORMAT),
                ..Default::default()
            },
        );
        let egui_state = egui_winit::State::new(
            egui.clone(),
            egui::ViewportId::ROOT,
            &*window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        Ok(Self {
            window,
            instance,
            surface,
            adapter,
            device,
            queue,
            config,
            mode: PresentMode::Fifo,
            modes: features.present_modes,
            renderer,
            egui,
            egui_state,
            egui_renderer,
            hud_paint: None,
            hud_dirty: true,
            hud_repaint_at: None,
            trial_pointer: None,
            drawable: inner.width > 0 && inner.height > 0,
            pace_fifo,
            next_redraw: None,
        })
    }

    fn fifo_redraw_period(&self) -> Option<Duration> {
        (self.pace_fifo && self.config.present_mode == PresentMode::Fifo)
            .then(|| self.window.current_monitor()?.refresh_rate_millihertz())
            .flatten()
            .filter(|&millihertz| millihertz > 0)
            .map(|millihertz| Duration::from_secs_f64(1000.0 / f64::from(millihertz)))
    }

    fn schedule_redraw(&mut self, started: Instant) {
        self.next_redraw = self.fifo_redraw_period().map(|period| {
            // Preserve the phase across ordinary wakeup jitter. Rebase after a
            // missed slot or a refresh change to avoid a burst of redraws.
            let due = self
                .next_redraw
                .filter(|(previous, _)| *previous == period)
                .map(|(_, due)| due + period)
                .filter(|&due| due > started)
                .unwrap_or(started + period);
            (period, due)
        });
        if self.next_redraw.is_none() {
            self.window.request_redraw();
        }
    }

    fn request_realtime_render(&self) -> io::Result<()> {
        if self.fifo_redraw_period().is_none() {
            return Err(io::Error::other(
                "Realtime rendering requires Linux X11, Vulkan and refresh-paced FIFO.",
            ));
        }

        // Winit runs on the initial thread, whose Linux TID equals the PID.
        // RealtimeKit resets scheduling for new threads. The kernel limit
        // bounds continuous realtime CPU use between blocking waits.
        let tid = process::id().to_string();
        let limit =
            format!("--rttime={REALTIME_RENDER_CPU_LIMIT_US}:{REALTIME_RENDER_CPU_LIMIT_US}");
        let output = Command::new("prlimit")
            .args(["--pid", &tid, &limit])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Could not set the render CPU limit. {}",
                String::from_utf8_lossy(&output.stderr).trim(),
            )));
        }
        let service = "org.freedesktop.RealtimeKit1";
        let output = Command::new("busctl")
            .args([
                "--system",
                "--timeout=2",
                "--allow-interactive-authorization=no",
                "call",
                service,
                "/org/freedesktop/RealtimeKit1",
                service,
                "MakeThreadRealtimeWithPID",
                "ttu",
                &tid,
                &tid,
                &REALTIME_RENDER_PRIORITY.to_string(),
            ])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "RealtimeKit did not grant render priority. {}",
                String::from_utf8_lossy(&output.stderr).trim(),
            )));
        }
        Ok(())
    }

    fn size(&self) -> [u32; 2] {
        [self.config.width, self.config.height]
    }

    fn resize(&mut self, size: [u32; 2]) {
        self.drawable = !size.contains(&0);
        if !self.drawable || self.size() != size {
            self.next_redraw = None;
        }
        if self.drawable {
            if self.size() != size {
                self.hud_dirty = true;
                [self.config.width, self.config.height] = size;
                self.surface.configure(&self.device, &self.config);
                self.renderer.resize(&self.device, size);
            }
            self.window.request_redraw();
        }
    }

    fn set_mode(&mut self, mode: PresentMode) {
        self.mode = mode;
        self.next_redraw = None;
        self.hud_dirty = true;
        self.config.present_mode = if mode == PresentMode::AutoNoVsync {
            [
                PresentMode::Immediate,
                PresentMode::Mailbox,
                PresentMode::Fifo,
            ]
            .into_iter()
            .find(|m| self.modes.contains(m))
            .unwrap_or(PresentMode::Fifo)
        } else {
            mode
        };
        if self.drawable {
            self.surface.configure(&self.device, &self.config);
        }
    }

    fn acquire(&mut self) -> io::Result<Option<wgpu::SurfaceTexture>> {
        if !self.drawable {
            return Ok(None);
        }
        match self.surface.get_current_texture() {
            CurrentSurfaceTexture::Success(frame) | CurrentSurfaceTexture::Suboptimal(frame) => {
                Ok(Some(frame))
            }
            CurrentSurfaceTexture::Timeout | CurrentSurfaceTexture::Occluded => Ok(None),
            CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                Ok(None)
            }
            CurrentSurfaceTexture::Lost => {
                self.surface = self
                    .instance
                    .create_surface(self.window.clone())
                    .map_err(io::Error::other)?;
                self.surface.configure(&self.device, &self.config);
                Ok(None)
            }
            CurrentSurfaceTexture::Validation => {
                Err(io::Error::other("Surface acquisition failed validation."))
            }
        }
    }

    fn prepare_egui(
        &mut self,
        events: &ActiveEventLoop,
        encoder: &mut wgpu::CommandEncoder,
        output: Option<egui::FullOutput>,
    ) -> (Vec<wgpu::CommandBuffer>, Vec<egui::TextureId>) {
        let mut extra = Vec::new();
        let mut free = Vec::new();
        if let Some(mut output) = output {
            self.hud_repaint_at = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .and_then(|root| Instant::now().checked_add(root.repaint_delay));
            self.egui_state.handle_platform_output_with_event_loop(
                &self.window,
                events,
                output.platform_output,
            );
            let jobs = self.egui.tessellate(output.shapes, output.pixels_per_point);
            let screen = egui_wgpu::ScreenDescriptor {
                size_in_pixels: self.size(),
                pixels_per_point: output.pixels_per_point,
            };
            for (id, deltas) in &output.textures_delta.set {
                for delta in deltas {
                    self.egui_renderer
                        .update_texture(&self.device, &self.queue, *id, delta);
                }
            }
            extra = self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                encoder,
                &jobs,
                &screen,
            );
            free.extend(output.textures_delta.free.iter().copied());
            output.textures_delta.clear();
            // Textures can be freed after submit for this frame. Callbacks
            // need preparation every frame if the HUD gains any later.
            self.hud_dirty = !free.is_empty()
                || jobs
                    .iter()
                    .any(|job| matches!(job.primitive, egui::epaint::Primitive::Callback(_)));
            self.hud_paint = Some(HudPaint { jobs, screen });
        }
        (extra, free)
    }

    fn render_state(&self) -> Value {
        json!({"surface_px": self.size(), "dpr": self.window.scale_factor(),
            "crosshair_offset_px": kf_render::crosshair_offset_px(self.size()),
            "present_mode": mode_name(self.config.present_mode), "frame_cap_hz": null})
    }

    fn render_header(&self) -> Value {
        let mut value = self.render_state();
        value["backend"] = json!(format!("{:?}", self.adapter.get_info().backend));
        value["desired_maximum_frame_latency"] = json!(self.config.desired_maximum_frame_latency);
        value
    }
}

fn mode_name(mode: PresentMode) -> &'static str {
    match mode {
        PresentMode::Fifo => "fifo",
        PresentMode::Mailbox => "mailbox",
        PresentMode::Immediate => "immediate",
        PresentMode::AutoNoVsync => "auto_no_vsync",
        PresentMode::AutoVsync => "auto_vsync",
        PresentMode::FifoRelaxed => "fifo_relaxed",
    }
}

fn mode_label(mode: PresentMode) -> &'static str {
    match mode {
        PresentMode::Fifo => "FIFO · VSync",
        PresentMode::Mailbox => "Mailbox",
        PresentMode::AutoNoVsync => "Auto no VSync",
        _ => mode_name(mode),
    }
}

fn style(ctx: &egui::Context) {
    let mut style = egui::Style::default();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.override_text_color = Some(INK);
    visuals.selection.bg_fill = Color32::from_rgb(35, 83, 73);
    visuals.selection.stroke.color = MINT;
    visuals.widgets.inactive.bg_fill = PANEL;
    visuals.widgets.inactive.weak_bg_fill = PANEL;
    visuals.widgets.inactive.bg_stroke.color = BORDER;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(39, 61, 73);
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.active.bg_fill = visuals.selection.bg_fill;
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.interact_size.y = 26.0;
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style);
}

struct Hud<'a> {
    status: &'a str,
    captured: bool,
    hits: u64,
    shots: u64,
    cpu_ms: Option<f64>,
    interval_ms: Option<f64>,
    present_modes: &'a [PresentMode],
    mode: PresentMode,
    settings: &'a mut Settings,
    capture_help: Option<&'a str>,
    notice: Option<&'a (String, bool)>,
}

struct HudAction {
    start: bool,
    mode: PresentMode,
}

fn hud(ctx: &egui::Context, hud: Hud<'_>) -> HudAction {
    let mut action = HudAction {
        start: false,
        mode: hud.mode,
    };
    let format_ms = |ms: Option<f64>| ms.map_or_else(|| "—".to_owned(), |ms| format!("{ms:.2} ms"));
    let timing = format!(
        "CPU {}   Frame {}",
        format_ms(hud.cpu_ms),
        format_ms(hud.interval_ms)
    );
    // These labels have no interactions. Paint them without building widget layouts.
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("status HUD"),
    ));
    let rect = ctx.content_rect();
    let left = rect.left() + 22.0;
    let top = rect.top() + 18.0;
    painter.text(
        egui::pos2(left, top),
        Align2::LEFT_TOP,
        "Static flick",
        egui::FontId::proportional(23.0),
        INK,
    );
    painter.text(
        egui::pos2(left, top + 32.0),
        Align2::LEFT_TOP,
        hud.status,
        egui::FontId::proportional(14.0),
        if hud.captured { MINT } else { MUTED },
    );
    painter.text(
        rect.right_top() + egui::vec2(-22.0, 19.0),
        Align2::RIGHT_TOP,
        timing,
        egui::FontId::monospace(14.0),
        MUTED,
    );
    if hud.captured {
        painter.text(
            egui::pos2(left, top + 54.0),
            Align2::LEFT_TOP,
            format!("{} / {} hits", hud.hits, hud.shots),
            egui::FontId::proportional(14.0),
            INK,
        );
        painter.text(
            egui::pos2(left, rect.bottom() - 18.0),
            Align2::LEFT_BOTTOM,
            "Esc ends recording",
            egui::FontId::proportional(14.0),
            MUTED,
        );
        return action;
    }
    egui::Area::new(egui::Id::unique("trial settings"))
        .anchor(Align2::LEFT_BOTTOM, egui::vec2(22.0, -22.0))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(BG)
                .stroke(egui::Stroke::new(1.0, BORDER))
                .corner_radius(10)
                .inner_margin(16)
                .show(ui, |ui| {
                    ui.set_width(276.0);
                    egui::Grid::new("trial controls")
                        .num_columns(2)
                        .spacing([20.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("Sensitivity");
                            ui.add(
                                egui::DragValue::new(&mut hud.settings.sensitivity)
                                    .range(0.1..=5.0)
                                    .speed(0.01)
                                    .fixed_decimals(2)
                                    .suffix("×"),
                            );
                            ui.end_row();
                            ui.label("Vertical FOV");
                            ui.add(
                                egui::DragValue::new(&mut hud.settings.vertical_fov_deg)
                                    .range(25.0..=115.0)
                                    .speed(0.5)
                                    .max_decimals(1)
                                    .suffix("°"),
                            );
                            ui.end_row();
                            ui.label("Present mode");
                            egui::ComboBox::from_id_salt("present mode")
                                .selected_text(mode_label(action.mode))
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        PresentMode::Fifo,
                                        PresentMode::AutoNoVsync,
                                        PresentMode::Mailbox,
                                    ] {
                                        if mode != PresentMode::Mailbox
                                            || hud.present_modes.contains(&mode)
                                        {
                                            ui.selectable_value(
                                                &mut action.mode,
                                                mode,
                                                mode_label(mode),
                                            );
                                        }
                                    }
                                });
                            ui.end_row();
                        });
                    ui.separator();
                    if let Some(help) = hud.capture_help {
                        ui.label(RichText::new(help).color(MUTED).size(12.0));
                    } else {
                        let button =
                            egui::Button::new(RichText::new("Start recording").color(BG).strong())
                                .fill(MINT);
                        action.start = ui.add_sized([ui.available_width(), 31.0], button).clicked();
                    }
                    if let Some((notice, error)) = hud.notice {
                        ui.label(
                            RichText::new(notice)
                                .color(if *error { ATTENTION } else { MINT })
                                .size(12.0),
                        );
                    }
                });
        });
    action
}
