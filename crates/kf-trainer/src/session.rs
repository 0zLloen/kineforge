//! Shared native and headless simulation/recording path.

use kf_core::records::{annotation_code, control_action, control_reason, frame_flags};
use kf_core::{
    Annotation, ClockKind, ClockMeaning, FrameTiming, InputEvent, LinearSensitivity, Nanos,
    Radians, SceneTarget, SceneView, ValueScale,
};
use kf_sim::experiment::ExperimentLink;
use kf_sim::flick::{DEFAULT_RAD_PER_COUNT, DEFAULT_SEED, DEFAULT_VERTICAL_FOV_DEG};
use kf_sim::{Control, FrameIn, Scenario, Sim, SimConfig, SimRecord};
use kf_store::{SessionWriter, WriterOptions};
use kf_telemetry::format::Kind;
use kf_telemetry::json::{
    ClockDomain, SCHEMA, Sensitivity, SessionEnd, SessionHeader, Simulation, end_reason,
};
use kf_telemetry::{FlushPolicy, Record, Recorder};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(all(test, feature = "alloc-probe"))]
mod allocation_tests;

#[derive(Clone, Copy)]
pub struct Settings {
    pub sensitivity: f64,
    pub vertical_fov_deg: f64,
    pub scenario: Scenario,
    pub seed: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sensitivity: 1.0,
            vertical_fov_deg: DEFAULT_VERTICAL_FOV_DEG,
            scenario: Scenario::StaticFlick(kf_sim::FlickConfig::default()),
            seed: DEFAULT_SEED,
        }
    }
}

impl Settings {
    pub fn sim_config(self, value_scale: ValueScale) -> SimConfig {
        let mut config = SimConfig::new(
            LinearSensitivity {
                yaw_rad_per_unit: DEFAULT_RAD_PER_COUNT,
                pitch_rad_per_unit: DEFAULT_RAD_PER_COUNT,
                sens_x: self.sensitivity,
                sens_y: self.sensitivity,
                invert_y: false,
            },
            value_scale,
            self.seed,
        );
        config.scenario = self.scenario;
        config
    }
}

pub fn control(t_ns: Nanos, action: u8, reason: u16) -> Control {
    Control {
        t_ns,
        action,
        reason,
        new_source: None,
    }
}

#[derive(Default)]
pub struct FrameMessage {
    pub records: Vec<SimRecord>,
    pub timing: Option<FrameTiming>,
    pub render_state: Option<Value>,
}

impl FrameMessage {
    pub fn buffered() -> Self {
        Self {
            records: Vec::with_capacity(256),
            ..Self::default()
        }
    }

    pub fn skip_render(&mut self) {
        if let Some(SimRecord::Frame(frame)) = self
            .records
            .iter_mut()
            .rev()
            .find(|r| matches!(r, SimRecord::Frame(_)))
        {
            frame.flags |= frame_flags::RENDER_SKIPPED;
        }
    }

