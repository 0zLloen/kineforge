//! The session clock and offsets between clock domains
//! (DATA_SPECIFICATION.md §2.1). Session time is nanoseconds since the
//! session started on the app's monotonic clock: `std::time::Instant`
//! natively, `performance.now()` on the web.

use kf_core::Nanos;

/// The app's monotonic clock, zero at session start. Copyable and cheap to
/// read from any thread.
#[derive(Clone, Copy, Debug)]
pub struct SessionClock {
    #[cfg(not(target_arch = "wasm32"))]
    start: std::time::Instant,
    #[cfg(target_arch = "wasm32")]
    start_ms: f64,
}

impl SessionClock {
    /// Starts a session clock now.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start() -> SessionClock {
        SessionClock {
            start: std::time::Instant::now(),
        }
    }

    /// Starts a session clock now (`performance.now()`).
    #[cfg(target_arch = "wasm32")]
    pub fn start() -> SessionClock {
        SessionClock {
            start_ms: crate::web::performance_now(),
        }
    }

    /// Nanoseconds since the session started.
    pub fn now(&self) -> Nanos {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Nanos(i64::try_from(self.start.elapsed().as_nanos()).unwrap_or(i64::MAX))
        }
        #[cfg(target_arch = "wasm32")]
        {
            Nanos(((crate::web::performance_now() - self.start_ms) * 1e6) as i64)
        }
    }
}

/// One measured relation between a clock domain and the session clock:
/// `session_ns = domain_ns + offset_ns`, known to ± `uncertainty_ns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OffsetSample {
    pub offset_ns: i64,
    pub uncertainty_ns: i64,
    /// Session time of the sample (the bracket's midpoint).
    pub t_ns: Nanos,
    /// The domain's reading.
    pub domain_ns: i64,
}

/// Brackets `tries` readings of `domain` between two session-clock readings
/// and keeps the tightest bracket: offset = midpoint − domain, uncertainty =
/// half the bracket (rounded up).
pub fn offset_sample(
    session: &SessionClock,
    tries: u32,
    mut domain: impl FnMut() -> i64,
) -> OffsetSample {
    let mut best: Option<(i64, OffsetSample)> = None;
    for _ in 0..tries.max(1) {
        let a = session.now().0;
        let d = domain();
        let b = session.now().0;
        let width = b - a;
        if best.is_none_or(|(w, _)| width < w) {
            let mid = a + width / 2;
            best = Some((
                width,
                OffsetSample {
                    offset_ns: mid.wrapping_sub(d),
                    uncertainty_ns: width / 2 + width % 2,
                    t_ns: Nanos(mid),
                    domain_ns: d,
                },
            ));
        }
    }
    best.expect("at least one try").1
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn offset_of_a_shifted_copy_of_the_session_clock() {
        let c = SessionClock::start();
        let s = offset_sample(&c, 200, || c.now().0 + 5_000_000_000);
        assert!(
            (s.offset_ns + 5_000_000_000).abs() <= s.uncertainty_ns,
            "{s:?}"
        );
        assert!(s.uncertainty_ns < 1_000_000, "{s:?}");
    }

    #[test]
    fn session_clock_is_monotonic_from_zero() {
        let c = SessionClock::start();
        let mut prev = c.now();
        for _ in 0..1000 {
            let n = c.now();
            assert!(n >= prev && n.0 >= 0);
            prev = n;
        }
    }
}
