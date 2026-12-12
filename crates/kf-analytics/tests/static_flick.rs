use kf_analytics::{AnalysisError, analyze_static_flick};
use kf_core::records::{target_event, target_shape};
use kf_core::{
    EvidenceClass, InputLevel, Nanos, ReceiptMeaning, SimCamera, SimShot, SimTarget, Units,
};
use kf_telemetry::json::{
    SCHEMA, SessionEnd, SessionHeader, Simulation, SourceDeclaration, to_value,
};
use kf_telemetry::{FlushPolicy, Kind, Record, Recorder, manifest::sha256_hex};
use serde_json::json;

const ID: &str = "69786c09-46ed-4426-8dbc-ccef58f767ad";

fn fixture(scenario: &str, groups: &[&[Record]]) -> Vec<u8> {
    let header = SessionHeader {
        schema: SCHEMA.into(),
        session_id: ID.into(),
        started_at_utc: None,
        clock_domains: vec![],
        simulation: Some(Simulation {
            sim_hz: 1000,
            input_source: 0,
            rest: Default::default(),
        }),
        sensitivity: None,
        rest: [("scenario".into(), json!({"id": scenario, "version": 1}))].into(),
    };
    let mut recorder = Recorder::new(&header, FlushPolicy::default()).unwrap();
    recorder
        .push(Record::Json {
            kind: Kind::SourceDeclare,
            value: to_value(&SourceDeclaration {
                id: 0,
                source_rank: None,
                backend: "analytics geometry fixture".into(),
                input_level: InputLevel::Synthetic,
                units: Units::Counts,
                value_scale: 1,
                clock_domain: 0,
                receipt_meaning: ReceiptMeaning::AppDequeue,
                evidence_class: EvidenceClass::SimulatedTruth,
                processing: vec![],
                rest: Default::default(),
            }),
        })
        .unwrap();
    let mut log = recorder.cut(Nanos(0));
    for (i, records) in groups.iter().enumerate() {
        for record in *records {
            recorder.push(record.clone()).unwrap();
        }
        log.extend(recorder.cut(Nanos((i as i64 + 1) * 10_000_000)));
    }
    let end = SessionEnd {
        completed: true,
        end_reason: "completed".into(),
        t_end_ns: 200_000_000,
        counts: Default::default(),
        dropped_chunks: 0,
        max_writer_backlog_bytes: 0,
        interruptions: 0,
        refresh_hz_measured: None,
        raf_hz_measured: None,
        rest: Default::default(),
    };
    log.extend(recorder.finish(end, Nanos(200_000_000)).unwrap());
    log
}

fn spawn(tick: u64, target: u32, pos_m: [f64; 3]) -> SimTarget {
    SimTarget {
        tick,
        target,
        event: target_event::SPAWN,
        shape: target_shape::SPHERE,
        pos_m,
        vel_m_s: [0.0; 3],
        radius_m: 10.0 * libm::sin(0.1),
    }
}

fn shot(
    tick: u64,
    target: Option<u32>,
    [ang_err_rad, d_yaw_rad, d_pitch_rad]: [f64; 3],
    hit: bool,
) -> Record {
    Record::SimShot(SimShot {
        tick,
        t_ns: Nanos(tick as i64 * 1_000_000),
        target,
        seq: tick as u32,
        ang_err_rad,
        d_yaw_rad,
        d_pitch_rad,
        hit,
    })
}

fn close(actual: Option<f64>, expected: f64) {
    assert!(
        (actual.unwrap() - expected).abs() < 1e-12,
        "{actual:?} != {expected}"
    );
}

