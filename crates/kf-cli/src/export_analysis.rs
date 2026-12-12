//! Computed Parquet tables accompanying an immutable KFLOG session.

use kf_analytics::{
    AnalysisError, StaticFlickReport, TrackingReport, analyze_static_flick, analyze_tracking,
};
use kf_sim::training::Family;
use kf_sim::{Attempt, Outcome};
use kf_telemetry::manifest::Manifest;
use kf_telemetry::parquet::DataType::{Boolean, Float64, Int64, UInt32, UInt64, Utf8};
use kf_telemetry::parquet::{AnalysisProvenance, Cell, Columns, Exported, export_analysis};
use serde_json::json;
use std::fs::File;
use std::io;
use std::path::Path;

const FLICKS: Columns = &[
    ("tick", UInt64, false),
    ("t_ns", Int64, false),
    ("seq", UInt32, false),
    ("target", UInt32, true),
    ("hit", Boolean, false),
    ("first_shot_at_target", Boolean, false),
    ("target_direction", Utf8, true),
    ("target_width_rad", Float64, true),
    ("target_amplitude_rad", Float64, true),
    ("target_age_ticks", UInt64, true),
    ("angular_error_rad", Float64, true),
    ("yaw_error_rad", Float64, true),
    ("pitch_error_rad", Float64, true),
    ("endpoint_along_rad", Float64, true),
    ("endpoint_across_rad", Float64, true),
    ("onset_after_spawn_ns", UInt64, true),
    ("movement_time_ns", UInt64, true),
    ("peak_overshoot_rad", Float64, true),
    ("corrective_bursts", UInt32, true),
];

const FITTS: Columns = &[
    ("samples", UInt64, false),
    ("effective_amplitude_rad", Float64, true),
    ("effective_width_rad", Float64, true),
    ("effective_index_bits", Float64, true),
    ("mean_movement_time_ns", Float64, true),
    ("bits_per_second", Float64, true),
];

const BIAS: Columns = &[
    ("direction", Utf8, false),
    ("samples", UInt64, false),
    ("mean_along_rad", Float64, true),
    ("mean_across_rad", Float64, true),
    ("along_ci95_low_rad", Float64, true),
    ("along_ci95_high_rad", Float64, true),
    ("across_ci95_low_rad", Float64, true),
    ("across_ci95_high_rad", Float64, true),
];

const METRICS: Columns = &[
    ("metric", Utf8, false),
    ("unit", Utf8, false),
    ("value_f64", Float64, true),
    ("value_u64", UInt64, true),
    ("value_i64", Int64, true),
];

const TRACKING_ERROR: Columns = &[
    ("samples", UInt64, false),
    ("on_target_samples", UInt64, false),
    ("rms_error_rad", Float64, true),
    ("time_on_target", Float64, true),
    ("lag_ns", Int64, true),
    ("lag_correlation", Float64, true),
    ("lag_sample_interval_ns", UInt64, false),
];

const TRIALS: Columns = &[
    ("ordinal", UInt32, false),
    ("trial", UInt32, false),
    ("outcome", Utf8, true),
    ("start_tick", UInt64, false),
    ("duration_ns", Int64, true),
    ("shots", UInt64, false),
    ("hits", UInt64, false),
    ("misses", UInt64, false),
    ("kills", UInt64, false),
    ("timeouts", UInt64, false),
    ("spawned", UInt64, false),
    ("shots_without_target", UInt64, false),
    ("accuracy", Float64, true),
    ("kills_per_s", Float64, true),
    ("mean_ttk_ns", Float64, true),
    ("mean_ang_err_rad", Float64, true),
    ("tracking_ticks", UInt64, true),
    ("tracking_on_target_ticks", UInt64, true),
    ("tracking_time_on_target", Float64, true),
    ("score", UInt64, true),
];

macro_rules! row {
    ($($value:expr),+ $(,)?) => { vec![$(Cell::from($value)),+] };
}

