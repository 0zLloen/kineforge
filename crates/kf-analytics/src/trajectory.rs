//! Streaming estimators for the first static-flick trajectory from target spawn
//! through the associated shot. All times are on the replay's simulation clock.
//!
//! The velocity gate uses 20°/s with each observation interval clamped to
//! 0.125–10 ms, so neither co-timed samples nor a long wait before the first
//! motion dominate the estimate. Onset also requires 0.2° of displacement
//! from the spawn aim. A corrective bout begins after 30 ms without a
//! qualifying sample or after a qualifying 0.2° reversal along the target
//! great circle within a bout. The reversal detector resets between bouts.

use kf_sim::geom::{self, V3};
use serde::Serialize;
use std::f64::consts::{PI, TAU};

const DEGREES: f64 = PI / 180.0;
const MIN_DISPLACEMENT_RAD: f64 = 0.2 * DEGREES;
const MIN_SPEED_RAD_PER_S: f64 = 20.0 * DEGREES;
const MIN_INTERVAL_NS: i128 = 125_000;
const MAX_INTERVAL_NS: i128 = 10_000_000;
const BETWEEN_BOUTS_NS: i128 = 30_000_000;
const ANGULAR_EPSILON: f64 = 1e-12;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrajectoryMetrics {
    /// Time from simulated target spawn to the first qualifying motion sample.
    pub onset_after_spawn_ns: u64,
    /// Time from that motion sample to the simulated shot.
    pub movement_time_ns: u64,
    /// Peak positive projected distance beyond the target centre after onset.
    /// Absent if the target arc or its projection is ambiguous.
    pub peak_overshoot_rad: Option<f64>,
    /// Qualifying bouts after onset, including confirmed along-axis reversals
    /// when the projection is available.
    pub corrective_bursts: u32,
}

pub(crate) struct Trajectory {
    spawn_tau_ns: i128,
    spawn_aim: V3,
    last_tau_ns: i128,
    last_aim: V3,
    projection: Option<Projection>,
    reversal: Reversal,
    peak_overshoot_rad: f64,
    onset_tau_ns: Option<i128>,
    last_qualifying_tau_ns: i128,
    corrective_bursts: u32,
    valid: bool,
}

impl Trajectory {
    pub(crate) fn new(spawn_tau_ns: i128, spawn_aim: V3, target: V3) -> Option<Self> {
        if spawn_tau_ns < 0 {
            return None;
        }
        let spawn_aim = unit(spawn_aim)?;
        let target = unit(target)?;
        Some(Self {
            spawn_tau_ns,
            spawn_aim,
            last_tau_ns: spawn_tau_ns,
            last_aim: spawn_aim,
            projection: Projection::new(spawn_aim, target),
            reversal: Reversal::new(0.0),
            peak_overshoot_rad: 0.0,
            onset_tau_ns: None,
            last_qualifying_tau_ns: spawn_tau_ns,
            corrective_bursts: 0,
            valid: true,
        })
    }

    /// Observes an actual applied motion in simulation order. Equal times
    /// preserve input ordering and use the minimum velocity interval.
    pub(crate) fn push(&mut self, tau_ns: i128, aim: V3) {
        let Some(aim) = unit(aim) else {
            self.valid = false;
            return;
        };
        if !self.valid || tau_ns < self.last_tau_ns {
            self.valid = false;
            return;
        }

        let dt_ns = (tau_ns - self.last_tau_ns).clamp(MIN_INTERVAL_NS, MAX_INTERVAL_NS);
        let distance = geom::angle_between(self.last_aim, aim);
        let qualifies = distance >= MIN_SPEED_RAD_PER_S * (dt_ns as f64 * 1e-9);
        self.last_tau_ns = tau_ns;
        self.last_aim = aim;

        let previous_progress = self.projection.as_ref().map(|arc| arc.progress);
        if let Some(arc) = &mut self.projection
            && !arc.push(aim)
        {
            self.projection = None;
        }
        if qualifies {
            self.qualifying_sample(tau_ns, aim, previous_progress);
        }
        if self.onset_tau_ns.is_some()
            && let Some(arc) = &self.projection
        {
            let overshoot = arc.progress - arc.target_rad;
            if overshoot > self.peak_overshoot_rad && overshoot > ANGULAR_EPSILON {
                self.peak_overshoot_rad = overshoot;
            }
        }
    }

