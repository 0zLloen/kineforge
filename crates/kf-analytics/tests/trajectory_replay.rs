//! Ground-truth flick through the ordinary simulation and KFLOG writer.

use kf_analytics::{TrajectoryStatus, analyze_static_flick};
use kf_core::input::{button, button_state};
use kf_core::records::control_action;
use kf_core::{
    Annotation, Button, ClockKind, ClockMeaning, EvidenceClass, GapReason, InputEvent, InputLevel,
    LinearSensitivity, Motion, Nanos, ReceiptMeaning, Units, ValueScale,
};
use kf_sim::{Control, FlickConfig, FrameIn, Scenario, Sim, SimConfig, SimRecord};
use kf_telemetry::json::{
    ClockDomain, SCHEMA, Sensitivity, SessionEnd, SessionHeader, Simulation, SourceDeclaration,
    to_value,
};
use kf_telemetry::{FlushPolicy, Kind, Record, Recorder};
use serde_json::json;

const SHOT_NS: i64 = 51_500_000;
const END_NS: i64 = 53_000_000;

fn header(config: &SimConfig) -> SessionHeader {
    let sensitivity = config.sensitivity;
    let flick = config.scenario.flick_config();
    SessionHeader {
        schema: SCHEMA.into(),
        session_id: "321fbaee-de46-11f0-9140-7ba582eafb61".into(),
        started_at_utc: None,
        clock_domains: vec![ClockDomain {
            id: 0,
            kind: ClockKind::Session,
            coi: None,
            meaning: ClockMeaning::SessionClock,
            resolution_ns: 1,
            offset_to_session_ns: 0,
            offset_uncertainty_ns: 0,
            drift_ppm: 0.0,
        }],
        simulation: Some(Simulation {
            sim_hz: config.sim_hz,
            input_source: config.driving_source,
            rest: [(
                "rng".into(),
                json!({
                    "algorithm": "xoshiro256++", "seeding": "splitmix64",
                    "seed": format!("{:#x}", config.seed),
                }),
            )]
            .into(),
        }),
        sensitivity: Some(Sensitivity {
            model: "linear".into(),
            yaw_rad_per_unit: sensitivity.yaw_rad_per_unit,
            pitch_rad_per_unit: sensitivity.pitch_rad_per_unit,
            sens_x: sensitivity.sens_x,
            sens_y: sensitivity.sens_y,
            invert_y: sensitivity.invert_y,
            rest: Default::default(),
        }),
        rest: [
            (
                "scenario".into(),
                json!({"id": "flick.static", "version": 1, "config": flick}),
            ),
            (
                "scoring".into(),
                json!({"model": "kf.flick.v1", "scoring_version": 1}),
            ),
        ]
        .into(),
    }
}

fn source() -> Record {
    Record::Json {
        kind: Kind::SourceDeclare,
        value: to_value(&SourceDeclaration {
            id: 0,
            source_rank: None,
            backend: "scripted trajectory fixture".into(),
            input_level: InputLevel::Synthetic,
            units: Units::Counts,
            value_scale: 1,
            clock_domain: 0,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            evidence_class: EvidenceClass::SimulatedTruth,
            processing: vec![],
            rest: Default::default(),
        }),
    }
}

fn control(t_ns: i64, action: u8) -> Control {
    Control {
        t_ns: Nanos(t_ns),
        action,
        reason: 0,
        new_source: None,
    }
}

fn sim_record(record: SimRecord) -> Record {
    match record {
        SimRecord::Frame(f) => Record::Frame(f),
        SimRecord::Drain(d) => Record::Drain(d),
        SimRecord::Control(c) => Record::SimControl(c),
        SimRecord::Camera(c) => Record::SimCamera(c),
        SimRecord::Target(t) => Record::SimTarget(t),
        SimRecord::Shot(s) => Record::SimShot(s),
    }
}

#[derive(Default)]
struct FixtureEdits {
    pause_resume: Option<[i64; 2]>,
    shot_error_override: Option<f64>,
    capture_gap: bool,
}

