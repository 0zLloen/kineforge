//! Portable E5 optical timing and E1 count-pattern logic. A board adapter
//! supplies the hardware counter, photodiode edges and USB endpoint status.

#![no_std]
#![forbid(unsafe_code)]

use core::num::NonZeroU64;

/// Extends chronologically sampled 32-bit counter values from a known start.
/// The adapter must read it at least once per half-wrap, including while idle.
pub struct CaptureClock {
    raw: u32,
    elapsed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockError {
    AmbiguousCounterStep,
    Overflow,
}

impl CaptureClock {
    pub fn starting_at(raw: u32) -> Self {
        Self { raw, elapsed: 0 }
    }

    pub fn read(&mut self, raw: u32) -> Result<u64, ClockError> {
        let step = raw.wrapping_sub(self.raw);
        if step >= (1 << 31) {
            return Err(ClockError::AmbiguousCounterStep);
        }
        self.elapsed = self
            .elapsed
            .checked_add(u64::from(step))
            .ok_or(ClockError::Overflow)?;
        self.raw = raw;
        Ok(self.elapsed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialKind {
    Display,
    LedLoopback { expected_delay_ns: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrialResult {
    pub kind: TrialKind,
    pub input_tick: u64,
    /// `None` is an explicit timeout.
    pub photon_tick: Option<u64>,
}

struct AwaitingEdge {
    kind: TrialKind,
    input_tick: u64,
    deadline: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialError {
    ClockWentBackwards,
    AlreadyAwaitingEdge,
    SensorStillBright,
    PreviousTrialJustEnded,
    DeadlineOverflow,
}

/// Captures one threshold crossing per trial on the adapter's common clock.
pub struct OpticalTiming {
    tick: u64,
    bright: bool,
    last_end: Option<u64>,
    trial: Option<AwaitingEdge>,
}

impl OpticalTiming {
    pub fn new(tick: u64, photodiode_high: bool) -> Self {
        Self {
            tick,
            bright: photodiode_high,
            last_end: None,
            trial: None,
        }
    }

    /// Check readiness before emitting a report or turning on the test LED.
    pub fn ready(&self, tick: u64) -> bool {
        tick >= self.tick && !self.bright && self.trial.is_none() && self.last_end != Some(tick)
    }

    /// Record the edge that was actually emitted, using the same clock as the
    /// comparator capture. Queuing a USB report does not timestamp its emission.
    pub fn emitted(
        &mut self,
        input_tick: u64,
        kind: TrialKind,
        timeout_ticks: NonZeroU64,
    ) -> Result<(), TrialError> {
        if input_tick < self.tick {
            return Err(TrialError::ClockWentBackwards);
        }
        if self.trial.is_some() {
            return Err(TrialError::AlreadyAwaitingEdge);
        }
        if self.bright {
            return Err(TrialError::SensorStillBright);
        }
        if self.last_end == Some(input_tick) {
            return Err(TrialError::PreviousTrialJustEnded);
        }
        let deadline = input_tick
            .checked_add(timeout_ticks.get())
            .ok_or(TrialError::DeadlineOverflow)?;
        self.tick = input_tick;
        self.trial = Some(AwaitingEdge {
            kind,
            input_tick,
            deadline,
        });
        Ok(())
    }

    /// Feed latched comparator edges in counter order. The board owns the
    /// threshold and hysteresis, so a recorded edge needs no software filtering.
    pub fn photodiode(&mut self, tick: u64, high: bool) -> Result<Option<TrialResult>, TrialError> {
        self.advance(tick)?;
        let rising = !self.bright && high;
        self.bright = high;
        Ok(self.outcome(tick, rising))
    }

    /// Poll after draining any queued comparator edges at or before `tick`.
    pub fn poll(&mut self, tick: u64) -> Result<Option<TrialResult>, TrialError> {
        self.advance(tick)?;
        Ok(self.outcome(tick, false))
    }

    fn advance(&mut self, tick: u64) -> Result<(), TrialError> {
        if tick < self.tick {
            return Err(TrialError::ClockWentBackwards);
        }
        self.tick = tick;
        Ok(())
    }

    fn outcome(&mut self, tick: u64, rising: bool) -> Option<TrialResult> {
        let trial = self.trial.as_ref()?;
        let photon_tick = if tick > trial.deadline {
            None
        } else if rising {
            Some(tick)
        } else {
            return None;
        };
        let result = TrialResult {
            kind: trial.kind,
            input_tick: trial.input_tick,
            photon_tick,
        };
        self.last_end = Some(tick);
        self.trial = None;
        Some(result)
    }
}

/// A separate seeded sequence of positive waiting times. Use ranges that
/// leave enough time to reset the light patch and span the display refresh.
pub struct TrialIntervals {
    state: u64,
    minimum: NonZeroU64,
    choices: NonZeroU64,
}

impl TrialIntervals {
    pub fn new(seed: u64, minimum: NonZeroU64, maximum: NonZeroU64) -> Option<Self> {
        let choices = maximum.get().checked_sub(minimum.get())? + 1;
        Some(Self {
            state: seed,
            minimum,
            choices: NonZeroU64::new(choices)?,
        })
    }

    pub fn next_ticks(&mut self) -> u64 {
        let choices = self.choices.get();
        // Discard the incomplete cycle at the bottom of the 64-bit range.
        let threshold = choices.wrapping_neg() % choices;
        loop {
            let sample = random_u64(&mut self.state);
            if sample >= threshold {
                return self.minimum.get() + sample % choices;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportWidth {
    Bits8,
    Bits16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountPattern {
    UnitSteps,
    LargeSteps,
    Diagonals,
    Sinusoid,
    RandomWalk { seed: u64 },
    Burst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionReport {
    pub sequence: u32,
    pub deadline_tick: u64,
    pub dx: i16,
    pub dy: i16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternError {
    UnsupportedRate,
    ClockTooSlow,
    InterlockOpen,
    AlreadyArmed,
    DeadlineOverflow,
    ClockWentBackwards,
    SlotMissed,
}

/// Pure motion reports for a future USB adapter. No button or wheel fields.
pub struct CountSource {
    width: ReportWidth,
    pattern: CountPattern,
    rate_hz: u32,
    clock_hz: u32,
    total_reports: u32,
    state: Option<Stream>,
}

struct Stream {
    origin: u64,
    last_tick: u64,
    sequence: u32,
    random: u64,
}

impl CountSource {
    pub fn new(
        pattern: CountPattern,
        width: ReportWidth,
        rate_hz: u32,
        clock_hz: u32,
        adapter_limit_hz: u32,
    ) -> Result<Self, PatternError> {
        if !matches!(rate_hz, 125 | 500 | 1000 | 4000 | 8000) || rate_hz > adapter_limit_hz {
            return Err(PatternError::UnsupportedRate);
        }
        if clock_hz < rate_hz {
            return Err(PatternError::ClockTooSlow);
        }
        let total_reports = match pattern {
            CountPattern::UnitSteps => 288,
            CountPattern::LargeSteps => 8,
            CountPattern::Diagonals => 124,
            CountPattern::Sinusoid => 20,
            CountPattern::RandomWalk { .. } => 2000,
            CountPattern::Burst => rate_hz,
        };
        Ok(Self {
            pattern,
            width,
            rate_hz,
            clock_hz,
            total_reports,
            state: None,
        })
    }

    /// The caller obtains `physical_interlock` from a local bench switch.
    /// A closed switch is necessary both here and on each subsequent poll.
    pub fn arm(&mut self, now: u64, physical_interlock: bool) -> Result<(), PatternError> {
        if !physical_interlock {
            self.disarm();
            return Err(PatternError::InterlockOpen);
        }
        if self.state.is_some() {
            return Err(PatternError::AlreadyArmed);
        }
        let horizon = tick_offset(self.total_reports, self.clock_hz, self.rate_hz);
        now.checked_add(horizon)
            .ok_or(PatternError::DeadlineOverflow)?;
        let random = match self.pattern {
            CountPattern::RandomWalk { seed } => seed,
            _ => 0,
        };
        self.state = Some(Stream {
            origin: now,
            last_tick: now,
            sequence: 0,
            random,
        });
        Ok(())
    }

    pub fn disarm(&mut self) {
        self.state = None;
    }

    /// Return at most one report in its slot, when the USB endpoint is ready.
    /// A missed slot ends the stream so an adapter never sends a catch-up burst.
    pub fn next_report(
        &mut self,
        now: u64,
        physical_interlock: bool,
        endpoint_ready: bool,
    ) -> Result<Option<MotionReport>, PatternError> {
        if !physical_interlock {
            self.disarm();
            return Ok(None);
        }
        let Some(stream) = &mut self.state else {
            return Ok(None);
        };
        let Some(elapsed) = now
            .checked_sub(stream.origin)
            .filter(|_| now >= stream.last_tick)
        else {
            self.disarm();
            return Err(PatternError::ClockWentBackwards);
        };
        stream.last_tick = now;
        let offset = tick_offset(stream.sequence, self.clock_hz, self.rate_hz);
        let next_offset = tick_offset(stream.sequence + 1, self.clock_hz, self.rate_hz);
        if elapsed >= next_offset {
            self.disarm();
            return Err(PatternError::SlotMissed);
        }
        if elapsed < offset || !endpoint_ready {
            return Ok(None);
        }
        let (dx, dy) = counts(
            self.pattern,
            self.width,
            stream.sequence,
            &mut stream.random,
        );
        let report = MotionReport {
            sequence: stream.sequence,
            deadline_tick: stream.origin + offset,
            dx,
            dy,
        };
        stream.sequence += 1;
        if stream.sequence == self.total_reports {
            self.disarm();
        }
        Ok(Some(report))
    }
}

fn tick_offset(sequence: u32, clock_hz: u32, rate_hz: u32) -> u64 {
    u64::from(sequence) * u64::from(clock_hz) / u64::from(rate_hz)
}

fn counts(pattern: CountPattern, width: ReportWidth, seq: u32, random: &mut u64) -> (i16, i16) {
    const DIRECTIONS: [(i16, i16); 8] = [
        (1, 0),
        (1, 1),
        (0, 1),
        (-1, 1),
        (-1, 0),
        (-1, -1),
        (0, -1),
        (1, -1),
    ];
    match pattern {
        CountPattern::UnitSteps => {
            let mut end = 0;
            for (index, direction) in DIRECTIONS.into_iter().enumerate() {
                end += 8 * (index as u32 + 1);
                if seq < end {
                    return direction;
                }
            }
            unreachable!("bounded unit-step pattern")
        }
        CountPattern::LargeSteps => {
            let (x, y) = DIRECTIONS[seq as usize];
            let magnitude = match width {
                ReportWidth::Bits8 => 127,
                ReportWidth::Bits16 => 32767,
            };
            (x * magnitude, y * magnitude)
        }
        CountPattern::Diagonals => {
            let m = (seq / 4 + 1) as i16;
            [(m, m), (2 * m, -2 * m), (-3 * m, 3 * m), (-4 * m, -4 * m)][seq as usize % 4]
        }
        CountPattern::Sinusoid => {
            // Rounded samples of 64·sin(2πi/16). Return the delta between
            // two sample positions, using a quarter-cycle shift on Y.
            const SINE: [i16; 16] = [
                0, 24, 45, 59, 64, 59, 45, 24, 0, -24, -45, -59, -64, -59, -45, -24,
            ];
            let diff = |i: usize| SINE[(i + 1) % 16] - SINE[i % 16];
            (diff(seq as usize), diff(seq as usize + 4))
        }
        CountPattern::RandomWalk { .. } => {
            let bits = random_u64(random);
            // Map the two 5-bit groups symmetrically to ±1…±16.
            let axis = |value: u64| {
                let i = (value & 31) as i16;
                if i < 16 { -(i + 1) } else { i - 15 }
            };
            (axis(bits), axis(bits >> 5))
        }
        CountPattern::Burst => ((1 + seq % 7) as i16, -((1 + seq % 5) as i16)),
    }
}

// SplitMix64 uses the same fixed transition as kf-sim::rng.
fn random_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let value = *state;
    let value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: NonZeroU64 = NonZeroU64::new(100).unwrap();

    #[test]
    fn extends_counter_wrap_and_rejects_an_ambiguous_step() {
        let mut clock = CaptureClock::starting_at(u32::MAX - 3);
        assert_eq!(clock.read(u32::MAX), Ok(3));
        assert_eq!(clock.read(10), Ok(14));
        assert_eq!(clock.read(9), Err(ClockError::AmbiguousCounterStep));
        assert_eq!(clock.read(12), Ok(16));
    }

    #[test]
    fn records_only_the_first_light_and_keeps_loopback_reference() {
        let mut rig = OpticalTiming::new(0, true);
        assert_eq!(
            rig.emitted(1, TrialKind::Display, TIMEOUT),
            Err(TrialError::SensorStillBright)
        );
        assert!(rig.photodiode(2, false).unwrap().is_none());
        assert!(rig.ready(3));
        rig.emitted(3, TrialKind::Display, TIMEOUT).unwrap();
        assert_eq!(
            rig.photodiode(12, true).unwrap(),
            Some(TrialResult {
                kind: TrialKind::Display,
                input_tick: 3,
                photon_tick: Some(12)
            })
        );
        assert!(rig.photodiode(13, true).unwrap().is_none());
        assert!(!rig.ready(14));
        rig.photodiode(15, false).unwrap();
        let kind = TrialKind::LedLoopback {
            expected_delay_ns: 3_000,
        };
        rig.emitted(20, kind, TIMEOUT).unwrap();
        assert_eq!(
            rig.photodiode(23, true).unwrap(),
            Some(TrialResult {
                kind,
                input_tick: 20,
                photon_tick: Some(23)
            })
        );
    }

    #[test]
    fn timeout_is_single_and_rising_edge_at_deadline_is_included() {
        let mut rig = OpticalTiming::new(0, false);
        rig.emitted(0, TrialKind::Display, TIMEOUT).unwrap();
        assert_eq!(rig.poll(100), Ok(None));
        assert_eq!(
            rig.photodiode(100, true).unwrap().unwrap().photon_tick,
            Some(100)
        );
        rig.photodiode(101, false).unwrap();
        rig.emitted(102, TrialKind::Display, TIMEOUT).unwrap();
        assert_eq!(rig.poll(203).unwrap().unwrap().photon_tick, None);
        assert!(!rig.ready(203));
        assert_eq!(rig.photodiode(204, true), Ok(None));
        assert_eq!(rig.poll(202), Err(TrialError::ClockWentBackwards));
    }

    #[test]
    fn report_stream_requires_arm_and_continuous_interlock() {
        let mut source = CountSource::new(
            CountPattern::LargeSteps,
            ReportWidth::Bits16,
            1000,
            1_000_000,
            1000,
        )
        .unwrap();
        assert_eq!(source.next_report(0, true, true), Ok(None));
        assert_eq!(source.arm(0, false), Err(PatternError::InterlockOpen));
        source.arm(0, true).unwrap();
        assert_eq!(
            source.next_report(0, true, true).unwrap().unwrap(),
            MotionReport {
                sequence: 0,
                deadline_tick: 0,
                dx: 32767,
                dy: 0
            }
        );
        assert_eq!(source.next_report(999, true, true), Ok(None));
        assert_eq!(source.next_report(1000, false, true), Ok(None));
        assert_eq!(source.next_report(1001, true, true), Ok(None));
        source.arm(2000, true).unwrap();
        assert_eq!(source.next_report(2000, true, false), Ok(None));
        assert_eq!(
            source.next_report(3000, true, true),
            Err(PatternError::SlotMissed)
        );
        assert_eq!(source.next_report(3001, true, true), Ok(None));
    }

    #[test]
    fn one_second_burst_has_exact_count_and_no_drift_at_fractional_tick_period() {
        assert!(matches!(
            CountSource::new(
                CountPattern::Burst,
                ReportWidth::Bits8,
                8000,
                1_000_003,
                1000
            ),
            Err(PatternError::UnsupportedRate)
        ));
        let mut source = CountSource::new(
            CountPattern::Burst,
            ReportWidth::Bits8,
            8000,
            1_000_003,
            8000,
        )
        .unwrap();
        source.arm(100, true).unwrap();
        let mut sum = (0_i64, 0_i64);
        for i in 0..8000 {
            let deadline = 100 + i * 1_000_003 / 8000;
            let result = source.next_report(deadline, true, true).unwrap().unwrap();
            assert_eq!(result.sequence, i as u32);
            assert_eq!(result.deadline_tick, deadline);
            sum.0 += i64::from(result.dx);
            sum.1 += i64::from(result.dy);
        }
        assert_eq!(sum, (31_997, -24_000));
        assert_eq!(source.next_report(1_000_103, true, true), Ok(None));
    }

    #[test]
    fn pattern_sums_match_integer_and_independent_random_fixtures() {
        for (pattern, count, sum) in [
            (CountPattern::UnitSteps, 288, (-32, -96)),
            (CountPattern::LargeSteps, 8, (0, 0)),
            (CountPattern::Diagonals, 124, (-1984, -992)),
            (CountPattern::Sinusoid, 20, (64, -64)),
            (
                CountPattern::RandomWalk { seed: 0x4b46_4531 },
                2000,
                (-31, 4),
            ),
        ] {
            let mut source =
                CountSource::new(pattern, ReportWidth::Bits8, 125, 1_000_000, 1000).unwrap();
            source.arm(0, true).unwrap();
            let actual = (0..count).fold((0_i64, 0_i64), |(x, y), i| {
                let report = source.next_report(i * 8_000, true, true).unwrap().unwrap();
                assert!(matches!(
                    (i8::try_from(report.dx), i8::try_from(report.dy)),
                    (Ok(_), Ok(_))
                ));
                (x + i64::from(report.dx), y + i64::from(report.dy))
            });
            assert_eq!(actual, sum, "{pattern:?}");
            assert_eq!(source.next_report(count * 8_000, true, true), Ok(None));
        }
    }

    #[test]
    fn seeded_inter_trial_spacing_is_bounded_and_reproducible() {
        let min = NonZeroU64::new(500).unwrap();
        let max = NonZeroU64::new(2000).unwrap();
        assert!(TrialIntervals::new(0, max, min).is_none());
        let mut a = TrialIntervals::new(184, min, max).unwrap();
        let mut b = TrialIntervals::new(184, min, max).unwrap();
        for _ in 0..500 {
            let value = a.next_ticks();
            assert!((500..=2000).contains(&value));
            assert_eq!(value, b.next_ticks());
        }
    }
}