/// The raw-record export also supports sessions with no analytics or logs
/// damaged enough to make analytics unavailable. Keep those tables usable.
pub(crate) fn export(
    dir: &Path,
    stage: &Path,
    manifest: &Manifest,
) -> io::Result<Vec<Exported<File>>> {
    match manifest.header["scenario"]["id"].as_str() {
        Some(kf_sim::flick::SCENARIO_ID) => {
            match analyze_static_flick(kf_store::session_stream(dir)?) {
                Ok(report) => export_flick(&report, stage, manifest),
                Err(error) => unavailable(error),
            }
        }
        Some(id) if Family::from_id(id).is_some_and(Family::tracks) => {
            match analyze_tracking(kf_store::session_stream(dir)?) {
                Ok(report) => export_tracking(&report, stage, manifest),
                Err(error) => unavailable(error),
            }
        }
        _ => Ok(Vec::new()),
    }
}

fn unavailable(error: AnalysisError) -> io::Result<Vec<Exported<File>>> {
    if let AnalysisError::Read(kf_telemetry::ReadError::Io(error)) = error {
        return Err(error);
    }
    eprintln!("kf-cli: analysis tables unavailable: {error}");
    Ok(Vec::new())
}

fn write_table(
    stage: &Path,
    name: &'static str,
    columns: Columns,
    rows: impl IntoIterator<Item = Vec<Cell>>,
    provenance: &AnalysisProvenance<'_>,
) -> io::Result<Exported<File>> {
    export_analysis(name, columns, rows, provenance, |name| {
        File::create_new(stage.join(format!("{name}.parquet")))
    })
}

fn export_flick(
    report: &StaticFlickReport,
    stage: &Path,
    manifest: &Manifest,
) -> io::Result<Vec<Exported<File>>> {
    check_identity(&report.session_identity_sha256, manifest)?;
    let params = json!({
        "scenario": manifest.header["scenario"],
        "scoring": manifest.header["scoring"],
        "experiment": manifest.header["experiment"],
        "sim_hz": report.sim_hz,
        "trajectory_status": report.trajectory_status,
    });
    let provenance = AnalysisProvenance {
        session_identity_sha256: &report.session_identity_sha256,
        algorithm: report.algorithm,
        algorithm_version: report.algorithm_version,
        params: &params,
    };
    let flicks = report.shots.iter().map(|shot| {
        let t = shot.trajectory;
        row![
            shot.tick,
            shot.t_ns,
            shot.seq,
            shot.target,
            shot.hit,
            shot.first_shot_at_target,
            shot.target_direction,
            shot.target_width_rad,
            shot.target_amplitude_rad,
            shot.target_age_ticks,
            shot.angular_error_rad,
            shot.yaw_error_rad,
            shot.pitch_error_rad,
            shot.endpoint_along_rad,
            shot.endpoint_across_rad,
            t.map(|t| t.onset_after_spawn_ns),
            t.map(|t| t.movement_time_ns),
            t.and_then(|t| t.peak_overshoot_rad),
            t.map(|t| t.corrective_bursts),
        ]
    });
    let summary = &report.summary;
    let fitts = &summary.fitts_throughput;
    let fitts = [row![
        fitts.samples,
        fitts.effective_amplitude_rad,
        fitts.effective_width_rad,
        fitts.effective_index_bits,
        fitts.mean_movement_time_ns,
        fitts.bits_per_second,
    ]];
    let directional = summary.directional_bias.iter().map(|sector| {
        row![
            sector.direction,
            sector.samples,
            sector.mean_along_rad,
            sector.mean_across_rad,
            sector.along_ci95_rad.map(|ci| ci[0]),
            sector.along_ci95_rad.map(|ci| ci[1]),
            sector.across_ci95_rad.map(|ci| ci[0]),
            sector.across_ci95_rad.map(|ci| ci[1]),
        ]
    });
    let metrics = [
        metric("shots", "count", summary.shots),
        metric("hits", "count", summary.hits),
        metric(
            "shots_without_target",
            "count",
            summary.shots_without_target,
        ),
        metric("targets_spawned", "count", summary.targets_spawned),
        metric("accuracy", "ratio", summary.accuracy),
        metric(
            "mean_angular_error_rad",
            "rad",
            summary.mean_angular_error_rad,
        ),
        metric(
            "mean_endpoint_along_rad",
            "rad",
            summary.mean_endpoint_along_rad,
        ),
        metric(
            "mean_endpoint_across_rad",
            "rad",
            summary.mean_endpoint_across_rad,
        ),
        metric(
            "shots_with_trajectory",
            "count",
            summary.shots_with_trajectory,
        ),
        metric(
            "mean_spawn_to_onset_ns",
            "ns",
            summary.mean_spawn_to_onset_ns,
        ),
        metric("mean_movement_time_ns", "ns", summary.mean_movement_time_ns),
        metric(
            "mean_peak_overshoot_rad",
            "rad",
            summary.mean_peak_overshoot_rad,
        ),
        metric(
            "mean_corrective_bursts",
            "count",
            summary.mean_corrective_bursts,
        ),
    ];
    let mut tables = vec![
        write_table(stage, "flicks", FLICKS, flicks, &provenance)?,
        write_table(stage, "fitts", FITTS, fitts, &provenance)?,
        write_table(stage, "directional_bias", BIAS, directional, &provenance)?,
        write_table(stage, "metrics", METRICS, metrics, &provenance)?,
    ];
    if let Some(attempts) = &report.attempts {
        tables.push(write_trials(stage, attempts, false, &provenance)?);
    }
    Ok(tables)
}

