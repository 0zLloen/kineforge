use crate::directional_bias::Moments;
use serde::Serialize;
use std::f64::consts::LN_2;

const EFFECTIVE_WIDTH_FACTOR: f64 = 4.133;
const MIN_SAMPLES: u64 = 3;
const MIN_WIDTH_RAD: f64 = 1e-12;

/// A descriptive estimate for the static-flick session's mix of target
/// widths and movement amplitudes. Trial samples include first-shot misses.
#[derive(Debug, PartialEq, Serialize)]
pub struct FittsThroughput {
    /// First shots with a measurable angular endpoint and positive replayed movement time.
    pub samples: u64,
    /// Mean spawn-to-target angle plus signed along-axis endpoint error.
    pub effective_amplitude_rad: Option<f64>,
    /// 4.133 times the sample standard deviation of signed along-axis endpoint error.
    pub effective_width_rad: Option<f64>,
    pub effective_index_bits: Option<f64>,
    pub mean_movement_time_ns: Option<f64>,
    pub bits_per_second: Option<f64>,
}

#[derive(Default)]
pub(crate) struct FittsAccumulator {
    along: Moments,
    amplitude: Moments,
    time_ns: Moments,
}

impl FittsAccumulator {
    pub(crate) fn push(&mut self, nominal_amplitude_rad: f64, along_rad: f64, time_ns: u64) {
        if time_ns == 0 {
            return;
        }
        self.along.push(along_rad);
        self.amplitude.push(nominal_amplitude_rad + along_rad);
        self.time_ns.push(time_ns as f64);
    }

    pub(crate) fn finish(self) -> FittsThroughput {
        let samples = self.along.count();
        let effective_amplitude_rad = self.amplitude.mean();
        let effective_width_rad = self.along.sample_sd().map(|sd| EFFECTIVE_WIDTH_FACTOR * sd);
        let effective_index_bits = match (effective_amplitude_rad, effective_width_rad) {
            (Some(amplitude), Some(width))
                if samples >= MIN_SAMPLES && amplitude > 0.0 && width > MIN_WIDTH_RAD =>
            {
                Some(libm::log1p(amplitude / width) / LN_2)
            }
            _ => None,
        };
        let mean_movement_time_ns = self.time_ns.mean();
        let bits_per_second = effective_index_bits
            .zip(mean_movement_time_ns)
            .map(|(bits, ns)| bits / (ns * 1e-9));
        FittsThroughput {
            samples,
            effective_amplitude_rad,
            effective_width_rad,
            effective_index_bits,
            mean_movement_time_ns,
            bits_per_second,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independently_calculated_mixed_amplitudes_and_timestamps() {
        let mut fitts = FittsAccumulator::default();
        fitts.push(0.10, -0.01, 200_000_000);
        fitts.push(0.20, 0.00, 300_000_000);
        fitts.push(0.30, 0.01, 400_000_000);
        fitts.push(0.50, -0.40, 0);
        let report = fitts.finish();
        assert_eq!(report.samples, 3);
        assert!((report.effective_amplitude_rad.unwrap() - 0.20).abs() < 1e-12);
        assert!((report.effective_width_rad.unwrap() - 0.04133).abs() < 1e-12);
        assert_eq!(report.mean_movement_time_ns, Some(300_000_000.0));
        assert!((report.bits_per_second.unwrap() - 8.485_820_002_991_778).abs() < 1e-12);
    }

    #[test]
    fn sample_count_dispersion_and_mean_amplitude_gate_throughput() {
        let estimate = |errors: &[f64]| {
            let mut fitts = FittsAccumulator::default();
            for &error in errors {
                fitts.push(0.10, error, 200_000_000);
            }
            fitts.finish()
        };
        let empty = estimate(&[]);
        assert_eq!(empty.samples, 0);
        assert_eq!(empty.effective_width_rad, None);
        assert_eq!(empty.bits_per_second, None);
        assert_eq!(estimate(&[-0.01, 0.01]).bits_per_second, None);
        assert_eq!(estimate(&[-0.01; 3]).bits_per_second, None);
        assert_eq!(estimate(&[-0.5, 0.01, -0.02]).bits_per_second, None);
        assert!(estimate(&[-0.17, 0.01, 0.00]).bits_per_second.unwrap() > 0.0);
    }
}
