//! Host timing for device-free trainer runs. FIFO acquisition and host
//! presentation are reported separately from work performed within a frame.

use std::time::{Duration, Instant};

pub struct FrameSample {
    pub cpu: Duration,
    pub hud: Duration,
    pub interval: Option<Duration>,
    pub cpu_interval: Option<Duration>,
    pub acquire: Duration,
    pub present: Duration,
    pub dispatch: Option<Duration>,
    pub hud_rebuilt: bool,
    pub focused: bool,
    #[cfg(feature = "alloc-probe")]
    pub allocations: FrameAllocations,
}

/// Allocation requests issued by the window thread while drawing one frame.
/// The probe is a no-op in regular builds.
pub struct FrameAllocations {
    #[cfg(feature = "alloc-probe")]
    enabled: bool,
    #[cfg(feature = "alloc-probe")]
    renderer: AllocationTotals,
    #[cfg(feature = "alloc-probe")]
    hud: AllocationTotals,
}

impl FrameAllocations {
    pub fn new(enabled: bool) -> Self {
        #[cfg(not(feature = "alloc-probe"))]
        let _ = enabled;
        Self {
            #[cfg(feature = "alloc-probe")]
            enabled,
            #[cfg(feature = "alloc-probe")]
            renderer: AllocationTotals::default(),
            #[cfg(feature = "alloc-probe")]
            hud: AllocationTotals::default(),
        }
    }

    pub fn renderer<T>(&mut self, work: impl FnOnce() -> T) -> T {
        #[cfg(feature = "alloc-probe")]
        if self.enabled {
            return self.renderer.measure(work);
        }
        work()
    }

    pub fn hud<T>(&mut self, work: impl FnOnce() -> T) -> T {
        #[cfg(feature = "alloc-probe")]
        if self.enabled {
            return self.hud.measure(work);
        }
        work()
    }
}

#[cfg(feature = "alloc-probe")]
#[derive(Clone, Copy, Default)]
struct AllocationTotals {
    requests: u64,
    bytes: u64,
}

#[cfg(feature = "alloc-probe")]
impl AllocationTotals {
    fn measure<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let mut result = None;
        let measured = allocation_counter::measure(|| result = Some(work()));
        self.requests += measured.count_total;
        self.bytes += measured.bytes_total;
        result.expect("measurement closure ran")
    }
}

enum Limit {
    Frames(usize),
    Time(Duration),
}

pub struct Measurement {
    label: &'static str,
    limit: Limit,
    warmup: usize,
    start: Option<Instant>,
    elapsed: Duration,
    samples: Vec<FrameSample>,
}

impl Measurement {
    pub fn preview(frames: usize) -> Self {
        Self::new("Preview", Limit::Frames(frames), frames.min(50_000))
    }

    pub fn benchmark(duration: Duration) -> Self {
        Self::new("Synthetic trial", Limit::Time(duration), 50_000)
    }

    fn new(label: &'static str, limit: Limit, capacity: usize) -> Self {
        Self {
            label,
            limit,
            warmup: 180,
            start: None,
            elapsed: Duration::ZERO,
            samples: Vec::with_capacity(capacity),
        }
    }

    pub fn add(&mut self, sample: FrameSample, now: Instant) -> bool {
        if self.warmup > 0 {
            self.warmup -= 1;
            if self.warmup == 0 {
                self.start = Some(now);
            }
            return false;
        }
        self.elapsed = now - *self.start.get_or_insert(now);
        self.samples.push(sample);
        match self.limit {
            Limit::Frames(frames) => self.samples.len() >= frames,
            Limit::Time(duration) => self.elapsed >= duration,
        }
    }