fn export_tracking(
    report: &TrackingReport,
    stage: &Path,
    manifest: &Manifest,
) -> io::Result<Vec<Exported<File>>> {
    check_identity(&report.session_identity_sha256, manifest)?;
    let params = json!({
        "scenario": manifest.header["scenario"],
        "scoring": manifest.header["scoring"],
        "experiment": manifest.header["experiment"],
        "sim_hz": report.sim_hz,
    });
    let provenance = AnalysisProvenance {
        session_identity_sha256: &report.session_identity_sha256,
        algorithm: report.algorithm,
        algorithm_version: report.algorithm_version,
        params: &params,
    };
    let s = &report.summary;
    let tracking = [row![
        s.samples,
        s.on_target_samples,
        s.rms_error_rad,
        s.time_on_target,
        s.lag_ns,
        s.lag_correlation,
        s.lag_sample_interval_ns,
    ]];
    let metrics = [
        metric("samples", "count", s.samples),
        metric("on_target_samples", "count", s.on_target_samples),
        metric("rms_error_rad", "rad", s.rms_error_rad),
        metric("time_on_target", "ratio", s.time_on_target),
        metric("lag_ns", "ns", s.lag_ns),
        metric("lag_correlation", "ratio", s.lag_correlation),
        metric("lag_sample_interval_ns", "ns", s.lag_sample_interval_ns),
    ];
    Ok(vec![
        write_table(
            stage,
            "tracking_error",
            TRACKING_ERROR,
            tracking,
            &provenance,
        )?,
        write_table(stage, "metrics", METRICS, metrics, &provenance)?,
        write_trials(stage, &report.attempts, true, &provenance)?,
    ])
}

fn check_identity(identity: &str, manifest: &Manifest) -> io::Result<()> {
    if identity == manifest.session_identity_sha256 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session changed during export",
        ))
    }
}

fn metric(name: &str, unit: &str, value: impl Into<Cell>) -> Vec<Cell> {
    let (float, count, integer) = match value.into() {
        Cell::F64(v) => (v, None, None),
        Cell::U64(v) => (None, v, None),
        Cell::I64(v) => (None, None, v),
        _ => unreachable!("metric must be numeric"),
    };
    row![name, unit, float, count, integer]
}

fn write_trials(
    stage: &Path,
    attempts: &[Attempt],
    tracking: bool,
    provenance: &AnalysisProvenance<'_>,
) -> io::Result<Exported<File>> {
    let rows = attempts.iter().map(|a| {
        let outcome = a.outcome.map(|outcome| match outcome {
            Outcome::Complete => "complete",
            Outcome::Aborted => "aborted",
            Outcome::Restarted => "restarted",
            Outcome::Ended => "ended",
        });
        row![
            a.ordinal,
            a.trial,
            outcome,
            a.start_tick,
            outcome.map(|_| a.duration_ns),
            a.shots,
            a.hits,
            a.misses(),
            a.kills,
            a.timeouts,
            a.spawned,
            a.shots_without_target,
            a.accuracy(),
            a.kills_per_s(),
            a.mean_ttk_ns(),
            a.mean_ang_err_rad(),
            tracking.then_some(a.tracking_ticks),
            tracking.then_some(a.tracking_on_target_ticks),
            a.time_on_target(),
            a.score(),
        ]
    });
    write_table(stage, "trials", TRIALS, rows, provenance)
}
