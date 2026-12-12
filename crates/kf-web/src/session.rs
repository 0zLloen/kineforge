use kf_core::input::{button, button_state};
use kf_core::records::{
    annotation_code, control_action as action, control_reason as reason, frame_flags,
};
use kf_core::{
    Annotation, Button, ClockKind, ClockMeaning, EvidenceClass, FrameTiming, GapReason, InputEvent,
    InputLevel, LinearSensitivity, Motion, Nanos, Radians, ReceiptMeaning, SceneTarget, SceneView,
    Units, ValueScale,
};
use kf_sim::{Control, FrameIn, Scenario, Sim, SimConfig, SimRecord, flick};
use kf_telemetry::json::{
    ClockDomain, SCHEMA, Sensitivity, SessionEnd, SessionHeader, Simulation, SourceDeclaration,
    end_reason, is_uuid, to_value,
};
use kf_telemetry::{FlushPolicy, Kind, Record, Recorder};
use serde_json::{Value, json};

const SHOT_INTERVAL_NS: i64 = 250_000_000;
const APPROACH_LEAD_NS: i64 = 75_000_000;
const PURSUIT_DELAY_NS: i64 = 80_000_000;
const MAX_POINTER_EVENTS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Scripted,
    Pointer,
}

pub(crate) struct Trial {
    input: InputMode,
    sim: Sim,
    frame: u64,
    seq: u32,
    next_shot: Nanos,
    approached_target: Option<u32>,
    now: Nanos,
    interruptions: u64,
    preview: SceneTarget,
    targets: Vec<SceneTarget>,
    records: Vec<SimRecord>,
    recorder: Option<Recorder>,
    max_writer_backlog_bytes: u64,
}

impl Trial {
    pub(crate) fn new() -> Result<Self, String> {
        Self::with_input(InputMode::Scripted)
    }

    pub(crate) fn pointer_practice() -> Result<Self, String> {
        Self::with_input(InputMode::Pointer)
    }

    fn with_input(input: InputMode) -> Result<Self, String> {
        Self::with_scenario(
            Scenario::StaticFlick(kf_sim::FlickConfig::default()),
            input == InputMode::Pointer,
        )
    }

    pub(crate) fn with_scenario(scenario: Scenario, pointer: bool) -> Result<Self, String> {
        let input = if pointer {
            InputMode::Pointer
        } else {
            InputMode::Scripted
        };
        let value_scale = match input {
            InputMode::Scripted => ValueScale::X1,
            InputMode::Pointer => ValueScale::X1024,
        };
        let mut config = SimConfig::new(
            LinearSensitivity {
                yaw_rad_per_unit: flick::DEFAULT_RAD_PER_COUNT,
                pitch_rad_per_unit: flick::DEFAULT_RAD_PER_COUNT,
                sens_x: 1.0,
                sens_y: 1.0,
                invert_y: false,
            },
            value_scale,
            flick::DEFAULT_SEED,
        );
        config.scenario = scenario;
        let flick = scenario.flick_config();
        let target = flick::FlickGen::new(config.seed, 0, &flick).next(&flick);
        Ok(Self {
            input,
            sim: Sim::new(config)
                .map_err(|error| format!("simulation configuration: {error:?}"))?,
            frame: 0,
            seq: 0,
            next_shot: Nanos(SHOT_INTERVAL_NS),
            approached_target: None,
            now: Nanos(0),
            interruptions: 0,
            preview: SceneTarget {
                center_m: target.pos,
                radius_m: target.radius_m,
            },
            targets: Vec::with_capacity(flick.concurrent as usize),
            records: Vec::with_capacity(32),
            recorder: None,
            max_writer_backlog_bytes: 0,
        })
    }