    fn qualifying_sample(&mut self, tau_ns: i128, aim: V3, previous_progress: Option<f64>) {
        let reversal_baseline = if self.onset_tau_ns.is_none() {
            if geom::angle_between(self.spawn_aim, aim) < MIN_DISPLACEMENT_RAD {
                return;
            }
            self.onset_tau_ns = Some(tau_ns);
            Some(0.0)
        } else if tau_ns - self.last_qualifying_tau_ns >= BETWEEN_BOUTS_NS {
            self.corrective_bursts = self.corrective_bursts.saturating_add(1);
            previous_progress
        } else {
            None
        };
        self.last_qualifying_tau_ns = tau_ns;

        if let Some(arc) = &self.projection {
            if let Some(baseline) = reversal_baseline {
                self.reversal = Reversal::new(baseline);
            }
            if self.reversal.push(arc.progress) {
                self.corrective_bursts = self.corrective_bursts.saturating_add(1);
            }
        }
    }

    /// The caller must stream motion before the shot. A different shot aim
    /// indicates missing observations and cannot supply a motion timestamp.
    pub(crate) fn finish(self, shot_tau_ns: i128, shot_aim: V3) -> Option<TrajectoryMetrics> {
        if !self.valid || shot_tau_ns < self.last_tau_ns {
            return None;
        }
        let shot_aim = unit(shot_aim)?;
        if geom::angle_between(self.last_aim, shot_aim) > ANGULAR_EPSILON {
            return None;
        }
        let onset_tau_ns = self.onset_tau_ns?;
        Some(TrajectoryMetrics {
            onset_after_spawn_ns: u64::try_from(onset_tau_ns - self.spawn_tau_ns).ok()?,
            movement_time_ns: u64::try_from(shot_tau_ns - onset_tau_ns).ok()?,
            peak_overshoot_rad: self.projection.map(|_| self.peak_overshoot_rad),
            corrective_bursts: self.corrective_bursts,
        })
    }
}

struct Projection {
    start: V3,
    forward: V3,
    target_rad: f64,
    last_angle: f64,
    progress: f64,
}

impl Projection {
    fn new(start: V3, target: V3) -> Option<Self> {
        let tangent = geom::sub(target, geom::scale(start, geom::dot(start, target)));
        let length = geom::norm(tangent);
        if length <= ANGULAR_EPSILON {
            return None;
        }
        Some(Self {
            start,
            forward: geom::scale(tangent, 1.0 / length),
            target_rad: geom::angle_between(start, target),
            last_angle: 0.0,
            progress: 0.0,
        })
    }

    /// Projects onto the directed great-circle plane and unwraps successive
    /// angles. An aim normal to the plane or a half-turn step is ambiguous.
    fn push(&mut self, aim: V3) -> bool {
        let (x, y) = (geom::dot(self.start, aim), geom::dot(self.forward, aim));
        if x * x + y * y <= ANGULAR_EPSILON * ANGULAR_EPSILON {
            return false;
        }
        let angle = libm::atan2(y, x);
        let step = angle - self.last_angle;
        if (step.abs() - PI).abs() <= ANGULAR_EPSILON {
            return false;
        }
        self.progress += if step > PI {
            step - TAU
        } else if step < -PI {
            step + TAU
        } else {
            step
        };
        self.last_angle = angle;
        true
    }
}

struct Reversal {
    extreme: f64,
    direction: f64,
}

impl Reversal {
    fn new(progress: f64) -> Self {
        Self {
            extreme: progress,
            direction: 0.0,
        }
    }

    fn push(&mut self, progress: f64) -> bool {
        let delta = progress - self.extreme;
        if self.direction == 0.0 {
            if delta.abs() >= MIN_DISPLACEMENT_RAD {
                self.direction = delta.signum();
                self.extreme = progress;
            }
            return false;
        }
        let advance = delta * self.direction;
        if advance > 0.0 {
            self.extreme = progress;
        } else if advance <= -MIN_DISPLACEMENT_RAD {
            self.direction = -self.direction;
            self.extreme = progress;
            return true;
        }
        false
    }
}

