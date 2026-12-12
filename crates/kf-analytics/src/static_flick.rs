use crate::directional_bias::{DIRECTIONS, DirectionalBias, DirectionalBiasAccumulator};
use crate::fitts::{FittsAccumulator, FittsThroughput};
use crate::trajectory::TrajectoryMetrics;
use crate::trajectory_report::TargetTrajectories;
use kf_core::records::{target_event, target_shape};
use kf_core::{
    EvidenceClass, GapReason, InputLevel, SimCamera, SimShot, SimTarget, SourceId, Units,
};
use kf_sim::flick::{SCENARIO_ID, SCENARIO_VERSION};
use kf_sim::replay::Replay;
use kf_sim::{Attempt, MAX_SIM_HZ, TraceEvent, geom};
use kf_telemetry::json::{
    SCHEMA_PREFIX, SessionEnd, SessionHeader, SourceDeclaration, from_value, is_uuid,
};
use kf_telemetry::replay::{replay_items, sim_config};
use kf_telemetry::{Chunk, Group, GroupReader, Kind, ReadError, Record, recover::hex};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    f64::consts::{FRAC_PI_4, PI},
    fmt,
    io::Read,
};

// A projection axis at coincident or antipodal directions is undefined.
const TANGENT_EPSILON: f64 = 1e-12;

#[derive(Debug)]
pub enum AnalysisError {
    Read(ReadError),
    Incomplete,
    UnsupportedScenario,
    Invalid(&'static str),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "could not read KFLOG: {error}"),
            Self::Incomplete => f.write_str("analysis needs a finalized KFLOG session"),
            Self::UnsupportedScenario => {
                f.write_str("the recorded scenario is unsupported by this analysis")
            }
            Self::Invalid(reason) => write!(f, "invalid analysis records: {reason}"),
        }
    }
}

impl std::error::Error for AnalysisError {}