    pub(crate) fn open(
        &mut self,
        id: String,
        coi: bool,
        resolution_ns: i64,
        backend: &str,
        origin: Nanos,
    ) -> Result<Vec<u8>, String> {
        if self.input == InputMode::Pointer {
            return Err("pointer practice does not support recording".into());
        }
        if self.frame != 0
            || self.recorder.is_some()
            || !is_uuid(&id)
            || resolution_ns <= 0
            || origin.0 < 0
        {
            return Err("invalid recording start".into());
        }
        let mut recorder = Recorder::new(
            &self.header(id, coi, resolution_ns, backend, origin),
            FlushPolicy::default(),
        )
        .map_err(|err| err.to_string())?;
        recorder
            .push(Record::Json {
                kind: Kind::SourceDeclare,
                value: to_value(&SourceDeclaration {
                    id: 0,
                    source_rank: None,
                    backend: "WebTrainerScript".into(),
                    input_level: InputLevel::Synthetic,
                    units: Units::Counts,
                    value_scale: 1,
                    clock_domain: 0,
                    receipt_meaning: ReceiptMeaning::AppDequeue,
                    evidence_class: EvidenceClass::SimulatedTruth,
                    processing: if self.sim.config().scenario.tracks() {
                        vec!["scripted_pursuit_80ms".into()]
                    } else {
                        vec!["scripted_target_aim".into(), "staged_motion".into()]
                    },
                    rest: Default::default(),
                }),
            })
            .map_err(|err| err.to_string())?;
        let initial = recorder.cut(Nanos(0));
        self.max_writer_backlog_bytes = initial.len() as u64;
        self.recorder = Some(recorder);
        Ok(initial)
    }

    fn header(
        &self,
        id: String,
        coi: bool,
        resolution_ns: i64,
        backend: &str,
        origin: Nanos,
    ) -> SessionHeader {
        let cfg = self.sim.config();
        let (scenario, scoring) = kf_telemetry::replay::scenario_metadata(&cfg.scenario);
        let sensitivity = cfg.sensitivity;
        SessionHeader {
            schema: SCHEMA.into(),
            session_id: id,
            started_at_utc: None,
            clock_domains: vec![
                ClockDomain {
                    id: 0,
                    kind: ClockKind::Session,
                    coi: None,
                    meaning: ClockMeaning::SessionClock,
                    resolution_ns,
                    offset_to_session_ns: 0,
                    offset_uncertainty_ns: 0,
                    drift_ppm: 0.0,
                },
                ClockDomain {
                    id: 1,
                    kind: ClockKind::BrowserPerf,
                    coi: Some(coi),
                    meaning: ClockMeaning::BrowserReceipt,
                    resolution_ns,
                    offset_to_session_ns: -origin.0,
                    offset_uncertainty_ns: resolution_ns,
                    drift_ppm: 0.0,
                },
            ],
            simulation: Some(Simulation {
                sim_hz: cfg.sim_hz,
                input_source: cfg.driving_source,
                rest: [("rng".into(), json!({
                    "algorithm": "xoshiro256++", "seeding": "splitmix64", "seed": format!("{:#x}", cfg.seed),
                }))].into(),
            }),
            sensitivity: Some(Sensitivity {
                model: "linear".into(),
                yaw_rad_per_unit: sensitivity.yaw_rad_per_unit,
                pitch_rad_per_unit: sensitivity.pitch_rad_per_unit,
                sens_x: sensitivity.sens_x,
                sens_y: sensitivity.sens_y,
                invert_y: sensitivity.invert_y,
                rest: [("fov".into(), json!({"model": "vertical", "value_deg": flick::DEFAULT_VERTICAL_FOV_DEG}))].into(),
            }),
            rest: [
                ("app".into(), json!({"name": "kf-web", "version": env!("CARGO_PKG_VERSION")})),
                ("scenario".into(), scenario),
                ("scoring".into(), scoring),
                ("render".into(), json!({"backend": backend, "present_mode": "browser_managed"})),
            ].into(),
        }
    }

