//! Offline statistics over recorded streams (EXPERIMENT_PLAN.md E0, E1):
//! clock characterisation, fidelity against a known pattern, the dual-source
//! ratio test and quantisation fingerprints. Pure functions: no I/O, no
//! clocks, no libm beyond `sqrt`, so a bundle gives the same numbers on every
//! target. Results hold summary statistics only, never events, and no clock
//! offset (it would reveal when the machine booted).
//!
//! The thresholds below were chosen by reasoning; they are not calibrated on
//! recorded streams yet (EXPERIMENT_PLAN.md §0.2: requires further
//! validation).

use kf_core::{Motion, Nanos, ValueScale};
use serde::Serialize;

// ---------------------------------------------------------------- clocks (E0)

/// Lower bounds of the step histogram's bins, in ns. Bin 0 counts steps below
/// 0, bin i steps in `[EDGES[i - 1], EDGES[i])`, the last bin everything from
/// 1 s. Bin 1 is exactly 0 (stamps shared by a batch). Between 100 µs and
/// 19.2 ms every polling period P = 125 µs × 2^k owns `[0.8 P, 1.2 P)` and
/// the bin after it holds what lies between two of them.
pub const DELTA_EDGES_NS: [i64; 23] = [
    0,
    1,
    1_000,
    10_000,
    50_000,
    100_000,
    150_000,
    200_000,
    300_000,
    400_000,
    600_000,
    800_000,
    1_200_000,
    1_600_000,
    2_400_000,
    3_200_000,
    4_800_000,
    6_400_000,
    9_600_000,
    12_800_000,
    19_200_000,
    100_000_000,
    1_000_000_000,
];

/// Steps Δ between consecutive stamps of one clock (saturating at `i64`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Steps {
    /// Smallest Δ > 0; `None` if the clock never advanced.
    pub resolution_ns: Option<i64>,
    /// Largest Δ > 0.
    pub longest_pause_ns: Option<i64>,
    /// Pairs with Δ < 0 (equal stamps are monotonic).
    pub non_monotonic: usize,
    /// Bins of [`DELTA_EDGES_NS`].
    pub histogram: [usize; DELTA_EDGES_NS.len() + 1],
}

impl Steps {
    fn of(stamps: impl Iterator<Item = i64> + Clone) -> Steps {
        let deltas = || {
            let next = stamps.clone().skip(1);
            stamps.clone().zip(next).map(|(a, b)| b.saturating_sub(a))
        };
        let mut histogram = [0; DELTA_EDGES_NS.len() + 1];
        for d in deltas() {
            histogram[DELTA_EDGES_NS.partition_point(|&e| e <= d)] += 1;
        }
        Steps {
            resolution_ns: deltas().filter(|&d| d > 0).min(),
            longest_pause_ns: deltas().filter(|&d| d > 0).max(),
            non_monotonic: histogram[0],
            histogram,
        }
    }
}

/// E0 statistics of one capture path.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClockStats {
    pub n: usize,
    /// The receipt clock (`t_ns`).
    pub receipt: Steps,
    /// The source's clock (`src_ts_ns`), if the path has one.
    pub src: Option<Steps>,
    /// Slope × 1e6 of the least-squares line of `src_ts − t` on `t`: positive
    /// when the source clock runs fast against the session clock. `None`
    /// without two different receipt times.
    pub drift_ppm: Option<f64>,
    /// √(SSR / (n − 2)) around that line: the jitter of the pair of stamps
    /// (receipt delays included). `None` below 3 pairs.
    pub residual_sd_ns: Option<f64>,
}

impl ClockStats {
    /// From `(src_ts_ns, t_ns)` pairs in arrival order.
    pub fn from_pairs(pairs: &[(Nanos, Nanos)]) -> ClockStats {
        // Differences to the first pair are taken exactly (the domains may be
        // 1e18 ns apart, beyond what f64 resolves to 1 ns).
        let first = pairs.first().copied().unwrap_or_default();
        let rel = |v: Nanos, zero: Nanos| i128::from(v.0) - i128::from(zero.0);
        let points: Vec<(f64, f64)> = pairs
            .iter()
            .map(|&(s, t)| {
                let (s, t) = (rel(s, first.0), rel(t, first.1));
                (t as f64, (s - t) as f64)
            })
            .collect();
        let line = regress(&points);
        ClockStats {
            n: pairs.len(),
            receipt: Steps::of(pairs.iter().map(|p| p.1.0)),
            src: Some(Steps::of(pairs.iter().map(|p| p.0.0))),
            drift_ppm: line.as_ref().map(|l| l.slope * 1e6),
            residual_sd_ns: line.and_then(|l| l.residual_sd),
        }
    }

    /// From receipt times alone (paths without source stamps).
    pub fn from_receipt(t_ns: &[Nanos]) -> ClockStats {
        ClockStats {
            n: t_ns.len(),
            receipt: Steps::of(t_ns.iter().map(|t| t.0)),
            src: None,
            drift_ppm: None,
            residual_sd_ns: None,
        }
    }
}

struct Line {
    slope: f64,
    residual_sd: Option<f64>,
    r2: f64,
}

/// Ordinary least squares of y on x about the means: slope = Sxy / Sxx,
/// residual SD = √(SSR / (n − 2)) for n ≥ 3, R² = 1 − SSR / Syy (0 for a
/// constant y). `None` if x does not vary.
fn regress(points: &[(f64, f64)]) -> Option<Line> {
    let n = points.len() as f64;
    let mean = |f: fn(&(f64, f64)) -> f64| points.iter().map(f).sum::<f64>() / n;
    let (mx, my) = (mean(|p| p.0), mean(|p| p.1));
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for &(x, y) in points {
        sxx += (x - mx) * (x - mx);
        sxy += (x - mx) * (y - my);
        syy += (y - my) * (y - my);
    }
    if sxx <= 0.0 {
        return None;
    }
    let slope = sxy / sxx;
    // Summed from the residuals: Syy − slope·Sxy cancels when drift dominates.
    let mut ssr = 0.0;
    for &(x, y) in points {
        let r = (y - my) - slope * (x - mx);
        ssr += r * r;
    }
    Some(Line {
        slope,
        residual_sd: (points.len() > 2).then(|| (ssr / (n - 2.0)).sqrt()),
        r2: if syy > 0.0 { 1.0 - ssr / syy } else { 0.0 },
    })
}

// -------------------------------------------------------------- fidelity (E1)

/// Largest shortest-edit distance (reports missing + extra) for which
/// reports are aligned.
/// ponytail: cost is O(n·d) time and O(d²) memory (≈ 8 MiB at this limit);
/// a linear-space diff would lift it if longer outages need aligning.
pub const MAX_EDITS: usize = 1024;

/// A report found at most this many places from where it was emitted counts
/// as reordered; further away it is one missing and one extra.
pub const MAX_REORDER: usize = 8;

/// Share of the captured values' Σ c² that a fitted scale must explain
/// ((Σ c·e)² / (Σ e²·Σ c²)): below it the reports are not paired rightly, or
/// the path does not scale.
pub const SCALE_MIN_R2: f64 = 0.8;

/// How the captured reports map onto the emitted ones, by value:
/// emitted = matched + reordered + missing, captured = matched + reordered +
/// extra. A report whose value changed is one missing and one extra. Within a
/// run of equal reports only the counts are meaningful, not which one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Alignment {
    pub matched: usize,
    pub reordered: usize,
    /// Largest displacement of a reordered report, in emitted places.
    pub max_displacement: usize,
    pub missing: usize,
    pub extra: usize,
}

/// E1 comparison of a captured stream with the pattern that was emitted.
/// All-zero reports are left out on both sides (evdev and X11 never show
/// them); the `*_zero` counts say how many.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Fidelity {
    /// Non-zero reports.
    pub emitted: usize,
    pub captured: usize,
    pub emitted_zero: usize,
    pub captured_zero: usize,
    /// Sequence numbers skipped between captured events: lost by KineForge,
    /// not by the path (buttons share the counter and would count too).
    pub seq_lost: u64,
    /// Σ per axis, in counts.
    pub sum_emitted: [i64; 2],
    /// Σ per axis, in captured units × value scale.
    pub sum_captured: [i64; 2],
    /// Σ captured − Σ emitted, in units × value scale (saturating).
    pub cumulative_error: [i64; 2],
    /// Every captured event equals the emitted report at its place.
    pub values_equal: bool,
    /// `None` when the streams differ by more than [`MAX_EDITS`] (scaled,
    /// accelerated or coalesced streams do).
    pub alignment: Option<Alignment>,
    /// Captured units per emitted count, per axis: the least-squares factor
    /// through the origin Σ c·e / Σ e². If more than half of the shorter
    /// stream aligns, over the matched and the changed reports (lost, invented
    /// and reordered ones have no partner); otherwise over the reports in
    /// order, if there are equally many. Failing both, Σ c / Σ e: unchanged by
    /// coalescing, and a loss biases it by at most twice the share of the path
    /// it took.
    ///
    /// `None` if the fitted reports never move on the axis, if the fit
    /// explains less than [`SCALE_MIN_R2`], or, for Σ c / Σ e, if the axis'
    /// net motion is less than half of its path.
    pub scale_factor: [Option<f64>; 2],
    /// Events with a value that is not a whole number of units.
    pub fractional_events: usize,
    /// What the Σ per axis leaves over a whole number of units, × value scale.
    pub residue: [i64; 2],
}

/// Compares `captured` (one relative source in `seq` order, values × `scale`)
/// with the `emitted` reports.
pub fn fidelity(emitted: &[(i32, i32)], captured: &[Motion], scale: ValueScale) -> Fidelity {
    let k = i64::from(scale.get());
    let e: Vec<[i64; 2]> = emitted
        .iter()
        .map(|&(x, y)| [i64::from(x) * k, i64::from(y) * k])
        .filter(|v| *v != [0, 0])
        .collect();
    let c: Vec<[i64; 2]> = captured
        .iter()
        .map(|m| [i64::from(m.dx), i64::from(m.dy)])
        .filter(|v| *v != [0, 0])
        .collect();
    let (se, sc) = (sum(&e), sum(&c));
    let edits = diff(&e, &c);
    Fidelity {
        emitted: e.len(),
        captured: c.len(),
        emitted_zero: emitted.len() - e.len(),
        captured_zero: captured.len() - c.len(),
        seq_lost: seq_lost(captured),
        sum_emitted: se.map(|s| to_i64(s / i128::from(k))),
        sum_captured: sc.map(to_i64),
        cumulative_error: [0, 1].map(|a| to_i64(sc[a] - se[a])),
        values_equal: e == c,
        scale_factor: scale_factor(&e, &c, edits.as_ref()),
        alignment: edits.map(|d| align(&e, &c, d)),
        fractional_events: c.iter().filter(|v| fractional(v, k)).count(),
        residue: sc.map(|s| to_i64(s % i128::from(k))),
    }
}

