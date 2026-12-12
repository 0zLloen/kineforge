//! `kf-cli capture` without devices: the probe's JSON, the command line, and
//! the clock and fidelity reports of bundles written here with `Recorder`.
//! `record` is never run from here: it would open real mice.

use kf_core::input::event_flags;
use kf_core::{Annotation, Button, ClockSync, Motion, Nanos};
use kf_telemetry::json::{SessionEnd, SessionHeader, from_value};
use kf_telemetry::{FlushPolicy, Kind, Record, Recorder};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ID: &str = "6f1c2b9e-4d7a-4f3e-9c21-0a5b7d3e8f11";
const MS: i64 = 1_000_000;
/// The X clock's distance to the session clock, and a motion value: neither
/// may show in a report.
const OFFSET: i64 = 987_654_321_000_000;
const SECRET: i32 = 31_337;

fn tmp(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("capture-{name}"));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kf-cli"))
        .arg("capture")
        .args(args)
        .output()
        .unwrap()
}

#[track_caller]
fn report(args: &[&str]) -> (Value, String) {
    let o = cli(args);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{:?}: {stderr}", o.status);
    let text = String::from_utf8(o.stdout).unwrap();
    (serde_json::from_str(&text).unwrap(), text)
}

fn source(id: u16, backend: &str, level: &str, units: &str, scale: u16, rest: Value) -> Record {
    let mut value = json!({
        "id": id, "backend": backend, "input_level": level, "units": units,
        "value_scale": scale, "clock_domain": u16::from(backend == "X11RawCapture"),
        "receipt_meaning": "app_dequeue", "evidence_class": "observed", "processing": [],
        "device": {"name": "Secret Mouse"}, "serial": "SN-42",
    });
    for (k, v) in rest.as_object().unwrap() {
        value[k] = v.clone();
    }
    Record::Json {
        kind: Kind::SourceDeclare,
        value,
    }
}

/// `v` at 1 kHz; with source stamps, ones that gain 50 ns per ms.
fn motions(source: u16, v: &[(i32, i32)], scale: i32, stamped: bool, flags: u16) -> Vec<Record> {
    let record = |(i, &(dx, dy)): (usize, &(i32, i32))| {
        let t = i as i64 * MS;
        Record::Motion(Motion {
            t_ns: Nanos(t),
            src_ts_ns: stamped.then_some(Nanos(t + OFFSET + i as i64 * 50)),
            dx: dx * scale,
            dy: dy * scale,
            seq: i as u32,
            source,
            flags,
        })
    };
    v.iter().enumerate().map(record).collect()
}

/// How a log ends: `None` is torn, otherwise the `end_reason`.
type End = Option<&'static str>;
const COMPLETED: End = Some("completed");

fn bundle(root: &Path, records: Vec<Record>, end: End) -> PathBuf {
    let header: SessionHeader = from_value(&json!({
        "schema": "kineforge.session/0.1",
        "session_id": ID,
        "started_at_utc": "2026-12-02T03:04:05Z",
        "app": {"name": "test", "version": "1", "host": "my-laptop"},
        "platform": {
            "os": "linux", "kernel": "7.0", "session_type": "x11", "hostname": "my-laptop",
            "polling_hz": 1000,
            "os_version": {"hostname": "my-laptop"}, "desktop": ["my-laptop"],
            "devices": [{"name": "Secret Mouse", "vendor_id": "258a", "product_id": "2031"}],
            "display": {"refresh_hz_declared": 165.0, "edid": "my-laptop"},
            "pointer_accel": [{"profile": "flat", "speed": 0.0, "device": "Secret Mouse"}],
            "declared": {"cpi": "1600", "firmware": "Secret Mouse v1", "owner": "my-laptop"},
        },
        "clock_domains": [
            {"id": 0, "kind": "session", "meaning": "session_clock", "resolution_ns": 1,
             "offset_to_session_ns": 0, "offset_uncertainty_ns": 0, "drift_ppm": 0.0},
            {"id": 1, "kind": "x_server_ms", "meaning": "os_dispatch", "resolution_ns": MS,
             "offset_to_session_ns": -OFFSET, "offset_uncertainty_ns": i64::MAX, "drift_ppm": 0.0},
        ],
    }))
    .unwrap();
    let mut rec = Recorder::new(&header, FlushPolicy::default()).unwrap();
    for r in records {
        rec.push(r).unwrap();
    }
    let t = Nanos(60_000 * MS);
    let mut log = rec.cut(t);
    if let Some(reason) = end {
        let end: SessionEnd = from_value(&json!({
            "completed": end == COMPLETED, "end_reason": reason, "t_end_ns": t.0,
            "counts": BTreeMap::<String, u64>::new(),
        }))
        .unwrap();
        log.extend(rec.finish(end, t).unwrap());
    }
    let dir = root.join("sessions").join(ID);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("raw.kflog"), log).unwrap();
    dir
}