#[test]
fn signed_endpoint_errors_and_source_provenance() {
    let first = spawn(1, 0, [10.0, 0.0, 0.0]);
    let log = fixture(
        "flick.static",
        &[
            &[Record::SimTarget(first), shot(0, None, [0.0; 3], false)],
            &[
                Record::SimCamera(SimCamera {
                    tick: 2,
                    yaw_units: 1,
                    pitch_units: 0,
                    yaw_rad: 1.0,
                    pitch_rad: 0.0,
                }),
                shot(5, Some(0), [0.2, -0.2, 0.0], false),
            ],
            &[
                Record::SimCamera(SimCamera {
                    tick: 6,
                    yaw_units: 0,
                    pitch_units: 0,
                    yaw_rad: 0.0,
                    pitch_rad: 0.0,
                }),
                Record::SimTarget(SimTarget {
                    tick: 6,
                    event: target_event::KILL,
                    ..first
                }),
                Record::SimTarget(spawn(6, 1, [0.0, 0.0, -10.0])),
                shot(6, Some(0), [0.05, 0.0, -0.05], true),
                shot(7, Some(1), [0.2, 0.2, 0.0], false),
            ],
        ],
    );
    let report = analyze_static_flick(log.as_slice()).unwrap();
    assert_eq!(report.session_id, ID);
    assert_eq!(
        report.session_identity_sha256,
        sha256_hex(log.as_slice()).unwrap()
    );
    assert_eq!(report.evidence_class, EvidenceClass::Derived);
    assert_eq!(
        report.initial_input_source.input_level,
        InputLevel::Synthetic
    );
    assert_eq!(
        report.initial_input_source.evidence_class,
        EvidenceClass::SimulatedTruth
    );
    assert_eq!(report.summary.shots, 4);
    assert_eq!(report.summary.hits, 1);
    assert_eq!(report.summary.targets_spawned, 2);
    assert_eq!(report.summary.shots_without_target, 1);
    close(report.summary.accuracy, 0.25);
    close(report.summary.mean_angular_error_rad, 0.15);
    close(report.summary.mean_endpoint_along_rad, 0.1);
    close(report.summary.mean_endpoint_across_rad, 0.025);
    assert_eq!(report.shots[0].angular_error_rad, None);
    assert_eq!(report.shots[0].target_age_ticks, None);
    assert!(!report.shots[0].first_shot_at_target);
    assert_eq!(report.shots[1].target_age_ticks, Some(3));
    close(report.shots[1].target_width_rad, 0.2);
    close(report.shots[1].endpoint_along_rad, 0.2);
    close(report.shots[1].endpoint_across_rad, 0.0);
    assert_eq!(report.shots[1].target_direction, Some("right"));
    assert!(report.shots[1].first_shot_at_target);
    close(report.shots[2].endpoint_along_rad, 0.0);
    close(report.shots[2].endpoint_across_rad, 0.05);
    assert!(!report.shots[2].first_shot_at_target);
    close(report.shots[3].angular_error_rad, 0.2);
    assert_eq!(report.shots[3].target_age_ticks, Some(0));
    assert_eq!(report.shots[3].endpoint_along_rad, None);
    assert_eq!(report.shots[3].endpoint_across_rad, None);
    assert_eq!(report.shots[3].target_direction, None);
    let bias = &report.summary.directional_bias[0];
    assert_eq!(bias.samples, 1, "first-shot miss counts, retry does not");
    close(bias.mean_along_rad, 0.2);
    assert_eq!(bias.along_ci95_rad, None);
    assert_eq!(report.summary.fitts_throughput.samples, 0);
}

#[test]
fn empty_report_serializes_undefined_metrics_as_null() {
    let log = fixture("flick.static", &[]);
    let report = analyze_static_flick(log.as_slice()).unwrap();
    assert!(report.shots.is_empty());
    assert_eq!(report.summary.accuracy, None);
    let result = serde_json::to_value(report).unwrap();
    assert!(result["summary"]["accuracy"].is_null());
    assert!(result["summary"]["mean_angular_error_rad"].is_null());
    assert!(result["summary"]["fitts_throughput"]["bits_per_second"].is_null());
}

#[test]
fn rejects_unsupported_incomplete_or_unmatched_records() {
    let unknown = fixture("tracking.smooth", &[]);
    assert!(matches!(
        analyze_static_flick(unknown.as_slice()),
        Err(AnalysisError::UnsupportedScenario)
    ));
    let log = fixture("flick.static", &[]);
    assert!(matches!(
        analyze_static_flick(&log[..log.len() - 3]),
        Err(AnalysisError::Read(_))
    ));
    let early = fixture(
        "flick.static",
        &[&[
            Record::SimTarget(spawn(3, 0, [10.0, 0.0, 0.0])),
            shot(2, Some(0), [0.2, -0.2, 0.0], false),
        ]],
    );
    assert!(matches!(
        analyze_static_flick(early.as_slice()),
        Err(AnalysisError::Invalid("shot precedes target spawn"))
    ));
    let no_kill = fixture(
        "flick.static",
        &[&[
            Record::SimTarget(spawn(1, 0, [10.0, 0.0, 0.0])),
            shot(2, Some(0), [0.0; 3], true),
        ]],
    );
    assert!(matches!(
        analyze_static_flick(no_kill.as_slice()),
        Err(AnalysisError::Invalid("hit without matching target kill"))
    ));
}
