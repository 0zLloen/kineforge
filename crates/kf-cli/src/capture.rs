//! `kf-cli capture`: what can be captured here, recording it into a session
//! bundle, and the E0/E1 analyses of a bundle (EXPERIMENT_PLAN.md). The
//! analyses print statistics only: no event values, no clock offsets (they
//! tell when the machine booted), and device identity only on request.

use crate::capture_session::{
    Environment, FIELDS, Only, Recording, Session, backends, choose, fidelity_report, header,
    missing, summary, x11_environment,
};
use crate::{Opts, Res, num, parse, session_dir, usage};
use kf_input::analysis::{ClockStats, DELTA_EDGES_NS};
use kf_input::caps::OFFSET_UNKNOWN;
use kf_input::{Availability, SessionClock};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

pub fn run(args: &[String]) -> Res {
    let Some((sub, rest)) = args.split_first() else {
        return usage("capture needs a command: caps, record, clock or fidelity".into());
    };
    let flags: &[&str] = match sub.as_str() {
        "record" => &["--seconds", "--events", "--out"],
        "clock" => &["--out"],
        "caps" | "fidelity" => &[],
        _ => return usage(format!("unknown capture command {sub:?}")),
    };
    let records = sub == "record";
    // `--backend` and `--declare` may be repeated and `--include-device` has
    // no value; the common parser knows neither.
    let (mut names, mut env, mut plain) = (Vec::new(), Environment::default(), Vec::new());
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--backend" if records => match it.next() {
                Some(v) if names.contains(&v.as_str()) => {
                    return usage(format!("backend {v} given twice"));
                }
                Some(v) => names.push(v.as_str()),
                None => return usage("--backend needs a value".into()),
            },
            "--declare" if records => {
                let Some((k, v)) = it.next().and_then(|kv| kv.split_once('=')) else {
                    return usage("--declare needs KEY=VALUE".into());
                };
                if v.is_empty() || !FIELDS.iter().any(|f| f.0 == k) {
                    let known = FIELDS.map(|f| f.0).join(", ");
                    return usage(format!("--declare {k}={v}: a value of one of {known}"));
                }
                if env.declared.insert(k.into(), v.into()).is_some() {
                    return usage(format!("{k} declared twice"));
                }
            }
            "--include-device" if sub != "caps" => env.include_device = true,
            _ => plain.push(a.clone()),
        }
    }
    let (pos, opts) = parse(&plain, flags)?;
    match (sub.as_str(), pos.as_slice()) {
        ("caps", []) => print(&caps()),
        ("record", []) => record(&names, &opts, env),
        ("clock", [d]) => {
            let fixture = clock_fixture(session_dir(d)?, env.include_device)?;
            match opts.get("--out") {
                Some(out) => {
                    let mut json = serde_json::to_vec_pretty(&fixture)?;
                    json.push(b'\n');
                    let file = File::create_new(out).map_err(|e| format!("{out}: {e}"))?;
                    (&file).write_all(&json)?;
                    Ok(ExitCode::SUCCESS)
                }
                None => print(&fixture),
            }
        }
        ("fidelity", [d]) => print(&fidelity_report(session_dir(d)?, env.include_device)?),
        _ => usage(format!("wrong arguments for capture {sub}")),
    }
}

fn print(v: &Value) -> Res {
    // writeln!, not println!: a closed pipe is an error main() handles.
    writeln!(io::stdout().lock(), "{}", serde_json::to_string_pretty(v)?)?;
    Ok(ExitCode::SUCCESS)
}

