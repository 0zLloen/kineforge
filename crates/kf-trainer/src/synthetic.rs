//! Device-free integration run through the trainer frame loop and KFLOG writer.

use crate::session::{
    FrameMessage, Recording, Run, Settings, control, initial_controls, session_domain,
};
use kf_core::input::{button, button_state};
use kf_core::records::{control_action, control_reason};
use kf_core::{
    Button, EvidenceClass, InputEvent, InputLevel, Motion, Nanos, ReceiptMeaning, Units, ValueScale,
};
use kf_telemetry::Record;
use kf_telemetry::format::Kind;
use kf_telemetry::json::{SourceDeclaration, end_reason, to_value};
use std::{
    io,
    path::{Path, PathBuf},
};

pub fn record(
    root: &Path,
    settings: Settings,
    experiment: Option<kf_sim::experiment::ExperimentLink>,
) -> io::Result<PathBuf> {
    let cfg = settings.sim_config(ValueScale::X1);
    let tracks = cfg.scenario.tracks();
    let flick = cfg.scenario.flick_config();
    let mut recording = Recording::new(
        root,
        &cfg,
        settings,
        vec![session_domain()],
        None,
        experiment,
    )?;
    recording.push(Record::Json {
        kind: Kind::SourceDeclare,
        value: to_value(&declaration()),
    })?;
    let mut run = Run::new(cfg)?;
    let mut msg = FrameMessage::default();
    let mut events = Vec::with_capacity(3);
    let mut seq = 0;
    const PERIOD: i64 = 6_060_606;
    let frames = if matches!(settings.scenario, kf_sim::Scenario::StaticFlick(_))
        && flick == kf_sim::FlickConfig::default()
    {
        168
    } else {
        let duration_ms = match settings.scenario {
            kf_sim::Scenario::Training(_, config) if flick.time_limit_ms == 0 => flick
                .targets
                .saturating_mul(config.spacing_ms.saturating_add(100))
                .min(120_000),
            _ => flick.time_limit_ms,
        };
        // Leave a running frame after the time limit so the simulation can
        // file a complete attempt before the final END control.
        (i64::from(duration_ms.max(2_000)) * 1_000_000 + 3 * PERIOD) / PERIOD
    };
    let mut completed = false;
    for i in 0..frames {
        let now = Nanos(i * PERIOD);
        events.clear();
        let click = !tracks && i % 4 == 2;
        if i < frames - 1
            && (tracks || matches!(i % 4, 1 | 2))
            && let Some(target) = run.sim.targets().first()
        {
            let delay = if tracks { PERIOD - 80_000_000 } else { PERIOD };
            let [x, y, z] = run.sim.target_position_after(target, Nanos(delay));
            let target_yaw = x.atan2(-z);
            let target_pitch = y.atan2(x.hypot(z));
            let camera = run.sim.camera();
            let s = run.sim.config().sensitivity;
            let fraction = if click || tracks { 1.0 } else { 0.5 };
            let dx = (fraction * (target_yaw - camera.yaw_rad()) / (s.yaw_rad_per_unit * s.sens_x))
                .round() as i32;
            let dy = (fraction * (camera.pitch_rad() - target_pitch)
                / (s.pitch_rad_per_unit * s.sens_y))
                .round() as i32;
            let motion = Motion {
                t_ns: now,
                src_ts_ns: None,
                dx,
                dy,
                seq,
                source: 0,
                flags: 0,
            };
            recording.push(Record::Motion(motion))?;
            events.push(InputEvent::Motion(motion));
            seq += 1;
            for state in [button_state::DOWN, 0].into_iter().filter(|_| click) {
                let click = Button {
                    t_ns: now,
                    src_ts_ns: None,
                    seq,
                    source: 0,
                    button: button::LEFT,
                    state,
                };
                recording.push(Record::Button(click))?;
                events.push(InputEvent::Button(click));
                seq += 1;
            }
        }
        let start = initial_controls(now);
        let end = [control(
            now,
            control_action::END,
            control_reason::SCENARIO_COMPLETE,
        )];
        let controls = if i == 0 {
            start.as_slice()
        } else if i == frames - 1 {
            end.as_slice()
        } else {
            &[]
        };
        run.step(now, now, controls, events.iter().copied(), &mut msg)?;
        completed |= run
            .sim
            .attempts()
            .last()
            .is_some_and(|a| a.outcome == Some(kf_sim::Outcome::Complete));
        msg.skip_render();
        msg = recording.frame(msg, now)?;
        if !recording.flush_if_due(now) {
            return recording.finish(now, end_reason::STORAGE_ERROR);
        }
    }
    recording.finish(
        Nanos(frames * PERIOD),
        if completed {
            end_reason::COMPLETED
        } else {
            "time_limit"
        },
    )
}