/// 4 s of 1 … 8 counts per report; one value is the secret.
fn pattern() -> Vec<(i32, i32)> {
    let mut v: Vec<_> = (0..4000)
        .map(|i| (1 + i / 500, if i % 2 == 0 { 1 } else { -1 }))
        .collect();
    v[1234].0 = SECRET;
    v
}

/// The pattern's source (0) and the first `emitted` of its reports.
fn pattern_source(reports: &[(i32, i32)], emitted: usize) -> Vec<Record> {
    let rest = json!({
        "evidence_class": "simulated_truth",
        "pattern": {"seed": 7, "name": "ramp", "reports": reports},
    });
    let decl = source(0, "e1_uinput", "synthetic", "counts", 1, rest);
    [vec![decl], motions(0, &reports[..emitted], 1, false, 0)].concat()
}

fn annotation(
    source: Option<u16>,
    code: u16,
    (t, first_seq): (i64, u32),
    lost: Option<u32>,
) -> Record {
    Record::Annotation(Annotation {
        t_ns: Nanos(t),
        code,
        source,
        first_seq,
        lost,
        text: "/home/my-laptop/failed".into(),
    })
}

/// What every fixture says of the header's environment.
fn environment() -> Value {
    json!({
        "app": {"name": "test", "version": "1"},
        "os": "linux", "kernel": "7.0", "session_type": "x11",
        "display": {"refresh_hz_declared": 165.0},
        "pointer_accel": [{"profile": "flat", "speed": 0.0}],
        "declared": {"cpi": "1600"},
        "missing": ["os_version", "desktop", "gpu", "polling_hz"],
        "withheld": ["mouse_model", "firmware"],
    })
}

/// The X11 source (× 1024, stamped, injected), as source 1.
fn x11(v: &[(i32, i32)]) -> Vec<Record> {
    let decl = source(
        1,
        "X11RawCapture",
        "os_unaccelerated",
        "os_units",
        1024,
        json!({
            "thread_priority": {"host": "my-laptop"},
            "pointer_accel": {"profile": "flat", "speed": 0.0, "host": "my-laptop"},
        }),
    );
    let motion = motions(1, v, 1024, true, event_flags::SUSPECT_INJECTED);
    [vec![decl], motion].concat()
}

/// The hidraw source (counts, no stamps), as source 2.
fn hidraw(v: &[(i32, i32)]) -> Vec<Record> {
    let decl = source(2, "HidrawCapture", "device_report", "counts", 1, json!({}));
    [vec![decl], motions(2, v, 1, false, 0)].concat()
}

#[test]
fn caps_list_backends_without_identity() {
    let (v, text) = report(&["caps"]);
    let list = v.as_array().unwrap();
    for c in list {
        assert_eq!(
            c.as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "availability",
                "backend",
                "level",
                "note",
                "record_as",
                "units",
                "value_scale"
            ]
        );
        let a = &c["availability"];
        let reason = match a["state"].as_str().unwrap() {
            "available" => "state",
            "needs_permission" => "how",
            "unsupported" => "why",
            s => panic!("{s}"),
        };
        assert!(!a[reason].as_str().unwrap().is_empty());
        assert!(a.get("what").is_none());
    }
    for path in ["/dev/", "/sys/", "\\\\?\\"] {
        assert!(!text.contains(path), "{path}: {text}");
    }
    #[cfg(target_os = "linux")]
    {
        let names: Vec<_> = list.iter().map(|c| c["record_as"].as_str()).collect();
        assert_eq!(names, [Some("hidraw"), Some("evdev"), Some("x11"), None]);
        let wayland = &list[3];
        assert_eq!(wayland["backend"], "WaylandRelativeCapture");
        assert_eq!(wayland["value_scale"], 256);
        let why = wayland["availability"]["why"].as_str().unwrap();
        assert!(why.contains("X-R6"), "{why}");
        assert_eq!(list[0]["level"], "device_report");
        assert_eq!(
            (&list[2]["units"], &list[2]["value_scale"]),
            (&json!("os_units"), &json!(1024))
        );
    }
}