fn unit(v: V3) -> Option<V3> {
    let length = geom::norm(v);
    (length.is_finite() && length > 0.0).then(|| geom::scale(v, 1.0 / length))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i128 = 1_000_000;

    fn yaw(degrees: f64) -> V3 {
        geom::forward(degrees * DEGREES, 0.0)
    }

    fn run(samples: &[(i128, f64)], target: f64, shot_ms: i128) -> Option<TrajectoryMetrics> {
        let mut path = Trajectory::new(0, yaw(0.0), yaw(target)).unwrap();
        for &(time_ms, angle) in samples {
            path.push(time_ms * MS, yaw(angle));
        }
        path.finish(shot_ms * MS, yaw(samples.last()?.1))
    }

    #[test]
    fn onset_overshoot_and_continuous_correction() {
        let result = run(
            &[(80, 0.04), (90, 0.09), (100, 3.0), (110, 12.0), (120, 10.0)],
            10.0,
            130,
        )
        .unwrap();
        assert_eq!(result.onset_after_spawn_ns, 100_000_000);
        assert_eq!(result.movement_time_ns, 30_000_000);
        assert!((result.peak_overshoot_rad.unwrap() - 2.0 * DEGREES).abs() < 1e-12);
        assert_eq!(result.corrective_bursts, 1);
    }

    #[test]
    fn pause_and_reversal_start_one_correction() {
        let result = run(&[(100, 3.0), (110, 6.0), (140, 4.0), (150, 3.0)], 10.0, 160).unwrap();
        assert_eq!(result.onset_after_spawn_ns, 100_000_000);
        assert_eq!(result.movement_time_ns, 60_000_000);
        assert_eq!(result.peak_overshoot_rad, Some(0.0));
        assert_eq!(result.corrective_bursts, 1);
    }

    #[test]
    fn reversal_after_onset_uses_the_spawn_axis_baseline() {
        let result = run(&[(1, 0.18), (2, 0.24), (3, -0.03)], 10.0, 4).unwrap();
        assert_eq!(result.onset_after_spawn_ns, 2_000_000);
        assert_eq!(result.corrective_bursts, 1);
    }

    #[test]
    fn allows_co_timed_motion_but_aim_at_shot_must_be_accounted_for() {
        let result = run(&[(0, 0.04), (0, 0.18), (0, 0.24)], 10.0, 0).unwrap();
        assert_eq!(result.onset_after_spawn_ns, 0);
        assert_eq!(result.movement_time_ns, 0);
        assert_eq!(result.corrective_bursts, 0);
        let mut incomplete = Trajectory::new(0, yaw(0.0), yaw(10.0)).unwrap();
        incomplete.push(MS, yaw(1.0));
        assert!(incomplete.finish(2 * MS, yaw(10.0)).is_none());
    }

    #[test]
    fn invalid_or_subthreshold_input_has_no_metrics() {
        assert!(run(&[(50, 0.04), (100, 0.12), (200, 0.21)], 10.0, 240).is_none());
        assert!(run(&[(5, 1.0), (4, 2.0)], 10.0, 10).is_none());
        assert!(run(&[(5, 1.0)], 10.0, 4).is_none());
        assert!(run(&[(5, f64::NAN)], 10.0, 10).is_none());
        assert!(Trajectory::new(-1, yaw(0.0), yaw(10.0)).is_none());
        assert!(Trajectory::new(0, yaw(0.0), [0.0; 3]).is_none());
    }

    #[test]
    fn off_axis_projection_and_degenerate_axes() {
        let mut path = Trajectory::new(0, yaw(179.0), yaw(-171.0)).unwrap();
        let off_axis = geom::forward(-169.0 * DEGREES, 20.0 * DEGREES);
        path.push(MS, off_axis);
        let result = path.finish(2 * MS, off_axis).unwrap();
        assert!((result.peak_overshoot_rad.unwrap() - 2.0 * DEGREES).abs() < 1e-12);
        assert_eq!(
            run(&[(1, -3.0)], 10.0, 2).unwrap().peak_overshoot_rad,
            Some(0.0)
        );
        for target in [0.0, 180.0] {
            assert_eq!(
                run(&[(1, 3.0)], target, 2).unwrap().peak_overshoot_rad,
                None
            );
        }
        let mut perpendicular = Trajectory::new(0, yaw(0.0), yaw(10.0)).unwrap();
        perpendicular.push(MS, yaw(12.0));
        perpendicular.push(2 * MS, [0.0, 1.0, 0.0]);
        let result = perpendicular.finish(3 * MS, [0.0, 1.0, 0.0]).unwrap();
        assert_eq!(result.onset_after_spawn_ns, 1_000_000);
        assert_eq!(result.peak_overshoot_rad, None);
    }
}
