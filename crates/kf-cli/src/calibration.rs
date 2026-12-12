//! Offline center-out calibration report. Ballistic segmentation, sector MAD
//! filtering, and gain generation follow ODD `calibration/core` at `3ea27cf`.
//! Trajectory JSON has declared provenance. It cannot authorize profile export.

use super::{Res, num, parse, usage};
use kf_core::{EvidenceClass, InputLevel, Units};
use kf_dirgain::{DPI_MAX, DPI_MIN, Engine, MAX_WINDOW_COUNTS, Profile, Q8_8_ONE, flags};
use kf_sim::rng::Xoshiro256pp;
use kf_telemetry::manifest::sha256_hex;
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

const SCHEMA: &str = "kineforge-calibration-trials-v1";
const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_SEED: u64 = 0x4b46_4341_4c49_4201;
const DIRECTIONS: [&str; 8] = [
    "right",
    "away-right",
    "away",
    "away-left",
    "left",
    "toward-left",
    "toward",
    "toward-right",
];

#[derive(Deserialize)]
struct Dataset {
    schema: String,
    source: Source,
    base_cpi: u16,
    trials: Vec<Trial>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Source {
    input_level: InputLevel,
    evidence_class: EvidenceClass,
    units: Units,
    #[serde(default)]
    acceleration_off: bool,
}

impl Source {
    fn synthetic(self) -> bool {
        self.input_level == InputLevel::Synthetic
            || self.evidence_class == EvidenceClass::SimulatedTruth
    }