#[derive(Debug, PartialEq, Serialize)]
pub struct InputProvenance {
    pub id: SourceId,
    pub input_level: InputLevel,
    pub units: Units,
    pub value_scale: u16,
    pub evidence_class: EvidenceClass,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct StaticFlickReport {
    pub algorithm: &'static str,
    pub algorithm_version: u32,
    pub evidence_class: EvidenceClass,
    pub session_id: String,
    pub session_identity_sha256: String,
    pub initial_input_source: InputProvenance,
    pub sim_hz: u32,
    /// A recovered or stopped session can have useful, partial results.
    pub completed: bool,
    pub end_reason: String,
    pub dropped_chunks: u64,
    pub trajectory_status: TrajectoryStatus,
    /// Attempt statistics from a verified replay, including the final
    /// interrupted attempt if the recording ends without a trial end.
    pub attempts: Option<Vec<Attempt>>,
    pub summary: StaticFlickSummary,
    pub shots: Vec<StaticFlickShot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrajectoryStatus {
    VerifiedReplay,
    ReplayUnavailable,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct StaticFlickSummary {
    pub shots: u64,
    pub hits: u64,
    pub shots_without_target: u64,
    pub targets_spawned: u64,
    /// Hits divided by all shots, including shots without a target.
    pub accuracy: Option<f64>,
    pub mean_angular_error_rad: Option<f64>,
    pub mean_endpoint_along_rad: Option<f64>,
    pub mean_endpoint_across_rad: Option<f64>,
    pub shots_with_trajectory: u64,
    pub mean_spawn_to_onset_ns: Option<f64>,
    pub mean_movement_time_ns: Option<f64>,
    pub mean_peak_overshoot_rad: Option<f64>,
    pub mean_corrective_bursts: Option<f64>,
    pub fitts_throughput: FittsThroughput,
    pub directional_bias: [DirectionalBias; DIRECTIONS.len()],
}

#[derive(Debug, PartialEq, Serialize)]
pub struct StaticFlickShot {
    pub tick: u64,
    /// Button receipt timestamp on the session timeline, in nanoseconds.
    pub t_ns: i64,
    pub seq: u32,
    pub target: Option<u32>,
    pub hit: bool,
    pub angular_error_rad: Option<f64>,
    /// Aim minus target azimuth, positive to the right.
    pub yaw_error_rad: Option<f64>,
    /// Aim minus target elevation, positive up.
    pub pitch_error_rad: Option<f64>,
    /// Geodesic endpoint error projected along the great circle from the aim
    /// at target spawn to its centre. Positive is beyond the centre.
    pub endpoint_along_rad: Option<f64>,
    /// The perpendicular component, positive counterclockwise from the along axis.
    pub endpoint_across_rad: Option<f64>,
    /// Angular diameter of the reference target as seen from the camera origin.
    pub target_width_rad: Option<f64>,
    /// Angular distance from the spawn aim to the target centre.
    pub target_amplitude_rad: Option<f64>,
    /// Sector of the target relative to the camera at spawn.
    pub target_direction: Option<&'static str>,
    /// Whether this was the first shot associated with the reference target.
    pub first_shot_at_target: bool,
    /// Whole simulation ticks from the spawn instant to the start of the shot's tick.
    /// Multiply by `1e9 / sim_hz` for the lower bound in nanoseconds.
    pub target_age_ticks: Option<u64>,
    /// Valid movement from the appearance of a sole target to its first shot.
    /// Times are on the replayed simulation clock.
    pub trajectory: Option<TrajectoryMetrics>,
}

/// Measures static-flick shot endpoints from the committed records and uses
/// verified, drain-faithful replay for trajectory metrics. Missing or
/// interrupted trajectories produce null metrics.
pub fn analyze_static_flick<R: Read>(log: R) -> Result<StaticFlickReport, AnalysisError> {
    let mut groups = GroupReader::new(HashRead {
        log,
        hash: Sha256::new(),
    })
    .map_err(AnalysisError::Read)?;
    let mut state = State::default();
    let mut session: Option<SessionHeader> = None;
    let mut input = None;
    let mut replay = None;
    let mut trace_supported = true;
    let mut trajectories = TargetTrajectories::default();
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
                                | Kind::SimCamera
                                | Kind::SimTarget
                                | Kind::SimShot
                        )
                    ) =>
                {
                    return Err(AnalysisError::Invalid("unsupported chunk version or flags"));
                }
                Chunk::Skipped { header, .. }
                    if matches!(
                        Kind::from_u8(header.kind),
                        Some(
                            Kind::InputMotion
                                | Kind::InputButton
                                | Kind::InputWheel
                                | Kind::Frame
                                | Kind::Drain
                                | Kind::SimControl
                                | Kind::Annotation
                        )
                    ) =>
                {
                    trace_supported = false;
                    replay = None;
                }
                _ => {}
            }
        }
        for record in group.records() {
            match record {
                Record::Json {
                    kind: Kind::SessionHeader,
                    value,
                } => {
                    if session.is_some() {
                        return Err(AnalysisError::Invalid("duplicate session header"));
                    }
                    let header: SessionHeader =
                        from_value(value).map_err(|_| AnalysisError::Invalid("session header"))?;
                    if !header.schema.starts_with(SCHEMA_PREFIX) || !is_uuid(&header.session_id) {
                        return Err(AnalysisError::Invalid("session schema or ID"));
                    }
                    if header.rest.get("scenario").and_then(|v| v["id"].as_str())
                        != Some(SCENARIO_ID)
                        || header
                            .rest
                            .get("scenario")
                            .and_then(|v| v["version"].as_u64())
                            != Some(u64::from(SCENARIO_VERSION))
                    {
                        return Err(AnalysisError::UnsupportedScenario);
                    }
                    let sim = header
                        .simulation
                        .as_ref()
                        .ok_or(AnalysisError::UnsupportedScenario)?;
                    if sim.sim_hz == 0 || sim.sim_hz > MAX_SIM_HZ || 1_000_000_000 % sim.sim_hz != 0
                    {
                        return Err(AnalysisError::Invalid("simulation tick rate"));
                    }
                    session = Some(header);
                }
                Record::Json {
                    kind: Kind::SourceDeclare,
                    value,
                } => {
                    let source: SourceDeclaration = from_value(value)
                        .map_err(|_| AnalysisError::Invalid("source declaration"))?;
                    if let Some(header) = &session
                        && header
                            .simulation
                            .as_ref()
                            .is_some_and(|sim| source.id == sim.input_source)
                    {
                        if input.is_some() || source.scale().is_none() {
                            return Err(AnalysisError::Invalid("initial input source"));
                        }
                        input = Some(InputProvenance {
                            id: source.id,
                            input_level: source.input_level,
                            units: source.units,
                            value_scale: source.value_scale,
                            evidence_class: source.evidence_class,
                        });
                        if trace_supported {
                            replay = sim_config(header, &source)
                                .ok()
                                .and_then(|config| Replay::new(config).ok());
                        }
                    }
                }
                Record::Annotation(annotation)
                    if annotation.code == GapReason::RecordQueueOverflow.code() =>
                {
                    return Err(AnalysisError::Invalid("the recorder lost frame messages"));
                }
                Record::SimCamera(_) | Record::SimTarget(_) | Record::SimShot(_)
                    if input.is_none() =>
                {
                    return Err(AnalysisError::Invalid(
                        "simulation records precede the initial input source",
                    ));
                }
                _ => {}
            }
        }
        let first_shot = state.shots.len();
        state.group(&group)?;
        if let Some(replay) = &mut replay
            && !replay.stopped()
        {
            for item in replay_items(&group) {
                replay.push(item);
            }
            let mut rows = state.shots[first_shot..].iter_mut();
            replay.end_group_traced(|event| {
                let shot = matches!(&event, TraceEvent::Shot { .. });
                let result = trajectories.observe(event);
                if shot && let Some(row) = rows.next() {
                    row.trajectory = result;
                }
            });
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
    let value = ending.session_end.ok_or(AnalysisError::Incomplete)?;
    let end: SessionEnd = from_value(&value).map_err(|_| AnalysisError::Invalid("session end"))?;
    let header = session.ok_or(AnalysisError::Invalid("missing session header"))?;
    let sim = header
        .simulation
        .ok_or(AnalysisError::UnsupportedScenario)?;
    let initial_input_source =
        input.ok_or(AnalysisError::Invalid("missing initial input source"))?;
    if end.counts.get(Kind::SimShot.name()).copied().unwrap_or(0) != state.shots.len() as u64 {
        return Err(AnalysisError::Invalid(
            "session-end shot count does not match",
        ));
    }
    let replayed = replay
        .map(Replay::finish)
        .filter(|report| report.identical() && report.compared[3] == state.shots.len() as u64);
    let trajectory_status = if replayed.is_some() {
        TrajectoryStatus::VerifiedReplay
    } else {
        for row in &mut state.shots {
            row.trajectory = None;
        }
        TrajectoryStatus::ReplayUnavailable
    };
    let attempts = replayed.map(|mut report| {
        report.attempts.extend(report.current);
        report.attempts
    });
    Ok(StaticFlickReport {
        algorithm: "kf.static_flick.shots",
        algorithm_version: 3,
        evidence_class: EvidenceClass::Derived,
        session_id: header.session_id,
        session_identity_sha256: hex(&log.hash.finalize()),
        initial_input_source,
        sim_hz: sim.sim_hz,
        completed: end.completed,
        end_reason: end.end_reason,
        dropped_chunks: end.dropped_chunks,
        trajectory_status,
        attempts,
        summary: summarize(&state.shots, state.targets_spawned, state.bias.finish()),
        shots: state.shots,
    })
}