    pub(crate) fn advance(&mut self, now: Nanos) -> Result<(), String> {
        if self.input != InputMode::Scripted {
            return Err("scripted frames require a scripted trial".into());
        }
        if self.frame == 0 {
            return self.start(now, []);
        }
        if self.sim.config().scenario.tracks() {
            let Some(target) = self.sim.targets().first().filter(|_| !self.sim.paused()) else {
                return self.step(now, &[], []);
            };
            let delay = Nanos(
                now.0
                    .saturating_sub(self.now.0)
                    .saturating_sub(PURSUIT_DELAY_NS),
            );
            let center = self.sim.target_position_after(target, delay);
            let [dx, dy] = self.aim_delta(center, 1.0);
            if [dx, dy] == [0, 0] {
                return self.step(now, &[], []);
            }
            let motion = Motion {
                t_ns: now,
                src_ts_ns: None,
                dx,
                dy,
                seq: self.seq,
                source: 0,
                flags: 0,
            };
            self.seq = self.seq.wrapping_add(1);
            self.push(Record::Motion(motion))?;
            return self.step(now, &[], [InputEvent::Motion(motion)]);
        }
        if now.0 >= self.next_shot.0.saturating_sub(APPROACH_LEAD_NS)
            && !self.sim.paused()
            && let Some(target) = self.sim.targets().first()
        {
            let shoot = now.0 >= self.next_shot.0;
            if !shoot && self.approached_target == Some(target.id) {
                return self.step(now, &[], []);
            }
            // Step partway toward the target before the shot so this scripted
            // recording exercises timed motion as well as replayed endpoints.
            let fraction = if shoot { 1.0 } else { 0.5 };
            let center = self
                .sim
                .target_position_after(target, Nanos(now.0.saturating_sub(self.now.0)));
            let [dx, dy] = self.aim_delta(center, fraction);
            let seq = self.seq;
            let event_count = if shoot { 3 } else { 1 };
            self.seq = self.seq.wrapping_add(event_count as u32);
            if shoot {
                self.next_shot = Nanos(now.0.saturating_add(SHOT_INTERVAL_NS));
                self.approached_target = None;
            } else {
                self.approached_target = Some(target.id);
            }
            let click = |offset, state| {
                InputEvent::Button(Button {
                    t_ns: now,
                    src_ts_ns: None,
                    seq: seq.wrapping_add(offset),
                    source: 0,
                    button: button::LEFT,
                    state,
                })
            };
            let motion = InputEvent::Motion(Motion {
                t_ns: now,
                src_ts_ns: None,
                dx,
                dy,
                seq,
                source: 0,
                flags: 0,
            });
            let events = [motion, click(1, button_state::DOWN), click(2, 0)];
            let events = &events[..event_count];
            for &event in events {
                self.push(match event {
                    InputEvent::Motion(m) => Record::Motion(m),
                    InputEvent::Button(b) => Record::Button(b),
                    _ => unreachable!("script only emits motion and button events"),
                })?;
            }
            return self.step(now, &[], events.iter().copied());
        }
        self.step(now, &[], [])
    }

    fn aim_delta(&self, [x, y, z]: [f64; 3], fraction: f64) -> [i32; 2] {
        let s = self.sim.config().sensitivity;
        let yaw = libm::atan2(x, -z);
        let pitch = libm::atan2(y, libm::hypot(x, z));
        let camera = self.sim.camera();
        [
            (fraction * (yaw - camera.yaw_rad()) / (s.yaw_rad_per_unit * s.sens_x)).round() as i32,
            (fraction * (camera.pitch_rad() - pitch) / (s.pitch_rad_per_unit * s.sens_y)).round()
                as i32,
        ]
    }

    pub(crate) fn advance_pointer(&mut self, now: Nanos, batch: &[f64]) -> Result<(), String> {
        if self.input != InputMode::Pointer {
            return Err("pointer frames require an unrecorded pointer practice trial".into());
        }
        let (triples, remainder) = batch.as_chunks::<3>();
        if !remainder.is_empty() || triples.len() > MAX_POINTER_EVENTS {
            return Err("pointer frame requires at most 4096 complete event triples".into());
        }
        if triples.iter().any(|&[dx, dy, kind]| match kind {
            0.0 => !dx.is_finite() || !dy.is_finite(),
            -1.0 | 1.0 => false,
            _ => true,
        }) {
            return Err("invalid pointer event".into());
        }

        let now = Nanos(self.now.0.max(now.0));
        let first = self.seq;
        // Rust's float-to-integer cast saturates at the signed motion limits.
        let scale = |movement: f64| (movement * f64::from(ValueScale::X1024.get())).round() as i32;
        let events = triples.iter().enumerate().map(|(index, &[dx, dy, kind])| {
            let seq = first.wrapping_add(index as u32);
            if kind == 0.0 {
                InputEvent::Motion(Motion {
                    t_ns: now,
                    src_ts_ns: None,
                    dx: scale(dx),
                    dy: scale(dy),
                    seq,
                    source: 0,
                    flags: 0,
                })
            } else {
                InputEvent::Button(Button {
                    t_ns: now,
                    src_ts_ns: None,
                    seq,
                    source: 0,
                    button: button::LEFT,
                    state: if kind > 0.0 { button_state::DOWN } else { 0 },
                })
            }
        });
        if self.frame == 0 {
            self.start(now, events)?;
        } else {
            self.step(now, &[], events)?;
        }
        self.seq = first.wrapping_add(triples.len() as u32);
        Ok(())
    }

