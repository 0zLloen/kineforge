use serde::Serialize;

pub(crate) const DIRECTIONS: [&str; 8] = [
    "right",
    "up_right",
    "up",
    "up_left",
    "left",
    "down_left",
    "down",
    "down_right",
];

/// Signed endpoint error in one movement sector, in radians.
#[derive(Debug, PartialEq, Serialize)]
pub struct DirectionalBias {
    pub direction: &'static str,
    pub samples: u64,
    pub mean_along_rad: Option<f64>,
    pub mean_across_rad: Option<f64>,
    /// Two-sided Student t interval for the mean. Needs at least two samples.
    pub along_ci95_rad: Option<[f64; 2]>,
    pub across_ci95_rad: Option<[f64; 2]>,
}

#[derive(Default)]
pub(crate) struct DirectionalBiasAccumulator {
    along: [Moments; DIRECTIONS.len()],
    across: [Moments; DIRECTIONS.len()],
}

impl DirectionalBiasAccumulator {
    pub(crate) fn push(&mut self, direction: usize, along_rad: f64, across_rad: f64) {
        if along_rad.is_finite() && across_rad.is_finite() {
            self.along[direction].push(along_rad);
            self.across[direction].push(across_rad);
        }
    }

    pub(crate) fn finish(self) -> [DirectionalBias; DIRECTIONS.len()] {
        std::array::from_fn(|index| {
            let along = &self.along[index];
            let across = &self.across[index];
            DirectionalBias {
                direction: DIRECTIONS[index],
                samples: along.count(),
                mean_along_rad: along.mean(),
                mean_across_rad: across.mean(),
                along_ci95_rad: along.ci95(),
                across_ci95_rad: across.ci95(),
            }
        })
    }
}

/// Online mean and sample dispersion using Welford's update.
#[derive(Default)]
pub(crate) struct Moments {
    count: u64,
    mean: f64,
    squared_deviations: f64,
}

impl Moments {
    pub(crate) fn push(&mut self, value: f64) {
        self.count += 1;
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.squared_deviations += delta * (value - self.mean);
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    pub(crate) fn mean(&self) -> Option<f64> {
        (self.count != 0).then_some(self.mean)
    }

    pub(crate) fn sample_sd(&self) -> Option<f64> {
        if self.count < 2 {
            return None;
        }
        Some(libm::sqrt(
            self.squared_deviations.max(0.0) / (self.count - 1) as f64,
        ))
    }

    fn ci95(&self) -> Option<[f64; 2]> {
        // NIST Engineering Statistics Handbook §1.3.5.2.
        let sd = self.sample_sd()?;
        let margin = student_t_critical_95(self.count - 1) * sd / libm::sqrt(self.count as f64);
        Some([self.mean - margin, self.mean + margin])
    }
}

fn student_t_critical_95(df: u64) -> f64 {
    // The .975 quantile for 1 through 32 degrees of freedom, found by
    // integrating the t density and checked against the NIST t table.
    const CRITICAL: [f64; 32] = [
        12.706_204_736_179_76,
        4.302_652_729_749_64,
        3.182_446_305_283_74,
        2.776_445_105_197_80,
        2.570_581_835_636_34,
        2.446_911_851_144_98,
        2.364_624_251_592_78,
        2.306_004_135_204_17,
        2.262_157_162_798_22,
        2.228_138_851_986_26,
        2.200_985_160_091_63,
        2.178_812_829_667_26,
        2.160_368_656_462_75,
        2.144_786_687_917_81,
        2.131_449_545_559_77,
        2.119_905_299_221_25,
        2.109_815_577_833_33,
        2.100_922_040_241_02,
        2.093_024_054_408_33,
        2.085_963_447_265_84,
        2.079_613_844_727_69,
        2.073_873_067_904_00,
        2.068_657_610_419_05,
        2.063_898_561_628_01,
        2.059_538_552_753_33,
        2.055_529_438_642_85,
        2.051_830_516_480_30,
        2.048_407_141_795_18,
        2.045_229_642_132_72,
        2.042_272_456_301_28,
        2.039_513_446_396_38,
        2.036_933_343_460_05,
    ];
    if df <= CRITICAL.len() as u64 {
        return CRITICAL[df as usize - 1];
    }

    // Abramowitz and Stegun §26.7.5, evaluated at the .975 normal quantile.
    let inv_df = 1.0 / df as f64;
    1.959_963_984_540_054
        + inv_df
            * (2.372_271_230_298_561
                + inv_df
                    * (2.822_498_615_739_609
                        + inv_df * (2.555_849_679_507_719 + inv_df * 1.589_534_053_393_82)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_means_and_intervals_match_sample_calculation() {
        let mut bias = DirectionalBiasAccumulator::default();
        for (along, across) in [(0.01, -0.06), (0.02, -0.04), (0.03, -0.02)] {
            bias.push(0, along, across);
        }
        bias.push(1, -0.02, 0.03);
        let report = bias.finish();

        let (right, up_right, up) = (&report[0], &report[1], &report[2]);
        assert_eq!(right.direction, "right");
        assert_eq!(right.samples, 3);
        assert!((right.mean_along_rad.unwrap() - 0.02).abs() < 1e-14);
        assert!((right.mean_across_rad.unwrap() + 0.04).abs() < 1e-14);
        // Sample standard deviations are 0.01 and 0.02. NIST gives t = 4.303
        // at df = 2. Use the higher-precision quantile for the expected limits.
        let margin = 4.302_652_729_749_64 * 0.01 / 3.0_f64.sqrt();
        let expected = [0.02 - margin, 0.02 + margin];
        for (actual, expected) in right.along_ci95_rad.unwrap().into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-14);
        }
        let expected = [-0.04 - 2.0 * margin, -0.04 + 2.0 * margin];
        for (actual, expected) in right.across_ci95_rad.unwrap().into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-14);
        }

        assert_eq!(up_right.direction, "up_right");
        assert_eq!(up_right.samples, 1);
        assert_eq!(up_right.mean_along_rad, Some(-0.02));
        assert_eq!(up_right.along_ci95_rad, None);
        assert_eq!(up_right.across_ci95_rad, None);
        assert_eq!(up.samples, 0);
        assert_eq!(up.mean_along_rad, None);
        assert_eq!(up.mean_across_rad, None);
    }

    #[test]
    fn repeated_values_have_zero_sample_dispersion() {
        let mut moments = Moments::default();
        moments.push(-0.25);
        moments.push(-0.25);
        assert_eq!(moments.sample_sd(), Some(0.0));
        assert_eq!(moments.ci95(), Some([-0.25, -0.25]));
    }

    #[test]
    fn student_t_expansion_agrees_with_numerical_inversion() {
        for (df, expected) in [(33, 2.034_515_297_449_378), (100, 1.983_971_518_523_772)] {
            assert!((student_t_critical_95(df) - expected).abs() < 2e-8);
        }
    }
}
