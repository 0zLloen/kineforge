use crate::{AnalysisError, static_flick::HashRead};
use kf_core::records::frame_flags;
use kf_core::{EvidenceClass, GapReason};
use kf_sim::{Attempt, TraceEvent, geom, geom::V3, replay::Replay};
use kf_telemetry::json::{
    SCHEMA_PREFIX, SessionEnd, SessionHeader, SourceDeclaration, from_value, is_uuid,
};
use kf_telemetry::replay::{replay_items, scenario_from_metadata, sim_config};
use kf_telemetry::{Chunk, GroupReader, Kind, Record, recover::hex};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, io::Read};

const MAX_LAG_NS: u64 = 500_000_000;
const MIN_LAG_PAIRS: u64 = 50;

#[derive(Debug, PartialEq, Serialize)]
pub struct TrackingReport {
    pub algorithm: &'static str,
    pub algorithm_version: u32,
    pub evidence_class: EvidenceClass,
    pub session_id: String,
    pub session_identity_sha256: String,
    pub sim_hz: u32,
    pub completed: bool,
    pub end_reason: String,
    pub summary: TrackingSummary,
    pub attempts: Vec<Attempt>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct TrackingSummary {
    pub samples: u64,
    pub on_target_samples: u64,
    pub rms_error_rad: Option<f64>,
    pub time_on_target: Option<f64>,
    /// Positive lag means the aim follows the target. Times use the simulation clock.
    pub lag_ns: Option<i64>,
    pub lag_correlation: Option<f64>,
    pub lag_sample_interval_ns: u64,
}

/// Derives pursuit performance from verified replay. The lag search considers
/// only pairs of samples in the same uninterrupted target path.
pub fn analyze_tracking(log: impl Read) -> Result<TrackingReport, AnalysisError> {
    let mut groups = GroupReader::new(HashRead {
        log,
        hash: Sha256::new(),
    })
    .map_err(AnalysisError::Read)?;
    let mut header: Option<SessionHeader> = None;
    let mut state = None;
    for group in groups.by_ref() {
        for chunk in &group.chunks {
            match chunk {
                Chunk::Undecodable { .. } => {
                    return Err(AnalysisError::Invalid("undecodable committed chunk"));
                }
                Chunk::Skipped { header, .. }
                    if matches!(
                        Kind::from_u8(header.kind),
                        Some(
                            Kind::SessionHeader
                                | Kind::SourceDeclare
                                | Kind::InputMotion
                                | Kind::InputButton
                                | Kind::InputWheel
                                | Kind::Frame
                                | Kind::Drain
                                | Kind::SimCamera
                                | Kind::SimControl
                                | Kind::SimTarget
                                | Kind::SimShot
                                | Kind::Annotation
                        )
                    ) =>
                {
                    return Err(AnalysisError::Invalid(
                        "unsupported tracking chunk version or flags",
                    ));
                }
                _ => {}
            }
        }
        for record in group.records() {
            match record {
                Record::Json {
                    kind: Kind::SessionHeader,
                    value,
                } if header.is_none() => {
                    let parsed: SessionHeader =
                        from_value(value).map_err(|_| AnalysisError::Invalid("session header"))?;
                    if !parsed.schema.starts_with(SCHEMA_PREFIX) || !is_uuid(&parsed.session_id) {
                        return Err(AnalysisError::Invalid("session schema or ID"));
                    }
                    if !parsed
                        .rest
                        .get("scenario")
                        .and_then(|v| scenario_from_metadata(v).ok())
                        .is_some_and(|s| s.tracks())
                    {
                        return Err(AnalysisError::UnsupportedScenario);
                    }
                    header = Some(parsed);
                }
                Record::Json {
                    kind: Kind::SessionHeader,
                    ..
                } => {
                    return Err(AnalysisError::Invalid("duplicate session header"));
                }
                Record::Json {
                    kind: Kind::SourceDeclare,
                    value,
                } => {
                    let source: SourceDeclaration = from_value(value)
                        .map_err(|_| AnalysisError::Invalid("source declaration"))?;
                    if let Some(header) = &header
                        && header
                            .simulation
                            .as_ref()
                            .is_some_and(|s| s.input_source == source.id)
                    {
                        if state.is_some() {
                            return Err(AnalysisError::Invalid("duplicate initial source"));
                        }
                        let config = sim_config(header, &source)
                            .map_err(|_| AnalysisError::Invalid("tracking configuration"))?;
                        let hz = config.sim_hz;
                        let replay = Replay::new(config)
                            .map_err(|_| AnalysisError::Invalid("tracking simulation"))?;
                        state = Some((replay, PursuitStats::new(hz)));
                    }
                }
                Record::Annotation(a) if a.code == GapReason::RecordQueueOverflow.code() => {
                    return Err(AnalysisError::Invalid("the recorder lost frame messages"));
                }
                _ => {}
            }
        }
        if let Some((replay, stats)) = &mut state {
            for record in replay_items(&group) {
                replay.push(record);
            }
            replay.end_group_traced(|event| stats.observe(event));
        } else if replay_items(&group).next().is_some() {
            return Err(AnalysisError::Invalid(
                "simulation records precede initial source",
            ));
        }
    }
    let (ending, log) = groups.ending();
    if let Some(error) = ending.error {
        return Err(AnalysisError::Read(error));
    }
    if !ending.after_end.is_empty() || !ending.uncommitted.is_empty() {
        return Err(AnalysisError::Invalid(
            "records outside the finalized session",
        ));
    }
    let end: SessionEnd = from_value(&ending.session_end.ok_or(AnalysisError::Incomplete)?)
        .map_err(|_| AnalysisError::Invalid("session end"))?;
    let header = header.ok_or(AnalysisError::Invalid("missing session header"))?;
    let sim = header
        .simulation
        .ok_or(AnalysisError::Invalid("missing simulation header"))?;
    let (replay, stats) = state.ok_or(AnalysisError::Invalid("missing initial source"))?;
    let mut report = replay.finish();
    if !report.identical() {
        return Err(AnalysisError::Invalid(
            "tracking requires identical simulation replay",
        ));
    }
    // Recovery can finalize the log without a simulated trial-end control.
    // Keep that attempt's coverage with its outcome and score still unset.
    report.attempts.extend(report.current);
    Ok(TrackingReport {
        algorithm: "kf.tracking.pursuit",
        algorithm_version: 1,
        evidence_class: EvidenceClass::Derived,
        session_id: header.session_id,
        session_identity_sha256: hex(&log.hash.finalize()),
        sim_hz: sim.sim_hz,
        completed: end.completed,
        end_reason: end.end_reason,
        summary: stats.finish(),
        attempts: report.attempts,
    })
}

struct PursuitStats {
    samples: u64,
    on_target: u64,
    sum_squared_error: f64,
    frame_clean: bool,
    lag_stride: u64,
    lag_interval_ns: u64,
    lag_radius: usize,
    lags: Vec<Correlation>,
    path_lags: Vec<Correlation>,
    previous: VecDeque<(V3, V3)>,
    last_sample: Option<(u32, u64)>,
}

impl PursuitStats {
    fn new(sim_hz: u32) -> Self {
        let lag_stride = u64::from(sim_hz.div_ceil(100));
        let lag_interval_ns = u64::from(1_000_000_000 / sim_hz) * lag_stride;
        let lag_radius = (MAX_LAG_NS / lag_interval_ns) as usize;
        Self {
            samples: 0,
            on_target: 0,
            sum_squared_error: 0.0,
            frame_clean: false,
            lag_stride,
            lag_interval_ns,
            lag_radius,
            lags: vec![Correlation::default(); 2 * lag_radius + 1],
            path_lags: vec![Correlation::default(); 2 * lag_radius + 1],
            previous: VecDeque::with_capacity(lag_radius),
            last_sample: None,
        }
    }

