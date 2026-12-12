//! winit owns the window and cursor. Only the explicit live-session action
//! opens a capture backend. The preview has no capture or file output.

use crate::latency_patch::OpticalPatch;
use crate::live::{self, Live};
use crate::practice::Practice;
use crate::results::Results;
use crate::results_ui::{self, ResultsAction};
use crate::session::Settings;
use crate::timing::{FrameAllocations, FrameSample, Measurement};
use crate::ui::{AppUi, Hud, HudAction, ResultsPlacement, hud, style};
use kf_core::records::control_reason;
use kf_core::{FrameTiming, Radians, SceneTarget, SceneView};
use kf_sim::experiment::ExperimentLink;
use kf_sim::flick::FlickGen;
use kf_sim::training::Family;
use kf_sim::{Scenario, Sim, TrialState};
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
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

const STATS_REFRESH: Duration = Duration::from_millis(250);
const HIT_ACCENT: Duration = Duration::from_millis(145);
const REALTIME_RENDER_PRIORITY: u32 = 1;
const REALTIME_RENDER_CPU_LIMIT_US: u64 = 100_000;

pub enum Launch {
    Preview,
    X11(u16),
    OpticalPatch(Option<u16>),
    PreviewTiming(usize),
    Benchmark(Benchmark),
}

pub struct Benchmark {
    pub duration: Duration,
    pub root: PathBuf,
    pub foreground: bool,
    pub realtime_render: bool,
}

pub fn run(
    launch: Launch,
    settings: Settings,
    fixed_scenario: bool,
    experiment: Option<ExperimentLink>,
) -> Result<(), Box<dyn std::error::Error>> {
    let loop_ = EventLoop::new()?;
    let latency_patch = matches!(&launch, Launch::OpticalPatch(_));
    let (device, measurement, benchmark) = match launch {
        Launch::Preview => (None, None, None),
        Launch::X11(id) => (Some(id), None, None),
        Launch::OpticalPatch(device) => (device, None, None),
        Launch::PreviewTiming(frames) => (None, Some(Measurement::preview(frames)), None),
        Launch::Benchmark(options) => (
            None,
            Some(Measurement::benchmark(options.duration)),
            Some(options),
        ),
    };
    let capture_help = match device {
        Some(id) => live::backend(id).err().map(|error| error.to_string()),
        None if cfg!(target_os = "linux") => {
            Some("Practice is unrecorded. Launch with --x11-device ID for X11 recording.".into())
        }
        None => Some("Practice is unrecorded.".into()),
    };
    let mut results = Results::default();
    let data_root = measurement.is_none().then(live::data_root).transpose();
    let storage_error = data_root.as_ref().err().map(ToString::to_string);
    let data_root = data_root.ok().flatten();
    if let Some(root) = &data_root {
        results.refresh(root.clone());
    }
    let mut app = Trainer {
        device,
        capture_help,
        gfx: None,
        live: None,
        practice: None,
        settings,
        preview: preview_target(settings),
        fixed_scenario,
        experiment,
        notice: storage_error.map(|error| (error, true)),
        ui: AppUi::default(),
        results,
        data_root,
        accent_crosshair: false,
        previous_hits: 0,
        hit_accent_until: None,
        last_cpu_ms: None,
        last_frame_at: None,
        last_cpu_at: None,
        last_present_end: None,
        last_interval_ms: None,
        next_stats_refresh: Instant::now(),
        hud_snapshot: None,
        pending_timing: None,
        rendered_state: None,
        measurement,
        benchmark,
        latency_patch,
        fatal: None,
        occluded: false,
    };
    loop_.run_app(&mut app)?;
    if let Some(error) = app.fatal {
        return Err(error.into());
    }
    Ok(())
}

fn preview_target(settings: Settings) -> [SceneTarget; 1] {
    let config = settings.scenario.flick_config();
    let target = FlickGen::new(settings.seed, 0, &config).next(&config);
    let center_m = if matches!(settings.scenario, Scenario::Training(Family::CentreOut, _)) {
        [0.0, 0.0, -config.distance_m]
    } else {
        target.pos
    };
    [SceneTarget {
        center_m,
        radius_m: target.radius_m,
    }]
}