pub(crate) struct HashRead<R> {
    pub(crate) log: R,
    pub(crate) hash: Sha256,
}

impl<R: Read> Read for HashRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.log.read(buf)?;
        self.hash.update(&buf[..len]);
        Ok(len)
    }
}

#[derive(Default)]
struct State {
    alive: BTreeMap<u32, Target>,
    camera: [f64; 2],
    last_camera_tick: Option<u64>,
    last_target_event_tick: u64,
    last_spawn_id: Option<u32>,
    targets_spawned: u64,
    shots: Vec<StaticFlickShot>,
    bias: DirectionalBiasAccumulator,
}

impl State {
    fn group(&mut self, group: &Group) -> Result<(), AnalysisError> {
        // KFLOG stores target, camera and shot records in separate chunks.
        // Align camera to spawn tick, then process shots before retiring targets.
        let mut cameras = group
            .records()
            .filter_map(|record| match record {
                Record::SimCamera(camera) => Some(camera),
                _ => None,
            })
            .peekable();
        for record in group.records() {
            if let Record::SimTarget(event) = record {
                while let Some(camera) = cameras.next_if(|camera| camera.tick <= event.tick) {
                    self.camera(camera)?;
                }
                self.target(event)?;
            }
        }
        for camera in cameras {
            self.camera(camera)?;
        }
        for record in group.records() {
            if let Record::SimShot(shot) = record {
                if self
                    .shots
                    .last()
                    .is_some_and(|previous| shot.tick < previous.tick)
                {
                    return Err(AnalysisError::Invalid("non-monotonic shot ticks"));
                }
                self.shots
                    .push(measure(shot, &mut self.alive, &mut self.bias)?);
            }
        }
        if self.alive.values().any(|target| {
            target
                .end
                .is_some_and(|end| end.event == target_event::KILL && !target.hit)
        }) {
            return Err(AnalysisError::Invalid(
                "target kill without a matching shot",
            ));
        }
        self.alive.retain(|_, target| target.end.is_none());
        Ok(())
    }