    fn break_path(&mut self) {
        if self.last_sample.is_some() {
            for (lag, path) in self.lags.iter_mut().zip(&mut self.path_lags) {
                lag.add_centered(std::mem::take(path));
            }
        }
        self.previous.clear();
        self.last_sample = None;
    }

    fn observe(&mut self, event: TraceEvent) {
        match event {
            TraceEvent::FrameStart { flags, input_gap } => {
                self.frame_clean = !input_gap && flags & frame_flags::CATCH_UP_CAPPED == 0;
                if !self.frame_clean {
                    self.break_path();
                }
            }
            TraceEvent::Boundary(_) => self.break_path(),
            TraceEvent::TrackingSample {
                tick,
                target,
                aim,
                center_m,
                on_target,
            } if self.frame_clean => {
                let angle = geom::angle_between(aim, center_m);
                self.sum_squared_error += angle * angle;
                self.samples += 1;
                self.on_target += u64::from(on_target);
                if tick.is_multiple_of(self.lag_stride) {
                    self.push_lag(
                        tick,
                        target,
                        aim,
                        geom::scale(center_m, 1.0 / geom::norm(center_m)),
                    );
                }
            }
            _ => {}
        }
    }

    fn push_lag(&mut self, tick: u64, target: u32, aim: V3, center: V3) {
        if self.last_sample
            != tick
                .checked_sub(self.lag_stride)
                .map(|previous| (target, previous))
        {
            self.break_path();
        }
        self.path_lags[self.lag_radius].push(center, aim);
        for (i, &(prior_aim, prior_center)) in self.previous.iter().rev().enumerate() {
            let offset = i + 1;
            self.path_lags[self.lag_radius + offset].push(prior_center, aim);
            self.path_lags[self.lag_radius - offset].push(center, prior_aim);
        }
        if self.lag_radius > 0 {
            if self.previous.len() == self.lag_radius {
                self.previous.pop_front();
            }
            self.previous.push_back((aim, center));
        }
        self.last_sample = Some((target, tick));
    }