struct Trainer {
    device: Option<u16>,
    capture_help: Option<String>,
    gfx: Option<Graphics>,
    live: Option<Live>,
    practice: Option<Practice>,
    settings: Settings,
    fixed_scenario: bool,
    experiment: Option<ExperimentLink>,
    preview: [SceneTarget; 1],
    notice: Option<(String, bool)>,
    ui: AppUi,
    results: Results,
    data_root: Option<PathBuf>,
    accent_crosshair: bool,
    previous_hits: u64,
    hit_accent_until: Option<Instant>,
    last_cpu_ms: Option<f64>,
    last_frame_at: Option<Instant>,
    last_cpu_at: Option<Instant>,
    last_present_end: Option<Instant>,
    last_interval_ms: Option<f64>,
    next_stats_refresh: Instant,
    hud_snapshot: Option<HudSnapshot>,
    pending_timing: Option<FrameTiming>,
    rendered_state: Option<([u32; 2], f64, PresentMode)>,
    measurement: Option<Measurement>,
    benchmark: Option<Benchmark>,
    latency_patch: bool,
    fatal: Option<io::Error>,
    occluded: bool,
}

struct HudSnapshot {
    status: &'static str,
    hits: u64,
    shots: u64,
    time_on_target: Option<f64>,
    elapsed_s: Option<f64>,
}