fn sum(v: &[[i64; 2]]) -> [i128; 2] {
    [0, 1].map(|a| v.iter().map(|p| i128::from(p[a])).sum())
}

fn to_i64(v: i128) -> i64 {
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn fractional(v: &[i64; 2], k: i64) -> bool {
    v[0] % k != 0 || v[1] % k != 0
}

/// Sequence numbers skipped between two consecutive events, across the u32
/// wrap. A step back (or of more than 2³¹) is not a hole.
fn skipped(w: &[Motion]) -> u32 {
    match w[1].seq.wrapping_sub(w[0].seq) {
        step @ 2..0x8000_0000 => step - 1,
        _ => 0,
    }
}

fn seq_lost(events: &[Motion]) -> u64 {
    events.windows(2).map(|w| u64::from(skipped(w))).sum()
}

fn scale_factor(e: &[[i64; 2]], c: &[[i64; 2]], edits: Option<&Edits>) -> [Option<f64>; 2] {
    // Most of them: a scaled stream also aligns a little, through chance.
    let aligned = edits.filter(|d| 2 * (e.len() - d.0.len()) > e.len().min(c.len()));
    let pairs = aligned
        .map(|d| pairs(d, e.len(), c.len()))
        .or_else(|| (e.len() == c.len()).then(|| (0..e.len()).map(|i| (i, i)).collect()));
    [0, 1].map(|axis| {
        let Some(pairs) = &pairs else {
            let net = sum(e)[axis];
            let path: i128 = e.iter().map(|v| i128::from(v[axis].abs())).sum();
            let steady = net != 0 && 2 * net.abs() >= path;
            return steady.then(|| sum(c)[axis] as f64 / net as f64);
        };
        let (mut ce, mut ee, mut cc) = (0.0, 0.0, 0.0);
        for &(i, j) in pairs {
            let (e, c) = (e[i][axis] as f64, c[j][axis] as f64);
            ce += c * e;
            ee += e * e;
            cc += c * c;
        }
        // Sums of integers: exactly 0 iff the axis never moved.
        (ee != 0.0 && ce * ce >= SCALE_MIN_R2 * ee * cc).then(|| ce / ee)
    })
}

/// The matched reports, and the changed ones: as many missing as extra between
/// two matches. `n` and `m` are the lengths of the streams.
fn pairs((missing, extra): &Edits, n: usize, m: usize) -> Vec<(usize, usize)> {
    let mut missing = missing.iter().peekable();
    let mut extra = extra.iter().peekable();
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    loop {
        let (i0, j0) = (i, j);
        while missing.next_if(|&&x| x == i).is_some() {
            i += 1;
        }
        while extra.next_if(|x| x.0 == j).is_some() {
            j += 1;
        }
        if i - i0 == j - j0 {
            out.extend((i0..i).zip(j0..j));
        }
        if i >= n || j >= m {
            return out;
        }
        out.push((i, j));
        (i, j) = (i + 1, j + 1);
    }
}

fn align(e: &[[i64; 2]], c: &[[i64; 2]], (mut missing, mut extra): Edits) -> Alignment {
    let matched = e.len() - missing.len();
    let (mut reordered, mut max_displacement) = (0, 0);
    missing.retain(|&i| {
        // `at` = the emitted place it arrived before; it moved past the
        // reports in between.
        let moved = |at: usize| if at > i { at - i - 1 } else { i - at };
        let found = extra
            .iter()
            .position(|&(j, at)| c[j] == e[i] && moved(at) <= MAX_REORDER);
        if let Some(p) = found {
            reordered += 1;
            max_displacement = max_displacement.max(moved(extra.remove(p).1));
        }
        found.is_none()
    });
    Alignment {
        matched,
        reordered,
        max_displacement,
        missing: missing.len(),
        extra: extra.len(),
    }
}

/// Indices of `a` missing from `b`, and indices of `b` extra to `a` with the
/// index of `a` they precede.
type Edits = (Vec<usize>, Vec<(usize, usize)>);

/// Shortest edit script from `a` to `b` (Myers 1986, greedy), `None` beyond
/// [`MAX_EDITS`].
fn diff(a: &[[i64; 2]], b: &[[i64; 2]]) -> Option<Edits> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (a.len() + b.len()).min(MAX_EDITS) as isize;
    // Whether the furthest path on diagonal k with d edits came from k + 1.
    let down = |row: &dyn Fn(isize) -> isize, k: isize, d: isize| {
        k == -d || (k != d && row(k - 1) < row(k + 1))
    };
    // v[k + max + 1] = furthest x on diagonal k = x − y.
    let mut v = vec![0isize; 2 * max as usize + 3];
    let at = |k: isize| (k + max + 1) as usize;
    // rows[d][k + d] = v after d edits.
    let mut rows: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max {
        for k in (-d..=d).step_by(2) {
            let mut x = if down(&|k| v[at(k)], k, d) {
                v[at(k + 1)]
            } else {
                v[at(k - 1)] + 1
            };
            while x < n && x - k < m && a[x as usize] == b[(x - k) as usize] {
                x += 1;
            }
            v[at(k)] = x;
            if k == n - m && x >= n {
                return Some(edits(&rows, n, m, d, down));
            }
        }
        rows.push(v[at(-d)..=at(d)].to_vec());
    }
    None
}

/// Walks the rows of [`diff`] back from `(n, m)`.
fn edits(
    rows: &[Vec<isize>],
    n: isize,
    m: isize,
    distance: isize,
    down: impl Fn(&dyn Fn(isize) -> isize, isize, isize) -> bool,
) -> Edits {
    let (mut missing, mut extra) = (Vec::new(), Vec::new());
    let mut k = n - m;
    for d in (1..=distance).rev() {
        let row = |k: isize| rows[(d - 1) as usize][(k + d - 1) as usize];
        if down(&row, k, d) {
            k += 1;
            let x = row(k);
            extra.push(((x - k) as usize, x as usize));
        } else {
            k -= 1;
            missing.push(row(k) as usize);
        }
    }
    missing.reverse();
    extra.reverse();
    (missing, extra)
}

// ----------------------------------------------- dual-source ratio test (E1)

/// Window length of the ratio test.
pub const WINDOW_NS: i64 = 500_000_000;
/// Distance between the starts of consecutive windows.
pub const HOP_NS: i64 = 100_000_000;
/// L1 path (counts) below which a window is too quiet to give a ratio.
pub const MIN_WINDOW_COUNTS: u32 = 100;
/// Fewer usable windows than this decide nothing.
pub const MIN_WINDOWS: usize = 10;
/// Less time than this in which both streams move (counted in steps of
/// [`HOP_NS`]) decides nothing: the streams then hardly overlap, and may not
/// even be the same device's.
pub const MIN_OVERLAP_NS: i64 = 1_000_000_000;
/// Largest lag of one stream behind the other that is not taken for a loss,
/// and how much of a stream's start and end the other may lack (captures do not
/// start and stop at the same instant).
pub const MAX_LATENCY_NS: i64 = 100_000_000;
/// Equal streams that lack events of each other at an end have the same lag at
/// both ends, within this. More may be a loss among equal values.
pub const LAG_TOLERANCE_NS: i64 = 5_000_000;
/// Motion is missing from a window that holds less than this share of what
/// the pooled ratio predicts, even with [`MAX_LATENCY_NS`] more at both ends.
pub const DROP_MAX_SHARE: f64 = 0.5;
/// Fastest window / slowest window needed to tell a constant scale from a
/// speed-dependent one.
pub const MIN_SPEED_RANGE: f64 = 2.0;
/// Ratios within this of 1 are equal sums.
pub const RATIO_TOLERANCE: f64 = 0.02;
/// Change of r over the observed speeds, relative to its mean, from which it
/// is speed-dependent...
pub const SPEED_MIN_CHANGE: f64 = 0.05;
/// ...if the regression on speed, or on its inverse (a gain that levels off),
/// also explains this share of its variance (window edges add scatter that does
/// not follow speed).
pub const SPEED_MIN_R2: f64 = 0.25;
/// Largest SD of r, relative to its mean, of a constant scale.
pub const SCALE_MAX_SD: f64 = 0.05;
/// Events at one end of a stream that the other may lack at most: ≥
/// [`MAX_LATENCY_NS`] at 8 kHz (stamps are untrusted).
const MAX_EDGE_EVENTS: usize = 1000;
/// Windows that the lag is taken from.
const LAG_WINDOWS: usize = 2000;

/// What the ratio test concludes about the tested stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The same events with the same values.
    Clean,
    /// r constant and not 1 (DPR, surface scale).
    ConstantScale,
    /// r changes with speed (acceleration).
    SpeedDependent,
    /// Equal sums in different events (coalesced or resampled; also values that
    /// are rounded with little effect on the sums).
    Coalesced,
    /// L1 events are missing: the tested stream is part of the L1 stream (also
    /// if it starts late or stops early), or motion is missing from a window.
    Drops,
    /// Too little (common) motion, motion the L1 stream lacks, too narrow a
    /// speed range, or none of the above.
    Inconclusive,
}

/// Result of [`ratio_test`]; speeds in L1 counts per ms.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RatioTest {
    pub verdict: Verdict,
    /// Windows used.
    pub windows: usize,
    /// Path length, in counts, that either stream has alone before the other's
    /// first event (zeros included) or after its last: by more than
    /// [`MAX_LATENCY_NS`], and not in its own first or last [`MAX_LATENCY_NS`].
    pub test_counts_outside: f64,
    pub l1_counts_outside: f64,
    /// Σ test / Σ L1 over all windows used.
    pub ratio: Option<f64>,
    /// Over the windows: unweighted mean of r and SD (n − 1).
    pub ratio_mean: Option<f64>,
    pub ratio_sd: Option<f64>,
    pub speed_min: Option<f64>,
    pub speed_max: Option<f64>,
    /// Regression of r on speed (the verdict also uses the one on 1 / speed);
    /// `None` below [`MIN_SPEED_RANGE`].
    pub slope_per_count_per_ms: Option<f64>,
    pub r2: Option<f64>,
    /// Slope × speed range / mean r: relative change of r over the speeds.
    pub relative_change: Option<f64>,
}