fn trajectory_log(cutoffs: &[i64], edits: FixtureEdits) -> Vec<u8> {
    let config = SimConfig {
        scenario: Scenario::StaticFlick(FlickConfig {
            targets: 1,
            concurrent: 1,
            directions: 1,
            offset_min_rad: 0.12,
            offset_max_rad: 0.12,
            radius_min_rad: 0.015,
            radius_max_rad: 0.015,
            ..FlickConfig::default()
        }),
        ..SimConfig::new(
            LinearSensitivity {
                yaw_rad_per_unit: 0.01,
                pitch_rad_per_unit: 0.01,
                sens_x: 1.0,
                sens_y: 1.0,
                invert_y: false,
            },
            ValueScale::X1,
            7,
        )
    };
    let mut recorder = Recorder::new(&header(&config), FlushPolicy::default()).unwrap();
    recorder.push(source()).unwrap();
    let mut sim = Sim::new(config).unwrap();
    let mut log = recorder.cut(Nanos(0));
    // Both first reports are applied between tick boundaries, so neither
    // their individual aim states nor their timing can be recovered from
    // the single end-of-tick camera record.
    let yaw_steps = [
        (11_250_000, 3),
        (11_750_000, 5),
        (25_250_000, 8),
        (41_250_000, -2),
        (45_250_000, -2),
    ];
    let mut events = yaw_steps
        .iter()
        .enumerate()
        .map(|(i, &(t_ns, dx))| {
            (
                t_ns,
                InputEvent::Motion(Motion {
                    t_ns: Nanos(t_ns),
                    src_ts_ns: None,
                    dx,
                    dy: 0,
                    seq: i as u32 + u32::from(edits.capture_gap && i >= 2),
                    source: 0,
                    flags: 0,
                }),
            )
        })
        .chain([(
            SHOT_NS,
            InputEvent::Button(Button {
                t_ns: Nanos(SHOT_NS),
                src_ts_ns: None,
                seq: yaw_steps.len() as u32 + u32::from(edits.capture_gap),
                source: 0,
                button: button::LEFT,
                state: button_state::DOWN,
            }),
        )])
        .peekable();
    let mut output = Vec::new();
    for (frame, &cutoff) in cutoffs.iter().enumerate() {
        let before = if frame == 0 {
            vec![control(0, control_action::START_TRIAL)]
        } else if edits
            .pause_resume
            .is_some_and(|[_, resume]| cutoff == resume)
        {
            vec![control(cutoff, control_action::RESUME)]
        } else {
            Vec::new()
        };
        let after = if cutoff == END_NS {
            vec![control(cutoff, control_action::END)]
        } else if edits.pause_resume.is_some_and(|[pause, _]| cutoff == pause) {
            vec![control(cutoff, control_action::PAUSE)]
        } else {
            Vec::new()
        };
        let mut drained = Vec::new();
        while let Some((_, event)) = events.next_if(|(at, _)| *at <= cutoff) {
            recorder
                .push(match event {
                    InputEvent::Motion(motion) => Record::Motion(motion),
                    InputEvent::Button(button) => Record::Button(button),
                    _ => unreachable!(),
                })
                .unwrap();
            drained.push(event);
        }
        sim.run_frame(
            FrameIn {
                frame: frame as u64,
                t_start_ns: Nanos(cutoff),
                t_input_cutoff_ns: Nanos(cutoff),
                ticks: None,
            },
            &before,
            drained,
            &after,
            &mut output,
        )
        .unwrap();
        for mut record in output.drain(..) {
            if let (SimRecord::Shot(shot), Some(error)) = (&mut record, edits.shot_error_override) {
                shot.ang_err_rad = error;
            }
            recorder.push(sim_record(record)).unwrap();
        }
        log.extend(recorder.cut(Nanos(cutoff)));
        if edits.capture_gap && cutoff == 12_000_000 {
            // Report the loss in its own committed group, before any frame
            // covers its receipt time. The replay still reproduces all of
            // the motion the simulation actually received.
            let t_ns = Nanos(13_000_000);
            recorder
                .push(Record::Annotation(Annotation {
                    t_ns,
                    code: GapReason::KernelDropped.code(),
                    source: Some(0),
                    first_seq: 2,
                    lost: Some(1),
                    text: String::new(),
                }))
                .unwrap();
            log.extend(recorder.cut(t_ns));
        }
    }
    assert!(events.next().is_none());
    let end = SessionEnd {
        completed: true,
        end_reason: "completed".into(),
        t_end_ns: END_NS,
        counts: Default::default(),
        dropped_chunks: 0,
        max_writer_backlog_bytes: 0,
        interruptions: u64::from(edits.pause_resume.is_some()),
        refresh_hz_measured: None,
        raf_hz_measured: None,
        rest: Default::default(),
    };
    log.extend(recorder.finish(end, Nanos(END_NS)).unwrap());
    log
}