    fn finish(mut self) -> TrackingSummary {
        self.break_path();
        let mut best: Option<(i64, f64)> = None;
        if self.lag_radius > 0 {
            for (i, lag) in self.lags.iter().enumerate() {
                let Some(correlation) = lag.coefficient() else {
                    continue;
                };
                let offset = i as i64 - self.lag_radius as i64;
                if best.is_none_or(|(old_offset, old)| {
                    correlation > old + 1e-12
                        || ((correlation - old).abs() <= 1e-12 && offset.abs() < old_offset.abs())
                }) {
                    best = Some((offset, correlation));
                }
            }
        }
        TrackingSummary {
            samples: self.samples,
            on_target_samples: self.on_target,
            rms_error_rad: (self.samples > 0)
                .then(|| (self.sum_squared_error / self.samples as f64).sqrt()),
            time_on_target: (self.samples > 0).then(|| self.on_target as f64 / self.samples as f64),
            lag_ns: best.map(|(offset, _)| offset * self.lag_interval_ns as i64),
            lag_correlation: best.map(|(_, correlation)| correlation),
            lag_sample_interval_ns: self.lag_interval_ns,
        }
    }
}

/// Normalized vector cross-correlation with running mean subtraction.
#[derive(Clone, Copy, Default)]
struct Correlation {
    count: u64,
    target_mean: V3,
    aim_mean: V3,
    target_variation: f64,
    aim_variation: f64,
    covariance: f64,
}

impl Correlation {
    // Merge only variation within paths. Different segment offsets cannot
    // make a stationary aim look correlated with a moving target.
    fn add_centered(&mut self, segment: Self) {
        self.count += segment.count;
        self.target_variation += segment.target_variation;
        self.aim_variation += segment.aim_variation;
        self.covariance += segment.covariance;
    }

    fn push(&mut self, target: V3, aim: V3) {
        self.count += 1;
        let scale = 1.0 / self.count as f64;
        let target_delta = geom::sub(target, self.target_mean);
        let aim_delta = geom::sub(aim, self.aim_mean);
        self.target_mean = geom::add(self.target_mean, geom::scale(target_delta, scale));
        self.aim_mean = geom::add(self.aim_mean, geom::scale(aim_delta, scale));
        let target_residual = geom::sub(target, self.target_mean);
        let aim_residual = geom::sub(aim, self.aim_mean);
        self.target_variation += geom::dot(target_delta, target_residual);
        self.aim_variation += geom::dot(aim_delta, aim_residual);
        self.covariance += geom::dot(target_delta, aim_residual);
    }

    fn coefficient(&self) -> Option<f64> {
        if self.count < MIN_LAG_PAIRS
            || self.target_variation <= 1e-14
            || self.aim_variation <= 1e-14
        {
            return None;
        }
        Some(
            (self.covariance / (self.target_variation * self.aim_variation).sqrt())
                .clamp(-1.0, 1.0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_and_time_on_target_exclude_a_dropped_frame() {
        let mut stats = PursuitStats::new(1_000);
        let center_m = geom::forward(0.0, 0.0);
        stats.observe(TraceEvent::FrameStart {
            flags: 0,
            input_gap: false,
        });
        for (tick, yaw, on_target) in [(0, 0.0, true), (1, 0.04, false)] {
            stats.observe(TraceEvent::TrackingSample {
                tick,
                target: 3,
                aim: geom::forward(yaw, 0.0),
                center_m,
                on_target,
            });
        }
        stats.observe(TraceEvent::FrameStart {
            flags: 0,
            input_gap: true,
        });
        stats.observe(TraceEvent::TrackingSample {
            tick: 2,
            target: 3,
            aim: geom::forward(0.9, 0.0),
            center_m,
            on_target: false,
        });
        let report = stats.finish();
        assert_eq!(report.samples, 2);
        assert_eq!(report.time_on_target, Some(0.5));
        assert!((report.rms_error_rad.unwrap() - 0.04 / 2.0_f64.sqrt()).abs() < 1e-13);
        assert_eq!(report.lag_ns, None);
    }

    #[test]
    fn known_lag_and_lead_keep_their_signs_across_two_paths() {
        let wave = |tick: i32| {
            let t = f64::from(tick);
            geom::forward(
                0.1 * libm::sin(t / 11.0) + 0.04 * libm::sin(t / 73.0),
                0.08 * libm::sin(t / 22.0),
            )
        };
        for offset in [-9, 7] {
            let mut stats = PursuitStats::new(100);
            for tick in 0..400 {
                stats.push_lag(
                    tick,
                    u32::from(tick >= 200),
                    wave(tick as i32 - offset),
                    wave(tick as i32),
                );
            }
            let report = stats.finish();
            assert_eq!(report.lag_ns, Some(i64::from(offset) * 10_000_000));
            assert!((report.lag_correlation.unwrap() - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn changes_in_offset_between_paths_do_not_create_lag() {
        let mut stats = PursuitStats::new(100);
        for tick in 0..400 {
            let second = tick >= 200;
            let offset = if second { 0.4 } else { -0.4 };
            let aim = geom::forward(offset, 0.0);
            let target = geom::forward(offset + 0.03 * libm::sin(tick as f64 / 10.0), 0.0);
            stats.push_lag(tick, u32::from(second), aim, target);
        }
        let report = stats.finish();
        assert_eq!(report.lag_ns, None);
        assert_eq!(report.lag_correlation, None);
    }
}