    fn encode(&mut self, recorder: &mut Recorder) -> io::Result<()> {
        if let Some(value) = self.render_state.take() {
            recorder
                .push(Record::Json {
                    kind: Kind::RenderState,
                    value,
                })
                .map_err(io::Error::other)?;
        }
        for record in self.records.drain(..) {
            recorder
                .push(match record {
                    SimRecord::Frame(f) => Record::Frame(f),
                    SimRecord::Drain(d) => Record::Drain(d),
                    SimRecord::Control(c) => Record::SimControl(c),
                    SimRecord::Camera(c) => Record::SimCamera(c),
                    SimRecord::Target(t) => Record::SimTarget(t),
                    SimRecord::Shot(s) => Record::SimShot(s),
                })
                .map_err(io::Error::other)?;
        }
        if let Some(timing) = self.timing.take() {
            recorder
                .push(Record::FrameTiming(timing))
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
}

pub struct Run {
    pub sim: Sim,
    pub next_frame: u64,
    targets: Vec<SceneTarget>,
}

impl Run {
    pub fn new(cfg: SimConfig) -> io::Result<Self> {
        let flick = cfg.scenario.flick_config();
        let sim =
            Sim::new(cfg).map_err(|e| io::Error::other(format!("simulation config: {e:?}")))?;
        Ok(Self {
            sim,
            next_frame: 0,
            targets: Vec::with_capacity(flick.concurrent as usize),
        })
    }

    pub fn step(
        &mut self,
        start: Nanos,
        cutoff: Nanos,
        before: &[Control],
        events: impl IntoIterator<Item = InputEvent>,
        message: &mut FrameMessage,
    ) -> io::Result<()> {
        message.records.clear();
        message.timing = None;
        message.render_state = None;
        self.sim
            .run_frame(
                FrameIn {
                    frame: self.next_frame,
                    t_start_ns: start,
                    t_input_cutoff_ns: cutoff,
                    ticks: None,
                },
                before,
                events,
                &[],
                &mut message.records,
            )
            .map_err(|e| {
                io::Error::other(format!("simulation frame {}: {e:?}", self.next_frame))
            })?;
        self.next_frame += 1;
        Ok(())
    }

    pub fn scene(&mut self, settings: Settings) -> SceneView<'_> {
        self.targets.clear();
        self.targets
            .extend(self.sim.targets().iter().map(|t| SceneTarget {
                center_m: self.sim.target_position(t),
                radius_m: t.radius_m,
            }));
        SceneView {
            yaw: Radians(self.sim.camera().yaw_rad()),
            pitch: Radians(self.sim.camera().pitch_rad()),
            vertical_fov: Radians(settings.vertical_fov_deg.to_radians()),
            targets: &self.targets,
        }
    }
}

pub struct Recording {
    recorder: Recorder,
    writer: SessionWriter,
    dir: PathBuf,
    storage_lost: bool,
    experiment: Option<ExperimentLink>,
}

impl Recording {
    pub fn new(
        root: &Path,
        cfg: &SimConfig,
        settings: Settings,
        domains: Vec<ClockDomain>,
        render: Option<Value>,
        experiment: Option<ExperimentLink>,
    ) -> io::Result<Self> {
        let session_id = kf_store::new_session_id();
        let header = header(
            cfg,
            settings,
            session_id,
            domains,
            render,
            experiment.as_ref(),
        );
        let recorder = Recorder::new(&header, FlushPolicy::default()).map_err(io::Error::other)?;
        let dir = kf_store::create_session_dir(root, &header.session_id)?;
        let writer = SessionWriter::create(&dir, WriterOptions::default())?;
        let mut recording = Self {
            recorder,
            writer,
            dir,
            storage_lost: false,
            experiment,
        };
        recording.mark_experiment(Nanos(0), true)?;
        Ok(recording)
    }

    pub fn push(&mut self, record: Record) -> io::Result<()> {
        self.recorder.push(record).map_err(io::Error::other)
    }

    fn mark_experiment(&mut self, now: Nanos, start: bool) -> io::Result<()> {
        let Some(link) = &self.experiment else {
            return Ok(());
        };
        let text =
            json!({"block_index": link.block_index, "condition_id": link.condition_id}).to_string();
        let codes = match (start, link.warmup) {
            (true, true) => &[
                annotation_code::BLOCK_START,
                annotation_code::CONDITION,
                annotation_code::WARMUP_START,
            ][..],
            (true, false) => &[annotation_code::BLOCK_START, annotation_code::CONDITION][..],
            (false, true) => &[annotation_code::WARMUP_END, annotation_code::BLOCK_END][..],
            (false, false) => &[annotation_code::BLOCK_END][..],
        };
        for &code in codes {
            self.push(Record::Annotation(Annotation {
                t_ns: now,
                code,
                source: None,
                first_seq: 0,
                lost: None,
                text: text.clone(),
            }))?;
        }
        Ok(())
    }

    pub fn frame(&mut self, mut message: FrameMessage, now: Nanos) -> io::Result<FrameMessage> {
        if message.records.iter().any(
            |r| matches!(r, SimRecord::Control(c) if c.action == control_action::SWITCH_SOURCE),
        ) {
            self.cut(now);
        }
        message.encode(&mut self.recorder)?;
        Ok(message)
    }