#[test]
fn scripted_trajectory_logs_replay_at_different_frame_boundaries() {
    for cutoffs in [
        &[
            0, 2_000_000, 12_000_000, 26_000_000, 42_000_000, 46_000_000, END_NS,
        ][..],
        &[0, END_NS][..],
    ] {
        let log = trajectory_log(cutoffs, FixtureEdits::default());
        let validated = kf_telemetry::validate::validate(log.as_slice());
        assert!(validated.is_valid(), "{:?}", validated.issues);
        let replay = kf_telemetry::replay::replay(log.as_slice()).unwrap();
        assert!(replay.report.identical(), "{:?}", replay.report);
        let report = analyze_static_flick(log.as_slice()).unwrap();
        assert_eq!(report.trajectory_status, TrajectoryStatus::VerifiedReplay);
        assert_eq!((report.summary.shots, report.summary.hits), (1, 1));
        assert!(report.shots[0].angular_error_rad.unwrap() < 1e-12);
        assert_eq!(report.summary.shots_with_trajectory, 1);
        let metrics = report.shots[0].trajectory.as_ref().unwrap();
        assert_eq!(metrics.onset_after_spawn_ns, 10_250_000);
        assert_eq!(metrics.movement_time_ns, 40_250_000);
        assert!((metrics.peak_overshoot_rad.unwrap() - 0.04).abs() < 1e-12);
        assert_eq!(metrics.corrective_bursts, 1);
        assert_eq!(report.summary.mean_spawn_to_onset_ns, Some(10_250_000.0));
        assert_eq!(report.summary.mean_movement_time_ns, Some(40_250_000.0));
        assert!((report.summary.mean_peak_overshoot_rad.unwrap() - 0.04).abs() < 1e-12);
        assert_eq!(report.summary.mean_corrective_bursts, Some(1.0));
    }
}

#[test]
fn pause_withholds_the_interrupted_trajectory_and_preserves_the_shot() {
    let log = trajectory_log(
        &[0, 12_000_000, 30_000_000, 39_000_000, 46_000_000, END_NS],
        FixtureEdits {
            pause_resume: Some([30_000_000, 39_000_000]),
            ..FixtureEdits::default()
        },
    );
    let replay = kf_telemetry::replay::replay(log.as_slice()).unwrap();
    assert!(replay.report.identical(), "{:?}", replay.report);
    let report = analyze_static_flick(log.as_slice()).unwrap();
    assert_eq!(report.trajectory_status, TrajectoryStatus::VerifiedReplay);
    assert_eq!((report.summary.shots, report.summary.hits), (1, 1));
    assert_eq!(report.summary.shots_with_trajectory, 0);
    assert!(report.shots[0].angular_error_rad.unwrap() < 1e-12);
    assert!(report.shots[0].trajectory.is_none());
}

#[test]
fn mismatched_replay_withholds_trajectory_metrics() {
    let log = trajectory_log(
        &[0, END_NS],
        FixtureEdits {
            shot_error_override: Some(0.01),
            ..FixtureEdits::default()
        },
    );
    let replay = kf_telemetry::replay::replay(log.as_slice()).unwrap();
    assert!(!replay.report.identical());
    let report = analyze_static_flick(log.as_slice()).unwrap();
    assert_eq!(
        report.trajectory_status,
        TrajectoryStatus::ReplayUnavailable
    );
    assert_eq!(report.summary.shots_with_trajectory, 0);
    assert_eq!(report.shots[0].angular_error_rad, Some(0.01));
    assert!(report.shots[0].trajectory.is_none());
}

#[test]
fn capture_gap_in_a_group_without_frames_withholds_the_trajectory() {
    let log = trajectory_log(
        &[0, 12_000_000, 26_000_000, END_NS],
        FixtureEdits {
            capture_gap: true,
            ..FixtureEdits::default()
        },
    );
    let validated = kf_telemetry::validate::validate(log.as_slice());
    assert!(validated.is_valid(), "{:?}", validated.issues);
    assert_eq!(validated.losses.len(), 1);
    assert!(validated.losses[0].annotated);
    let replay = kf_telemetry::replay::replay(log.as_slice()).unwrap();
    assert!(replay.report.identical(), "{:?}", replay.report);
    let report = analyze_static_flick(log.as_slice()).unwrap();
    assert_eq!(report.trajectory_status, TrajectoryStatus::VerifiedReplay);
    assert_eq!((report.summary.shots, report.summary.hits), (1, 1));
    assert_eq!(report.summary.shots_with_trajectory, 0);
    assert!(report.shots[0].angular_error_rad.unwrap() < 1e-12);
    assert!(report.shots[0].trajectory.is_none());
}