#[test]
fn bad_command_lines_exit_2() {
    let t = tmp("usage");
    let dir = t.to_str().unwrap();
    // Every `record` line names no real backend: should one be accepted by
    // mistake, nothing is captured (and the message tells).
    const NEEDS: &str = "needs --backend";
    let cases: &[(&[&str], &str)] = &[
        (&[], "needs a command"),
        (&["nope"], "unknown capture command"),
        (&["caps", "x"], "wrong arguments"),
        (&["caps", "--out", "x"], "unknown option --out"),
        (
            &["caps", "--include-device"],
            "unknown option --include-device",
        ),
        (&["record"], NEEDS),
        (&["record", "--backend", "nope"], NEEDS),
        (&["record", "--backend", "nope", "--seconds", "1"], NEEDS),
        (&["record", "--seconds", "1", "--out", "x"], NEEDS),
        (&["record", "--backend", "nope", "--out", "x"], NEEDS),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--out",
                "x",
                "--seconds",
                "0",
            ],
            NEEDS,
        ),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--out",
                "x",
                "--seconds",
                "-1",
            ],
            "--seconds",
        ),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--out",
                "x",
                "--seconds",
                "1",
                "--events",
                "many",
            ],
            "--events",
        ),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--backend",
                "nope",
                "--seconds",
                "1",
                "--out",
                "x",
            ],
            "given twice",
        ),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--seconds",
                "1",
                "--out",
                "x",
            ],
            "unknown backend \"nope\"",
        ),
        (
            &["record", "--seconds", "1", "--out", "x", "--backend"],
            "--backend needs a value",
        ),
        (
            &[
                "record",
                "--backend",
                "nope",
                "--seconds",
                "1",
                "--out",
                "x",
                "extra",
            ],
            "wrong arguments",
        ),
        (&["clock"], "wrong arguments"),
        (&["clock", dir, dir], "wrong arguments"),
        (&["clock", "/no/such/dir"], "not a session directory"),
        (&["clock", dir, "--out"], "--out needs a value"),
        (
            &["clock", dir, "--backend", "x11"],
            "unknown option --backend",
        ),
        (&["fidelity"], "wrong arguments"),
        (&["fidelity", "/no/such/dir"], "not a session directory"),
        (
            &["fidelity", dir, "--declare", "cpi=1600"],
            "unknown option --declare",
        ),
        (&["record", "--declare"], "--declare needs KEY=VALUE"),
        (&["record", "--declare", "cpi"], "--declare needs KEY=VALUE"),
        (&["record", "--declare", "cpi="], "a value of one of"),
        (&["record", "--declare", "owner=me"], "a value of one of"),
        (
            &["record", "--declare", "cpi=1", "--declare", "cpi=2"],
            "cpi declared twice",
        ),
        (&["record", "--declare", "cpi=1"], NEEDS),
    ];
    for (args, message) in cases {
        let o = cli(args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {stderr}");
        let first = stderr.lines().next().unwrap();
        assert!(first.contains(message), "{args:?}: {first}");
        assert!(stderr.contains("usage: kf-cli") && o.stdout.is_empty());
    }
    assert!(!Path::new("x").exists());
    // No session in it: a failure, not a usage error.
    assert_eq!(cli(&["clock", dir]).status.code(), Some(1));
    fs::remove_dir_all(t).unwrap();
}