    pub fn flush_if_due(&mut self, now: Nanos) -> bool {
        let status = self.writer.status();
        self.recorder.written(status.written_bytes);
        self.storage_lost |= status.storage_error;
        if self.recorder.due(now) {
            self.cut(now);
        }
        !self.storage_lost
    }

    fn cut(&mut self, now: Nanos) {
        if !self.storage_lost {
            self.storage_lost = !self.writer.submit(self.recorder.cut(now));
        }
    }

    pub fn finish(mut self, now: Nanos, reason: &str) -> io::Result<PathBuf> {
        if !self.storage_lost {
            self.mark_experiment(now, false)?;
        }
        self.cut(now);
        let status = self.writer.drain();
        self.storage_lost |= status.storage_error;
        let reason = if self.storage_lost {
            self.recorder
                .writer_lost(status.written_bytes, now)
                .map_err(io::Error::other)?;
            end_reason::STORAGE_ERROR
        } else {
            reason
        };
        let end = SessionEnd {
            completed: reason == end_reason::COMPLETED,
            end_reason: reason.into(),
            t_end_ns: now.0,
            counts: Default::default(),
            dropped_chunks: 0,
            max_writer_backlog_bytes: status.max_backlog_bytes,
            interruptions: 0,
            refresh_hz_measured: None,
            raf_hz_measured: None,
            rest: Default::default(),
        };
        self.writer
            .close(self.recorder.finish(end, now).map_err(io::Error::other)?)?;
        kf_store::write_manifest(&self.dir)?;
        if reason == end_reason::STORAGE_ERROR {
            return Err(io::Error::other(format!(
                "Storage failed. The saved prefix is at {}.",
                self.dir.display()
            )));
        }
        Ok(self.dir)
    }
}

pub fn session_domain() -> ClockDomain {
    ClockDomain {
        id: 0,
        kind: ClockKind::Session,
        coi: None,
        meaning: ClockMeaning::SessionClock,
        resolution_ns: 1,
        offset_to_session_ns: 0,
        offset_uncertainty_ns: 0,
        drift_ppm: 0.0,
    }
}

fn header(
    cfg: &SimConfig,
    settings: Settings,
    session_id: String,
    clock_domains: Vec<ClockDomain>,
    render: Option<Value>,
    experiment: Option<&ExperimentLink>,
) -> SessionHeader {
    let (scenario, scoring) = kf_telemetry::replay::scenario_metadata(&cfg.scenario);
    let s = cfg.sensitivity;
    let mut rest: kf_telemetry::json::Rest = [
        (
            "app".into(),
            json!({"name": "kf-trainer", "version": env!("CARGO_PKG_VERSION")}),
        ),
        ("scenario".into(), scenario),
        ("scoring".into(), scoring),
    ]
    .into();
    if let Some(render) = render {
        rest.insert("render".into(), render);
    }
    if let Some(experiment) = experiment {
        rest.insert("experiment".into(), json!(experiment));
    }
    SessionHeader {
        schema: SCHEMA.into(),
        session_id,
        started_at_utc: None,
        clock_domains,
        simulation: Some(Simulation {
            sim_hz: cfg.sim_hz,
            input_source: cfg.driving_source,
            rest: [("rng".into(), json!({"algorithm": "xoshiro256++", "seeding": "splitmix64", "seed": format!("{:#x}", cfg.seed)}))].into(),
        }),
        sensitivity: Some(Sensitivity {
            model: "linear".into(),
            yaw_rad_per_unit: s.yaw_rad_per_unit,
            pitch_rad_per_unit: s.pitch_rad_per_unit,
            sens_x: s.sens_x,
            sens_y: s.sens_y,
            invert_y: s.invert_y,
            rest: [("fov".into(), json!({"model": "vertical", "value_deg": settings.vertical_fov_deg})), ("directional_gain".into(), Value::Null)].into(),
        }),
        rest,
    }
}

pub fn initial_controls(now: Nanos) -> [Control; 3] {
    use control_action::{PAUSE, RESUME, START_TRIAL};
    [PAUSE, RESUME, START_TRIAL].map(|action| control(now, action, control_reason::USER))
}
