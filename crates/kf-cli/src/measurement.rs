//! Offline E5 photodiode and E6 host timing reports.

use super::{Res, open, parse, usage};
use kf_core::records::frame_flags::{CATCH_UP_CAPPED, PAUSED, RENDER_SKIPPED};
use kf_core::{Drain, Frame, FrameTiming, SourceId};
use kf_telemetry::json::{SessionEnd, SessionHeader, from_value};
use kf_telemetry::{Chunk, GroupReader, Kind, Record};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::process::ExitCode;

const SELF_TEST_LIMIT_NS: u64 = 100_000;
const BASELINE_RESPONSES: usize = 500;
const RIG_FORMAT_VERSION: u64 = 1;

pub(crate) fn run(args: &[String]) -> Res {
    let error = || {
        "use measure pacing <raw.kflog | session-dir> [--refresh-hz HZ] or measure latency <rig-run.json>".into()
    };
    let Some((command, args)) = args.split_first() else {
        return usage(error());
    };
    let flags: &[&str] = if command == "pacing" {
        &["--refresh-hz"]
    } else {
        &[]
    };
    let (pos, opts) = parse(args, flags)?;
    let [path] = pos.as_slice() else {
        return usage(error());
    };
    let report = match command.as_str() {
        "latency" => latency(&serde_json::from_reader(BufReader::new(File::open(path)?))?)?,
        "pacing" => {
            let refresh_hz = match opts.get("--refresh-hz") {
                Some(value) => match value.parse::<f64>().ok().filter(|&hz| valid_hz(hz)) {
                    Some(hz) => Some(hz),
                    None => {
                        return usage(
                            "--refresh-hz needs a positive finite frequency in Hz".into(),
                        );
                    }
                },
                None => None,
            };
            pacing(|| open(Path::new(path)), refresh_hz)?
        }
        _ => return usage(error()),
    };
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &report)?;
    writeln!(out)?;
    Ok(ExitCode::SUCCESS)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Same nearest-rank convention as the trainer's pacing report.
fn distribution(mut ns: Vec<u64>) -> Value {
    ns.sort_unstable();
    let n = ns.len();
    let quantile = |per_thousand: u128| {
        let rank = ((n as u128 * per_thousand).div_ceil(1000)) as usize;
        rank.checked_sub(1).map(|i| ns[i])
    };
    let (mean, deviations) = ns
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(mean, m2), (i, &ns)| {
            let value = ns as f64;
            let difference = value - mean;
            let mean = mean + difference / (i + 1) as f64;
            (mean, m2 + difference * (value - mean))
        });
    json!({
        "samples": n,
        "min_ns": ns.first(),
        "max_ns": ns.last(),
        "mean_ns": (n != 0).then_some(mean),
        "sample_sd_ns": (n > 1).then(|| (deviations / (n - 1) as f64).sqrt()),
        "p05_ns": quantile(50),
        "p50_ns": quantile(500),
        "p95_ns": quantile(950),
        "p99_ns": quantile(990),
        "p999_ns": quantile(999),
    })
}

fn text_field<'a>(row: &'a Value, key: &str) -> io::Result<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid(format!("rig {key} must be a nonempty string")))
}

fn integer_field(row: &Value, key: &str) -> io::Result<u64> {
    row.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid(format!("rig {key} must be an unsigned integer")))
}

fn ticks_to_ns(start: u64, end: u64, period: u64) -> io::Result<u64> {
    end.checked_sub(start)
        .and_then(|ticks| ticks.checked_mul(period))
        .ok_or_else(|| {
            invalid("rig timestamps go backwards or the duration exceeds u64 nanoseconds")
        })
}