/// Dual-source ratio test (EXPERIMENT_PLAN.md E1) of `test` (values ×
/// `scale`) against `l1`, a `device_report` source (counts, scale 1), both in
/// `seq` order and on the session clock: r = Σ|Δ test| / Σ|Δ L1| over sliding
/// windows of the common time, regressed on L1 speed.
///
/// **The caller must pair simultaneous streams of the same device.** Nothing
/// here can tell: two mice moved at the same time give a verdict, and only
/// `Clean` shows by itself that they were one. Streams that move together for
/// less than [`MIN_OVERLAP_NS`] are inconclusive.
///
/// **Nor does it know what a recording lacks** (sequence holes, gaps): then
/// only `Clean` stands, as it compares every event, and any other verdict may
/// be the recording's doing.
///
/// |Δ| is |dx| + |dy|: coalescing then leaves r at 1 unless an axis reverses
/// within one coalesced event, while the Euclidean length would shrink most at
/// low speed and look like acceleration. A coalesced stream with much such
/// dither still reads as r slightly below 1. A sign flip does not show in r (see
/// [`Fidelity::scale_factor`]).
///
/// The windows are compared at the lag (up to [`MAX_LATENCY_NS`]) that fits the
/// streams best. The verdict uses, in this order:
/// - equal event sequences → clean. Either may have events of its own in its
///   first and last [`MAX_LATENCY_NS`], which nothing can then say anything
///   about, if the lag is the same at both ends ([`LAG_TOLERANCE_NS`]);
///   otherwise inconclusive, as a loss among equal values looks like that. One up
///   to an end of the recording is not seen if it is shorter than the tolerance,
///   or if the tested capture ended as much later (equal sequences);
/// - motion of [`MIN_WINDOW_COUNTS`] that only the tested stream has at an end
///   → inconclusive; that only L1 has → drops;
/// - equal but for other events in the first and last [`MAX_LATENCY_NS`] →
///   inconclusive;
/// - the tested sequence (without its first and last [`MAX_LATENCY_NS`])
///   contained in the L1 sequence → drops. (A path that shrinks reports of one
///   count to fewer reports of one count looks the same.);
/// - r following speed → speed-dependent; r steady and pooled r ≈ 1 →
///   coalesced; r steady → constant scale;
/// - r < 1 and motion missing from a window → drops.
///
/// A lag beyond [`MAX_LATENCY_NS`] may read as drops, and one that varies
/// scatters r: then a scale or coalescing is inconclusive.
pub fn ratio_test(test: &[Motion], scale: ValueScale, l1: &[Motion]) -> RatioTest {
    let k = i64::from(scale.get());
    let (test, l1) = (Path::new(test, 1), Path::new(l1, k));
    let mut out = RatioTest {
        verdict: Verdict::Inconclusive,
        windows: 0,
        test_counts_outside: 0.0,
        l1_counts_outside: 0.0,
        ratio: None,
        ratio_mean: None,
        ratio_sd: None,
        speed_min: None,
        speed_max: None,
        slope_per_count_per_ms: None,
        r2: None,
        relative_change: None,
    };
    let (Some(test_span), Some(l1_span)) = (test.span(), l1.span()) else {
        return out;
    };
    if test_span.0.max(l1_span.0) > test_span.1.min(l1_span.1) {
        return out;
    }
    let slack = i128::from(MAX_LATENCY_NS);
    let (window, hop) = (i128::from(WINDOW_NS), i128::from(HOP_NS));
    let outside = |p: &Path, other: &Path| {
        let before = p.length(p.seen.0 + slack, other.seen.0 - slack);
        before + p.length(other.seen.1 + slack, p.seen.1 - slack)
    };
    let (test_outside, l1_outside) = (outside(&test, &l1), outside(&l1, &test));
    out.test_counts_outside = test_outside as f64 / k as f64;
    out.l1_counts_outside = l1_outside as f64 / k as f64;

    // The common time (on the L1 stream's clock) at a lag, less `margin`, and
    // the windows in it that are not too quiet.
    let enough = u128::from(MIN_WINDOW_COUNTS) * k as u128;
    let common = |lag: i128, margin: i128| {
        let from = l1_span.0.max(test_span.0 - lag) + margin;
        (from, l1_span.1.min(test_span.1 - lag) - margin)
    };
    let starts = |(from, to): (i128, i128)| {
        let (mut starts, mut s) = (Vec::new(), from);
        while s + window <= to {
            let (a, b) = (l1.index(s), l1.index(s + window));
            if a == b {
                // Jump to the first window that holds the next L1 event (`to`
                // is not after the last one, so there is one): stamps are
                // untrusted and may be centuries apart.
                s += ((l1.t[b] - s - window) / hop + 1) * hop;
                continue;
            }
            if l1.length(s, s + window) >= enough {
                starts.push(s);
            }
            s += hop;
        }
        starts
    };
    let lag = best_lag(&test, &l1, &starts(common(0, slack)));
    let (from, to) = common(lag, 0);

    let mut points: Vec<(f64, f64)> = Vec::new();
    let (mut sum_test, mut sum_l1) = (0u128, 0u128);
    let (mut overlap, mut lowest) = (0, f64::INFINITY);
    for s in starts((from, to)) {
        let in_test = |a: i128, b: i128| test.length(a + lag, b + lag);
        let (w_test, w_l1) = (in_test(s, s + window), l1.length(s, s + window));
        let counts = w_l1 as f64 / k as f64;
        let speed = counts / (WINDOW_NS as f64 / 1e6);
        points.push((speed, w_test as f64 / w_l1 as f64));
        sum_test += w_test;
        sum_l1 += w_l1;
        // The steps at the windows' starts do not overlap.
        if in_test(s, s + hop) > 0 && l1.length(s, s + hop) > 0 {
            overlap += HOP_NS;
        }
        // A late stream's motion is cut off at the end.
        if s + window + slack <= to {
            let reach = in_test(s - slack, s + window + slack);
            lowest = lowest.min(reach as f64 / w_l1 as f64);
        }
    }
    out.windows = points.len();
    if points.is_empty() {
        return out;
    }

    let (mean, sd) = mean_sd(points.iter().map(|p| p.1));
    let slowest = points.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let fastest = points.iter().map(|p| p.0).fold(0.0, f64::max);
    let ratio = sum_test as f64 / sum_l1 as f64;
    out.ratio = Some(ratio);
    out.ratio_mean = Some(mean);
    out.ratio_sd = (points.len() > 1).then_some(sd);
    out.speed_min = Some(slowest);
    out.speed_max = Some(fastest);
    let wide = fastest >= MIN_SPEED_RANGE * slowest;
    if let Some(line) = regress(&points).filter(|_| wide) {
        out.slope_per_count_per_ms = Some(line.slope);
        out.r2 = Some(line.r2);
        // A stream silent in every window has no mean to relate to.
        out.relative_change = (mean > 0.0).then(|| line.slope * (fastest - slowest) / mean);
    }
    if points.len() < MIN_WINDOWS || overlap < MIN_OVERLAP_NS {
        return out;
    }

    // A gain that levels off is nearly linear in 1 / speed.
    let inverse: Vec<_> = points.iter().map(|p| (1.0 / p.0, p.1)).collect();
    let follows_speed = [
        (&points, fastest - slowest),
        (&inverse, 1.0 / slowest - 1.0 / fastest),
    ]
    .into_iter()
    .any(|(points, range)| {
        wide && regress(points).is_some_and(|l| {
            l.r2 >= SPEED_MIN_R2 && (l.slope * range).abs() >= SPEED_MIN_CHANGE * mean
        })
    });
    out.verdict = match aligned(&test, &l1) {
        Some(true) => Verdict::Clean,
        Some(false) => Verdict::Inconclusive,
        None if test_outside >= enough => Verdict::Inconclusive,
        None if l1_outside >= enough => Verdict::Drops,
        None if edges_differ(&test, &l1) => Verdict::Inconclusive,
        None if contained(&test, &l1) => Verdict::Drops,
        None if follows_speed => Verdict::SpeedDependent,
        None if !wide => Verdict::Inconclusive,
        None if sd <= SCALE_MAX_SD * mean => {
            if (ratio - 1.0).abs() <= RATIO_TOLERANCE {
                Verdict::Coalesced
            } else {
                Verdict::ConstantScale
            }
        }
        None if ratio < 1.0 && lowest < DROP_MAX_SHARE * ratio => Verdict::Drops,
        None => Verdict::Inconclusive,
    };
    out
}

/// Mean and SD (n − 1).
fn mean_sd(v: impl ExactSizeIterator<Item = f64> + Clone) -> (f64, f64) {
    let n = v.len() as f64;
    let mean = v.clone().sum::<f64>() / n;
    let ss: f64 = v.map(|x| (x - mean) * (x - mean)).sum();
    (mean, (ss / (n - 1.0).max(1.0)).sqrt())
}

/// By how much (whole ms, up to [`MAX_LATENCY_NS`]) the tested stream is late:
/// where the changes of its speed fit those of the L1 stream best, over a sample
/// of the windows that start at `starts`; 0 if they fit nowhere. (Changes, and
/// not speeds, so that neither a trend nor a gain curve shifts it.)
fn best_lag(test: &Path, l1: &Path, starts: &[i128]) -> i128 {
    let half = i128::from(HOP_NS / 2);
    let change = |p: &Path, t: i128| {
        let (a, b) = (p.length(t, t + half), p.length(t + half, t + 2 * half));
        b as f64 - a as f64
    };
    // Every 10 ms: steps of 50 are three 60 Hz frames, always at one phase.
    let dense = |&s: &i128| (0..10).map(move |i| s + i * 10_000_000);
    let step = starts.len().div_ceil(LAG_WINDOWS).max(1);
    let at = starts.iter().step_by(step).flat_map(dense);
    let sample: Vec<_> = at.map(|t| (t, change(l1, t))).collect();
    let fit = |lag: i128| -> f64 {
        let products = sample.iter().map(|&(t, c)| change(test, t + lag) * c);
        products.sum()
    };
    let ms = 1_000_000;
    let mut best = (fit(0).max(0.0), 0);
    for i in 1..=i128::from(MAX_LATENCY_NS) / ms {
        for lag in [i * ms, -i * ms] {
            let x = fit(lag);
            if x > best.0 {
                best = (x, lag);
            }
        }
    }
    best.1
}