pub(crate) fn declaration() -> SourceDeclaration {
    SourceDeclaration {
        id: 0,
        source_rank: None,
        backend: "TrainerSynthetic".into(),
        input_level: InputLevel::Synthetic,
        units: Units::Counts,
        value_scale: 1,
        clock_domain: 0,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::SimulatedTruth,
        processing: vec!["injected_test_stream".into()],
        rest: Default::default(),
    }
}

/// The rendered benchmark exercises the same capture rings, intake thread,
/// simulation and writer as a live trial. It has no OS input registration.
pub struct BenchmarkCapture(pub Settings);

impl kf_input::Capture for BenchmarkCapture {
    fn info(&self) -> kf_input::CaptureInfo {
        kf_input::CaptureInfo {
            backend: "TrainerSynthetic",
            availability: kf_input::Availability::Available,
            level: InputLevel::Synthetic,
            units: Units::Counts,
            value_scale: ValueScale::X1,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            clock_domains: vec![],
            processing: vec!["injected_test_stream"],
            note: None,
        }
    }

    fn start(
        self: Box<Self>,
        sink: kf_input::CaptureSink,
    ) -> Result<Box<dyn kf_input::StopHandle>, kf_input::CaptureError> {
        use kf_sim::flick::FlickGen;
        use std::{
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        };
        let mut source = sink.declare(declaration()).map_err(|error| {
            kf_input::CaptureError::Failed(format!("declare synthetic source: {error:?}"))
        })?;
        let clock = *sink.clock();
        let config = self.0.sim_config(ValueScale::X1);
        let flick = config.scenario.flick_config();
        let mut stimuli = FlickGen::new(config.seed, 0, &flick);
        let s = config.sensitivity;
        let aims: Vec<_> = (0..flick.targets)
            .map(|_| {
                let [x, y, z] = stimuli.next(&flick).pos;
                [
                    (x.atan2(-z) / (s.yaw_rad_per_unit * s.sens_x)).round() as i32,
                    (-y.atan2(x.hypot(z)) / (s.pitch_rad_per_unit * s.sens_y)).round() as i32,
                ]
            })
            .collect();
        let (stop, stopped) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("kf-benchmark-input".into())
            .spawn(move || {
                let period = Duration::from_millis(1);
                let mut deadline = Instant::now();
                let mut previous = [0; 2];
                for i in 0_usize.. {
                    let stamp = clock.now();
                    let current = if let Some(tick) = i.checked_sub(1_000) {
                        let phase = (tick % 250) as i32;
                        let target = (tick / 250) % aims.len();
                        let start = if tick < 250 {
                            [0; 2]
                        } else {
                            aims[(target + aims.len() - 1) % aims.len()]
                        };
                        let end = aims[target];
                        if phase < 125 {
                            std::array::from_fn(|axis| {
                                start[axis] + (end[axis] - start[axis]) * phase / 125
                            })
                        } else {
                            end
                        }
                    } else {
                        [0; 2]
                    };
                    source.motion(
                        stamp,
                        None,
                        current[0] - previous[0],
                        current[1] - previous[1],
                        0,
                    );
                    previous = current;
                    if i >= 1_000 {
                        match i % 250 {
                            170 => {
                                source.button(stamp, None, button::LEFT, button_state::DOWN);
                            }
                            190 => {
                                source.button(stamp, None, button::LEFT, 0);
                            }
                            _ => {}
                        }
                    }
                    let now = Instant::now();
                    deadline += period;
                    if now > deadline + Duration::from_millis(4) {
                        deadline = now + period;
                    }
                    if stopped.recv_timeout(deadline.saturating_duration_since(now))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
            })
            .map_err(|error| kf_input::CaptureError::Failed(error.to_string()))?;
        Ok(Box::new(StopBenchmark {
            stop,
            thread: handle,
        }))
    }
}

struct StopBenchmark {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl kf_input::StopHandle for StopBenchmark {
    fn stop(self: Box<Self>) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}