fn elapsed_attempt_ns(sim: &Sim, start_tick: u64) -> i64 {
    let tick_period_ns = 1_000_000_000 / u64::from(sim.config().sim_hz);
    let elapsed = sim.next_tick().saturating_sub(start_tick);
    i64::try_from(elapsed.saturating_mul(tick_period_ns)).unwrap_or(i64::MAX)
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
        let minimum = LogicalSize::new(480.0, 360.0);
        let preferred = LogicalSize::new(1440.0, 900.0);
        let initial_size = if self.measurement.is_some() {
            LogicalSize::new(1080.0, 680.0)
        } else if let Some(monitor) = events
            .primary_monitor()
            .or_else(|| events.available_monitors().next())
        {
            let screen = monitor.size().to_logical::<f64>(monitor.scale_factor());
            LogicalSize::new(
                (screen.width * 0.9).clamp(minimum.width, preferred.width),
                (screen.height * 0.9).clamp(minimum.height, preferred.height),
            )
        } else {
            preferred
        };
        let title = if self.latency_patch {
            "KineForge · Optical test"
        } else {
            "KineForge"
        };
        let attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(initial_size)
            .with_min_inner_size(minimum)
            .with_active(
                self.measurement.is_none() || self.benchmark.as_ref().is_some_and(|b| b.foreground),
            );
        match events
            .create_window(attributes)
            .map_err(io::Error::other)
            .and_then(|window| Graphics::new(Arc::new(window), events, self.latency_patch))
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
        self.stop_practice(events, None);
        self.gfx = None;
        if self.benchmark.is_some() {
            self.fatal = Some(io::Error::other("The benchmark window was suspended."));
            events.exit();
        }
    }

    fn exiting(&mut self, events: &ActiveEventLoop) {
        self.end(control_reason::USER, None);
        self.stop_practice(events, None);
    }

    fn device_event(&mut self, _events: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (x, y) } = event
            && let Some(practice) = &mut self.practice
            && self.gfx.as_ref().is_some_and(|gfx| gfx.window.has_focus())
        {
            practice.motion(x, y);
        }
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
            } if self.live.is_some() || self.practice.is_some() => {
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
            | WindowEvent::KeyboardInput { .. } => self.live.is_some() || self.practice.is_some(),
            _ => false,
        };
        if !skip_ui_input {
            gfx.hud_dirty |= gfx.egui_state.on_window_event(&gfx.window, &event).repaint;
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.end(control_reason::USER, None);
                self.stop_practice(events, None);
                if self.benchmark.is_some() {
                    self.fatal = Some(io::Error::other("The benchmark window was closed."));
                }
                events.exit();
            }
            WindowEvent::Focused(false) if self.benchmark.is_none() => {
                if let Some(patch) = &mut gfx.optical_patch {
                    patch.reset();
                }
                self.end(control_reason::FOCUS_LOST, None);
                self.stop_practice(events, None);
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                gfx.next_redraw = None;
                if occluded {
                    if let Some(patch) = &mut gfx.optical_patch {
                        patch.reset();
                    }
                    self.end(control_reason::VISIBILITY_HIDDEN, None);
                    self.stop_practice(events, None);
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
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } if gfx.window.has_focus() => {
                if let Some(practice) = &mut self.practice {
                    practice.click(state == ElementState::Pressed);
                }
            }
            // A fullscreen transition can move focus while the trial owns the cursor grab.
            WindowEvent::KeyboardInput { event, .. }
                if self.live.is_none()
                    && self.practice.is_none()
                    && self.measurement.is_none()
                    && event.state == ElementState::Pressed
                    && !event.repeat
                    && event.logical_key == Key::Named(NamedKey::F11) =>
            {
                gfx.toggle_fullscreen();
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                self.end(control_reason::USER, None);
                self.stop_practice(events, None);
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
                    self.stop_practice(events, Some(error.to_string()));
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
        if let Some(practice) = &mut self.practice {
            match practice.step() {
                Err(error) => self.stop_practice(events, Some(error.to_string())),
                Ok(()) => {
                    if let Some(patch) =
                        self.gfx.as_mut().and_then(|gfx| gfx.optical_patch.as_mut())
                    {
                        patch.observe(practice.records());
                    }
                }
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
        if let (Some(patch), Some(message)) = (&mut gfx.optical_patch, &frame_message) {
            patch.observe(&message.records);
        }
        let practicing = self.practice.is_some();
        let captured = self.live.is_some() || practicing;
        let sim = self
            .live
            .as_ref()
            .map(|live| &live.run.sim)
            .or_else(|| self.practice.as_ref().map(|practice| &practice.run.sim));
        let attempt = sim.and_then(Sim::current_attempt);
        let hits = attempt.map_or(0, |attempt| attempt.hits);
        if hits > self.previous_hits {
            self.hit_accent_until = Some(window_start + HIT_ACCENT);
        } else if !captured || hits < self.previous_hits {
            self.hit_accent_until = None;
        }
        self.previous_hits = hits;
        gfx.renderer.set_accent_crosshair(
            self.accent_crosshair ^ self.hit_accent_until.is_some_and(|end| window_start < end),
        );
        let status_text = match self.live.as_ref() {
            Some(_) if self.benchmark.is_some() => "Synthetic benchmark",
            Some(live) if live.run.sim.trial_state() == TrialState::Idle => {
                "Opening selected X11 source…"
            }
            Some(_) => "Recording locally",
            None if practicing => "Unrecorded practice",
            None => "Preview",
        };
        let mut action = HudAction {
            start: false,
            practice: false,
            toggle_fullscreen: false,
            mode: gfx.mode,
            accent_crosshair: self.accent_crosshair,
            run_scripted: false,
        };
        let mut results_action = ResultsAction::None;
        let hud_start = Instant::now();
        let metrics_due = window_start >= self.next_stats_refresh;
        if metrics_due
            || self
                .hud_snapshot
                .as_ref()
                .is_none_or(|shown| shown.status != status_text)
        {
            let elapsed_s = sim
                .zip(attempt)
                .map(|(sim, attempt)| elapsed_attempt_ns(sim, attempt.start_tick) as f64 / 1e9);
            self.hud_snapshot = Some(HudSnapshot {
                status: status_text,
                hits,
                shots: attempt.map_or(0, |attempt| attempt.shots),
                time_on_target: attempt.and_then(|attempt| attempt.time_on_target()),
                elapsed_s,
            });
            self.next_stats_refresh = window_start + STATS_REFRESH;
            gfx.hud_dirty = true;
        }
        if !captured && self.measurement.is_none() && self.results.poll() {
            gfx.hud_dirty = true;
        }
        let snapshot = self.hud_snapshot.as_ref().expect("HUD status initialized");
        let refresh_hud = gfx.hud_dirty || gfx.hud_repaint_at.is_some_and(|at| at <= hud_start);
        let old_scenario = self.settings.scenario;
        let output = refresh_hud.then(|| {
            allocations.hud(|| {
                let raw = gfx.egui_state.take_egui_input(&gfx.window);
                gfx.egui.run_ui(raw, |ui| {
                    let input_source = if self.benchmark.is_some() {
                        "Scripted"
                    } else if practicing {
                        "Mouse"
                    } else if captured || self.capture_help.is_none() {
                        "X11"
                    } else {
                        "Mouse available"
                    };
                    let recording_state = if self.benchmark.is_some()
                        || self
                            .live
                            .as_ref()
                            .is_some_and(|live| live.run.sim.trial_state() != TrialState::Idle)
                    {
                        "On"
                    } else if practicing {
                        "Unrecorded"
                    } else {
                        "Idle"
                    };
                    let storage_state = if self.benchmark.is_some() {
                        "Benchmark directory"
                    } else if self.data_root.is_none() {
                        "Unavailable"
                    } else if self.results.busy() {
                        "Working"
                    } else {
                        "Local"
                    };
                    action = hud(
                        ui,
                        Hud {
                            status: status_text,
                            captured,
                            practicing,
                            allow_practice: self.measurement.is_none() && self.experiment.is_none(),
                            hits: snapshot.hits,
                            shots: snapshot.shots,
                            time_on_target: snapshot.time_on_target,
                            elapsed_s: snapshot.elapsed_s,
                            fixed_scenario: self.fixed_scenario || self.measurement.is_some(),
                            fixed_settings: self.experiment.is_some(),
                            cpu_ms: self.last_cpu_ms,
                            interval_ms: self.last_interval_ms,
                            present_modes: &gfx.modes,
                            mode: gfx.mode,
                            effective_mode: gfx.config.present_mode,
                            fullscreen: (!captured && self.measurement.is_none())
                                .then(|| gfx.window.fullscreen().is_some()),
                            settings: &mut self.settings,
                            capture_help: self.capture_help.as_deref(),
                            notice: self.notice.as_ref(),
                            display_hz: (!captured)
                                .then(|| gfx.window.current_monitor())
                                .flatten()
                                .and_then(|monitor| monitor.refresh_rate_millihertz())
                                .map(|mhz| f64::from(mhz) / 1000.0),
                            backend: &gfx.backend_name,
                            surface_size: gfx.size(),
                            scale_factor: gfx.window.scale_factor(),
                            desired_frame_latency: gfx.config.desired_maximum_frame_latency,
                            input_source,
                            recording_state,
                            storage_state,
                            accent_crosshair: self.accent_crosshair,
                            preview_only: self.measurement.is_some() && self.benchmark.is_none(),
                        },
                        &mut self.ui,
                        |ui, placement| {
                            results_action = match placement {
                                ResultsPlacement::Home => results_ui::home(ui, &self.results),
                                ResultsPlacement::Screen => results_ui::show(ui, &mut self.results),
                            };
                        },
                    );
                })
            })
        });
        if self.settings.scenario != old_scenario {
            self.preview = preview_target(self.settings);
            gfx.window.request_redraw();
        }
        let hud_logic = hud_start.elapsed();
        let scene = match (&mut self.live, &mut self.practice) {
            (Some(live), _) => live.run.scene(self.settings),
            (_, Some(practice)) => practice.run.scene(self.settings),
            (None, None) => SceneView {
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
        if let Some(patch) = &mut gfx.optical_patch {
            let size = [gfx.config.width, gfx.config.height];
            allocations.renderer(|| patch.draw(&mut pass, size, Instant::now()));
        }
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
        self.accent_crosshair = action.accent_crosshair;
        if gfx.mode != action.mode && self.benchmark.as_ref().is_none_or(|b| !b.realtime_render) {
            gfx.set_mode(action.mode);
        }
        if self.benchmark.is_none() && self.live.as_ref().is_some_and(Live::done) {
            self.end(control_reason::SCENARIO_COMPLETE, None);
        } else if self
            .practice
            .as_ref()
            .is_some_and(|p| p.run.sim.trial_state() == TrialState::Done)
        {
            self.stop_practice(events, None);
        } else if action.toggle_fullscreen {
            gfx.toggle_fullscreen();
        } else if action.start {
            self.start();
        } else if action.practice {
            self.start_practice(events);
        } else if action.run_scripted
            && let Some(root) = &self.data_root
            && self.results.run_scripted(root.clone(), self.settings)
        {
            self.ui.open_results();
            gfx.hud_dirty = true;
        } else {
            self.handle_results_action(results_action);
        }
        Ok(())
    }

    fn handle_results_action(&mut self, action: ResultsAction) {
        match action {
            ResultsAction::None => return,
            ResultsAction::Back => self.ui.open_home(),
            ResultsAction::Refresh => {
                if let Some(root) = &self.data_root {
                    self.results.refresh(root.clone());
                }
            }
            ResultsAction::Load(path) => {
                if self.results.open(path) {
                    self.ui.open_results();
                }
            }
            ResultsAction::Export(path) => {
                self.results.export(path);
            }
        }
        if let Some(gfx) = &mut self.gfx {
            gfx.hud_dirty = true;
        }
    }

    fn start_practice(&mut self, events: &ActiveEventLoop) {
        let Some(gfx) = &mut self.gfx else { return };
        if !gfx.window.has_focus() || self.live.is_some() || self.practice.is_some() {
            return;
        }
        let started = gfx
            .window
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| gfx.window.set_cursor_grab(CursorGrabMode::Confined))
            .map_err(io::Error::other)
            .and_then(|()| Practice::new(self.settings));
        match started {
            Ok(practice) => {
                self.practice = Some(practice);
                events.listen_device_events(DeviceEvents::WhenFocused);
                gfx.window.set_cursor_visible(false);
                self.notice = None;
            }
            Err(error) => {
                release(&gfx.window);
                self.notice = Some((format!("Could not start practice. {error}"), true));
            }
        }
        gfx.hud_dirty = true;
    }

    fn stop_practice(&mut self, events: &ActiveEventLoop, error: Option<String>) {
        let Some(practice) = self.practice.take() else {
            return;
        };
        events.listen_device_events(DeviceEvents::Never);
        if let Some(gfx) = &mut self.gfx {
            gfx.restore_pointer();
        }
        let sim = &practice.run.sim;
        let attempt = sim.current_attempt().or_else(|| sim.attempts().last());
        let elapsed_ns = attempt.map_or(0, |attempt| {
            if attempt.outcome.is_some() {
                attempt.duration_ns
            } else {
                elapsed_attempt_ns(sim, attempt.start_tick)
            }
        });
        if !self.latency_patch {
            self.results
                .show_practice(self.settings.scenario, attempt, elapsed_ns);
            self.ui.open_results();
        }
        self.notice = Some(match error {
            Some(error) => (error, true),
            None => {
                let score = attempt.and_then(|attempt| attempt.score());
                (
                    score.map_or_else(
                        || "Practice ended".into(),
                        |score| format!("Practice complete. Score {score}"),
                    ),
                    false,
                )
            }
        });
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
        let started = grab.map_err(io::Error::other).and_then(|()| {
            Live::start(
                device,
                self.settings,
                gfx.render_header(),
                self.experiment.clone(),
            )
        });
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
            gfx.restore_pointer();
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
                if saved && self.experiment.take().is_some() {
                    self.capture_help =
                        Some("This launch recorded its assigned experiment block.".into());
                }
                if let Some(path) = path {
                    println!("{}", path.display());
                    if self.benchmark.is_none() && !self.latency_patch {
                        self.results.open(path);
                        self.ui.open_results();
                    }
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
    backend_name: String,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    mode: PresentMode,
    modes: Vec<PresentMode>,
    renderer: kf_render::Renderer,
    optical_patch: Option<OpticalPatch>,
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
    fn restore_pointer(&mut self) {
        if let Some((device_id, position)) = self.trial_pointer.take() {
            let _ = self.egui_state.on_window_event(
                &self.window,
                &WindowEvent::CursorMoved {
                    device_id,
                    position,
                },
            );
        }
        release(&self.window);
        self.hud_dirty = true;
    }

    fn new(window: Arc<Window>, events: &ActiveEventLoop, latency_patch: bool) -> io::Result<Self> {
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
            kf_sim::flick::MAX_CONCURRENT as usize,
        );
        let optical_patch = latency_patch.then(|| OpticalPatch::new(&device, config.format));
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
        let backend_name = format!("{:?}", adapter.get_info().backend);
        Ok(Self {
            window,
            instance,
            surface,
            adapter,
            backend_name,
            device,
            queue,
            config,
            mode: PresentMode::Fifo,
            modes: features.present_modes,
            renderer,
            optical_patch,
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

    fn toggle_fullscreen(&mut self) {
        let fullscreen = self
            .window
            .fullscreen()
            .is_none()
            .then_some(Fullscreen::Borderless(None));
        self.window.set_fullscreen(fullscreen);
        self.next_redraw = None;
        self.hud_dirty = true;
        self.window.request_redraw();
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
        let mut state = json!({"surface_px": self.size(), "dpr": self.window.scale_factor(),
            "crosshair_offset_px": kf_render::crosshair_offset_px(self.size()),
            "present_mode": mode_name(self.config.present_mode), "frame_cap_hz": null});
        if let Some(patch) = &self.optical_patch {
            state["latency_patch"] = patch.metadata(self.size());
        }
        state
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