    fn camera(&mut self, camera: &SimCamera) -> Result<(), AnalysisError> {
        if self
            .last_camera_tick
            .is_some_and(|tick| camera.tick <= tick)
            || !camera.yaw_rad.is_finite()
            || !camera.pitch_rad.is_finite()
        {
            return Err(AnalysisError::Invalid("camera samples"));
        }
        self.camera = [camera.yaw_rad, camera.pitch_rad];
        self.last_camera_tick = Some(camera.tick);
        Ok(())
    }

    fn target(&mut self, event: &SimTarget) -> Result<(), AnalysisError> {
        if event.tick < self.last_target_event_tick
            || event.shape != target_shape::SPHERE
            || event.vel_m_s != [0.0; 3]
        {
            return Err(AnalysisError::Invalid(
                "unordered or non-static target records",
            ));
        }
        self.last_target_event_tick = event.tick;
        match event.event {
            target_event::SPAWN => {
                if self.last_spawn_id.is_some_and(|id| event.target <= id)
                    || self.last_camera_tick.is_some_and(|tick| tick > event.tick)
                {
                    return Err(AnalysisError::Invalid("target ID or spawn order"));
                }
                self.alive
                    .insert(event.target, Target::from_spawn(event, self.camera)?);
                self.last_spawn_id = Some(event.target);
                self.targets_spawned += 1;
            }
            target_event::KILL | target_event::DESPAWN => {
                let target = self
                    .alive
                    .get_mut(&event.target)
                    .ok_or(AnalysisError::Invalid("target ended before spawn"))?;
                if target.end.is_some() {
                    return Err(AnalysisError::Invalid("target ended twice"));
                }
                target.end = Some(*event);
            }
            _ => {
                return Err(AnalysisError::Invalid(
                    "unsupported static-flick target event",
                ));
            }
        }
        Ok(())
    }
}

