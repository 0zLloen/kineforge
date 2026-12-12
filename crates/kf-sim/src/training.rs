//! Versioned, original training tasks built on the deterministic target clock.

use crate::flick::FlickConfig;
use crate::geom::{self, V3};
use crate::rng::Xoshiro256pp;
use crate::{Scenario, Target};
use core::f64::consts::TAU;
use kf_core::units::RAD_PER_DEG;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    DynamicFlick,
    CentreOut,
    Switching,
    Reflex,
    Precision,
    SmoothTracking,
    ReactiveTracking,
}

impl Family {
    pub const ALL: [Self; 7] = [
        Self::DynamicFlick,
        Self::CentreOut,
        Self::Switching,
        Self::Reflex,
        Self::Precision,
        Self::SmoothTracking,
        Self::ReactiveTracking,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::DynamicFlick => "flick.dynamic",
            Self::CentreOut => "flick.centre_out",
            Self::Switching => "flick.switching",
            Self::Reflex => "flick.reflex",
            Self::Precision => "flick.precision",
            Self::SmoothTracking => "tracking.smooth",
            Self::ReactiveTracking => "tracking.reactive",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.id() == id)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::DynamicFlick => "Dynamic Flick",
            Self::CentreOut => "Centre-out",
            Self::Switching => "Switching",
            Self::Reflex => "Reflex",
            Self::Precision => "Precision",
            Self::SmoothTracking => "Smooth Tracking",
            Self::ReactiveTracking => "Reactive Tracking",
        }
    }

    pub const fn tracks(self) -> bool {
        matches!(self, Self::SmoothTracking | Self::ReactiveTracking)
    }

    pub fn preset(self) -> Scenario {
        let mut config = TrainingConfig {
            targets: FlickConfig::default(),
            spacing_ms: 60,
            motion_rad: 0.0,
            score_scale: 100,
            weight_accuracy: true,
        };
        match self {
            Self::DynamicFlick => {
                config.targets.lifetime_ms = 1_200;
                config.motion_rad = 7.0 * RAD_PER_DEG;
            }
            Self::CentreOut => {}
            Self::Switching => {
                config.targets.concurrent = 4;
                config.targets.offset_min_rad = 9.0 * RAD_PER_DEG;
                config.targets.radius_max_rad = 1.1 * RAD_PER_DEG;
            }
            Self::Reflex => {
                config.targets.lifetime_ms = 450;
                config.spacing_ms = 300;
            }
            Self::Precision => {
                config.targets.radius_min_rad = 0.30 * RAD_PER_DEG;
                config.targets.radius_max_rad = 0.45 * RAD_PER_DEG;
            }
            Self::SmoothTracking | Self::ReactiveTracking => {
                config.targets.targets = 1;
                config.targets.directions = 1;
                config.targets.offset_min_rad = 0.0;
                config.targets.offset_max_rad = 0.0;
                config.targets.radius_min_rad = 1.25 * RAD_PER_DEG;
                config.targets.radius_max_rad = config.targets.radius_min_rad;
                config.targets.time_limit_ms = 20_000;
                config.spacing_ms = 0;
                config.motion_rad = 6.0 * RAD_PER_DEG;
                config.score_scale = 1_000;
                config.weight_accuracy = false;
            }
        }
        Scenario::Training(self, config)
    }
}

/// Scenario configuration for version 1 of the additional training families.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TrainingConfig {
    pub targets: FlickConfig,
    /// Delay after resolving a target before its replacement.
    pub spacing_ms: u32,
    /// Tracking drive amplitude in radians, or dynamic flick speed in rad/s.
    pub motion_rad: f64,
    pub score_scale: u32,
    pub weight_accuracy: bool,
}