/// The non-zero events of a stream by time.
struct Path {
    /// First and last event, zeros included.
    seen: (i128, i128),
    t: Vec<i128>,
    v: Vec<[i64; 2]>,
    /// `cum[i]` = Σ |dx| + |dy| of the first i events.
    cum: Vec<u128>,
}

impl Path {
    /// Values × `k`.
    fn new(events: &[Motion], k: i64) -> Path {
        let mut p: Vec<(i128, [i64; 2])> = events
            .iter()
            .filter(|m| m.dx != 0 || m.dy != 0)
            .map(|m| {
                let v = [i64::from(m.dx) * k, i64::from(m.dy) * k];
                (i128::from(m.t_ns.0), v)
            })
            .collect();
        // Stable: events of one batch keep their order. A recorded stream is
        // sorted already; an imported one may not be.
        p.sort_by_key(|e| e.0);
        let mut cum = vec![0u128];
        for &(_, v) in &p {
            let len = v[0].unsigned_abs() + v[1].unsigned_abs(); // ≤ 2^42
            cum.push(cum[cum.len() - 1] + u128::from(len));
        }
        let (t, v) = p.into_iter().unzip();
        let stamps = events.iter().map(|m| i128::from(m.t_ns.0));
        let seen = (stamps.clone().min().unwrap_or(0), stamps.max().unwrap_or(0));
        Path { seen, t, v, cum }
    }

    fn span(&self) -> Option<(i128, i128)> {
        Some((*self.t.first()?, *self.t.last()?))
    }

    /// Index of the first event at or after `t`.
    fn index(&self, t: i128) -> usize {
        self.t.partition_point(|&e| e < t)
    }

    /// Path length in `[from, to)`; 0 if that is empty.
    fn length(&self, from: i128, to: i128) -> u128 {
        self.cum[self.index(to)].saturating_sub(self.cum[self.index(from)])
    }

    /// Indices of the first event after the first [`MAX_LATENCY_NS`], and of the
    /// first one in the last [`MAX_LATENCY_NS`]. Not of an empty path.
    fn edges(&self) -> (usize, usize) {
        let slack = i128::from(MAX_LATENCY_NS);
        let n = self.t.len();
        (
            self.index(self.t[0] + slack),
            self.index(self.t[n - 1] - slack),
        )
    }
}

/// Whether the sequences of two (not empty) paths are equal but for events that
/// only one has within [`MAX_LATENCY_NS`] of its first or last; then, whether
/// the lag is the same at both ends of what is equal. Always true of wholly
/// equal sequences.
fn aligned(a: &Path, b: &Path) -> Option<bool> {
    if a.v == b.v {
        return Some(true);
    }
    let mut found = None;
    for (x, y) in [(a, b), (b, a)] {
        let ((head, x_tail), (_, y_tail)) = (x.edges(), y.edges());
        for i in 0..=head.min(MAX_EDGE_EVENTS) {
            let n = (x.v.len() - i).min(y.v.len());
            let (left_x, left_y) = (x.v.len() - i - n, y.v.len() - n);
            let ends = i + n >= x_tail && n >= y_tail && left_x.max(left_y) <= MAX_EDGE_EVENTS;
            if n == 0 || !ends || x.v[i..i + n] != y.v[..n] {
                continue;
            }
            let lag = |j: usize| x.t[i + j] - y.t[j];
            if (lag(n - 1) - lag(0)).abs() <= i128::from(LAG_TOLERANCE_NS) {
                return Some(true);
            }
            found = Some(false);
        }
    }
    found
}

/// Whether the tested sequence, without its first and last [`MAX_LATENCY_NS`], is
/// a block of `l1` that leaves out no more at either end than that and the same
/// again (the captures did not start and stop together).
fn edges_differ(test: &Path, l1: &Path) -> bool {
    let (from, to) = test.edges();
    let inner = test.v.get(from..to).unwrap_or_default();
    let (slack, n) = (2 * i128::from(MAX_LATENCY_NS), l1.t.len());
    let head = l1.index(l1.t[0] + slack).min(2 * MAX_EDGE_EVENTS);
    let tail = l1.index(l1.t[n - 1] - slack);
    let tail = tail.max(n.saturating_sub(2 * MAX_EDGE_EVENTS));
    let block = |i: usize| i + inner.len() >= tail && l1.v[i..].starts_with(inner);
    !inner.is_empty() && (0..=head).any(block)
}

/// Whether the tested sequence, without its first and last [`MAX_LATENCY_NS`],
/// is a subsequence of `l1`.
fn contained(test: &Path, l1: &Path) -> bool {
    let (from, to) = test.edges();
    let inner = test.v.get(from..to).unwrap_or_default();
    let mut rest = l1.v.iter();
    !inner.is_empty() && inner.iter().all(|v| rest.any(|w| w == v))
}

// -------------------------------------------------- quantisation fingerprints

/// Distinct stamps needed before their common unit means anything.
pub const MIN_STAMPS: usize = 20;

/// Traces that processing leaves in values and stamps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fingerprints {
    pub events: usize,
    /// Events with a value that is not a whole number of units: from an
    /// integer source, the stream was scaled.
    pub fractional_events: usize,
    /// Different source stamps.
    pub stamps: usize,
    /// Of those, multiples of 1 µs and of 1 ms (µs stamps ≡ 0 mod 1000).
    pub multiples_of_1us: usize,
    pub multiples_of_1ms: usize,
    /// Unit the source stamps come in: 1 000 000 (a millisecond source), 1000
    /// or 1 ns. `None` below [`MIN_STAMPS`].
    pub stamp_unit_ns: Option<i64>,
}