    fn start(
        &mut self,
        now: Nanos,
        events: impl IntoIterator<Item = InputEvent>,
    ) -> Result<(), String> {
        let start = [action::PAUSE, action::RESUME, action::START_TRIAL]
            .map(|code| control(now, code, reason::USER));
        self.step(now, &start, events)
    }

    fn step(
        &mut self,
        now: Nanos,
        before: &[Control],
        events: impl IntoIterator<Item = InputEvent>,
    ) -> Result<(), String> {
        self.now.0 = self.now.0.max(now.0);
        self.sim
            .run_frame(
                FrameIn {
                    frame: self.frame,
                    t_start_ns: self.now,
                    t_input_cutoff_ns: self.now,
                    ticks: None,
                },
                before,
                events,
                &[],
                &mut self.records,
            )
            .map_err(|err| format!("simulation frame {}: {err:?}", self.frame))?;
        self.frame += 1;
        Ok(())
    }

    pub(crate) fn scene(&mut self) -> SceneView<'_> {
        self.targets.clear();
        if self.frame == 0 {
            self.targets.push(self.preview);
        } else {
            self.targets
                .extend(self.sim.targets().iter().map(|t| SceneTarget {
                    center_m: self.sim.target_position(t),
                    radius_m: t.radius_m,
                }));
        }
        SceneView {
            yaw: Radians(self.sim.camera().yaw_rad()),
            pitch: Radians(self.sim.camera().pitch_rad()),
            vertical_fov: Radians(flick::DEFAULT_VERTICAL_FOV_DEG.to_radians()),
            targets: &self.targets,
        }
    }

    pub(crate) fn store_frame(&mut self, submit: Option<Nanos>) -> Result<(), String> {
        if let Some(recorder) = &mut self.recorder {
            for record in self.records.drain(..) {
                recorder
                    .push(match record {
                        SimRecord::Frame(mut frame) => {
                            if submit.is_none() {
                                frame.flags |= frame_flags::RENDER_SKIPPED;
                            }
                            Record::Frame(frame)
                        }
                        SimRecord::Drain(d) => Record::Drain(d),
                        SimRecord::Control(c) => Record::SimControl(c),
                        SimRecord::Camera(c) => Record::SimCamera(c),
                        SimRecord::Target(t) => Record::SimTarget(t),
                        SimRecord::Shot(s) => Record::SimShot(s),
                    })
                    .map_err(|err| err.to_string())?;
            }
            if let Some(t_submit_ns) = submit {
                self.push(Record::FrameTiming(FrameTiming {
                    frame: self.frame - 1,
                    t_submit_ns,
                    t_present_ns: None,
                    cpu_ns: u32::try_from(t_submit_ns.0.saturating_sub(self.now.0))
                        .unwrap_or(u32::MAX),
                    gpu_ns: None,
                }))?;
            }
        } else {
            self.records.clear();
        }
        Ok(())
    }

    pub(crate) fn visibility(&mut self, now: Nanos, hidden: bool) -> Result<(), String> {
        if self.frame == 0 {
            self.start(now, [])?;
            self.store_frame(None)?;
        }
        if self.sim.paused() == hidden {
            return Ok(());
        }
        let (action, code, text) = if hidden {
            self.interruptions += 1;
            (
                action::PAUSE,
                GapReason::VisibilityHidden.code(),
                "page hidden",
            )
        } else {
            (
                action::RESUME,
                annotation_code::VISIBILITY_VISIBLE,
                "page visible",
            )
        };
        self.push(Record::Annotation(Annotation {
            t_ns: now,
            code,
            source: None,
            first_seq: 0,
            lost: None,
            text: text.into(),
        }))?;
        self.step(now, &[control(now, action, reason::VISIBILITY_HIDDEN)], [])?;
        self.store_frame(None)
    }

    pub(crate) fn end(&mut self, now: Nanos, reason_code: u16) -> Result<(), String> {
        if reason_code == reason::CONTEXT_LOST {
            self.interruptions += 1;
            self.push(Record::Annotation(Annotation {
                t_ns: now,
                code: annotation_code::CONTEXT_LOST,
                source: None,
                first_seq: 0,
                lost: None,
                text: "graphics context lost".into(),
            }))?;
            self.step(
                now,
                &[
                    control(now, action::ABORT_TRIAL, reason_code),
                    control(now, action::END, reason_code),
                ],
                [],
            )?;
        } else {
            self.step(now, &[control(now, action::END, reason_code)], [])?;
        }
        self.store_frame(None)
    }

    fn push(&mut self, record: Record) -> Result<(), String> {
        if let Some(recorder) = &mut self.recorder {
            recorder.push(record).map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn cut(&mut self, force: bool) -> Vec<u8> {
        let group = self
            .recorder
            .as_mut()
            .filter(|r| force || r.due(self.now))
            .map(|r| r.cut(self.now))
            .unwrap_or_default();
        // The browser waits for each append before it cuts the next group.
        self.max_writer_backlog_bytes = self.max_writer_backlog_bytes.max(group.len() as u64);
        group
    }

    pub(crate) fn written(&mut self, bytes: u64) {
        if let Some(recorder) = &mut self.recorder {
            recorder.written(bytes);
        }
    }

    pub(crate) fn finish(
        &mut self,
        persisted: Option<u64>,
        raf: Option<f64>,
        context_lost: bool,
    ) -> Result<Vec<u8>, String> {
        let Some(mut recorder) = self.recorder.take() else {
            return Ok(Vec::new());
        };
        let end_reason = if let Some(bytes) = persisted {
            recorder
                .writer_lost(bytes, self.now)
                .map_err(|err| err.to_string())?;
            end_reason::STORAGE_ERROR
        } else if context_lost {
            "context_lost"
        } else {
            end_reason::COMPLETED
        };
        recorder
            .finish(
                SessionEnd {
                    completed: end_reason == end_reason::COMPLETED,
                    end_reason: end_reason.into(),
                    t_end_ns: self.now.0,
                    counts: Default::default(),
                    dropped_chunks: 0,
                    max_writer_backlog_bytes: self.max_writer_backlog_bytes,
                    interruptions: self.interruptions,
                    refresh_hz_measured: None,
                    raf_hz_measured: raf,
                    rest: Default::default(),
                },
                self.now,
            )
            .map_err(|err| err.to_string())
    }

    /// Advance the same scripted input as a recorded trial, but expose a
    /// stationary observer's view so the movement of the aim is visible.
    pub(crate) fn demo_frame(&mut self, now: Nanos) -> Result<Value, String> {
        if self.recorder.is_some() {
            return Err("cannot preview a recording".into());
        }
        self.advance(now)?;
        self.store_frame(None)?;
        let hits = self.sim.current_attempt().map_or(0, |a| a.hits);
        let scene = self.scene();
        let targets: Vec<_> = scene
            .targets
            .iter()
            .map(|target| {
                let [x, y, z] = target.center_m;
                let horizontal = libm::hypot(x, z);
                [
                    libm::atan2(x, -z),
                    libm::atan2(y, horizontal),
                    libm::asin(target.radius_m / libm::hypot(horizontal, y)),
                ]
            })
            .collect();
        Ok(json!({
            "aim": [scene.yaw.0, scene.pitch.0],
            "targets": targets,
            "hits": hits,
        }))
    }

    pub(crate) fn score(&self) -> Value {
        let attempt = self
            .sim
            .current_attempt()
            .or_else(|| self.sim.attempts().last());
        let duration_ns = attempt.map(|attempt| {
            if attempt.outcome.is_some() {
                return attempt.duration_ns;
            }
            let tick_ns = 1_000_000_000 / u64::from(self.sim.config().sim_hz);
            let ticks = self.sim.next_tick().saturating_sub(attempt.start_tick);
            i64::try_from(ticks.saturating_mul(tick_ns)).unwrap_or(i64::MAX)
        });
        json!({
            "shots": attempt.map_or(0, |a| a.shots),
            "hits": attempt.map_or(0, |a| a.hits),
            "score": attempt.and_then(|a| a.score()),
            "time_on_target": attempt.and_then(|a| a.time_on_target()),
            "mean_ang_err_rad": attempt.and_then(|a| a.mean_ang_err_rad()),
            "duration_ns": duration_ns,
        })
    }
}

fn control(t_ns: Nanos, action: u8, reason: u16) -> Control {
    Control {
        t_ns,
        action,
        reason,
        new_source: None,
    }
}