struct Target {
    spawn_tick: u64,
    center: geom::V3,
    angles: [f64; 2],
    axes: Option<[geom::V3; 2]>,
    width_rad: f64,
    amplitude_rad: f64,
    direction: Option<usize>,
    end: Option<SimTarget>,
    hit: bool,
    fired_at: bool,
}

impl Target {
    fn from_spawn(spawn: &SimTarget, [yaw, pitch]: [f64; 2]) -> Result<Target, AnalysisError> {
        let distance = geom::norm(spawn.pos_m);
        if !distance.is_finite() || !(0.0 < spawn.radius_m && spawn.radius_m < distance) {
            return Err(AnalysisError::Invalid("target position or radius"));
        }
        let center = geom::scale(spawn.pos_m, 1.0 / distance);
        let start = geom::forward(yaw, pitch);
        let axes = unit_tangent(geom::scale(start, -1.0), center)
            .map(|along| [along, geom::cross(along, center)]);
        let (y, p) = geom::relative_angles(spawn.pos_m, 0.0, 0.0);
        Ok(Target {
            spawn_tick: spawn.tick,
            center,
            angles: [y, p],
            axes,
            width_rad: 2.0 * libm::asin(spawn.radius_m / distance),
            amplitude_rad: geom::angle_between(start, center),
            direction: axes.map(|_| target_direction(yaw, start, center)),
            end: None,
            hit: false,
            fired_at: false,
        })
    }
}

// Angle in the spawn camera's tangent plane, with right at zero and up at
// π/2. Centre each sector on a cardinal or intercardinal direction.
fn target_direction(yaw: f64, start: geom::V3, center: geom::V3) -> usize {
    let right = [libm::cos(yaw), 0.0, libm::sin(yaw)];
    let up = geom::cross(right, start);
    let angle = libm::atan2(geom::dot(center, up), geom::dot(center, right));
    let sector = libm::floor(angle / FRAC_PI_4 + 0.5) as isize;
    sector.rem_euclid(DIRECTIONS.len() as isize) as usize
}

fn unit_tangent(ray: geom::V3, center: geom::V3) -> Option<geom::V3> {
    let tangent = geom::sub(ray, geom::scale(center, geom::dot(ray, center)));
    let length = geom::norm(tangent);
    (length > TANGENT_EPSILON).then(|| geom::scale(tangent, 1.0 / length))
}