/// Fingerprints of one source's events (values × `scale`).
pub fn fingerprints(events: &[Motion], scale: ValueScale) -> Fingerprints {
    let k = i64::from(scale.get());
    let mut stamps: Vec<i64> = events
        .iter()
        .filter_map(|m| m.src_ts_ns)
        .map(|t| t.0)
        .collect();
    stamps.sort_unstable();
    stamps.dedup();
    let multiples = |unit: i64| stamps.iter().filter(|&t| t % unit == 0).count();
    let n = stamps.len();
    let (us, ms) = (multiples(1_000), multiples(1_000_000));
    Fingerprints {
        events: events.len(),
        fractional_events: events
            .iter()
            .filter(|m| fractional(&[m.dx.into(), m.dy.into()], k))
            .count(),
        stamps: n,
        multiples_of_1us: us,
        multiples_of_1ms: ms,
        stamp_unit_ns: (n >= MIN_STAMPS).then_some(if ms == n {
            1_000_000
        } else if us == n {
            1_000
        } else {
            1
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn near(a: Option<f64>, b: f64, tol: f64) {
        let a = a.expect("a value");
        assert!((a - b).abs() <= tol, "{a} is not {b} ± {tol}");
    }

    /// Bins that are not empty.
    fn bins(s: &Steps) -> Vec<(usize, usize)> {
        let all = s.histogram.iter().copied().enumerate();
        all.filter(|b| b.1 > 0).collect()
    }

    fn pairs(v: &[(i64, i64)]) -> ClockStats {
        let p: Vec<_> = v.iter().map(|&(s, t)| (Nanos(s), Nanos(t))).collect();
        ClockStats::from_pairs(&p)
    }

    #[test]
    fn clock_guards() {
        for v in [&[][..], &[(7, 9)]] {
            let c = pairs(v);
            let src = c.src.as_ref().expect("pairs have source stamps");
            for s in [&c.receipt, src] {
                assert_eq!((s.resolution_ns, s.longest_pause_ns), (None, None));
                assert!(bins(s).is_empty());
            }
            assert_eq!((c.n, c.drift_ppm, c.residual_sd_ns), (v.len(), None, None));
        }
        // All equal: monotonic, no resolution, no line.
        let c = pairs(&[(5, 8); 4]);
        assert_eq!(bins(&c.receipt), [(1, 3)]);
        assert_eq!(
            (c.receipt.resolution_ns, c.receipt.non_monotonic),
            (None, 0)
        );
        assert_eq!((c.drift_ppm, c.residual_sd_ns), (None, None));
        // Two points make a line but no residual.
        let c = pairs(&[(0, 0), (1_000_100, MS)]);
        near(c.drift_ppm, 100.0, 1e-9);
        assert_eq!(c.residual_sd_ns, None);
        let c = ClockStats::from_receipt(&[Nanos(3), Nanos(10)]);
        assert_eq!((c.n, c.receipt.resolution_ns, c.src), (2, Some(7), None));
    }

    #[test]
    fn clock_steps() {
        // Δ: 0.125 ms, 1 ms, 0, −0.4 ms, 3 ms, 2 s.
        let t = [
            0,
            125_000,
            1_125_000,
            1_125_000,
            725_000,
            3_725_000,
            2_003_725_000,
        ];
        let c = ClockStats::from_receipt(&t.map(Nanos));
        assert_eq!(c.receipt.resolution_ns, Some(125_000));
        assert_eq!(c.receipt.longest_pause_ns, Some(2_000_000_000));
        assert_eq!(c.receipt.non_monotonic, 1);
        // 125 µs ∈ [100, 150) µs: edges[5]; 1 ms ∈ [0.8, 1.2): edges[11];
        // 3 ms ∈ [2.4, 3.2): edges[14]; 2 s: the last.
        assert_eq!(
            bins(&c.receipt),
            [(0, 1), (1, 1), (6, 1), (12, 1), (15, 1), (23, 1)]
        );
        assert!(DELTA_EDGES_NS.is_sorted());
        // The extremes saturate instead of overflowing.
        let c = ClockStats::from_receipt(&[i64::MIN, i64::MAX, i64::MIN].map(Nanos));
        assert_eq!(c.receipt.longest_pause_ns, Some(i64::MAX));
        assert_eq!(bins(&c.receipt), [(0, 1), (23, 1)]);
    }

    #[test]
    fn clock_drift() {
        // A domain 1e18 ns away gaining 50 ns per ms: 50 ppm, exactly linear.
        let v: Vec<_> = (0..1000)
            .map(|i| (1_000_000_000_000_000_000 + i * 1_000_050, i * MS))
            .collect();
        let c = pairs(&v);
        near(c.drift_ppm, 50.0, 1e-9);
        near(c.residual_sd_ns, 0.0, 1e-3);
        // A millisecond source on a 0.5 ms clock, losing nothing overall.
        let v: Vec<_> = (0..1001).map(|i| (i / 2 * MS, i * MS / 2)).collect();
        let c = pairs(&v);
        assert_eq!(c.src.as_ref().unwrap().resolution_ns, Some(MS));
        assert_eq!(bins(c.src.as_ref().unwrap()), [(1, 500), (12, 500)]);
        // src − t alternates 0, −0.5 ms: SD 0.25 ms about its mean.
        near(c.residual_sd_ns, 250_000.0, 500.0);
        // y = +100, −100, −100, +100: slope 0, SSR 4·100², SD √(40000 / 2).
        let c = pairs(&[
            (100, 0),
            (MS - 100, MS),
            (2 * MS - 100, 2 * MS),
            (3 * MS + 100, 3 * MS),
        ]);
        near(c.drift_ppm, 0.0, 1e-9);
        near(c.residual_sd_ns, 141.421_356_237, 1e-6);
        // The full range neither overflows nor turns non-finite.
        let c = pairs(&[(i64::MAX, i64::MIN), (0, 0), (i64::MIN, i64::MAX)]);
        near(c.drift_ppm, -2e6, 1e-3);
        assert!(c.residual_sd_ns.unwrap().is_finite());
    }

    /// Motion with `seq` from `first_seq` and t = index × 1 ms.
    fn stream(v: &[(i32, i32)], first_seq: u32) -> Vec<Motion> {
        let events = v.iter().enumerate().map(|(i, &(dx, dy))| Motion {
            t_ns: Nanos(i as i64 * MS),
            src_ts_ns: None,
            dx,
            dy,
            seq: first_seq.wrapping_add(i as u32),
            source: 0,
            flags: 0,
        });
        events.collect()
    }

    fn scaled(v: &[(i32, i32)], k: i32) -> Vec<(i32, i32)> {
        v.iter().map(|&(x, y)| (x * k, y * k)).collect()
    }

    /// Different non-zero reports.
    fn pattern(n: i32) -> Vec<(i32, i32)> {
        (0..n).map(|i| (i + 1, -2 * i - 1)).collect()
    }

    fn alignment(
        matched: usize,
        reordered: usize,
        max: usize,
        missing: usize,
        extra: usize,
    ) -> Option<Alignment> {
        Some(Alignment {
            matched,
            reordered,
            max_displacement: max,
            missing,
            extra,
        })
    }

    #[test]
    fn fidelity_exact() {
        // Zero reports on either side do not matter; the seq wraps.
        let e = [
            (1, 0),
            (0, 0),
            (-127, 127),
            (i32::MAX / 1024, i32::MIN / 1024),
        ];
        let mut c = scaled(&[e[0], e[2], e[3]], 1024);
        c.push((0, 0));
        let f = fidelity(&e, &stream(&c, u32::MAX - 1), ValueScale::X1024);
        assert_eq!((f.emitted, f.captured), (3, 3));
        assert_eq!((f.emitted_zero, f.captured_zero, f.seq_lost), (1, 1, 0));
        assert!(f.values_equal);
        assert_eq!(f.alignment, alignment(3, 0, 0, 0, 0));
        assert_eq!(f.sum_emitted, [2_097_025, -2_097_025]);
        assert_eq!(f.sum_captured, [2_097_025 * 1024, -2_097_025 * 1024]);
        assert_eq!((f.cumulative_error, f.residue), ([0, 0], [0, 0]));
        assert_eq!(f.fractional_events, 0);
        near(f.scale_factor[0], 1.0, 1e-12);
        near(f.scale_factor[1], 1.0, 1e-12);
    }

    #[test]
    fn fidelity_empty_and_one() {
        let f = fidelity(&[], &[], ValueScale::X1);
        assert!(f.values_equal);
        assert_eq!(f.alignment, alignment(0, 0, 0, 0, 0));
        assert_eq!(f.scale_factor, [None, None]);
        let f = fidelity(&[(3, 0)], &[], ValueScale::X256);
        assert!(!f.values_equal);
        assert_eq!(f.alignment, alignment(0, 0, 0, 1, 0));
        assert_eq!(f.cumulative_error, [-768, 0]);
        near(f.scale_factor[0], 0.0, 0.0);
        assert_eq!(f.scale_factor[1], None);
        let f = fidelity(&[], &stream(&[(0, -4)], 0), ValueScale::X1);
        assert_eq!(f.alignment, alignment(0, 0, 0, 0, 1));
        assert_eq!(
            (f.cumulative_error, f.scale_factor),
            ([0, -4], [None, None])
        );
    }

    #[test]
    fn fidelity_missing_extra_changed() {
        let e = pattern(100);
        // Reports 40–59 lost by the path: no hole in seq.
        let mut c = e.clone();
        c.drain(40..60);
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        assert_eq!(f.alignment, alignment(80, 0, 0, 20, 0));
        // Σ_{i=40}^{59} (i + 1) = 1010; Σ (2 i + 1) = 2000.
        assert_eq!(f.cumulative_error, [-1010, 2000]);
        assert_eq!(f.seq_lost, 0);
        // The same loss in KineForge's ring leaves a hole, across the wrap.
        let mut m = stream(&e, u32::MAX - 49);
        m.drain(40..60);
        let f = fidelity(&e, &m, ValueScale::X1);
        assert_eq!((f.seq_lost, f.alignment), (20, alignment(80, 0, 0, 20, 0)));
        // One invented, one changed (= one missing, one extra).
        let mut c = e.clone();
        c.insert(10, (500, 500));
        c[70].0 += 1;
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        assert_eq!(f.alignment, alignment(99, 0, 0, 1, 2));
        assert!(!f.values_equal);
        // A step back in seq is not a hole.
        let mut m = stream(&e, 0);
        m[50].seq = 3;
        assert_eq!(fidelity(&e, &m, ValueScale::X1).seq_lost, 47);
    }

    #[test]
    fn fidelity_reordered() {
        let e = pattern(100);
        let mut c = e.clone();
        c.swap(20, 21);
        let moved = c.remove(50);
        c.insert(55, moved); // past 5 reports
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        assert_eq!(f.alignment, alignment(98, 2, 5, 0, 0));
        assert_eq!(f.cumulative_error, [0, 0]);
        assert!(!f.values_equal);
        // Earlier, at the limit; then one place too far.
        for (to, want) in [
            (50 - MAX_REORDER, alignment(99, 1, MAX_REORDER, 0, 0)),
            (49 - MAX_REORDER, alignment(99, 0, 0, 1, 1)),
        ] {
            let mut c = e.clone();
            let moved = c.remove(50);
            c.insert(to, moved);
            let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
            assert_eq!(f.alignment, want);
        }
    }

    #[test]
    fn fidelity_scaled() {
        // × 1.25 on x, × −0.5 on y, in 1/1024 units: 1280 and −512 per count.
        let e: Vec<_> = (1..=2000).map(|i| (i % 7 - 3, 2 * (i % 5) + 1)).collect();
        let c: Vec<_> = e.iter().map(|&(x, y)| (x * 1280, y * -512)).collect();
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1024);
        near(f.scale_factor[0], 1.25, 1e-12);
        near(f.scale_factor[1], -0.5, 1e-12);
        // Every y is odd, so every event has half a unit on y.
        assert_eq!(f.fractional_events, 2000);
        // Σ y = 2000 · 5 = 10 000 counts → −5000 units: nothing left over.
        // Σ x = 285 · 0 + (1 + 2 + … of the last 5: i % 7 − 3 = −2 … 2) = 0.
        assert_eq!((f.sum_emitted, f.residue), ([0, 10_000], [0, 0]));
        // No report keeps its value: too far apart to align.
        assert_eq!(f.alignment, None);
        assert!(!f.values_equal);
        // One count at 1.25: a quarter left over, toward zero for −1.25.
        for s in [1, -1] {
            let f = fidelity(&[(s, 0)], &stream(&[(1280 * s, 0)], 0), ValueScale::X1024);
            assert_eq!(f.residue, [256 * i64::from(s), 0]);
            assert_eq!(f.cumulative_error, [256 * i64::from(s), 0]);
            assert_eq!(f.fractional_events, 1);
        }
    }

    #[test]
    fn fidelity_coalesced_and_extreme() {
        let e = pattern(10);
        let c: Vec<_> = e
            .chunks(2)
            .map(|p| (p[0].0 + p[1].0, p[0].1 + p[1].1))
            .collect();
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        assert_eq!((f.emitted, f.captured), (10, 5));
        assert_eq!(f.cumulative_error, [0, 0]);
        near(f.scale_factor[0], 1.0, 1e-12);
        near(f.scale_factor[1], 1.0, 1e-12);
        // Extreme values at the largest scale do not overflow.
        let e = [(i32::MIN, i32::MAX); 3];
        let f = fidelity(&e, &stream(&e, 0), ValueScale::X1024);
        assert_eq!(f.sum_emitted[0], 3 * i64::from(i32::MIN));
        assert_eq!(f.cumulative_error[0], -1023 * 3 * i64::from(i32::MIN));
        near(f.scale_factor[0], 1.0 / 1024.0, 1e-15);
    }

    /// 0 ≤ values < `below`, the same on every run.
    fn random(below: u32) -> impl FnMut() -> i32 {
        let mut x = 0x2545_F491u32;
        move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x % below) as i32
        }
    }

    /// A random walk: the net sums are small against the reports.
    fn walk(n: usize) -> Vec<(i32, i32)> {
        let mut r = random(41);
        let mut step = || (r() - 20, r() - 20);
        std::iter::repeat_with(&mut step)
            .filter(|&v| v != (0, 0))
            .take(n)
            .collect()
    }

    #[test]
    fn scale_factor_pairs_the_reports() {
        let e = walk(2000);
        let factors = |c: &[(i32, i32)]| {
            let f = fidelity(&e, &stream(c, 0), ValueScale::X1);
            (f.scale_factor, f.alignment)
        };
        // One report lost: neither shifts the pairs nor enters as a bias.
        let mut lost = e.clone();
        lost.remove(300);
        let (f, a) = factors(&lost);
        assert_eq!((f, a), ([Some(1.0); 2], alignment(1999, 0, 0, 1, 0)));
        // One lost, one invented elsewhere: equally many reports.
        let mut both = lost.clone();
        both.insert(1700, (500, 500));
        let (f, a) = factors(&both);
        assert_eq!((f, a), ([Some(1.0); 2], alignment(1999, 0, 0, 1, 1)));
        // Most reports lost, but all that arrived are exact.
        let few: Vec<_> = e.iter().copied().step_by(3).collect();
        let f = fidelity(&e[..1200], &stream(&few[..400], 0), ValueScale::X1);
        assert_eq!(f.scale_factor, [Some(1.0); 2]);
        // A path that doubles one report in five is not 1.
        let some = (0..).zip(&e).map(|(i, &(x, y))| {
            let k = if i % 5 == 0 { 2 } else { 1 };
            (x * k, y * k)
        });
        let some: Vec<_> = some.collect();
        near(factors(&some).0[0], 1.2, 0.05);
        // A scaled stream, in order; short enough to align through chance.
        let short: Vec<_> = (0..500).map(|i| (1 + i % 7, -(1 + i % 5))).collect();
        let f = fidelity(&short, &stream(&scaled(&short, 2), 0), ValueScale::X1);
        assert!(f.alignment.is_some_and(|a| a.matched > 0));
        assert_eq!(f.scale_factor, [Some(2.0); 2]);
        assert_eq!(factors(&scaled(&e, 2)).0, [Some(2.0); 2]);
        // Scaled with a loss: nothing pairs the reports, and their sums
        // cancel. None rather than a wrong factor, with equal counts too.
        for c in [&lost, &both] {
            let (f, a) = factors(&scaled(c, 2));
            assert!(a.is_none_or(|a| a.matched < 1000));
            assert_eq!(f, [None; 2]);
        }
        // Without cancelling sums the ratio stands, off by the share lost.
        let e = scaled(&pattern(2000), 3);
        let mut c = scaled(&e, 2);
        c.remove(1000);
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        near(f.scale_factor[0], 2.0, 2.0 * 2.0 / 2000.0);
        // A silent axis is a factor of 0.
        let e = walk(50);
        let c: Vec<_> = e.iter().map(|&(x, _)| (2 * x, 0)).collect();
        let c: Vec<_> = c.into_iter().filter(|&v| v != (0, 0)).collect();
        let e: Vec<_> = e.into_iter().filter(|&(x, _)| x != 0).collect();
        let f = fidelity(&e, &stream(&c, 0), ValueScale::X1);
        assert_eq!(f.scale_factor, [Some(2.0), Some(0.0)]);
    }

    /// Every pair of sequences over {a, b} of up to 5 reports: the script has
    /// the length the LCS gives and turns one into the other.
    #[test]
    fn diff_is_shortest_and_valid() {
        let seqs: Vec<Vec<[i64; 2]>> = (0..6u32)
            .flat_map(|n| (0..1u32 << n).map(move |bits| (n, bits)))
            .map(|(n, bits)| (0..n).map(|i| [i64::from(bits >> i & 1), 1]).collect())
            .collect();
        for a in &seqs {
            for b in &seqs {
                let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
                for i in 0..a.len() {
                    for j in 0..b.len() {
                        lcs[i + 1][j + 1] = if a[i] == b[j] {
                            lcs[i][j] + 1
                        } else {
                            lcs[i][j + 1].max(lcs[i + 1][j])
                        };
                    }
                }
                let (missing, extra) = diff(a, b).expect("short");
                let common = lcs[a.len()][b.len()];
                assert_eq!(a.len() - missing.len(), common);
                assert_eq!(b.len() - extra.len(), common);
                let mut built = Vec::new();
                for i in 0..=a.len() {
                    let here = extra.iter().filter(|x| x.1 == i);
                    built.extend(here.map(|x| b[x.0]));
                    if i < a.len() && !missing.contains(&i) {
                        built.push(a[i]);
                    }
                }
                assert_eq!(&built, b);
            }
        }
    }

    /// 12 s at 1 kHz, one plateau of 1 … 12 counts per report per second;
    /// the direction alternates between +x and −y every 50 reports.
    fn motion_1khz() -> Vec<Motion> {
        let v: Vec<_> = (0..12_000)
            .map(|i| {
                let d = 1 + i / 1000;
                if i / 50 % 2 == 0 { (d, 0) } else { (0, -d) }
            })
            .collect();
        stream(&v, 0)
    }

    /// `f` on every event, later by `delay_ns`.
    fn processed(l1: &[Motion], delay_ns: i64, f: impl Fn(i32) -> i32) -> Vec<Motion> {
        let shift = |m: &Motion| Motion {
            t_ns: Nanos(m.t_ns.0 + delay_ns),
            dx: f(m.dx),
            dy: f(m.dy),
            ..*m
        };
        l1.iter().map(shift).collect()
    }

    /// Contiguous sequence numbers: what the path lost is not a hole in what
    /// was recorded from it.
    fn renumbered(events: impl IntoIterator<Item = Motion>) -> Vec<Motion> {
        let events = (0..).zip(events);
        events.map(|(seq, m)| Motion { seq, ..m }).collect()
    }

    /// Groups of 16 reports summed, stamped with the last one.
    fn coalesced(l1: &[Motion], f: impl Fn(i32) -> i32) -> Vec<Motion> {
        let group = |g: &[Motion]| Motion {
            dx: f(g.iter().map(|m| m.dx).sum()),
            dy: f(g.iter().map(|m| m.dy).sum()),
            ..g[g.len() - 1]
        };
        renumbered(l1.chunks(16).map(group))
    }

    #[test]
    fn ratio_clean() {
        let l1 = motion_1khz();
        // A different scale and 2 ms of latency.
        let test = processed(&l1, 2 * MS, |v| v * 1024);
        let r = ratio_test(&test, ValueScale::X1024, &l1);
        assert_eq!(r.verdict, Verdict::Clean, "{r:?}");
        // Common time 2 … 11 999 ms: starts 2, 102, … ≤ 11 499 ms.
        assert_eq!(r.windows, 115);
        near(r.ratio, 1.0, 0.01);
        near(r.speed_min, 1.0, 0.01);
        near(r.speed_max, 12.0, 0.01);
        // The captures started and ended a little apart.
        let r = ratio_test(&test[50..11_950], ValueScale::X1024, &l1);
        assert_eq!(r.verdict, Verdict::Clean, "{r:?}");
        let r = ratio_test(&test, ValueScale::X1024, &l1[50..11_950]);
        assert_eq!(r.verdict, Verdict::Clean, "{r:?}");
        // Identical stamps and values: exactly 1.
        let r = ratio_test(&l1, ValueScale::X1, &l1);
        assert_eq!(r.ratio, Some(1.0));
        assert_eq!((r.ratio_sd, r.relative_change), (Some(0.0), Some(0.0)));
    }

    #[test]
    fn ratio_constant_scale() {
        let l1 = motion_1khz();
        for (k, want) in [(1280, 1.25), (512, 0.5), (-2048, 2.0)] {
            let test = processed(&l1, MS, |v| v * k);
            let r = ratio_test(&test, ValueScale::X1024, &l1);
            assert_eq!(r.verdict, Verdict::ConstantScale, "{r:?}");
            near(r.ratio, want, 0.01);
        }
        // Scaled and coalesced is still a constant scale.
        let r = ratio_test(&coalesced(&l1, |v| v * 1536), ValueScale::X1024, &l1);
        assert_eq!(r.verdict, Verdict::ConstantScale, "{r:?}");
        near(r.ratio, 1.5, 0.01);
    }

    #[test]
    fn ratio_speed_dependent() {
        let l1 = motion_1khz();
        // r = 1 + speed / 10.
        let test = processed(&l1, MS, |v| v * (10 + v.abs()) * 100);
        let mut r = ratio_test(&test, ValueScale::X1, &l1);
        assert_eq!(r.verdict, Verdict::SpeedDependent, "{r:?}");
        near(r.slope_per_count_per_ms, 100.0, 2.0);
        // Deceleration: r = 1.2 − speed / 20.
        let test = processed(&l1, MS, |v| v * (24 - v.abs()) * 51);
        r = ratio_test(&test, ValueScale::X1024, &l1);
        assert_eq!(r.verdict, Verdict::SpeedDependent, "{r:?}");
        near(r.slope_per_count_per_ms, -51.0 / 1024.0, 1e-3);
    }

    #[test]
    fn ratio_coalesced() {
        let l1 = motion_1khz();
        let test = coalesced(&l1, |v| v);
        let r = ratio_test(&test, ValueScale::X1, &l1);
        assert_eq!(r.verdict, Verdict::Coalesced, "{r:?}");
        near(r.ratio, 1.0, 0.01);
    }

    #[test]
    fn ratio_drops() {
        let l1 = motion_1khz();
        let keep = |f: &dyn Fn(usize) -> bool| -> Vec<Motion> {
            let kept = l1.iter().enumerate().filter(|(i, _)| f(*i));
            renumbered(kept.map(|(_, m)| *m))
        };
        // One event in 100; one event in 2; a 2 s outage.
        for f in [
            &(|i: usize| i % 100 != 50) as &dyn Fn(usize) -> bool,
            &|i| i % 2 == 0,
            &|i| !(5000..7000).contains(&i),
        ] {
            let r = ratio_test(&keep(f), ValueScale::X1, &l1);
            assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
            assert!(r.ratio.is_some_and(|r| r < 1.0));
        }
        // Coalesced with an outage: no event matches, the sums fall short in
        // some windows only.
        let test = coalesced(&keep(&|i| !(5000..8000).contains(&i)), |v| v);
        let r = ratio_test(&test, ValueScale::X1, &l1);
        assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
    }

    /// 60 s of flicks (80–330 ms at up to 12 counts per report) with pauses
    /// (50–450 ms) between them, in changing directions.
    fn flicks() -> Vec<Motion> {
        let (mut r, mut v) = (random(1000), Vec::new());
        while v.len() < 60_000 {
            let (len, peak) = (80 + r() % 250, 3 + r() % 10);
            let (sx, sy) = (1 - 2 * (r() % 2), 1 - 2 * (r() % 2));
            v.extend((0..len).map(|i| {
                let d = 1 + peak * i.min(len - i) * 2 / len;
                (sx * d, sy * (d / 2))
            }));
            v.resize(v.len() + 50 + r() as usize % 400, (0, 0));
        }
        stream(&v, 0)
    }

    #[test]
    fn ratio_latency_is_not_a_loss() {
        let l1 = flicks();
        // Every event scaled by 0.7, none lost.
        let run = |test: &[Motion]| ratio_test(test, ValueScale::X1024, &l1);
        let frames = coalesced(&l1, |v| v * 717);
        let mut late: Vec<_> = [-20, 1, 8, 12, 16, 33, 99]
            .map(|ms| processed(&l1, ms * MS, |v| v * 717))
            .into();
        late.push(processed(&frames, 8 * MS, |v| v));
        for test in &late {
            let r = run(test);
            near(r.ratio, 0.7, 0.01);
            assert_eq!(r.verdict, Verdict::ConstantScale, "{r:?}");
        }
        // Coalesced, in frames of 16 ms.
        for ms in [0, 8, 33] {
            let r = run(&processed(&coalesced(&l1, |v| v * 1024), ms * MS, |v| v));
            assert_eq!(r.verdict, Verdict::Coalesced, "{r:?}");
        }
        // The same with 3 s missing.
        for test in &late {
            let cut = |m: &&Motion| !(30_000..33_000).contains(&(m.t_ns.0 / MS));
            let r = run(&renumbered(test.iter().filter(cut).copied()));
            assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
        }
    }

    /// A path that stalls in the stroke in which both captures stop: the late
    /// stream lacks its end.
    #[test]
    fn ratio_end_of_a_late_stream_is_not_a_loss() {
        let mut v = Vec::new();
        for i in 0..20 {
            v.resize(i * 400, (0, 0));
            v.extend((0..60).map(|_| (8 + i as i32 * 7 % 9, 0)));
        }
        v.resize(8300, (0, 0));
        v.extend([(12, 0); 105]);
        let l1 = stream(&v, 0);
        let late =
            |m: &Motion| processed(&[*m], (m.t_ns.0 / (8300 * MS)) * 90 * MS, |v| v * 717)[0];
        let end = l1[l1.len() - 1].t_ns;
        let test = l1.iter().map(late).filter(|m| m.t_ns <= end);
        let r = ratio_test(&renumbered(test), ValueScale::X1024, &l1);
        assert_ne!(r.verdict, Verdict::Drops, "{r:?}");
    }

    /// 60 Hz frames, stamped at their end: 50 ms are three of them.
    #[test]
    fn best_lag_of_60_hz_frames() {
        let flicks = flicks();
        for part in flicks.as_chunks::<20_000>().0 {
            let v: Vec<_> = part.iter().map(|m| (m.dx, m.dy)).collect();
            let l1 = stream(&v, 0);
            let frame = |m: &Motion| m.t_ns.0 * 60 / 1_000_000_000;
            let groups = l1.chunk_by(|a, b| frame(a) == frame(b));
            let frames = renumbered(groups.map(|g| Motion {
                t_ns: Nanos((frame(&g[0]) + 1) * 1_000_000_000 / 60),
                dx: g.iter().map(|m| m.dx).sum(),
                dy: g.iter().map(|m| m.dy).sum(),
                ..g[0]
            }));
            let starts: Vec<_> = (0..190)
                .map(|i| i128::from(200 + i * 100) * 1_000_000)
                .collect();
            let lag = best_lag(&Path::new(&frames, 1), &Path::new(&l1, 1), &starts);
            // Half a frame.
            assert!((lag - 8_000_000).abs() <= 3_000_000, "{lag}");
        }
    }

    #[test]
    fn best_lag_is_the_delay() {
        let l1 = flicks();
        let a = Path::new(&l1, 1);
        let starts: Vec<_> = (0..590)
            .map(|i| 200 * 1_000_000 + i * 100_000_000)
            .collect();
        for ms in [-100, -77, 0, 1, 33, 100] {
            let b = Path::new(&processed(&l1, ms * MS, |v| v * 2), 1);
            let off = best_lag(&b, &a, &starts) - i128::from(ms * MS);
            assert!(off.abs() <= 1_000_000, "{ms}: {off}");
        }
    }

    /// A gain that rises to 1 at low speed and stays there: nothing is lost, but
    /// the slowest windows hold a third of what the others do.
    #[test]
    fn ratio_gain_that_levels_off_is_speed_dependent() {
        let (mut r, mut v) = (random(1000), Vec::new());
        while v.len() < 30_000 {
            // Strokes of up to 1/2 … 32 counts per ms.
            let (len, peak) = (100 + r() % 600, 8 << (r() % 7));
            let mut rest = 0;
            v.extend((0..len).map(|i| {
                rest += peak * i.min(len - i) * 2 / len;
                let d = rest / 16;
                rest %= 16;
                (d, 0)
            }));
            v.resize(v.len() + r() as usize % 400, (0, 0));
        }
        let l1 = stream(&v, 0);
        let test = l1.iter().enumerate().map(|(i, m)| {
            let last = &v[i.saturating_sub(19)..=i];
            let speed = f64::from(last.iter().map(|d| d.0).sum::<i32>()) / 20.0;
            let gain = (0.3 + speed - 0.6).clamp(0.3, 1.0);
            Motion {
                dx: (f64::from(m.dx) * gain * 1024.0) as i32,
                ..*m
            }
        });
        let test: Vec<_> = test.collect();
        let r = ratio_test(&test, ValueScale::X1024, &l1);
        assert_eq!(r.verdict, Verdict::SpeedDependent, "{r:?}");
    }

    /// The first and last [`MAX_LATENCY_NS`] decide nothing.
    #[test]
    fn ratio_other_events_at_an_end_are_not_a_loss() {
        let l1 = motion_1khz();
        let test = processed(&l1, 2 * MS, |v| v);
        for i in [1, 20, 11_970, 11_998] {
            let mut changed = test.clone();
            changed[i].dx += 5;
            let mut merged = test.clone();
            let gone = merged.remove(i);
            merged[i].dx += gone.dx;
            merged[i].dy += gone.dy;
            let mut twice = test.clone();
            twice.insert(i, Motion { dx: 5, ..test[i] });
            for t in [changed, merged, twice] {
                let r = ratio_test(&renumbered(t), ValueScale::X1, &l1);
                assert_eq!(r.verdict, Verdict::Inconclusive, "{i}: {r:?}");
            }
        }
        // Elsewhere, one event less is a loss.
        let mut lost = test.clone();
        lost.remove(250);
        let r = ratio_test(&renumbered(lost), ValueScale::X1, &l1);
        assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
    }

    /// Captures that start and stop up to [`MAX_LATENCY_NS`] apart.
    #[test]
    fn ratio_margins() {
        let l1 = motion_1khz();
        let test = processed(&l1, 0, |v| v * 2);
        for part in [&test[150..], &test[..11_850]] {
            let r = ratio_test(part, ValueScale::X1, &l1);
            let got = (r.verdict, r.l1_counts_outside);
            assert_eq!(got, (Verdict::ConstantScale, 0.0));
        }
        let lossy = l1.iter().enumerate().filter(|(i, _)| i % 100 != 50);
        let lossy = renumbered(lossy.map(|(_, m)| *m));
        for part in [&l1[50..], &l1[..11_950]] {
            let r = ratio_test(&lossy, ValueScale::X1, part);
            assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
        }
        // The same windows are too quiet at any scale.
        let mut slow = l1.clone();
        for (i, m) in (0..).zip(&mut slow[..4000]) {
            (m.dx, m.dy) = (i32::from(i % 10 == 0), 0);
        }
        let a = ratio_test(&slow, ValueScale::X1, &slow).windows;
        let scaled = processed(&slow, 0, |v| v * 1024);
        let b = ratio_test(&scaled, ValueScale::X1024, &slow).windows;
        assert!(a == b && a < 85, "{a} {b}");
    }

    /// Where the sequences are equal, the lag at their ends counts; the number
    /// of events that an end may lack is bounded, as stamps are untrusted.
    #[test]
    fn ratio_alignment_margins() {
        let l1 = motion_1khz();
        let verdict = |a: &[Motion], b: &[Motion]| ratio_test(a, ValueScale::X1, b).verdict;
        let mut late = l1.clone();
        for m in &mut late[6000..] {
            m.t_ns = Nanos(m.t_ns.0 + 20 * MS);
        }
        assert_eq!(verdict(&late, &l1), Verdict::Clean);
        for (ms, want) in [(5, Verdict::Clean), (6, Verdict::Inconclusive)] {
            let mut part = l1[50..].to_vec();
            let last = part.last_mut().expect("not empty");
            last.t_ns = Nanos(last.t_ns.0 + ms * MS);
            assert_eq!(verdict(&part, &l1), want, "{ms}");
        }
        let extra = |from: i64| {
            (0..1500).map(move |i| Motion {
                t_ns: Nanos(from + i * 30_000),
                dx: 7,
                ..l1_event()
            })
        };
        let end = l1[11_999].t_ns.0;
        let before = renumbered(extra(l1[0].t_ns.0 - 50 * MS).chain(l1.iter().copied()));
        let after = renumbered(l1.iter().copied().chain(extra(end + MS)));
        for long in [before, after] {
            assert_ne!(verdict(&long, &l1), Verdict::Clean);
            assert_ne!(verdict(&l1, &long), Verdict::Clean);
        }
        // A later alignment may be the right one.
        let mut ones = stream(&vec![(1, 0); 4000], 0);
        ones[0].t_ns = Nanos(ones[0].t_ns.0 - 40 * MS);
        assert_eq!(verdict(&ones[1..], &ones), Verdict::Clean);
    }

    fn l1_event() -> Motion {
        stream(&[(0, 0)], 0)[0]
    }

    /// A path that stalls now and then.
    #[test]
    fn ratio_stalls_are_not_a_loss() {
        for (lag, stall) in [(0, 90), (90, 0)] {
            let (mut r, mut v) = (random(1000), Vec::new());
            for _ in 0..40 {
                let d = 4 + r() % 9;
                v.extend((0..60).map(|_| (d, 0)));
                v.resize(v.len() + 640, (0, 0));
            }
            let l1 = stream(&v, 0);
            let late = |m: &Motion| {
                let fifth = m.t_ns.0 / (700 * MS) % 5 == 4;
                let by = if fifth { stall } else { lag };
                let mut m = processed(&[*m], by * MS, |v| v * 717)[0];
                m.seq = 0;
                m
            };
            let test = renumbered(l1.iter().map(late));
            let r = ratio_test(&test, ValueScale::X1024, &l1);
            assert_ne!(r.verdict, Verdict::Drops, "{r:?}");
        }
    }

    /// Equal events, however late (up to [`MAX_LATENCY_NS`]) and dense.
    #[test]
    fn ratio_lag_is_clean() {
        let l1 = motion_1khz();
        let fast: Vec<_> = l1.iter().map(|m| (m.dx, m.dy)).collect();
        let mut fast = stream(&fast.repeat(8), 0);
        for (i, m) in (0..).zip(&mut fast) {
            m.t_ns = Nanos(i * 125_000);
        }
        for l1 in [&l1, &fast] {
            for ms in [0, 1, 8, 9, 12, 16, 33, 65, 80, 99] {
                let test = processed(l1, ms * MS, |v| v);
                let r = ratio_test(&test, ValueScale::X1, l1);
                assert_eq!(r.verdict, Verdict::Clean, "{ms}: {r:?}");
                let r = ratio_test(l1, ValueScale::X1, &test);
                assert_eq!(r.verdict, Verdict::Clean, "-{ms}: {r:?}");
            }
        }
        // Acceleration that is 1 on average, and late.
        let l1 = flicks();
        let gain = |v: i32| v * (614 + v.abs() * 82);
        let r = ratio_test(&processed(&l1, 33 * MS, gain), ValueScale::X1024, &l1);
        assert_ne!(r.verdict, Verdict::Coalesced, "{r:?}");
        assert_ne!(r.verdict, Verdict::Clean, "{r:?}");
    }

    /// A loss in a run of equal values that lasts to the end shows as a shorter
    /// stream only.
    #[test]
    fn ratio_loss_among_equal_values_is_not_clean() {
        let at = |v: &[(i32, i32)], period_ns: i64| {
            let mut m = stream(v, 0);
            for (i, m) in (0..).zip(&mut m) {
                m.t_ns = Nanos(i * period_ns);
            }
            m
        };
        let ramp: Vec<_> = (0..10_000).map(|i| (1 + i / 1250, 0)).collect();
        let ones = vec![(1, 0); 96_000];
        for (l1, from, n, want) in [
            (at(&ramp, MS), 9000, 0, Verdict::Clean),
            (at(&ramp, MS), 9000, 10, Verdict::Inconclusive),
            (at(&ramp, MS), 9000, 90, Verdict::Inconclusive),
            (at(&ramp, MS), 9000, 150, Verdict::Drops),
            (at(&ramp, MS), 300, 90, Verdict::Inconclusive),
            (at(&ones, MS / 8), 48_000, 200, Verdict::Inconclusive),
            (at(&ones, MS / 8), 48_000, 3000, Verdict::Drops),
            (at(&ones[..2000], MS), 1000, 90, Verdict::Inconclusive),
            (at(&ones[..2000], MS), 1000, 300, Verdict::Drops),
        ] {
            for lag in [0, 2, 40] {
                let mut test = processed(&l1, lag * MS, |v| v);
                test.drain(from..from + n);
                let r = ratio_test(&renumbered(test), ValueScale::X1, &l1);
                assert_eq!(r.verdict, want, "{n} at {from}, {lag} ms: {r:?}");
            }
        }
    }

    /// Reports of no motion show that a path is alive.
    #[test]
    fn ratio_of_a_path_that_rounds_a_slow_end_away() {
        let mut l1 = motion_1khz();
        for m in &mut l1[11_500..] {
            (m.dx, m.dy) = (1, 0);
        }
        let r = ratio_test(&processed(&l1, MS, |v| v / 2), ValueScale::X1, &l1);
        assert_ne!(r.verdict, Verdict::Drops, "{r:?}");
        assert_eq!(r.l1_counts_outside, 0.0);
    }

    /// Motion outside the common time is compared as well.
    #[test]
    fn ratio_of_a_path_that_starts_late_or_stops_early() {
        let l1 = motion_1khz();
        let test = processed(&l1, 2 * MS, |v| v);
        for part in [&test[..6000], &test[6000..]] {
            let r = ratio_test(part, ValueScale::X1, &l1);
            assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
            assert!(r.l1_counts_outside > 10_000.0, "{r:?}");
            assert_eq!(r.test_counts_outside, 0.0);
            // Of a path that scales as well.
            let r = ratio_test(&processed(part, 0, |v| v * 2), ValueScale::X1, &l1);
            assert_eq!(r.verdict, Verdict::Drops, "{r:?}");
        }
        for part in [&l1[..6000], &l1[6000..]] {
            let r = ratio_test(&test, ValueScale::X1, part);
            assert_eq!(r.verdict, Verdict::Inconclusive, "{r:?}");
            assert!(r.test_counts_outside > 10_000.0, "{r:?}");
        }
    }

    #[test]
    fn ratio_needs_common_motion() {
        let l1 = motion_1khz();
        // Values L1 has too, so a subsequence of it: two taps of 30 ms, then
        // moving in too few 100 ms steps, then in enough.
        for (until, want) in [
            (30, Verdict::Inconclusive),
            (900, Verdict::Inconclusive),
            (1000, Verdict::Drops),
        ] {
            let kept = l1.iter().enumerate();
            let kept = kept.filter(|(i, _)| *i < until || *i >= 11_970);
            let r = ratio_test(&renumbered(kept.map(|(_, m)| *m)), ValueScale::X1, &l1);
            assert_eq!((r.verdict, r.windows), (want, 115), "{until}: {r:?}");
        }
    }

    #[test]
    fn ratio_inconclusive() {
        let l1 = motion_1khz();
        let empty = ratio_test(&[], ValueScale::X1, &[]);
        assert_eq!((empty.verdict, empty.windows), (Verdict::Inconclusive, 0));
        for (a, b) in [(&l1[..], &[][..]), (&[], &l1), (&l1[..1], &l1[..1])] {
            assert_eq!(ratio_test(a, ValueScale::X1, b), empty);
        }
        // All-zero reports are no motion.
        let still = processed(&l1, 0, |_| 0);
        assert_eq!(ratio_test(&still, ValueScale::X1, &still), empty);
        // Not in the same time.
        let later = processed(&l1, 60_000 * MS, |v| v);
        assert_eq!(ratio_test(&later, ValueScale::X1, &l1), empty);
        // Below MIN_WINDOWS, even if every event is equal: 1.4 s hold 9.
        let r = ratio_test(&l1[..1400], ValueScale::X1, &l1[..1400]);
        assert_eq!((r.verdict, r.windows), (Verdict::Inconclusive, 9));
        // One speed only: a scale cannot be told from acceleration.
        let slow = &l1[3000..4000];
        let long: Vec<Motion> = (0..4)
            .flat_map(|s| processed(slow, s * 1000 * MS, |v| v))
            .collect();
        let test = processed(&long, 0, |v| v * 3);
        let r = ratio_test(&test, ValueScale::X1, &long);
        assert_eq!(r.verdict, Verdict::Inconclusive, "{r:?}");
        near(r.ratio, 3.0, 1e-12);
        assert_eq!((r.slope_per_count_per_ms, r.r2), (None, None));
        // A silent test stream has no mean ratio to relate a change to.
        let ends = renumbered([l1[0], l1[11_999]]);
        let r = ratio_test(&ends, ValueScale::X1, &l1[1..11_999]);
        assert_eq!((r.windows, r.ratio_mean), (115, Some(0.0)));
        assert_eq!(
            (r.verdict, r.relative_change),
            (Verdict::Inconclusive, None)
        );
    }

    #[test]
    fn ratio_survives_hostile_stamps() {
        // Two bursts as far apart as i64 allows, unsorted, extreme values:
        // the gap is jumped, not walked.
        let mut l1 = motion_1khz();
        for (i, m) in l1.iter_mut().enumerate() {
            let t = i as i64 * MS;
            m.t_ns = Nanos(if i < 6000 { i64::MIN + t } else { i64::MAX - t });
            (m.dx, m.dy) = (i32::MIN, i32::MAX);
        }
        let r = ratio_test(&l1, ValueScale::X1, &l1);
        assert_eq!(r.ratio, Some(1.0));
        assert!((100..=120).contains(&r.windows), "{r:?}");
        let r = ratio_test(&l1, ValueScale::X1024, &l1);
        near(r.ratio, 1.0 / 1024.0, 1e-15);
        assert!(r.ratio_sd.is_some_and(f64::is_finite));
    }

    fn stamped(stamps: impl IntoIterator<Item = i64>) -> Vec<Motion> {
        let stamps = stamps.into_iter();
        stamps
            .map(|t| Motion {
                src_ts_ns: Some(Nanos(t)),
                ..stream(&[(1, 1)], 0)[0]
            })
            .collect()
    }

    #[test]
    fn fingerprint_stamps() {
        let unit = |m: &[Motion]| fingerprints(m, ValueScale::X1).stamp_unit_ns;
        assert_eq!(unit(&stamped((-10..10).map(|i| i * 3 * MS))), Some(MS));
        assert_eq!(unit(&stamped((1..=20).map(|i| i * 1_001_000))), Some(1000));
        assert_eq!(unit(&stamped((1..=20).map(|i| i * MS + 1))), Some(1));
        // 19 different stamps, however often repeated, say nothing.
        assert_eq!(unit(&stamped((0..400).map(|i| i % 19 * MS))), None);
        assert_eq!(unit(&stamped([0; 400])), None);
        let f = fingerprints(&stamped([i64::MIN, -MS, 0, 5000, 5001]), ValueScale::X1);
        assert_eq!(
            (f.stamps, f.multiples_of_1us, f.multiples_of_1ms),
            (5, 3, 2)
        );
        // No stamps, no events.
        let f = fingerprints(&stream(&[(1, 2)], 0), ValueScale::X1);
        assert_eq!((f.events, f.stamps, f.stamp_unit_ns), (1, 0, None));
        assert_eq!(fingerprints(&[], ValueScale::X256).events, 0);
    }

    #[test]
    fn fingerprint_values() {
        let v = [
            (1024, -2048),
            (1, 0),
            (0, -1023),
            (0, 0),
            (i32::MIN, i32::MAX),
        ];
        let f = |s| fingerprints(&stream(&v, 0), s).fractional_events;
        assert_eq!(f(ValueScale::X1), 0);
        assert_eq!(f(ValueScale::X256), 3);
        assert_eq!(f(ValueScale::X1024), 3);
    }

    #[test]
    fn results_serialise() {
        let l1 = motion_1khz();
        let v = serde_json::to_value(ratio_test(&l1, ValueScale::X1, &l1)).unwrap();
        assert_eq!(v["verdict"], "clean");
        let v = serde_json::to_value(pairs(&[(0, 0), (MS, MS)])).unwrap();
        assert_eq!(v["receipt"]["histogram"].as_array().unwrap().len(), 24);
        assert!(v["residual_sd_ns"].is_null());
        let f = fidelity(&[(1, 0)], &l1[..1], ValueScale::X1);
        let v = serde_json::to_value(f).unwrap();
        assert_eq!(v["alignment"]["matched"], 1);
        let v = serde_json::to_value(fingerprints(&l1, ValueScale::X1)).unwrap();
        assert_eq!(v["events"], 12_000);
    }
}