    pub fn report(&self, size: [u32; 2], refresh_millihertz: Option<u32>) {
        let hz = refresh_millihertz
            .map(|mhz| f64::from(mhz) / 1000.0)
            .filter(|hz| *hz > 0.0);
        let count = self.samples.len();
        let focused = self.samples.iter().filter(|sample| sample.focused).count();
        let updates = self
            .samples
            .iter()
            .filter(|sample| sample.hud_rebuilt)
            .count();
        let cpu: f64 = self
            .samples
            .iter()
            .map(|sample| sample.cpu.as_secs_f64())
            .sum();
        let hud: f64 = self
            .samples
            .iter()
            .map(|sample| sample.hud.as_secs_f64())
            .sum();
        println!(
            "{} · {}×{} · {:.2} s · {count} frames · {:.2} fps · {focused} focused · {updates} HUD rebuilds · {:.1}% of CPU time in HUD",
            self.label,
            size[0],
            size[1],
            self.elapsed.as_secs_f64(),
            count as f64 / self.elapsed.as_secs_f64(),
            100.0 * hud / cpu
        );
        report_series("CPU", self.samples.iter().map(|s| s.cpu));
        report_series("HUD", self.samples.iter().map(|s| s.hud));
        report_series(
            "Frame interval",
            self.samples.iter().filter_map(|s| s.interval),
        );
        report_series(
            "Post-acquire interval",
            self.samples.iter().filter_map(|s| s.cpu_interval),
        );
        report_series("Acquire", self.samples.iter().map(|s| s.acquire));
        report_series("Present", self.samples.iter().map(|s| s.present));
        report_series(
            "Present return to redraw",
            self.samples.iter().filter_map(|s| s.dispatch),
        );
        #[cfg(feature = "alloc-probe")]
        self.report_allocations();
        if let Some(hz) = hz {
            let late_threshold = 1.5 / hz;
            let intervals = self.samples.iter().filter_map(|s| s.interval);
            let n = intervals.clone().count();
            let late = intervals
                .filter(|d| d.as_secs_f64() > late_threshold)
                .count();
            if n > 0 {
                println!(
                    "{hz:.3} Hz · {late}/{n} intervals > {:.3} ms ({:.4}%)",
                    late_threshold * 1000.0,
                    100.0 * late as f64 / n as f64
                );
            }
        }
    }

    #[cfg(feature = "alloc-probe")]
    fn report_allocations(&self) {
        println!(
            "N6 allocation scope: Rust allocator requests in renderer and HUD calls on the window thread, including acquire, submit and present. Recorder, simulation, window-event input handling and native driver allocations are outside this scope."
        );
        report_allocation_series(
            "Renderer + HUD",
            self.samples.iter().map(|sample| AllocationTotals {
                requests: sample.allocations.renderer.requests + sample.allocations.hud.requests,
                bytes: sample.allocations.renderer.bytes + sample.allocations.hud.bytes,
            }),
        );
        report_allocation_series(
            "Renderer",
            self.samples
                .iter()
                .map(|sample| sample.allocations.renderer),
        );
        report_allocation_series(
            "HUD",
            self.samples.iter().map(|sample| sample.allocations.hud),
        );
        for (label, rebuilt) in [("HUD cached", false), ("HUD rebuilt", true)] {
            report_allocation_series(
                label,
                self.samples
                    .iter()
                    .filter(|sample| sample.hud_rebuilt == rebuilt)
                    .map(|sample| sample.allocations.hud),
            );
        }
    }
}

fn report_series(label: &str, durations: impl Iterator<Item = Duration>) {
    let mut samples: Vec<_> = durations.collect();
    if samples.is_empty() {
        return;
    }
    samples.sort_unstable();
    let percentile = |numerator: usize| {
        let index = (samples.len() * numerator).div_ceil(1000) - 1;
        samples[index].as_secs_f64() * 1000.0
    };
    println!(
        "{label} p50 {:.3} ms · p99 {:.3} ms · p99.9 {:.3} ms",
        percentile(500),
        percentile(990),
        percentile(999)
    );
}

#[cfg(feature = "alloc-probe")]
fn report_allocation_series(label: &str, samples: impl Iterator<Item = AllocationTotals>) {
    let (mut requests, mut bytes): (Vec<_>, Vec<_>) = samples
        .map(|sample| (sample.requests, sample.bytes))
        .unzip();
    let count = requests.len();
    if count == 0 {
        return;
    }
    requests.sort_unstable();
    bytes.sort_unstable();
    let p50 = count.div_ceil(2) - 1;
    let p99 = (count * 99).div_ceil(100) - 1;
    let max = count - 1;
    println!(
        "N6 {label} · {count} frames · requests/frame p50 {} p99 {} max {} · bytes/frame p50 {} p99 {} max {}",
        requests[p50], requests[p99], requests[max], bytes[p50], bytes[p99], bytes[max]
    );
}

#[cfg(all(test, feature = "alloc-probe"))]
mod tests {
    use super::FrameAllocations;
    use std::hint::black_box;

    #[test]
    fn allocation_scopes_report_only_their_own_requests() {
        let mut frame = FrameAllocations::new(true);
        let renderer_value = frame.renderer(|| black_box(Box::new([0_u8; 16])));
        let _outside = black_box(Box::new([0_u8; 64]));
        let hud_value = frame.hud(|| black_box(Box::new([0_u8; 32])));

        assert_eq!((*renderer_value, *hud_value), ([0; 16], [0; 32]));
        assert_eq!((frame.renderer.requests, frame.renderer.bytes), (1, 16));
        assert_eq!((frame.hud.requests, frame.hud.bytes), (1, 32));
    }
}