fn caps() -> Value {
    let recordable: Vec<(&str, &str)> = backends(0, &Only::default())
        .iter()
        .map(|(name, b)| (b.info().backend, *name))
        .collect();
    kf_input::capabilities()
        .iter()
        .map(|c| {
            json!({
                "backend": c.backend,
                "record_as": recordable.iter().find(|r| r.0 == c.backend).map(|r| r.1),
                "level": c.level,
                "units": c.units,
                "value_scale": c.value_scale.get(),
                "availability": match &c.availability {
                    Availability::Available => json!({"state": "available"}),
                    // `what` can be a device node's path: not reported.
                    Availability::NeedsPermission { how, .. } => {
                        json!({"state": "needs_permission", "how": how})
                    }
                    Availability::Unsupported { why } => {
                        json!({"state": "unsupported", "why": why})
                    }
                },
                "note": c.note,
            })
        })
        .collect()
}

fn record(names: &[&str], opts: &Opts, mut env: Environment) -> Res {
    let seconds = num(opts, "--seconds", 0)?;
    let events = num(opts, "--events", u64::MAX)?;
    let (Some(out), false, true) = (opts.get("--out"), names.is_empty(), seconds > 0) else {
        return usage(
            "capture record needs --backend (once or more), --seconds (> 0) and --out".into(),
        );
    };
    let clock = SessionClock::start();
    let (chosen, domains) = choose(names, &clock).or_else(usage)?;
    env.x11 = x11_environment(None);
    let header = header("kf-cli capture", domains, &env);
    let missing = missing(&header.rest["platform"]);
    if !missing.is_empty() {
        eprintln!(
            "kf-cli: not admissible as an experiment without: {} (--declare, --include-device)",
            missing.join(", ")
        );
    }
    // No source of its own: the sink goes.
    let (rec, _) = Recording::start(Path::new(out), &header, chosen, clock)?;
    eprintln!(
        "kf-cli: recording for at most {seconds} s: {}",
        rec.dir.display()
    );
    rec.wait(Duration::from_secs(seconds), events);
    let (report, ok) = summary(&rec.finish()?)?;
    let code = if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    print(&report).map(|_| code)
}

/// The E0 fixture of a bundle: clock statistics per source and what is needed
/// to read them.
fn clock_fixture(dir: &Path, include_device: bool) -> Res<Value> {
    let s = Session::load(dir)?;
    let h = s.report.header.as_ref().ok_or("no session_header")?;
    let domains: Vec<Value> = h
        .clock_domains
        .iter()
        .map(|d| {
            let measured = s.sync.get(&d.id).copied().unwrap_or(OFFSET_UNKNOWN);
            let uncertainty = measured.min(d.offset_uncertainty_ns);
            json!({
                "id": d.id,
                "kind": d.kind,
                "coi": d.coi,
                "meaning": d.meaning,
                // What the backend says of its clock. Measured resolution and
                // drift are in `sources`: the header's drift is none.
                "declared_resolution_ns": d.resolution_ns,
                "offset_uncertainty_ns": (uncertainty != OFFSET_UNKNOWN).then_some(uncertainty),
            })
        })
        .collect();
    let sources: Vec<Value> = s
        .report
        .sources
        .values()
        .map(|d| {
            let m = s.motions(d.id);
            let pairs: Vec<_> = m
                .iter()
                .filter_map(|m| Some((m.src_ts_ns?, m.t_ns)))
                .collect();
            let stats = if pairs.is_empty() {
                ClockStats::from_receipt(&m.iter().map(|m| m.t_ns).collect::<Vec<_>>())
            } else {
                ClockStats::from_pairs(&pairs)
            };
            let mut v = s.label(d);
            v["input_motion"] = m.len().into();
            v["seqs_lost"] = s.seqs_lost(d.id).into();
            v["clock"] = json!(stats);
            if include_device {
                v["device"] = d.rest.get("device").cloned().into();
            }
            v
        })
        .collect();
    Ok(json!({
        "experiment": "E0",
        "algorithm": "kf_input::analysis::ClockStats",
        "algorithm_version": env!("CARGO_PKG_VERSION"),
        "evidence_class": "derived",
        "session_identity_sha256": s.identity,
        "environment": s.environment(include_device)?,
        "session": s.integrity(),
        "clock_domains": domains,
        "delta_edges_ns": DELTA_EDGES_NS,
        "sources": sources,
    }))
}