    fn estimator_allowed(self) -> bool {
        if self.units == Units::Abs65535 {
            return false;
        }
        match self.input_level {
            InputLevel::Synthetic => self.evidence_class == EvidenceClass::SimulatedTruth,
            InputLevel::DeviceReport | InputLevel::OsRawCounts => {
                self.evidence_class == EvidenceClass::Observed && self.units == Units::Counts
            }
            InputLevel::BrowserLockedUnadjusted => self.evidence_class == EvidenceClass::Observed,
            InputLevel::OsUnaccelerated => {
                self.evidence_class == EvidenceClass::Observed && self.acceleration_off
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trial {
    target_x: f64,
    target_y: f64,
    samples: Vec<Sample>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    x: f64,
    y: f64,
    t_ms: f64,
}

#[derive(Clone, Copy)]
struct Analysis {
    sector: usize,
    primary_index: usize,
    radial_ratio: f64,
    heading_error_deg: f64,
    path_length_ratio: f64,
    submovement_count: u32,
}

#[derive(Serialize)]
struct SectorStats {
    direction: &'static str,
    samples_before_filter: usize,
    valid_trial_count: usize,
    median_radial_ratio: Option<f64>,
    mad_radial_ratio: Option<f64>,
    median_heading_error_deg: Option<f64>,
}

#[derive(Serialize)]
struct Fit {
    normalization: &'static str,
    smoothed_gains_ccw_before_normalization: [f64; 8],
    replay_window_counts: u8,
    sectors_below_five_samples: Vec<&'static str>,
}

#[derive(Default, Serialize)]
struct HoldoutError {
    samples: usize,
    mean_signed_before: Option<f64>,
    mean_signed_after: Option<f64>,
    rms_before: Option<f64>,
    rms_after: Option<f64>,
}

#[derive(Serialize)]
struct Holdout {
    method: &'static str,
    trials_with_count_replay: usize,
    aggregate: HoldoutError,
    by_sector_ccw: [HoldoutError; 8],
}

#[derive(Serialize)]
struct Report {
    schema: &'static str,
    algorithm: &'static str,
    evidence_class: EvidenceClass,
    input_sha256: String,
    source: Source,
    data_scope: &'static str,
    provenance_verified: bool,
    firmware_export_allowed: bool,
    firmware_export_reason: &'static str,
    base_cpi: u16,
    seed: String,
    input_trials: usize,
    analyzed_trials: usize,
    mean_path_length_ratio: Option<f64>,
    mean_submovement_count: Option<f64>,
    training_trials: usize,
    held_out_trials: usize,
    sector_statistics_scope: &'static str,
    sectors_ccw: [SectorStats; 8],
    fit: Option<Fit>,
    holdout: Option<Holdout>,
}

pub(super) fn run(args: &[String]) -> Res {
    let (pos, opts) = parse(args, &["--seed"])?;
    let ["report", file] = pos.as_slice() else {
        return usage("use calibration report <trajectories.json> [--seed N]".into());
    };
    let path = Path::new(file);
    if !fs::metadata(path)?.is_file() {
        return Err("expected a regular calibration dataset file".into());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(format!("calibration dataset exceeds {MAX_INPUT_BYTES} bytes").into());
    }
    let dataset: Dataset =
        serde_json::from_slice(&bytes).map_err(|error| format!("{file}: {error}"))?;
    if dataset.schema != SCHEMA || !(DPI_MIN..=DPI_MAX).contains(&dataset.base_cpi) {
        return Err(
            format!("expected {SCHEMA} with base_cpi between {DPI_MIN} and {DPI_MAX}").into(),
        );
    }
    let report = analyze(
        &dataset,
        num(&opts, "--seed", DEFAULT_SEED)?,
        sha256_hex(bytes.as_slice())?,
    );
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &report)?;
    writeln!(out)?;
    Ok(ExitCode::SUCCESS)
}

fn direction_angle(x: f64, y: f64) -> f64 {
    let deg = libm::atan2(-y, x) * 180.0 / PI;
    if deg < 0.0 { deg + 360.0 } else { deg }
}

fn analyze_trial(trial: &Trial) -> Option<Analysis> {
    let target_distance = libm::hypot(trial.target_x, trial.target_y);
    let origin = trial.samples.first()?;
    if origin.x != 0.0
        || origin.y != 0.0
        || trial.samples.len() < 4
        || !target_distance.is_finite()
        || target_distance < 1e-3
    {
        return None;
    }
    let target_angle = direction_angle(trial.target_x, trial.target_y);
    let normalized = ((target_angle % 360.0) + 360.0) % 360.0;
    let sector = (normalized / 45.0).round() as usize % 8;
    let ux = trial.target_x / target_distance;
    let uy = trial.target_y / target_distance;
    let mut speeds = Vec::with_capacity(trial.samples.len());
    speeds.push(0.0);
    let (mut length, mut peak, mut peak_index) = (0.0, 0.0, 0);
    for (index, pair) in trial.samples.windows(2).enumerate() {
        let dt = pair[1].t_ms - pair[0].t_ms;
        let step = libm::hypot(pair[1].x - pair[0].x, pair[1].y - pair[0].y);
        if !dt.is_finite() || dt < 0.0 || !step.is_finite() {
            return None;
        }
        length += step;
        let speed = step / dt.max(0.125);
        speeds.push(speed);
        if speed > peak {
            peak = speed;
            peak_index = index + 1;
        }
    }
    if peak == 0.0 || !peak.is_finite() || !length.is_finite() {
        return None;
    }
    let last = trial.samples.len() - 1;
    let (mut primary, mut in_dip, mut submovements) = (last, false, 1);
    for (index, &speed) in speeds.iter().enumerate().skip(peak_index + 1) {
        let point = &trial.samples[index];
        if primary == last
            && point.x * ux + point.y * uy >= target_distance * 0.4
            && speed <= peak * 0.18
        {
            primary = index;
        }
        if speed <= peak * 0.2 {
            in_dip = true;
        } else if in_dip && speed >= peak * 0.22 {
            submovements += 1;
            in_dip = false;
        }
    }
    let point = &trial.samples[primary];
    let radial_ratio = (point.x * ux + point.y * uy).max(0.0) / target_distance;
    let path_length_ratio = length / target_distance;
    let mut heading = direction_angle(point.x, point.y) - target_angle;
    if heading > 180.0 {
        heading -= 360.0;
    } else if heading < -180.0 {
        heading += 360.0;
    }
    (radial_ratio.is_finite() && path_length_ratio.is_finite()).then_some(Analysis {
        sector,
        primary_index: primary,
        radial_ratio,
        heading_error_deg: heading,
        path_length_ratio,
        submovement_count: submovements,
    })
}

fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut sorted: Vec<_> = values.collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_unstable_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    Some(if sorted.len().is_multiple_of(2) {
        0.5 * (sorted[mid - 1] + sorted[mid])
    } else {
        sorted[mid]
    })
}

fn sector_statistics(sector: usize, analyses: &[(usize, Analysis)]) -> SectorStats {
    let trials = || {
        analyses
            .iter()
            .filter(|(_, row)| (0.4..=2.2).contains(&row.radial_ratio))
    };
    let center = median(trials().map(|(_, row)| row.radial_ratio)).unwrap_or(1.0);
    let mad = median(trials().map(|(_, row)| (row.radial_ratio - center).abs()));
    let threshold = (3.0 * mad.unwrap_or(1.0) * 1.4826).max(0.15);
    let retained = || trials().filter(|(_, row)| (row.radial_ratio - center).abs() <= threshold);
    SectorStats {
        direction: DIRECTIONS[sector],
        samples_before_filter: analyses.len(),
        valid_trial_count: retained().count(),
        median_radial_ratio: median(retained().map(|(_, row)| row.radial_ratio)),
        mad_radial_ratio: mad,
        median_heading_error_deg: median(retained().map(|(_, row)| row.heading_error_deg)),
    }
}

// JavaScript's toFixed(4) rounds the exact positive floating-point value,
// including halfway ties, which arise inside this bounded gain range.
fn round_gain(value: f64) -> f64 {
    let bits = value.to_bits();
    let shift = 1075 - ((bits >> 52) & 0x7ff);
    let significand = u128::from((bits & ((1 << 52) - 1)) | (1 << 52));
    let units = (significand * 10_000 + (1 << (shift - 1))) >> shift;
    units as f64 / 10_000.0
}

fn make_fit(sectors: &[SectorStats; 8], base_cpi: u16) -> Option<(Fit, Profile)> {
    if sectors.iter().all(|row| row.valid_trial_count == 0) {
        return None;
    }
    let mut raw = [1.0; 8];
    for (gain, sector) in raw.iter_mut().zip(sectors) {
        if let Some(ratio) = sector.median_radial_ratio {
            *gain = (1.0 / ratio).clamp(0.8, 1.25);
        }
    }
    let smoothed = std::array::from_fn(|i| {
        if sectors[i].valid_trial_count == 0 {
            return 1.0;
        }
        let w = 0.15;
        round_gain(
            (w * raw[(i + 7) % 8] + (1.0 - 2.0 * w) * raw[i] + w * raw[(i + 1) % 8])
                .clamp(0.8, 1.25),
        )
    });
    let mean = smoothed.iter().sum::<f64>() / 8.0;
    let mut profile = Profile::new_default(base_cpi);
    profile.flags = flags::ENABLED | flags::FRAME_SENSOR_CCW;
    profile.multipliers_q8_8 =
        smoothed.map(|gain| (gain / mean * f64::from(Q8_8_ONE)).round() as u16);
    let window = (f64::from(base_cpi) / 50.8)
        .round()
        .clamp(1.0, f64::from(MAX_WINDOW_COUNTS)) as u8;
    profile.set_window_counts(window);
    profile.sanitize_and_sign();
    let sparse_directions = sectors
        .iter()
        .filter(|row| row.valid_trial_count < 5)
        .map(|row| row.direction)
        .collect();
    Some((
        Fit {
            normalization: "mean_preserving",
            smoothed_gains_ccw_before_normalization: smoothed,
            replay_window_counts: window,
            sectors_below_five_samples: sparse_directions,
        },
        profile,
    ))
}

fn replay_primary(trial: &Trial, end: usize, profile: &Profile) -> Option<f64> {
    let raw_count = |value: f64| {
        (value.fract() == 0.0 && (-32768.0..=32767.0).contains(&value)).then_some(value as i16)
    };
    let mut engine = Engine::new(profile.base_dpi);
    engine.set_profile(profile);
    let start_ms = trial.samples[0].t_ms;
    let mut output = [0.0, 0.0];
    for pair in trial.samples[..=end].windows(2) {
        let dx = raw_count(pair[1].x - pair[0].x)?;
        let dy = raw_count(pair[1].y - pair[0].y)?;
        let time_ms = pair[1].t_ms - start_ms;
        if time_ms >= f64::from(u32::MAX) + 1.0 {
            return None;
        }
        let (ox, oy) = engine.process_motion(dx, dy, time_ms as u32);
        output[0] += f64::from(ox);
        output[1] += f64::from(oy);
    }
    let distance = libm::hypot(trial.target_x, trial.target_y);
    Some(
        (output[0] * (trial.target_x / distance) + output[1] * (trial.target_y / distance))
            .max(0.0)
            / distance,
    )
}

fn error_summary(values: impl Iterator<Item = (f64, f64)>) -> HoldoutError {
    let (mut n, mut before, mut after, mut before_ss, mut after_ss) = (0, 0.0, 0.0, 0.0, 0.0);
    for (raw, replayed) in values {
        let (a, b) = (raw - 1.0, replayed - 1.0);
        n += 1;
        before += a;
        after += b;
        before_ss += a * a;
        after_ss += b * b;
    }
    if n == 0 {
        return HoldoutError::default();
    }
    let divisor = n as f64;
    HoldoutError {
        samples: n,
        mean_signed_before: Some(before / divisor),
        mean_signed_after: Some(after / divisor),
        rms_before: Some(libm::sqrt(before_ss / divisor)),
        rms_after: Some(libm::sqrt(after_ss / divisor)),
    }
}

fn evaluate(
    trials: &[Trial],
    held_out: &[Vec<(usize, Analysis)>; 8],
    profile: &Profile,
) -> Holdout {
    let observations: [Vec<(f64, f64)>; 8] = std::array::from_fn(|sector| {
        held_out[sector]
            .iter()
            .filter_map(|(index, row)| {
                Some((
                    row.radial_ratio,
                    replay_primary(&trials[*index], row.primary_index, profile)?,
                ))
            })
            .collect()
    });
    Holdout {
        method: "inferred_open_loop_odd_on_original_primary_count_prefix",
        trials_with_count_replay: observations.iter().map(Vec::len).sum(),
        aggregate: error_summary(observations.iter().flatten().copied()),
        by_sector_ccw: std::array::from_fn(|i| error_summary(observations[i].iter().copied())),
    }
}

fn analyze(dataset: &Dataset, seed: u64, input_sha256: String) -> Report {
    let mut groups: [Vec<(usize, Analysis)>; 8] = std::array::from_fn(|_| Vec::new());
    let (mut count, mut length, mut submoves) = (0, 0.0, 0.0);
    for (i, trial) in dataset.trials.iter().enumerate() {
        if let Some(row) = analyze_trial(trial) {
            count += 1;
            length += (row.path_length_ratio - length) / count as f64;
            submoves += (f64::from(row.submovement_count) - submoves) / count as f64;
            groups[row.sector].push((i, row));
        }
    }
    let fit_allowed = dataset.source.estimator_allowed();
    let mut rng = Xoshiro256pp::from_seed(seed);
    let held_out: [Vec<_>; 8] = std::array::from_fn(|i| {
        let group = &mut groups[i];
        if fit_allowed && group.len() >= 2 {
            // Within each populated direction, round 30% to a whole trial
            // and keep at least one observation in both partitions.
            rng.shuffle(group);
            let n = ((group.len() * 3 + 5) / 10).clamp(1, group.len() - 1);
            group.split_off(group.len() - n)
        } else {
            Vec::new()
        }
    });
    let sectors = std::array::from_fn(|i| sector_statistics(i, &groups[i]));
    let (fit, holdout) = if let Some((fit, profile)) = fit_allowed
        .then(|| make_fit(&sectors, dataset.base_cpi))
        .flatten()
    {
        let holdout = (dataset.source.units == Units::Counts)
            .then(|| evaluate(&dataset.trials, &held_out, &profile));
        (Some(fit), holdout)
    } else {
        (None, None)
    };
    Report {
        schema: "kineforge-calibration-report-v1",
        algorithm: "odd_directional_error_mean_preserving_3ea27cf",
        evidence_class: EvidenceClass::Derived,
        input_sha256,
        source: dataset.source,
        data_scope: if dataset.source.synthetic() {
            "synthetic"
        } else {
            "unverified_import"
        },
        provenance_verified: false,
        firmware_export_allowed: false,
        firmware_export_reason: "trajectory JSON carries declared provenance only",
        base_cpi: dataset.base_cpi,
        seed: format!("{seed:#018x}"),
        input_trials: dataset.trials.len(),
        analyzed_trials: count,
        mean_path_length_ratio: (count != 0).then_some(length),
        mean_submovement_count: (count != 0).then_some(submoves),
        training_trials: if fit_allowed {
            groups.iter().map(Vec::len).sum()
        } else {
            0
        },
        held_out_trials: held_out.iter().map(Vec::len).sum(),
        sector_statistics_scope: if fit_allowed {
            "training"
        } else {
            "diagnostic_only"
        },
        sectors_ccw: sectors,
        fit,
        holdout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGETS: [[f64; 2]; 8] = [
        [100.0, 0.0],
        [100.0, -100.0],
        [0.0, -100.0],
        [-100.0, -100.0],
        [-100.0, 0.0],
        [-100.0, 100.0],
        [0.0, 100.0],
        [100.0, 100.0],
    ];
    const RATIOS: [f64; 8] = [0.90, 1.05, 0.80, 1.12, 1.00, 1.08, 0.94, 1.13];

    fn trial([target_x, target_y]: [f64; 2], ratio: f64, integer_counts: bool) -> Trial {
        let times = [0.0, 1.0, 2.0, 3.0, 8.0, 9.0, 13.0];
        let positions = [
            0.0,
            0.16 * ratio / 0.9,
            0.55 * ratio / 0.9,
            0.88 * ratio / 0.9,
            ratio,
            ratio + 0.15,
            ratio + 0.15,
        ];
        let scale = |val: f64| if integer_counts { val.round() } else { val };
        let samples = times
            .into_iter()
            .zip(positions)
            .map(|(t_ms, at)| Sample {
                t_ms,
                x: scale(target_x * at),
                y: scale(target_y * at),
            })
            .collect();
        Trial {
            target_x,
            target_y,
            samples,
        }
    }

    #[test]
    fn synthetic_port_matches_upstream_typescript() {
        // Computed with Node 24 running the original ODD TypeScript modules at
        // 3ea27cf over these generated samples, with mean-preserving normalization.
        let analysis = std::array::from_fn::<_, 8, _>(|i| {
            analyze_trial(&trial(TARGETS[i], RATIOS[i], false)).unwrap()
        });
        assert_eq!(analysis[0].primary_index, 4);
        assert_eq!(analysis[0].submovement_count, 2);
        assert!((analysis[0].path_length_ratio - 1.05).abs() < 1e-12);
        let sectors = std::array::from_fn(|i| sector_statistics(i, &[(i, analysis[i])]));
        for (i, stats) in sectors.iter().enumerate() {
            assert_eq!(analysis[i].sector, i);
            assert_eq!(stats.valid_trial_count, 1);
            assert!((stats.median_radial_ratio.unwrap() - RATIOS[i]).abs() < 1e-12);
            assert!(stats.median_heading_error_deg.unwrap().abs() < 1e-12);
        }
        let (fit, profile) = make_fit(&sectors, 800).unwrap();
        assert_eq!(
            fit.smoothed_gains_ccw_before_normalization,
            [
                1.0534, 1.0208, 1.1518, 0.9625, 0.9728, 0.9577, 1.0163, 0.9457
            ]
        );
        assert_eq!(
            profile.multipliers_q8_8,
            [267, 259, 292, 244, 247, 243, 258, 240]
        );
        assert_eq!(profile.window_counts(), 16);
    }

    #[test]
    fn synthetic_counts_replay_a_stable_disjoint_holdout_without_export() {
        let mut dataset = Dataset {
            schema: SCHEMA.into(),
            source: Source {
                input_level: InputLevel::Synthetic,
                evidence_class: EvidenceClass::SimulatedTruth,
                units: Units::Counts,
                acceleration_off: false,
            },
            base_cpi: 800,
            trials: TARGETS
                .into_iter()
                .zip(RATIOS)
                .flat_map(|(target, ratio)| {
                    (0..10).map(move |k| trial(target, ratio + f64::from(k) * 0.001, true))
                })
                .collect(),
        };
        let report = analyze(&dataset, 42, String::new());
        assert_eq!(report.training_trials, 56);
        assert_eq!(report.held_out_trials, 24);
        assert_eq!(report.analyzed_trials, 80);
        assert_eq!(report.data_scope, "synthetic");
        assert!(!report.firmware_export_allowed);
        let holdout = report.holdout.as_ref().unwrap();
        assert_eq!(holdout.trials_with_count_replay, 24);
        assert!(
            holdout
                .by_sector_ccw
                .iter()
                .all(|sector| sector.samples == 3)
        );
        assert!(holdout.aggregate.rms_after.unwrap() < holdout.aggregate.rms_before.unwrap());
        let first = serde_json::to_value(report).unwrap();
        let again = serde_json::to_value(analyze(&dataset, 42, String::new())).unwrap();
        assert_eq!(first, again);

        dataset.source.input_level = InputLevel::BrowserLocked;
        dataset.source.evidence_class = EvidenceClass::Observed;
        dataset.source.units = Units::CssPx;
        let report = analyze(&dataset, 42, String::new());
        assert_eq!(report.sector_statistics_scope, "diagnostic_only");
        assert_eq!(report.training_trials, 0);
        assert!(report.fit.is_none() && report.holdout.is_none());
        assert!(!report.firmware_export_allowed);
    }

    #[test]
    fn directional_filter_rejects_outliers_and_malformed_motion() {
        let analyses: Vec<_> = [0.9, 0.91, 0.9, 2.0, 3.0]
            .into_iter()
            .enumerate()
            .map(|(i, ratio)| {
                (
                    i,
                    Analysis {
                        sector: 0,
                        primary_index: 0,
                        radial_ratio: ratio,
                        heading_error_deg: 0.0,
                        path_length_ratio: 1.0,
                        submovement_count: 1,
                    },
                )
            })
            .collect();
        let stats = sector_statistics(0, &analyses);
        assert_eq!(stats.valid_trial_count, 3);
        assert_eq!(stats.median_radial_ratio, Some(0.9));
        let mut invalid_trial = trial(TARGETS[0], RATIOS[0], false);
        invalid_trial.samples[5].t_ms = 1.0;
        assert!(analyze_trial(&invalid_trial).is_none());
    }
}