fn measure(
    shot: &SimShot,
    alive: &mut BTreeMap<u32, Target>,
    bias: &mut DirectionalBiasAccumulator,
) -> Result<StaticFlickShot, AnalysisError> {
    let mut row = StaticFlickShot {
        tick: shot.tick,
        t_ns: shot.t_ns.0,
        seq: shot.seq,
        target: shot.target,
        hit: shot.hit,
        angular_error_rad: None,
        yaw_error_rad: None,
        pitch_error_rad: None,
        endpoint_along_rad: None,
        endpoint_across_rad: None,
        target_width_rad: None,
        target_amplitude_rad: None,
        target_direction: None,
        first_shot_at_target: false,
        target_age_ticks: None,
        trajectory: None,
    };
    let Some(id) = shot.target else {
        if shot.hit || [shot.ang_err_rad, shot.d_yaw_rad, shot.d_pitch_rad] != [0.0; 3] {
            return Err(AnalysisError::Invalid("shot without a reference target"));
        }
        return Ok(row);
    };
    let target = alive.get_mut(&id).ok_or(AnalysisError::Invalid(
        "shot references an unknown or ended target",
    ))?;
    if target.hit || target.end.is_some_and(|end| shot.tick > end.tick) {
        return Err(AnalysisError::Invalid("shot references an ended target"));
    }
    if shot.hit {
        if !target
            .end
            .is_some_and(|end| end.event == target_event::KILL && end.tick == shot.tick)
        {
            return Err(AnalysisError::Invalid("hit without matching target kill"));
        }
        target.hit = true;
    }
    let age = shot
        .tick
        .checked_sub(target.spawn_tick)
        .and_then(|diff| diff.checked_sub(1))
        .ok_or(AnalysisError::Invalid("shot precedes target spawn"))?;
    if !(0.0..=PI).contains(&shot.ang_err_rad)
        || !(-PI..=PI).contains(&shot.d_yaw_rad)
        || !(-PI..=PI).contains(&shot.d_pitch_rad)
    {
        return Err(AnalysisError::Invalid("shot angles"));
    }
    row.angular_error_rad = Some(shot.ang_err_rad);
    row.yaw_error_rad = Some(-shot.d_yaw_rad);
    row.pitch_error_rad = Some(-shot.d_pitch_rad);
    row.target_age_ticks = Some(age);
    row.target_width_rad = Some(target.width_rad);
    row.target_amplitude_rad = Some(target.amplitude_rad);
    row.target_direction = target.direction.map(|direction| DIRECTIONS[direction]);
    row.first_shot_at_target = !std::mem::replace(&mut target.fired_at, true);
    if let Some([along, across]) = target.axes {
        if shot.ang_err_rad == 0.0 {
            row.endpoint_along_rad = Some(0.0);
            row.endpoint_across_rad = Some(0.0);
        } else {
            let aim = geom::forward(
                target.angles[0] - shot.d_yaw_rad,
                target.angles[1] - shot.d_pitch_rad,
            );
            if let Some(direction) = unit_tangent(aim, target.center) {
                let error = geom::scale(direction, shot.ang_err_rad);
                row.endpoint_along_rad = Some(geom::dot(error, along));
                row.endpoint_across_rad = Some(geom::dot(error, across));
            }
        }
    }
    if row.first_shot_at_target
        && let (Some(direction), Some(along), Some(across)) = (
            target.direction,
            row.endpoint_along_rad,
            row.endpoint_across_rad,
        )
    {
        bias.push(direction, along, across);
    }
    Ok(row)
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0_u64), |(sum, count), value| (sum + value, count + 1));
    (count != 0).then(|| sum / count as f64)
}

fn summarize(
    shots: &[StaticFlickShot],
    targets_spawned: u64,
    directional_bias: [DirectionalBias; DIRECTIONS.len()],
) -> StaticFlickSummary {
    let hits = shots.iter().filter(|shot| shot.hit).count() as u64;
    let trajectories = || shots.iter().filter_map(|s| s.trajectory.as_ref());
    let mut fitts = FittsAccumulator::default();
    for shot in shots {
        if let (Some(trajectory), Some(amplitude), Some(along)) = (
            &shot.trajectory,
            shot.target_amplitude_rad,
            shot.endpoint_along_rad,
        ) {
            fitts.push(amplitude, along, trajectory.movement_time_ns);
        }
    }
    StaticFlickSummary {
        shots: shots.len() as u64,
        hits,
        shots_without_target: shots.iter().filter(|shot| shot.target.is_none()).count() as u64,
        targets_spawned,
        accuracy: (!shots.is_empty()).then(|| hits as f64 / shots.len() as f64),
        mean_angular_error_rad: mean(shots.iter().filter_map(|s| s.angular_error_rad)),
        mean_endpoint_along_rad: mean(shots.iter().filter_map(|s| s.endpoint_along_rad)),
        mean_endpoint_across_rad: mean(shots.iter().filter_map(|s| s.endpoint_across_rad)),
        shots_with_trajectory: trajectories().count() as u64,
        mean_spawn_to_onset_ns: mean(trajectories().map(|t| t.onset_after_spawn_ns as f64)),
        mean_movement_time_ns: mean(trajectories().map(|t| t.movement_time_ns as f64)),
        mean_peak_overshoot_rad: mean(trajectories().filter_map(|t| t.peak_overshoot_rad)),
        mean_corrective_bursts: mean(trajectories().map(|t| f64::from(t.corrective_bursts))),
        fitts_throughput: fitts.finish(),
        directional_bias,
    }
}