fn latency(rig: &Value) -> Res<Value> {
    if integer_field(rig, "format_version")? != RIG_FORMAT_VERSION {
        return Err(invalid("unsupported rig format version").into());
    }
    let source_kind = text_field(rig, "source_kind")?;
    let measurement = match source_kind {
        "physical" => "input_to_photon",
        "synthetic_fixture" => "simulated_input_to_photon",
        _ => return Err(invalid("rig source_kind must be physical or synthetic_fixture").into()),
    };
    let rig_id = text_field(rig, "rig_id")?;
    let firmware_build = text_field(rig, "firmware_build")?;
    let condition = text_field(rig, "condition")?;
    let clock_period_ns = integer_field(rig, "clock_period_ns")?;
    if clock_period_ns == 0 {
        return Err(invalid("rig clock_period_ns must be positive").into());
    }
    let trials = rig
        .get("trials")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| invalid("rig trials must be a nonempty array"))?;
    let mut input_ticks = None;
    let mut last_detection = None;
    let mut durations = Vec::with_capacity(trials.len());
    for trial in trials {
        let input = integer_field(trial, "input_tick")?;
        if input_ticks.is_some_and(|prev| input <= prev)
            || last_detection.is_some_and(|end| input <= end)
        {
            return Err(invalid("rig trials are unordered or overlap").into());
        }
        let photon = trial
            .get("photon_tick")
            .ok_or_else(|| invalid("each rig trial needs photon_tick or explicit null"))?;
        if !photon.is_null() {
            let photon = integer_field(trial, "photon_tick")?;
            durations.push(ticks_to_ns(input, photon, clock_period_ns)?);
            last_detection = Some(photon);
        }
        input_ticks = Some(input);
    }
    let responses = durations.len();
    let loopback = match rig.get("led_loopback").filter(|value| !value.is_null()) {
        Some(test) => {
            let reference = text_field(test, "reference")?;
            let samples = test
                .get("samples")
                .and_then(Value::as_array)
                .filter(|rows| !rows.is_empty())
                .ok_or_else(|| {
                    invalid("LED loopback needs at least one independently referenced sample")
                })?;
            let errors = samples
                .iter()
                .map(|sample| {
                    let expected = integer_field(sample, "expected_delay_ns")?;
                    let start = integer_field(sample, "start_tick")?;
                    let observed = integer_field(sample, "detected_tick")?;
                    Ok(ticks_to_ns(start, observed, clock_period_ns)?.abs_diff(expected))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let within = (clock_period_ns <= SELF_TEST_LIMIT_NS)
                .then(|| errors.iter().all(|&err| err <= SELF_TEST_LIMIT_NS));
            json!({
                "reference": reference,
                "absolute_error_ns": distribution(errors),
                "limit_ns": SELF_TEST_LIMIT_NS,
                "within_limit": within,
            })
        }
        None => Value::Null,
    };
    Ok(json!({
        "algorithm": "kf.measure.latency",
        "algorithm_version": 1,
        "evidence_class": "derived",
        "measurement": measurement,
        "source_kind": source_kind,
        "condition": condition,
        "rig_id": rig_id,
        "firmware_build": firmware_build,
        "clock_period_ns": clock_period_ns,
        "trials": trials.len(),
        "responses": responses,
        "timeouts": trials.len() - responses,
        "minimum_baseline_responses": BASELINE_RESPONSES,
        "meets_minimum_responses": responses >= BASELINE_RESPONSES,
        "latency_ns": distribution(durations),
        "led_loopback": loopback,
    }))
}

fn valid_hz(hz: f64) -> bool {
    hz.is_finite() && hz > 0.0 && (1.5e9 / hz).is_finite()
}

fn duration(later: i64, earlier: i64) -> Option<u64> {
    u64::try_from(i128::from(later) - i128::from(earlier)).ok()
}

fn active(frame: &Frame) -> bool {
    frame.flags & PAUSED == 0
}

struct ReceiptSample {
    cutoff: i64,
    latest_receipt: Option<i64>,
}

fn pacing<R: Read>(
    mut open_log: impl FnMut() -> io::Result<R>,
    override_hz: Option<f64>,
) -> Res<Value> {
    let mut groups = GroupReader::new(open_log()?)?;
    let mut header: Option<SessionHeader> = None;
    let mut frames = BTreeMap::<u64, Frame>::new();
    let mut timing = BTreeMap::<u64, FrameTiming>::new();
    let mut drains = BTreeMap::<u64, Drain>::new();
    for group in groups.by_ref() {
        for chunk in &group.chunks {
            match chunk {
                Chunk::Undecodable { .. } => {
                    return Err(invalid("undecodable committed KFLOG chunk").into());
                }
                Chunk::Skipped { header, .. }
                    if matches!(
                        Kind::from_u8(header.kind),
                        Some(
                            Kind::Frame
                                | Kind::FrameTiming
                                | Kind::Drain
                                | Kind::InputMotion
                                | Kind::InputButton
                                | Kind::InputWheel
                                | Kind::SessionHeader
                        )
                    ) =>
                {
                    return Err(invalid("unsupported KFLOG timing or input record version").into());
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
                    if header.replace(from_value(value)?).is_some() {
                        return Err(invalid("duplicate KFLOG session header").into());
                    }
                }
                Record::Frame(f) if frames.insert(f.frame, *f).is_some() => {
                    return Err(invalid("duplicate KFLOG frame").into());
                }
                Record::FrameTiming(t) if timing.insert(t.frame, *t).is_some() => {
                    return Err(invalid("duplicate KFLOG frame timing").into());
                }
                Record::Drain(d) if drains.insert(d.frame, *d).is_some() => {
                    return Err(invalid("duplicate KFLOG drain").into());
                }
                _ => {}
            }
        }
    }
    let end = terminal(groups)?;
    let header = header.ok_or_else(|| invalid("missing KFLOG session header"))?;
    if frames.is_empty() {
        return Err(invalid("KFLOG session has no committed frame records").into());
    }
    let refresh = override_hz
        .map(|hz| (hz, "override"))
        .or_else(|| {
            end.refresh_hz_measured
                .filter(|&hz| valid_hz(hz))
                .map(|hz| (hz, "measured"))
        })
        .or_else(|| {
            header
                .rest
                .get("platform")?
                .pointer("/display/refresh_hz_declared")?
                .as_f64()
                .filter(|&hz| valid_hz(hz))
                .map(|hz| (hz, "declared"))
        });

    let mut host_intervals = Vec::new();
    let mut present_intervals = Vec::new();
    let mut host_work = Vec::new();
    let mut gpu_work = Vec::new();
    let mut start_to_submit = Vec::new();
    let mut previous: Option<&Frame> = None;
    let mut inputs = BTreeMap::<(SourceId, u32), Vec<ReceiptSample>>::new();
    for frame in frames.values() {
        if active(frame) {
            if let Some(t) = timing.get(&frame.frame) {
                host_work.push(u64::from(t.cpu_ns));
                gpu_work.extend(t.gpu_ns.map(u64::from));
                start_to_submit.extend(duration(t.t_submit_ns.0, frame.t_start_ns.0));
            }
            if let Some(prev) = previous
                .filter(|prev| active(prev) && prev.frame.checked_add(1) == Some(frame.frame))
            {
                host_intervals.push(
                    duration(frame.t_start_ns.0, prev.t_start_ns.0)
                        .ok_or_else(|| invalid("KFLOG frame start time went backwards"))?,
                );
                if let (Some(a), Some(b)) = (
                    timing.get(&prev.frame).and_then(|x| x.t_present_ns),
                    timing.get(&frame.frame).and_then(|x| x.t_present_ns),
                ) {
                    present_intervals.extend(duration(b.0, a.0));
                }
            }
            if let Some(drain) = drains.get(&frame.frame) {
                inputs
                    .entry((drain.source, drain.last_seq))
                    .or_default()
                    .push(ReceiptSample {
                        cutoff: frame.t_input_cutoff_ns.0,
                        latest_receipt: None,
                    });
            }
        }
        previous = Some(frame);
    }

    if !inputs.is_empty() {
        let mut reader = GroupReader::new(open_log()?)?;
        for group in reader.by_ref() {
            for record in group.records() {
                if let (Some(key), Some(receipt)) = (record.source_seq(), record.input_t_ns())
                    && let Some(matches) = inputs.get_mut(&key)
                {
                    for anchor in matches {
                        if receipt.0 <= anchor.cutoff
                            && anchor.latest_receipt.is_none_or(|old| receipt.0 > old)
                        {
                            anchor.latest_receipt = Some(receipt.0);
                        }
                    }
                }
            }
        }
        if terminal(reader)? != end {
            return Err(invalid("KFLOG session changed while reading input timestamps").into());
        }
    }
    let drain_count = inputs.values().map(Vec::len).sum::<usize>();
    let receipt_ages = inputs
        .into_values()
        .flatten()
        .filter_map(|anchor| duration(anchor.cutoff, anchor.latest_receipt?))
        .collect::<Vec<_>>();
    let late = refresh.map(|(hz, source)| {
        let threshold = 1.5e9 / hz;
        let late_count = |intervals: &[u64]| intervals.iter().filter(|&&d| d as f64 > threshold).count();
        json!({
            "hz": hz,
            "source": source,
            "late_threshold_ns": threshold,
            "host_intervals_over_threshold": late_count(&host_intervals),
            "present_intervals_over_threshold": (!present_intervals.is_empty()).then(|| late_count(&present_intervals)),
        })
    });
    Ok(json!({
        "algorithm": "kf.measure.pacing",
        "algorithm_version": 1,
        "evidence_class": "derived",
        "session_id": header.session_id,
        "end_reason": end.end_reason,
        "completed": end.completed,
        "dropped_chunks": end.dropped_chunks,
        "interruptions": end.interruptions,
        "frames": frames.len(),
        "paused_frames": frames.values().filter(|f| f.flags & PAUSED != 0).count(),
        "catch_up_capped_frames": frames.values().filter(|f| f.flags & CATCH_UP_CAPPED != 0).count(),
        "render_skipped_frames": frames.values().filter(|f| f.flags & RENDER_SKIPPED != 0).count(),
        "refresh": late,
        "raf_hz_measured": end.raf_hz_measured,
        "host_frame_start_interval_ns": distribution(host_intervals),
        "host_start_to_submit_ns": distribution(start_to_submit),
        "host_work_ns": distribution(host_work),
        "gpu_work_ns": distribution(gpu_work),
        "present_interval_ns": distribution(present_intervals),
        "active_drains_without_receipt_match": drain_count - receipt_ages.len(),
        "last_drained_receipt_age_ns": distribution(receipt_ages),
    }))
}

fn terminal<R: Read>(groups: GroupReader<R>) -> Res<SessionEnd> {
    let (ending, _) = groups.ending();
    if let Some(error) = ending.error {
        return Err(error.into());
    }
    if !ending.uncommitted.is_empty() || !ending.after_end.is_empty() {
        return Err(invalid("records outside finalized KFLOG session").into());
    }
    let end = ending
        .session_end
        .ok_or_else(|| invalid("pacing needs a finalized KFLOG session"))?;
    Ok(from_value(&end)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig() -> Value {
        json!({
            "format_version": 1, "source_kind": "synthetic_fixture", "rig_id": "fixture-1",
            "firmware_build": "fixture", "condition": "test", "clock_period_ns": 1_000,
            "trials": [
                {"input_tick": 100, "photon_tick": 1_100},
                {"input_tick": 2_000, "photon_tick": 6_000},
                {"input_tick": 10_000, "photon_tick": null},
                {"input_tick": 12_000, "photon_tick": 19_000},
            ],
        })
    }

    #[test]
    fn explicit_fixture_clock_derives_quantiles_and_timeouts() {
        let report = latency(&rig()).unwrap();
        assert_eq!(report["measurement"], "simulated_input_to_photon");
        assert_eq!(report["trials"], 4);
        assert_eq!(report["timeouts"], 1);
        assert_eq!(report["latency_ns"]["p05_ns"], 1_000_000);
        assert_eq!(report["latency_ns"]["p50_ns"], 4_000_000);
        assert_eq!(report["latency_ns"]["p95_ns"], 7_000_000);
        assert_eq!(report["latency_ns"]["mean_ns"], 4_000_000.0);
        assert_eq!(report["latency_ns"]["sample_sd_ns"], 3_000_000.0);
        assert!(report["led_loopback"].is_null());
    }

    #[test]
    fn loopback_uses_independent_reference_sample_and_fixed_limit() {
        let mut rig = rig();
        rig["led_loopback"] = json!({"reference": "test fixture", "samples": [
            {"expected_delay_ns": 100_000, "start_tick": 500, "detected_tick": 700},
        ]});
        let report = latency(&rig).unwrap();
        assert_eq!(
            report["led_loopback"]["absolute_error_ns"]["max_ns"],
            100_000
        );
        assert_eq!(report["led_loopback"]["within_limit"], true);
        rig["led_loopback"]["samples"][0]["detected_tick"] = json!(701);
        assert_eq!(
            latency(&rig).unwrap()["led_loopback"]["within_limit"],
            false
        );
    }

    #[test]
    fn rejects_overlapping_and_overflowing_rig_timestamps() {
        let mut rig = rig();
        rig["trials"][1]["input_tick"] = json!(1000);
        assert!(latency(&rig).unwrap_err().to_string().contains("overlap"));
        rig["trials"][1]["input_tick"] = json!(2000);
        rig["clock_period_ns"] = json!(u64::MAX);
        assert!(latency(&rig).unwrap_err().to_string().contains("exceeds"));
    }

    #[test]
    fn golden_pacing_separates_host_work_and_sparse_presentation_evidence() {
        let log = kf_telemetry::golden::full();
        let report = pacing(|| Ok(log.as_slice()), None).unwrap();
        assert_eq!(report["frames"], 6);
        assert_eq!(report["refresh"]["source"], "measured");
        assert_eq!(report["refresh"]["host_intervals_over_threshold"], 0);
        assert_eq!(report["host_frame_start_interval_ns"]["samples"], 5);
        assert_eq!(report["host_frame_start_interval_ns"]["p999_ns"], 6_060_606);
        assert_eq!(report["host_work_ns"]["p99_ns"], 850_000);
        assert_eq!(report["host_start_to_submit_ns"]["p95_ns"], 900_000);
        assert_eq!(report["gpu_work_ns"]["samples"], 5);
        assert_eq!(report["present_interval_ns"]["samples"], 0);
        assert!(report["refresh"]["present_intervals_over_threshold"].is_null());
        assert_eq!(report["active_drains_without_receipt_match"], 0);
        assert_eq!(report["last_drained_receipt_age_ns"]["samples"], 6);
        assert_eq!(report["last_drained_receipt_age_ns"]["p05_ns"], 400);
        assert_eq!(report["last_drained_receipt_age_ns"]["p50_ns"], 1_000);

        let overridden = pacing(|| Ok(log.as_slice()), Some(300.0)).unwrap();
        assert_eq!(overridden["refresh"]["source"], "override");
        assert_eq!(overridden["refresh"]["host_intervals_over_threshold"], 5);
    }

    #[test]
    fn pacing_rejects_torn_and_frameless_sessions() {
        let torn = kf_telemetry::golden::torn();
        let no_frames = kf_telemetry::golden::minimal();
        assert!(pacing(|| Ok(torn.as_slice()), None).is_err());
        assert!(
            pacing(|| Ok(no_frames.as_slice()), None)
                .unwrap_err()
                .to_string()
                .contains("no committed frame")
        );
    }
}