#[test]
fn clock_writes_statistics_only() {
    let t = tmp("clock");
    let sync = |t_ns, uncertainty_ns| {
        Record::ClockSync(ClockSync {
            t_ns: Nanos(t_ns),
            domain: 1,
            src_ts_ns: Nanos(t_ns + OFFSET),
            uncertainty_ns,
        })
    };
    let records = [
        x11(&pattern()),
        hidraw(&pattern()),
        vec![sync(0, 1_500_000), sync(5 * MS, 1_200_000)],
    ];
    let dir = bundle(&t, records.concat(), COMPLETED);
    let dir = dir.to_str().unwrap();
    let (v, text) = report(&["clock", dir]);
    assert_eq!(
        v["session_identity_sha256"],
        kf_store::identity_sha256(Path::new(dir)).unwrap()
    );
    assert_eq!(v["environment"], environment());
    let session = json!({
        "completed": true, "end_reason": "completed", "gaps": [], "capture_errors": [],
        "losses_without_annotation": 0,
    });
    assert_eq!(v["session"], session);
    // Not measured: the header's drift and resolution are no result.
    let domain = v["clock_domains"][1].as_object().unwrap();
    assert!(!domain.contains_key("drift_ppm") && !domain.contains_key("resolution_ns"));
    assert_eq!(domain["declared_resolution_ns"], MS);
    // The header does not know the X clock's offset, the records do.
    assert_eq!(v["clock_domains"][1]["offset_uncertainty_ns"], 1_200_000);
    assert_eq!(v["clock_domains"][1]["kind"], "x_server_ms");
    let [x, h] = &v["sources"].as_array().unwrap()[..] else {
        panic!("{v:#}")
    };
    assert_eq!(
        (&x["backend"], &x["value_scale"]),
        (&json!("X11RawCapture"), &json!(1024))
    );
    assert_eq!(
        (&x["input_level"], &x["units"]),
        (&json!("os_unaccelerated"), &json!("os_units"))
    );
    assert_eq!(
        (&x["clock_domain"], &x["seqs_lost"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(x["clock"]["n"], 4000);
    let flat = json!({"profile": "flat", "speed": 0.0});
    assert_eq!(
        (&x["pointer_accel"], &h["pointer_accel"]),
        (&flat, &Value::Null)
    );
    // 50 ns per ms, on a clock ≈ 10^15 ns away.
    assert!(
        (x["clock"]["drift_ppm"].as_f64().unwrap() - 50.0).abs() < 1e-6,
        "{x:#}"
    );
    assert_eq!(x["clock"]["src"]["resolution_ns"], 1_000_050);
    assert_eq!(x["clock"]["receipt"]["resolution_ns"], MS);
    // No stamps of its own: receipt statistics only.
    assert_eq!(
        (&h["clock"]["n"], &h["clock"]["src"]),
        (&json!(4000), &Value::Null)
    );
    for hidden in [
        "31337",
        "987654",
        "Secret",
        "258a",
        "SN-42",
        "my-laptop",
        "2026-12-02",
        "offset_to",
        ID,
    ] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    // Opted in: the mouse, still no serial number, offset or host name.
    let out = t.join("e0.json");
    let o = cli(&[
        "clock",
        dir,
        "--include-device",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(o.status.success() && o.stdout.is_empty());
    let text = fs::read_to_string(&out).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["environment"]["devices"][0]["vendor_id"], "258a");
    let declared = json!({"cpi": "1600", "firmware": "Secret Mouse v1"});
    assert_eq!(v["environment"]["declared"], declared);
    let missing = json!(["os_version", "desktop", "gpu", "polling_hz"]);
    assert_eq!(v["environment"]["missing"], missing);
    assert_eq!(v["environment"]["withheld"], json!([]));
    assert_eq!(v["sources"][0]["device"]["name"], "Secret Mouse");
    for hidden in ["31337", "987654", "SN-42", "my-laptop"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    // Never overwrites.
    let o = cli(&["clock", dir, "--out", out.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    fs::remove_dir_all(t).unwrap();
}

#[test]
fn fidelity_compares_with_the_pattern_and_the_device() {
    let t = tmp("fidelity");
    let p = pattern();
    // Four reports lost by the X path; an absolute source to leave alone.
    let mut lossy = p.clone();
    lossy.drain(2000..2004);
    let absolute = source(
        3,
        "X11RawCapture",
        "os_absolute_pointer",
        "os_units",
        1024,
        json!({}),
    );
    let records = [
        pattern_source(&p, p.len()),
        x11(&lossy),
        hidraw(&p),
        vec![absolute],
        motions(3, &p, 1024, true, event_flags::ABSOLUTE),
    ];
    let dir = bundle(&t.join("a"), records.concat(), COMPLETED);
    let (v, text) = report(&["fidelity", dir.to_str().unwrap()]);
    assert_eq!(
        v["pattern"],
        json!({
            "source": 0, "name": "ramp", "seed": 7,
            "reports": 4000, "emitted": 4000, "aborted": false,
        })
    );
    assert_eq!(v["environment"], environment());
    assert_eq!(v["session"]["end_reason"], "completed");
    let [x, h] = &v["sources"].as_array().unwrap()[..] else {
        panic!("{v:#}")
    };
    assert_eq!((&x["id"], &h["id"]), (&json!(1), &json!(2)));
    assert_eq!(
        (&x["suspect_injected"], &h["suspect_injected"]),
        (&json!(3996), &json!(0))
    );
    assert_eq!(x["fidelity"]["alignment"]["missing"], 4);
    assert_eq!(x["fidelity"]["values_equal"], false);
    assert_eq!(h["fidelity"]["values_equal"], true);
    assert_eq!(
        (&x["verdict"], &h["verdict"]),
        (&json!("mismatch"), &json!("equal"))
    );
    assert_eq!(h["fidelity"]["cumulative_error"], json!([0, 0]));
    assert_eq!(x["fingerprints"]["fractional_events"], 0);
    assert_eq!(h["fingerprints"]["stamps"], 0);
    let [r] = &v["ratio_tests"].as_array().unwrap()[..] else {
        panic!("{v:#}")
    };
    assert_eq!((&r["test"], &r["device_report"]), (&json!(1), &json!(2)));
    assert_eq!(r["ratio_test"]["verdict"], "drops");
    assert_eq!(r["caveats"], json!([]));
    for hidden in ["987654", "Secret", "SN-42", "my-laptop"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    let (v, _) = report(&["fidelity", dir.to_str().unwrap(), "--include-device"]);
    assert_eq!(v["environment"]["devices"][0]["vendor_id"], "258a");

    // Aborted after 100 reports: compared with those, and said so.
    let records = [pattern_source(&p, 100), x11(&p[..100])].concat();
    let dir = bundle(&t.join("aborted"), records, COMPLETED);
    let (v, _) = report(&["fidelity", dir.to_str().unwrap()]);
    assert_eq!(
        (&v["pattern"]["emitted"], &v["pattern"]["aborted"]),
        (&json!(100), &json!(true))
    );
    let x = &v["sources"][0];
    assert_eq!(x["verdict"], "aborted");
    assert_eq!(x["fidelity"]["emitted"], 100);
    assert_eq!(x["fidelity"]["cumulative_error"], json!([0, 0]));

    // The same events on both paths; no pattern is needed for that.
    let dir = bundle(&t.join("b"), [x11(&p), hidraw(&p)].concat(), COMPLETED);
    let (v, _) = report(&["fidelity", dir.to_str().unwrap()]);
    assert_eq!(v["pattern"], Value::Null);
    assert_eq!(v["sources"][0]["fidelity"], Value::Null);
    assert_eq!(v["ratio_tests"][0]["ratio_test"]["verdict"], "clean");

    // Nothing to compare with, a bad pattern, two of them, an unfinished log.
    let bad = json!({"pattern": {"reports": [[1, "2"]]}});
    let bad = source(0, "e1", "synthetic", "counts", 1, bad);
    let scaled = json!({"pattern": {"reports": [[1, 2]]}});
    let scaled = source(0, "e1", "synthetic", "counts", 256, scaled);
    let mut second = pattern_source(&p, 0);
    if let Record::Json { value, .. } = &mut second[0] {
        value["id"] = json!(9);
    }
    let pattern = || pattern_source(&p, p.len());
    let cases = [
        ("none", x11(&p), COMPLETED, "nothing to compare"),
        (
            "bad",
            [vec![bad], x11(&p)].concat(),
            COMPLETED,
            "pattern.reports",
        ),
        (
            "scaled",
            [vec![scaled], x11(&p)].concat(),
            COMPLETED,
            "not in counts",
        ),
        (
            "two",
            [pattern(), second, x11(&p)].concat(),
            COMPLETED,
            "more than one",
        ),
        (
            "torn",
            [pattern(), x11(&p)].concat(),
            None,
            "not a valid session",
        ),
    ];
    for (name, records, end, error) in cases {
        let dir = bundle(&t.join(name), records, end);
        let o = cli(&["fidelity", dir.to_str().unwrap()]);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{name}: {stderr}");
        assert!(stderr.contains(error), "{name}: {stderr}");
    }
    fs::remove_dir_all(t).unwrap();
}

/// 10 s of 1 … 8 counts per report.
fn long() -> Vec<(i32, i32)> {
    (0..10_000).map(|i| (1 + i / 1250, i % 3 - 1)).collect()
}

/// Source `id` of a backend that was not used for the real mouse's streams.
fn other(id: u16, backend: &str, level: &str, scale: u16, v: &[(i32, i32)]) -> Vec<Record> {
    let units = if scale == 1 { "counts" } else { "os_units" };
    let decl = source(id, backend, level, units, scale, json!({}));
    let stamped = backend == "X11RawCapture";
    [vec![decl], motions(id, v, scale.into(), stamped, 0)].concat()
}

#[test]
fn the_ratio_test_is_for_one_device() {
    let t = tmp("ratio");
    let fidelity = |name: &str, records: Vec<Record>| {
        let dir = bundle(&t.join(name), records, COMPLETED);
        report(&["fidelity", dir.to_str().unwrap()]).0["ratio_tests"].clone()
    };
    #[track_caller]
    fn refused(r: &Value, why: &str) {
        for r in r.as_array().unwrap() {
            assert_eq!(r["ratio_test"], Value::Null, "{r:#}");
            let reason = r["reason"].as_str().unwrap();
            assert!(reason.contains(why), "{reason}");
        }
        assert!(!r.as_array().unwrap().is_empty());
    }
    let v = long();
    let mouse = || [x11(&v), hidraw(&v)].concat();
    let x = "X11RawCapture";
    // A touchpad that was touched for a while, next to the mouse.
    let mut taps = vec![(0, 0); v.len()];
    taps[3000..3100].fill((5, 5));
    let touchpad = other(3, x, "os_unaccelerated", 1024, &taps);
    refused(
        &fidelity("touched", [mouse(), touchpad].concat()),
        "more than one device",
    );
    // Never touched: the mouse is the only one that moved.
    let touchpad = other(3, x, "os_unaccelerated", 1024, &[(0, 0)]);
    let r = fidelity("untouched", [mouse(), touchpad].concat());
    assert_eq!(r[0]["ratio_test"]["verdict"], "clean");
    assert_eq!(
        (&r[1]["test"], &r[1]["ratio_test"]),
        (&json!(3), &Value::Null)
    );
    // Two mice on one backend are never one: no pair among them, and with
    // both moving none with another backend.
    let second = || other(4, "HidrawCapture", "device_report", 1, &taps);
    let r = fidelity("mice", [mouse(), second()].concat());
    assert_eq!(r.as_array().unwrap().len(), 2);
    refused(&r, "more than one device");
    let dir = bundle(&t.join("two"), [hidraw(&v), second()].concat(), COMPLETED);
    let o = cli(&["fidelity", dir.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("nothing to compare"));
    // Not at the same time.
    let mut late = x11(&v[..100]);
    for r in &mut late {
        if let Record::Motion(m) = r {
            m.t_ns.0 += 20_000 * MS;
        }
    }
    let r = fidelity("late", [late, hidraw(&v)].concat());
    refused(&r, "do not overlap");
    let r = fidelity("still", [x11(&v[..0]), hidraw(&v)].concat());
    refused(&r, "did not move");
    fs::remove_dir_all(t).unwrap();
}

#[test]
fn losses_of_the_recording_are_reported_and_not_the_paths() {
    let t = tmp("gaps");
    let v = long();
    // The kernel dropped 100 reports of the hidraw source, with a gap; seqs
    // go on. The X11 stream is whole.
    let mut lossy = v.clone();
    lossy.drain(2000..2100);
    let mut l1 = hidraw(&lossy);
    for r in &mut l1 {
        if let Record::Motion(m) = r
            && m.seq >= 2000
        {
            m.t_ns.0 += 100 * MS;
        }
    }
    let dropped = annotation(Some(2), 0x0001, (2100 * MS, 2000), None);
    l1.insert(2001, dropped);
    let at_end = 10_000 * MS;
    let tail = annotation(Some(1), 0x0002, (at_end, 10_000), Some(500));
    let error = annotation(Some(1), 0x0108, (at_end, 10_500), None);
    let skipped = annotation(None, 0x0109, (at_end, 0), None);
    let records = [x11(&v), l1, vec![tail, error, skipped]].concat();
    let dir = bundle(&t.join("a"), records, COMPLETED);
    let dir = dir.to_str().unwrap();
    let session = json!({
        "completed": true, "end_reason": "completed",
        "gaps": [
            {"source": 1, "reason": "queue_overflow", "count": 1, "lost": 500, "lost_unknown": 0},
            {"source": 2, "reason": "kernel_dropped", "count": 1, "lost": 0, "lost_unknown": 1},
        ],
        "capture_errors": [{"source": 1, "count": 1}],
        "losses_without_annotation": 0,
    });
    let (clock, text) = report(&["clock", dir]);
    assert_eq!(clock["session"], session);
    assert_eq!(clock["sources"][0]["seqs_lost"], 500);
    assert_eq!(clock["sources"][1]["seqs_lost"], 0);
    assert!(!text.contains("my-laptop"));
    let (f, text) = report(&["fidelity", dir]);
    assert_eq!(f["session"], session);
    assert!(!text.contains("my-laptop"));
    let r = &f["ratio_tests"][0];
    // Not equal, and not the path's doing.
    assert_eq!(r["ratio_test"]["verdict"], "inconclusive", "{r:#}");
    let caveats = json!([
        "source 1 has a capture_error",
        "source 1 has a queue_overflow gap",
        "source 2 has a kernel_dropped gap",
    ]);
    assert_eq!(r["caveats"], caveats);

    // A seq hole nothing accounts for, a device removed after its last event,
    // and an abnormal end; the path doubles what is left.
    let doubled: Vec<_> = v[..9_000].iter().map(|&(x, y)| (2 * x, 2 * y)).collect();
    let mut x = x11(&doubled);
    x.remove(5001);
    let removed = annotation(Some(1), 0x0009, (at_end, 9_000), None);
    let records = [x, hidraw(&v), vec![removed]].concat();
    let dir = bundle(&t.join("b"), records, Some("storage_error"));
    let (clock, _) = report(&["clock", dir.to_str().unwrap()]);
    assert_eq!(clock["sources"][0]["seqs_lost"], 1);
    assert_eq!(clock["session"]["end_reason"], "storage_error");
    assert_eq!(clock["session"]["completed"], false);
    assert_eq!(clock["session"]["losses_without_annotation"], 1);
    let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
    assert_eq!(f["session"], clock["session"]);
    let r = &f["ratio_tests"][0];
    assert_eq!(r["ratio_test"]["verdict"], "inconclusive", "{r:#}");
    let caveats = json!([
        "source 1 lacks seqs without a gap",
        "the session ended by storage_error",
    ]);
    assert_eq!(r["caveats"], caveats);

    // Equal events show that nothing is missing; the caveat stays.
    let mut records = [x11(&v), hidraw(&v)].concat();
    records.push(annotation(Some(2), 0x0001, (at_end, 10_000), None));
    let dir = bundle(&t.join("c"), records, COMPLETED);
    let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
    let r = &f["ratio_tests"][0];
    assert_eq!(r["ratio_test"]["verdict"], "clean");
    assert_eq!(r["caveats"], json!(["source 2 has a kernel_dropped gap"]));

    // The X device was away for the first half: its earlier source says so.
    let mut back = other(3, "X11RawCapture", "os_unaccelerated", 1, &v[5000..]);
    for r in &mut back {
        if let Record::Motion(m) = r {
            m.t_ns.0 += 5000 * MS;
        }
    }
    let away = annotation(Some(1), 0x0009, (500 * MS, 0), None);
    let records = [x11(&[]), hidraw(&v), back, vec![away]].concat();
    let dir = bundle(&t.join("e"), records, COMPLETED);
    let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
    let r = f["ratio_tests"].as_array().unwrap();
    let r = r.iter().find(|r| r["test"] == 3).unwrap();
    assert_eq!(r["ratio_test"]["verdict"], "inconclusive", "{r:#}");
    assert_eq!(r["caveats"], json!(["source 1 has a device_removed gap"]));

    // Against a pattern: a loss of KineForge's own is no mismatch.
    let p = pattern();
    let mut x = x11(&p);
    x.drain(101..111);
    x.insert(101, annotation(Some(1), 0x0002, (110 * MS, 100), Some(10)));
    let records = [pattern_source(&p, p.len()), x].concat();
    let dir = bundle(&t.join("d"), records, COMPLETED);
    let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
    let x = &f["sources"][0];
    assert_eq!(x["fidelity"]["values_equal"], false);
    assert_eq!(x["verdict"], "inconclusive");
    assert_eq!(x["caveats"], json!(["source 1 has a queue_overflow gap"]));
    fs::remove_dir_all(t).unwrap();
}

/// `records` (a source and its motion) with a click after every 1000th event,
/// which takes a seq, and `lost` events of the path missing after each.
fn clicked(records: Vec<Record>, lost: usize) -> Vec<Record> {
    let (mut out, mut seq, mut n) = (Vec::new(), 0, 0);
    for r in records {
        let Record::Motion(m) = r else {
            out.push(r);
            continue;
        };
        n += 1;
        if n <= 1000 || (n - 1) % 1000 >= lost {
            out.push(Record::Motion(Motion { seq, ..m }));
            seq += 1;
        }
        if n % 1000 == 0 {
            out.push(Record::Button(Button {
                t_ns: m.t_ns,
                src_ts_ns: None,
                seq,
                source: m.source,
                button: 0,
                state: 1,
            }));
            seq += 1;
        }
    }
    out
}

#[test]
fn what_a_path_drops_is_not_a_loss_of_the_recording() {
    let t = tmp("drops");
    let v = long();
    let ratio = |name: &str, records| {
        let dir = bundle(&t.join(name), records, COMPLETED);
        let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
        f["ratio_tests"][0].clone()
    };
    // Clicks take seqs; the motion dropped after them is not excused.
    for (lost, want) in [(0, "clean"), (1, "drops"), (60, "drops"), (150, "drops")] {
        let records = [clicked(x11(&v), lost), clicked(hidraw(&v), 0)].concat();
        let r = ratio(&format!("click{lost}"), records);
        assert_eq!(r["ratio_test"]["verdict"], want, "{lost}: {r:#}");
        assert_eq!(r["caveats"], json!([]));
    }
    // The path stops, or starts late.
    let r = ratio("stop", [x11(&v[..5000]), hidraw(&v)].concat());
    assert_eq!(r["ratio_test"]["verdict"], "drops", "{r:#}");
    assert_eq!(r["caveats"], json!([]));
    let mut late = x11(&v);
    late.drain(1..5001);
    for (seq, r) in (0..).zip(&mut late[1..]) {
        if let Record::Motion(m) = r {
            m.seq = seq;
        }
    }
    let r = ratio("late", [late, hidraw(&v)].concat());
    assert_eq!(r["ratio_test"]["verdict"], "drops", "{r:#}");
    // Because its device went away, as recorded.
    let removed = annotation(Some(1), 0x0009, (5000 * MS, 5000), None);
    let r = ratio(
        "gone",
        [x11(&v[..5000]), hidraw(&v), vec![removed]].concat(),
    );
    assert_eq!(r["ratio_test"]["verdict"], "inconclusive", "{r:#}");
    assert_eq!(r["caveats"], json!(["source 1 has a device_removed gap"]));
    // At the end, the other source may be a little later.
    let removed = annotation(Some(1), 0x0009, (9_950 * MS, 10_000), None);
    let r = ratio("end", [x11(&v), hidraw(&v), vec![removed]].concat());
    assert_eq!(r["caveats"], json!([]), "{r:#}");
    // Not with a pattern: the device went away in it.
    let p = pattern();
    let removed = annotation(Some(1), 0x0009, (3_990 * MS, 3_990), None);
    let records = [pattern_source(&p, p.len()), x11(&p[..3990]), vec![removed]].concat();
    let dir = bundle(&t.join("pattern"), records, COMPLETED);
    let (f, _) = report(&["fidelity", dir.to_str().unwrap()]);
    assert_eq!(f["sources"][0]["verdict"], "inconclusive");
    fs::remove_dir_all(t).unwrap();
}