impl TrainingConfig {
    pub fn validate(self, family: Family) -> Result<(), &'static str> {
        self.targets.validate()?;
        let distance = self.targets.distance_m;
        let smallest_radius = distance * libm::sin(self.targets.radius_min_rad);
        if distance > f64::from(f32::MAX) / 16.0 || smallest_radius < f64::from(f32::MIN_POSITIVE) {
            return Err("target position and radius must fit the renderer's coordinate range");
        }
        if self.spacing_ms > 10_000 || !(1..=1_000_000).contains(&self.score_scale) {
            return Err("spacing must be ≤ 10 seconds and score scale in 1..=1000000");
        }
        if !self.motion_rad.is_finite() || !(0.0..=15.0 * RAD_PER_DEG).contains(&self.motion_rad) {
            return Err("motion_rad must be between 0 and 15 degrees");
        }
        match family {
            Family::DynamicFlick
                if self.motion_rad == 0.0 || !(100..=3_000).contains(&self.targets.lifetime_ms) =>
            {
                Err("dynamic flick requires positive motion and a 100–3000 ms target lifetime")
            }
            Family::SmoothTracking | Family::ReactiveTracking
                if self.targets.targets != 1
                    || self.targets.concurrent != 1
                    || self.targets.lifetime_ms != 0
                    || !(1_000..=120_000).contains(&self.targets.time_limit_ms)
                    || self.spacing_ms != 0
                    || self.motion_rad == 0.0
                    || self.weight_accuracy =>
            {
                Err(
                    "tracking requires one moving target, a 1–120 s trial, and time-on-target scoring",
                )
            }
            Family::CentreOut
                if self.targets.concurrent != 1 || !self.targets.targets.is_multiple_of(2) =>
            {
                Err("centre-out requires an even target count and one target at a time")
            }
            Family::Switching if self.targets.concurrent < 2 => {
                Err("switching requires two or more concurrent targets")
            }
            Family::Reflex if self.targets.lifetime_ms == 0 => {
                Err("reflex requires a target lifetime")
            }
            _ => Ok(()),
        }
    }
}

/// Extra motion relative to a target's position at the spawn instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Pursuit {
    Smooth {
        phase: [f64; 4],
        initial: [f64; 4],
        scale_m: f64,
    },
    Reactive {
        seed: u64,
        scale_m: f64,
    },
}

impl Pursuit {
    pub(crate) fn position(&self, dt_ns: i128) -> V3 {
        let xy = match *self {
            Self::Smooth {
                phase,
                initial,
                scale_m,
            } => {
                let wave = |offset, slow_hz, fast_hz| {
                    let t = dt_ns as f64 * 1e-9;
                    let slow = libm::sin(phase[offset] + TAU * slow_hz * t) - initial[offset];
                    let fast =
                        libm::sin(phase[offset + 1] + TAU * fast_hz * t) - initial[offset + 1];
                    scale_m * (0.36 * slow + 0.14 * fast)
                };
                [wave(0, 0.37, 0.83), wave(2, 0.47, 1.13)]
            }
            Self::Reactive { seed, scale_m } => {
                const SEGMENT_NS: i128 = 330_000_000;
                let segment = (dt_ns / SEGMENT_NS) as u64;
                let phase = (dt_ns % SEGMENT_NS) as f64 / SEGMENT_NS as f64;
                let point = |index: u64| {
                    if index == 0 {
                        return [0.0, 0.0];
                    }
                    let mut rng = Xoshiro256pp::from_seed(seed ^ index);
                    [
                        rng.range_f64(-scale_m, scale_m),
                        rng.range_f64(-scale_m, scale_m),
                    ]
                };
                let a = point(segment);
                let b = point(segment + 1);
                [a[0] + (b[0] - a[0]) * phase, a[1] + (b[1] - a[1]) * phase]
            }
        };
        [xy[0], xy[1], 0.0]
    }
}

pub(crate) fn apply_motion(target: &mut Target, family: Family, motion_rad: f64, seed: u64) {
    if !family.tracks() && family != Family::DynamicFlick {
        return;
    }
    let scale_m = geom::norm(target.pos_m) * libm::tan(motion_rad);
    match family {
        Family::DynamicFlick => {
            let phase = Xoshiro256pp::from_seed(seed).range_f64(0.0, TAU);
            target.vel_m_s = [scale_m * libm::cos(phase), scale_m * libm::sin(phase), 0.0];
        }
        Family::SmoothTracking => {
            let mut rng = Xoshiro256pp::from_seed(seed);
            let phase = std::array::from_fn(|_| rng.range_f64(0.0, TAU));
            target.pursuit = Some(Pursuit::Smooth {
                phase,
                initial: phase.map(libm::sin),
                scale_m,
            });
        }
        Family::ReactiveTracking => target.pursuit = Some(Pursuit::Reactive { seed, scale_m }),
        _ => {}
    }
}
