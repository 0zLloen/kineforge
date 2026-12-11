//! The capture recording driver (EXPERIMENT_PLAN.md E0, E1): the session
//! header, the chosen backends, and the thread that turns their intake into a
//! KFLOG session bundle (the recorder-thread protocol of `kf_store`); and the
//! E1 comparison of such a bundle.
//!
//! Uses std and the kf crates only, never `crate::`, so that an
//! example can include it: `#[path = "../src/capture_session.rs"] mod capture_session;`
//! (with `#[allow(dead_code)]` for what it does not use).

use kf_core::input::event_flags;
use kf_core::records::annotation_code;
use kf_core::{
    Annotation, ClockKind, ClockMeaning, Gap, GapReason, InputLevel, Motion, SourceId, ValueScale,
};
use kf_input::analysis::{MAX_LATENCY_NS, Verdict, fidelity, fingerprints, ratio_test};
use kf_input::caps::OFFSET_UNKNOWN;
use kf_input::evdev_decode::is_plain_mouse;
use kf_input::{Capture, CaptureSink, Intake, SessionClock, StopHandle, capture_sink};
use kf_store::{DERIVED, MANIFEST, RAW, RESERVE, SIDECAR, SessionWriter, WriterOptions};
use kf_telemetry::json::{
    ClockDomain, SCHEMA, SessionEnd, SessionHeader, SourceDeclaration, end_reason,
};
use kf_telemetry::kfz::DERIVED_TABLES;
use kf_telemetry::validate::{Report, validate};
use kf_telemetry::{FlushPolicy, GroupReader, Record, Recorder};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often the recorder drains the rings (which hold 2 s at 8 kHz), and how
/// finely a limit is kept.
const POLL: Duration = Duration::from_millis(5);

/// Restricts capture to one test device; default: every mouse.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux backends only
#[derive(Clone, Debug, Default)]
pub struct Only {
    /// X device id (`x11`).
    pub x11_device: Option<u16>,
    /// evdev node (`evdev`).
    pub evdev_node: Option<std::path::PathBuf>,
}

/// The backends of this platform by their command-line names; those with a
/// clock of their own get `clock_domain` as its id. Nothing is opened.
pub fn backends(clock_domain: u16, only: &Only) -> Vec<(&'static str, Box<dyn Capture>)> {
    let _ = (clock_domain, only); // not every platform's backends have one
    #[cfg(target_os = "linux")]
    {
        use kf_input::linux::{evdev::EvdevCapture, hidraw::HidrawCapture, x11::X11RawCapture};
        vec![
            ("hidraw", Box::new(HidrawCapture::probe())),
            (
                "evdev",
                Box::new(EvdevCapture {
                    clock_domain,
                    only_node: only.evdev_node.clone(),
                }),
            ),
            (
                "x11",
                Box::new(X11RawCapture {
                    clock_domain,
                    only_device: only.x11_device,
                }),
            ),
        ]
    }
    #[cfg(windows)]
    {
        vec![(
            "rawinput",
            Box::new(kf_input::windows::RawInputCapture) as Box<dyn Capture>,
        )]
    }
    #[cfg(target_os = "macos")]
    {
        vec![(
            "iohid",
            Box::new(kf_input::macos::IoHidCapture { clock_domain }) as Box<dyn Capture>,
        )]
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Backends, and the header's clock domains: the session clock (0) and every
/// domain the backends list, in order.
pub type Chosen = (Vec<Box<dyn Capture>>, Vec<ClockDomain>);

/// The named backends.
pub fn choose(names: &[&str], clock: &SessionClock) -> Result<Chosen, String> {
    choose_only(names, clock, &Only::default())
}

/// [`choose`], capturing only the devices `only` names.
pub fn choose_only(names: &[&str], clock: &SessionClock, only: &Only) -> Result<Chosen, String> {
    let mut domains = vec![ClockDomain {
        id: 0,
        kind: ClockKind::Session,
        coi: None,
        meaning: ClockMeaning::SessionClock,
        resolution_ns: 1,
        offset_to_session_ns: 0,
        offset_uncertainty_ns: 0,
        drift_ppm: 0.0,
    }];
    let mut chosen = Vec::new();
    for name in names {
        let here = backends(domains.len() as u16, only);
        let known: Vec<_> = here.iter().map(|b| b.0).collect();
        let known = known.join(", ");
        let Some((_, backend)) = here.into_iter().find(|b| b.0 == *name) else {
            return Err(format!("unknown backend {name:?} (here: {known})"));
        };
        for mut d in backend.info().clock_domains {
            d.id = domains.len() as u16;
            sample_offset(&mut d, clock);
            domains.push(d);
        }
        chosen.push(backend);
    }
    Ok((chosen, domains))
}

/// Fills in the offset of a domain whose clock can be read here. The others
/// stay `OFFSET_UNKNOWN`; their backends record `clock_sync`.
fn sample_offset(d: &mut ClockDomain, clock: &SessionClock) {
    #[cfg(target_os = "linux")]
    if d.kind == ClockKind::LinuxMonotonic {
        use kf_input::{clock::offset_sample, linux::evdev::monotonic_ns};
        let s = offset_sample(clock, 16, monotonic_ns);
        d.offset_to_session_ns = s.offset_ns;
        d.offset_uncertainty_ns = s.uncertainty_ns;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (d, clock);
}

/// The environment block of EXPERIMENT_PLAN.md §0.3 for a native capture, and
/// where [`platform`] has each field; the user can declare any of them.
pub const FIELDS: [(&str, &str); 11] = [
    ("os_version", "/os_version"),
    ("kernel", "/kernel"),
    ("session_type", "/session_type"),
    ("desktop", "/desktop"),
    ("gpu", "/gpu"), // with its driver
    ("refresh_hz", "/display/refresh_hz_declared"),
    ("pointer_accel", "/pointer_accel"),
    ("mouse_model", "/devices"),
    // Nothing here can read these.
    ("firmware", "/firmware"),
    ("cpi", "/cpi"),
    ("polling_hz", "/polling_hz"),
];
/// Those that identify hardware: in a fixture on request only (§12).
const IDENTITY: [&str; 3] = ["gpu", "mouse_model", "firmware"];

/// What a session header says about where it was recorded.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    /// Adds the names and USB ids of the connected mice and the PCI ids and
    /// drivers of the GPUs (Linux).
    pub include_device: bool,
    /// What the user vouches for, by a name in [`FIELDS`].
    pub declared: BTreeMap<String, String>,
    /// [`x11_environment`], or null.
    pub x11: Value,
}

/// The fields nobody read or declared: with any of them an experiment is not
/// admissible (EXPERIMENT_PLAN.md §0.3).
pub fn missing(platform: &Value) -> Vec<&'static str> {
    let empty = |v: Option<&Value>| {
        v.is_none_or(|v| {
            v.is_null() || v.as_str() == Some("") || v.as_array().is_some_and(Vec::is_empty)
        })
    };
    let unknown = |(name, path): &(&'static str, &str)| {
        (empty(platform.pointer(path)) && empty(platform["declared"].get(name))).then_some(*name)
    };
    FIELDS.iter().filter_map(unknown).collect()
}

/// A session header without a simulation. It identifies neither the person
/// nor the machine (DATA_SPECIFICATION.md §12), unless `env` asks for that.
pub fn header(app: &str, clock_domains: Vec<ClockDomain>, env: &Environment) -> SessionHeader {
    SessionHeader {
        schema: SCHEMA.into(),
        session_id: kf_store::new_session_id(),
        started_at_utc: Some(kf_store::utc_now_rfc3339()),
        clock_domains,
        simulation: None,
        sensitivity: None,
        rest: [
            (
                "app",
                json!({"name": app, "version": env!("CARGO_PKG_VERSION")}),
            ),
            ("platform", platform(env)),
        ]
        .map(|(k, v)| (k.to_owned(), v))
        .into(),
    }
}

/// [`header`]'s `platform`; null = unknown.
fn platform(env: &Environment) -> Value {
    let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let os_version = os_release
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"'));
    let mut p = json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "os_version": os_version,
        "kernel": kernel.as_deref().map(str::trim),
        "session_type": var("XDG_SESSION_TYPE"),
        "desktop": var("XDG_CURRENT_DESKTOP"),
        "display": {"refresh_hz_declared": env.x11["refresh_hz"]},
        "pointer_accel": env.x11["pointer_accel"],
        "declared": env.declared,
    });
    if env.include_device {
        p["devices"] = devices(Path::new("/sys/class/input")).into();
        p["gpu"] = gpus(Path::new("/sys")).into();
    }
    p["missing"] = missing(&p).into();
    p
}

/// The mice in a `/sys/class/input`: sysfs only, and not `uniq`, which can be
/// a serial number.
fn devices(class: &Path) -> Vec<Value> {
    let mut found: Vec<[String; 3]> = Vec::new();
    for e in fs::read_dir(class).into_iter().flatten().flatten() {
        let device = e.path().join("device");
        let read = |name: &str| {
            let text = fs::read_to_string(device.join(name)).unwrap_or_default();
            text.trim().to_owned()
        };
        if e.file_name().as_encoded_bytes().starts_with(b"event")
            && is_plain_mouse(&read("capabilities/rel"), &read("capabilities/key"))
        {
            found.push(["name", "id/vendor", "id/product"].map(read));
        }
    }
    found.sort();
    let json = |[name, vendor, product]: [String; 3]| json!({"name": name, "vendor_id": vendor, "product_id": product});
    found.into_iter().map(json).collect()
}

/// The PCI GPUs in a `/sys`. A driver of the kernel itself has no version of
/// its own.
fn gpus(sys: &Path) -> Vec<Value> {
    let mut found: Vec<(String, String, Option<String>)> = Vec::new();
    let cards = fs::read_dir(sys.join("class/drm"));
    for e in cards.into_iter().flatten().flatten() {
        // Connectors (card0-DP-1) and render nodes repeat or lack these.
        let is_card = e.file_name().as_encoded_bytes().starts_with(b"card");
        let uevent = fs::read_to_string(e.path().join("device/uevent")).unwrap_or_default();
        let line = |key| uevent.lines().find_map(|l| l.strip_prefix(key));
        if let (true, Some(id), Some(driver)) = (is_card, line("PCI_ID="), line("DRIVER=")) {
            let version = sys.join("module").join(driver).join("version");
            let version = fs::read_to_string(version).ok();
            let version = version.map(|v| v.trim().to_owned());
            found.push((id.to_owned(), driver.to_owned(), version));
        }
    }
    found.sort();
    let json =
        |(id, driver, version)| json!({"pci_id": id, "driver": driver, "driver_version": version});
    found.into_iter().map(json).collect()
}

/// What this X session (and X device `only`) gives for [`Environment::x11`].
pub fn x11_environment(only: Option<u16>) -> Value {
    #[cfg(target_os = "linux")]
    {
        kf_input::linux::environment::x11(only).unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = only;
        Value::Null
    }
}

/// `out` must not exist, and not be where git could pick a recording up:
/// inside a work tree git must ignore all that the bundle in it can hold.
fn check_out(out: &Path, session_id: &str) -> io::Result<()> {
    let refuse = |why: &str| Err(io::Error::other(format!("{}: {why}", out.display())));
    if fs::symlink_metadata(out).is_ok() {
        return refuse("exists already (a recording needs a new directory)");
    }
    // The part that exists decides where it is (symlinks resolved).
    let full = std::path::absolute(out)?;
    let Some(existing) = full.ancestors().find(|p| p.exists()) else {
        return refuse("no such place");
    };
    let rest = full.strip_prefix(existing).expect("an ancestor");
    if rest.components().any(|c| c == Component::ParentDir) {
        return refuse("goes through a directory that does not exist");
    }
    // They name a work tree that no `.git` in it shows.
    if ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
    {
        return refuse("not while GIT_DIR, GIT_WORK_TREE or GIT_COMMON_DIR is set");
    }
    let real = existing.canonicalize()?;
    if !real.ancestors().any(|p| p.join(".git").exists()) {
        return Ok(());
    }
    // Paths below it: an ignore rule for directories matches only those, and
    // git cannot tell yet that this will be one. Not the log alone, as a rule
    // for files (`*.kflog`) or an exception (`!*.parquet`) would do for that:
    // every file of the bundle, and, in each of its directories, one with a
    // name that no rule is made for.
    let out_dir = Path::new(".").join(rest);
    let bundle = out_dir.join("sessions").join(session_id);
    let derived = bundle.join(DERIVED);
    let mut paths: Vec<PathBuf> = [&out_dir, &bundle, &derived]
        .map(|d| d.join(session_id))
        .into();
    paths.extend([RAW, RESERVE, SIDECAR, MANIFEST].map(|f| bundle.join(f)));
    paths.extend(DERIVED_TABLES.map(|t| derived.join(format!("{t}.parquet"))));
    let ignored = Command::new("git")
        .arg("-C")
        .arg(existing)
        .args(["check-ignore", "--"])
        .args(&paths)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    // It prints the ignored ones, one (quoted) path per line.
    let lines = |o: &std::process::Output| o.stdout.iter().filter(|b| **b == b'\n').count();
    if ignored.is_ok_and(|o| o.status.success() && lines(&o) == paths.len()) {
        Ok(())
    } else {
        refuse("is in a git work tree that does not ignore it")
    }
}

/// Stops the backends on every path.
struct Running(Vec<Box<dyn StopHandle>>);

impl Drop for Running {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            h.stop();
        }
    }
}

/// `end_reason` of a session in which a backend failed, or that ended because
/// every backend was gone.
pub const CAPTURE_ERROR_END: &str = "capture_error";

/// A recording in progress.
pub struct Recording {
    /// The session bundle.
    pub dir: PathBuf,
    running: Running,
    shared: Arc<Shared>,
    recorder: JoinHandle<io::Result<()>>,
}

/// What the recorder thread shares with [`Recording`].
#[derive(Default)]
struct Shared {
    /// The backends are being stopped: that they go is no failure.
    stopping: AtomicBool,
    /// Nothing more will be pushed.
    stop: AtomicBool,
    motions: AtomicU64,
}

impl Recording {
    /// Starts every backend, then creates `out` (a new directory) with the
    /// bundle in it; meanwhile the rings hold what arrives. The sink is for
    /// sources of the caller's own (a test pattern): while it or one of them
    /// is kept, the recording goes on without backends.
    pub fn start(
        out: &Path,
        header: &SessionHeader,
        backends: Vec<Box<dyn Capture>>,
        clock: SessionClock,
    ) -> io::Result<(Recording, CaptureSink)> {
        check_out(out, &header.session_id)?;
        let rec = Recorder::new(header, FlushPolicy::default()).map_err(io::Error::other)?;
        let (sink, side) = capture_sink(clock);
        let mut running = Running(Vec::new());
        for b in backends {
            let name = b.info().backend;
            let handle = b.start(sink.clone());
            let handle = handle.map_err(|e| io::Error::other(format!("{name}: {e}")))?;
            running.0.push(handle);
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::create_dir(out)?;
        let dir = kf_store::create_session_dir(out, &header.session_id)?;
        let writer = SessionWriter::create(&dir, WriterOptions::default())?;
        let shared = Arc::new(Shared::default());
        let recorder = thread::Builder::new().name("kf-recorder".into()).spawn({
            let shared = shared.clone();
            let intake = Intake::new(side);
            move || record(intake, rec, writer, clock, &shared)
        })?;
        let recording = Recording {
            dir,
            running,
            shared,
            recorder,
        };
        Ok((recording, sink))
    }

    /// Waits until `limit` has passed, `events` motion records (of all
    /// sources) were recorded, or the recorder gave up (storage error, or
    /// every backend and the sink of [`Recording::start`] are gone).
    pub fn wait(&self, limit: Duration, events: u64) {
        let start = Instant::now();
        while start.elapsed() < limit
            && self.shared.motions.load(Relaxed) < events
            && !self.recorder.is_finished()
        {
            thread::sleep(POLL);
        }
    }

    /// Stops the backends, records what they still had, and ends the session.
    /// The caller's own sources should have ended before.
    pub fn finish(self) -> io::Result<PathBuf> {
        self.shared.stopping.store(true, Release);
        drop(self.running);
        self.shared.stop.store(true, Release);
        self.recorder
            .join()
            .map_err(|_| io::Error::other("the recorder thread panicked"))??;
        Ok(self.dir)
    }
}

/// The recorder thread, until `stop` or until every producer is gone.
fn record(
    mut intake: Intake,
    mut rec: Recorder,
    writer: SessionWriter,
    clock: SessionClock,
    shared: &Shared,
) -> io::Result<()> {
    let (mut lost, mut failed) = (false, false);
    loop {
        thread::sleep(POLL);
        // Read before the poll: the pass that sees the stop also takes
        // everything that was pushed before it.
        let last = shared.stop.load(Acquire);
        let mut pushed = Ok(());
        let open = intake.poll(clock.now(), &mut |r| {
            let motion = matches!(r, Record::Motion(_));
            shared.motions.fetch_add(u64::from(motion), Relaxed);
            failed |= is_capture_error(&r);
            if pushed.is_ok() {
                pushed = rec.push(r);
            }
        });
        pushed.map_err(io::Error::other)?;
        let st = writer.status();
        rec.written(st.written_bytes);
        let now = clock.now();
        if rec.due(now) {
            // Any writer drop ends the session (kf_store writer docs).
            lost = !writer.submit(rec.cut(now)) || st.storage_error;
        }
        // Every backend is gone; read after the poll, so that it is not taken
        // for a failure when that was the stop's doing.
        failed |= !open && !shared.stopping.load(Acquire);
        if last || lost || !open {
            break;
        }
    }
    // The last regular group goes through the writer like the others, so
    // `finish` adds only the commit and session_end, which fit the reserve.
    if !lost {
        lost = !writer.submit(rec.cut(clock.now()));
    }
    let st = writer.drain();
    lost |= st.storage_error;
    let t = clock.now();
    if lost {
        rec.writer_lost(st.written_bytes, t)
            .map_err(io::Error::other)?;
    }
    let reason = if lost {
        end_reason::STORAGE_ERROR
    } else if failed {
        CAPTURE_ERROR_END
    } else {
        end_reason::COMPLETED
    };
    let end = SessionEnd {
        completed: reason == end_reason::COMPLETED,
        end_reason: reason.into(),
        t_end_ns: t.0,
        counts: BTreeMap::new(),
        dropped_chunks: 0,
        max_writer_backlog_bytes: st.max_backlog_bytes,
        interruptions: 0,
        refresh_hz_measured: None,
        raf_hz_measured: None,
        rest: BTreeMap::new(),
    };
    writer.close(rec.finish(end, t).map_err(io::Error::other)?)?;
    Ok(())
}

fn is_capture_error(r: &Record) -> bool {
    matches!(r, Record::Annotation(a) if a.code == annotation_code::CAPTURE_ERROR)
}

/// Gap annotations by source and reason.
fn gaps_json(gaps: &[Gap]) -> Vec<Value> {
    let mut counts: BTreeMap<(Option<SourceId>, u16), [u64; 3]> = BTreeMap::new();
    for g in gaps {
        let n = counts.entry((g.source, g.reason.code())).or_default();
        n[0] += 1;
        n[1] += g.lost.map_or(0, u64::from);
        n[2] += u64::from(g.lost.is_none());
    }
    counts
        .into_iter()
        .map(|((source, code), [n, lost, unknown])| {
            let reason = GapReason::from_code(code).map(reason_name);
            json!({"source": source, "reason": reason, "count": n, "lost": lost, "lost_unknown": unknown})
        })
        .collect()
}

/// `KernelDropped` as DATA_SPECIFICATION.md §6.7 spells it: `kernel_dropped`.
fn reason_name(r: GapReason) -> String {
    let mut name = String::new();
    for c in format!("{r:?}").chars() {
        if c.is_ascii_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.push(c.to_ascii_lowercase());
    }
    name
}

/// Validates a bundle's log and summarises what it holds: counts per source,
/// gaps, issues, notes; and whether it is valid and complete.
pub fn summary(dir: &Path) -> io::Result<(Value, bool)> {
    let log = || File::open(dir.join(RAW)).map(BufReader::new);
    let report = validate(log()?);
    let mut counts: BTreeMap<SourceId, (u64, u64)> = BTreeMap::new();
    let mut gaps: Vec<Gap> = Vec::new();
    let mut notes: Vec<Annotation> = Vec::new();
    for group in GroupReader::new(log()?).map_err(io::Error::other)? {
        for r in group.records() {
            match r {
                Record::Motion(m) => counts.entry(m.source).or_default().0 += 1,
                Record::Button(b) => counts.entry(b.source).or_default().1 += 1,
                Record::Annotation(a) => match a.gap() {
                    Some(g) => gaps.push(g),
                    None => notes.push(a.clone()),
                },
                _ => {}
            }
        }
    }
    let sources: Vec<Value> = report
        .sources
        .values()
        .map(|d| {
            let (motion, button) = counts.get(&d.id).copied().unwrap_or_default();
            json!({
                "id": d.id, "backend": d.backend, "input_level": d.input_level,
                "processing": d.processing, "input_motion": motion, "input_button": button,
            })
        })
        .collect();
    let notes: Vec<Value> = notes
        .iter()
        .map(|a| json!({"code": a.code, "source": a.source, "text": a.text}))
        .collect();
    let (errors, warnings) = report.issue_counts();
    let issues: Vec<String> = report
        .issues
        .iter()
        .take(20)
        .map(ToString::to_string)
        .collect();
    let completed = report.session_end.as_ref().is_some_and(|e| e.completed);
    let ok = report.is_valid() && completed;
    let out = json!({
        "session_dir": dir,
        "valid": report.is_valid(),
        "completed": completed,
        "sources": sources,
        "gaps": gaps_json(&gaps),
        "losses_without_annotation": report.losses.iter().filter(|l| !l.annotated).count(),
        "errors": errors,
        "warnings": warnings,
        "issues": issues,
        "notes": notes,
        "session_end": report.session_end,
    });
    Ok((out, ok))
}

/// A valid session bundle, with every motion record in memory.
// ponytail: 40 B per record, ≈ 1.2 GB for an hour at 8 kHz; stream per source
// if recordings ever get that long.
pub struct Session {
    pub identity: String,
    pub report: Report,
    motions: BTreeMap<SourceId, Vec<Motion>>,
    /// In log order.
    pub gaps: Vec<Gap>,
    /// `capture_error` annotations per source. Their texts are the operating
    /// system's, so no fixture shows them.
    capture_errors: BTreeMap<Option<SourceId>, u64>,
    /// Smallest uncertainty of the `clock_sync` records, per domain.
    pub sync: BTreeMap<u16, i64>,
}

impl Session {
    pub fn load(dir: &Path) -> Result<Session, Box<dyn Error>> {
        let report = validate(kf_store::session_stream(dir)?);
        if let Some(e) = report.errors().next() {
            return Err(format!("{}: not a valid session: {e}", dir.display()).into());
        }
        let mut s = Session {
            identity: kf_store::identity_sha256(dir)?,
            report,
            motions: BTreeMap::new(),
            gaps: Vec::new(),
            capture_errors: BTreeMap::new(),
            sync: BTreeMap::new(),
        };
        for group in GroupReader::new(kf_store::session_stream(dir)?)? {
            for r in group.records() {
                match r {
                    Record::Motion(m) => s.motions.entry(m.source).or_default().push(*m),
                    Record::ClockSync(c) => {
                        let best = s.sync.entry(c.domain).or_insert(OFFSET_UNKNOWN);
                        *best = c.uncertainty_ns.min(*best);
                    }
                    Record::Annotation(a) if is_capture_error(r) => {
                        *s.capture_errors.entry(a.source).or_default() += 1;
                    }
                    Record::Annotation(a) => s.gaps.extend(a.gap()),
                    _ => {}
                }
            }
        }
        Ok(s)
    }

    pub fn motions(&self, source: SourceId) -> &[Motion] {
        self.motions.get(&source).map_or(&[], Vec::as_slice)
    }

    /// Seqs of a source that are not in the log, also before its first and
    /// after its last event. (A kernel's loss takes no seqs: see `gaps`.)
    pub fn seqs_lost(&self, source: SourceId) -> u64 {
        let overflow = [GapReason::QueueOverflow, GapReason::RecordQueueOverflow];
        let annotated = self.gaps.iter();
        let annotated = annotated
            .filter(|g| g.source == Some(source) && overflow.contains(&g.reason))
            .map(|g| g.lost.map_or(0, u64::from));
        let silent = self.report.losses.iter();
        let silent = silent.filter(|l| l.source == source && !l.annotated);
        annotated.sum::<u64>() + silent.map(|l| l.count).sum::<u64>()
    }

    /// How the session went, for a fixture: without the bundle, nothing else
    /// tells what the streams lack.
    pub fn integrity(&self) -> Value {
        let end = self.report.session_end.as_ref();
        let errors = self.capture_errors.iter();
        let losses = self.report.losses.iter();
        json!({
            "completed": end.is_some_and(|e| e.completed),
            "end_reason": end.map(|e| &e.end_reason),
            "gaps": gaps_json(&self.gaps),
            "capture_errors": errors.map(|(s, n)| json!({"source": s, "count": n})).collect::<Vec<_>>(),
            "losses_without_annotation": losses.filter(|l| !l.annotated).count(),
        })
    }

    /// Why a difference between these sources may not be their paths' doing.
    /// That a device was removed takes nothing away if none of them moved more
    /// than `latency_ns` after that.
    fn caveats(&self, sources: &[SourceId], latency_ns: i64) -> Vec<String> {
        let mut why: Vec<String> = Vec::new();
        match &self.report.session_end {
            Some(e) if e.completed => {}
            Some(e) => why.push(format!("the session ended by {}", e.end_reason)),
            None => why.push("the session has no end".into()),
        }
        let concerns = |s: Option<SourceId>| s.is_none_or(|s| sources.contains(&s));
        let of = |s: Option<SourceId>| s.map_or("the session".into(), |s| format!("source {s}"));
        let last = sources.iter().filter_map(|s| self.motions(*s).last());
        let last = last.map(|m| m.t_ns.0.saturating_sub(latency_ns)).max();
        for g in self.gaps.iter().filter(|g| concerns(g.source)) {
            let removed = g.reason == GapReason::DeviceRemoved;
            if !(removed && last.is_none_or(|t| t <= g.t_ns.0)) {
                why.push(format!(
                    "{} has a {} gap",
                    of(g.source),
                    reason_name(g.reason)
                ));
            }
        }
        for s in self.capture_errors.keys().filter(|s| concerns(**s)) {
            why.push(format!("{} has a capture_error", of(*s)));
        }
        let silent = self.report.losses.iter().filter(|l| !l.annotated);
        for l in silent.filter(|l| sources.contains(&l.source)) {
            why.push(format!("source {} lacks seqs without a gap", l.source));
        }
        why.sort();
        why.dedup();
        why
    }

    /// The environment block (EXPERIMENT_PLAN.md §0.3): what the header says
    /// about where the session ran, and what it does not. An allow-list, as a
    /// header may hold anything.
    pub fn environment(&self, include_device: bool) -> Result<Value, &'static str> {
        let h = self.report.header.as_ref().ok_or("no session_header")?;
        let platform = h.rest.get("platform");
        let part = |k| platform.and_then(|p| p.get(k));
        let keys = [
            "os",
            "arch",
            "os_version",
            "kernel",
            "session_type",
            "desktop",
        ];
        let mut env = pick(platform, &keys);
        // Withheld below.
        for k in ["devices", "gpu"] {
            env.extend(part(k).map(|v| (k.to_owned(), v.clone())));
        }
        let accel = part("pointer_accel").and_then(Value::as_array);
        let accel = accel.into_iter().flatten();
        env.extend(
            [
                ("app", pick(h.rest.get("app"), &["name", "version"]).into()),
                (
                    "display",
                    pick(part("display"), &["refresh_hz_declared"]).into(),
                ),
                (
                    "pointer_accel",
                    accel
                        .map(|a| pick(Some(a), &["profile", "speed"]))
                        .collect(),
                ),
                (
                    "declared",
                    pick(part("declared"), &FIELDS.map(|f| f.0)).into(),
                ),
            ]
            .map(|(k, v)| (k.to_owned(), v)),
        );
        let mut env = Value::from(env);
        let missing = missing(&env);
        let mut withheld = Vec::new();
        if !include_device {
            withheld.extend(IDENTITY.into_iter().filter(|k| !missing.contains(k)));
            let hide = |of: Option<&mut Value>, keys: &[&str]| {
                let of = of.and_then(Value::as_object_mut).expect("built here");
                of.retain(|k, _| !keys.contains(&k.as_str()));
            };
            hide(Some(&mut env), &["devices", "gpu"]);
            hide(env.get_mut("declared"), &IDENTITY);
        }
        env["missing"] = missing.into();
        env["withheld"] = withheld.into();
        Ok(env)
    }

    /// A declaration's fields that say how to read the source's values; an
    /// allow-list, because `rest` may hold anything.
    pub fn label(&self, d: &SourceDeclaration) -> Value {
        json!({
            "id": d.id,
            "backend": d.backend,
            "input_level": d.input_level,
            "units": d.units,
            "value_scale": d.value_scale,
            "clock_domain": d.clock_domain,
            "receipt_meaning": d.receipt_meaning,
            "evidence_class": d.evidence_class,
            "processing": d.processing,
            "pointer_accel": d.rest.get("pointer_accel").filter(|a| a.is_object())
                .map(|a| pick(Some(a), &["profile", "speed"])),
            "thread_priority": scalar(d.rest.get("thread_priority")),
        })
    }
}

/// The named fields of an object, less what may hold anything itself.
fn pick(v: Option<&Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| Some(((*k).to_owned(), scalar(v?.get(k))?.clone())))
        .collect()
}

fn scalar(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_object() && !v.is_array())
}

/// A relative source and the scale of its values.
type Relative<'a> = (&'a SourceDeclaration, ValueScale);

/// The dual-source ratio test of every device report source with every source
/// of another backend. A pair without a test has the reason instead: the
/// declarations name no device, and a backend declares one source per device,
/// so two of its sources are never the same one, and a pair is known to be
/// only if nothing else moved on either backend.
fn ratio_tests(s: &Session, relative: &[Relative]) -> Vec<Value> {
    let moves = |m: &&Motion| m.dx != 0 || m.dy != 0;
    let span = |d: &SourceDeclaration| {
        let mut events = s.motions(d.id).iter().filter(moves).map(|m| m.t_ns);
        let first = events.next()?;
        Some((first, events.next_back().unwrap_or(first)))
    };
    let moving = |d: &SourceDeclaration| {
        let same = relative.iter().filter(|(o, _)| o.backend == d.backend);
        same.filter(|(o, _)| span(o).is_some()).count()
    };
    let mut tests = Vec::new();
    for (l1, scale) in relative {
        if l1.input_level != InputLevel::DeviceReport || *scale != ValueScale::X1 {
            continue;
        }
        for (test, scale) in relative.iter().filter(|(d, _)| d.backend != l1.backend) {
            let why = match (span(test), span(l1)) {
                (None, _) | (_, None) => Some("one of them did not move"),
                _ if moving(test) > 1 || moving(l1) > 1 => Some(
                    "more than one device moved on one of the backends: which is which is not \
                     recorded",
                ),
                (Some(a), Some(b)) if a.1 < b.0 || b.1 < a.0 => Some("they do not overlap in time"),
                _ => None,
            };
            let mut v = match why {
                Some(why) => json!({"ratio_test": null, "reason": why}),
                None => ratio(s, test, *scale, l1),
            };
            v["test"] = test.id.into();
            v["device_report"] = l1.id.into();
            tests.push(v);
        }
    }
    tests
}

/// The ratio test of two sources of one device; the only user of `ratio_test`,
/// which knows nothing of what the recording lacks. So where something may be
/// missing, only `clean` stands (equal events show by themselves that nothing
/// is), and no other verdict is put on the path.
fn ratio(
    s: &Session,
    test: &SourceDeclaration,
    scale: ValueScale,
    l1: &SourceDeclaration,
) -> Value {
    let mut r = ratio_test(s.motions(test.id), scale, s.motions(l1.id));
    // A device that was away comes back as another source of its backend.
    let sources = s.report.sources.values();
    let concerned = sources.filter(|d| d.backend == test.backend || d.backend == l1.backend);
    let concerned: Vec<_> = concerned.map(|d| d.id).collect();
    let caveats = s.caveats(&concerned, MAX_LATENCY_NS);
    if !caveats.is_empty() && r.verdict != Verdict::Clean {
        r.verdict = Verdict::Inconclusive;
    }
    json!({"ratio_test": r, "caveats": caveats})
}

/// A test pattern and what was emitted of it.
struct Pattern<'a> {
    source: &'a SourceDeclaration,
    json: &'a Value,
    planned: Vec<(i32, i32)>,
    /// The source's recorded events: what was written to the device.
    emitted: Vec<(i32, i32)>,
}

impl Pattern<'_> {
    /// Not emitted as planned (or the record of it has holes).
    fn aborted(&self) -> bool {
        self.emitted != self.planned
    }
}

/// The synthetic source with a `pattern`, if there is one.
fn find_pattern(s: &Session) -> Result<Option<Pattern<'_>>, Box<dyn Error>> {
    let mut found = None;
    for source in s.report.sources.values() {
        let Some(json) = source.rest.get("pattern") else {
            continue;
        };
        if source.input_level != InputLevel::Synthetic {
            continue;
        }
        if found.is_some() {
            return Err("more than one source has a pattern: which was captured?".into());
        }
        let bad = |e: &dyn std::fmt::Display| format!("source {}: pattern.reports: {e}", source.id);
        let planned = json.get("reports").cloned().unwrap_or_default();
        let planned = serde_json::from_value(planned).map_err(|e| bad(&e))?;
        if source.scale() != Some(ValueScale::X1) {
            return Err(bad(&"the source is not in counts").into());
        }
        let emitted = s.motions(source.id).iter().map(|m| (m.dx, m.dy));
        found = Some(Pattern {
            source,
            json,
            planned,
            emitted: emitted.collect(),
        });
    }
    Ok(found)
}

/// The E1 comparison of a bundle's relative sources with the pattern that was
/// emitted (a synthetic source's events), and with every device report
/// source. Both need only one of them.
pub fn fidelity_report(dir: &Path, include_device: bool) -> Result<Value, Box<dyn Error>> {
    let s = Session::load(dir)?;
    let pattern = find_pattern(&s)?;
    // Positions are no motion, and the pattern is not compared with itself.
    let relative: Vec<Relative> = s
        .report
        .sources
        .values()
        .filter(|d| {
            !matches!(
                d.input_level,
                InputLevel::Synthetic | InputLevel::OsAbsolutePointer | InputLevel::BrowserUnlocked
            )
        })
        .filter_map(|d| Some((d, d.scale()?)))
        .collect();
    let ratios = ratio_tests(&s, &relative);
    if pattern.is_none() && ratios.is_empty() {
        return Err(
            "nothing to compare with: no synthetic source has a pattern, and there is no \
             device_report source next to one of another backend"
                .into(),
        );
    }
    let sources: Vec<Value> = relative
        .iter()
        .map(|(d, scale)| {
            let m = s.motions(d.id);
            // Tells the test device's source from the real mouse's.
            let suspect = m
                .iter()
                .filter(|m| m.flags & event_flags::SUSPECT_INJECTED != 0);
            let mut v = s.label(d);
            v["input_motion"] = m.len().into();
            v["suspect_injected"] = suspect.count().into();
            v["fingerprints"] = json!(fingerprints(m, *scale));
            v["fidelity"] = Value::Null;
            if let Some(p) = &pattern {
                let f = fidelity(&p.emitted, m, *scale);
                let caveats = s.caveats(&[d.id, p.source.id], 0);
                v["verdict"] = if p.aborted() {
                    "aborted" // what was under way may be missing
                } else if f.values_equal {
                    "equal"
                } else if caveats.is_empty() {
                    "mismatch"
                } else {
                    "inconclusive"
                }
                .into();
                v["fidelity"] = json!(f);
                v["caveats"] = caveats.into();
            }
            v
        })
        .collect();
    Ok(json!({
        "experiment": "E1",
        "algorithm": "kf_input::analysis",
        "algorithm_version": env!("CARGO_PKG_VERSION"),
        "evidence_class": "derived",
        "session_identity_sha256": s.identity,
        "environment": s.environment(include_device)?,
        "session": s.integrity(),
        "pattern": pattern.as_ref().map(|p| json!({
            "source": p.source.id,
            "name": scalar(p.json.get("name")),
            "seed": scalar(p.json.get("seed")),
            "reports": p.planned.len(),
            "emitted": p.emitted.len(),
            "aborted": p.aborted(),
        })),
        "sources": sources,
        "ratio_tests": ratios,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kf_core::Nanos;
    use kf_core::{
        GapReason, InputLevel, ReceiptMeaning, Units, ValueScale, records::annotation_code,
    };
    use kf_input::{Availability, CaptureError, CaptureInfo, SourceTx};
    use kf_telemetry::json::SourceDeclaration;

    /// A temporary directory, removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("kf-capture-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_header_lists_the_domains_and_no_identity() {
        let clock = SessionClock::start();
        let names: Vec<_> = backends(0, &Only::default()).iter().map(|b| b.0).collect();
        // Reversed, so that the ids follow the choice and not the list.
        let reversed: Vec<_> = names.iter().rev().copied().collect();
        let (chosen, domains) = choose(&reversed, &clock).unwrap();
        assert_eq!(chosen.len(), names.len());
        assert_eq!(
            domains.iter().map(|d| d.id).collect::<Vec<_>>(),
            (0..domains.len() as u16).collect::<Vec<_>>()
        );
        assert_eq!(domains[0].meaning, ClockMeaning::SessionClock);
        #[cfg(target_os = "linux")]
        {
            let [_, x, mono] = &domains[..] else {
                panic!("{domains:?}")
            };
            let unknown = kf_input::caps::OFFSET_UNKNOWN;
            assert_eq!(
                (x.kind, x.offset_uncertainty_ns),
                (ClockKind::XServerMs, unknown)
            );
            assert_eq!(mono.kind, ClockKind::LinuxMonotonic);
            assert!((0..1_000_000).contains(&mono.offset_uncertainty_ns));
            // session = monotonic + offset, now.
            let now = kf_input::linux::evdev::monotonic_ns() + mono.offset_to_session_ns;
            assert!((clock.now().0 - now).abs() < 1_000_000_000);
        }
        let h = header("test", domains, &Environment::default());
        assert!(h.simulation.is_none() && h.sensitivity.is_none());
        assert_eq!(h.rest.keys().collect::<Vec<_>>(), ["app", "platform"]);
        let platform = h.rest["platform"].as_object().unwrap();
        assert_eq!(
            platform.keys().collect::<Vec<_>>(),
            [
                "arch",
                "declared",
                "desktop",
                "display",
                "kernel",
                "missing",
                "os",
                "os_version",
                "pointer_accel",
                "session_type"
            ]
        );
        assert_eq!(platform["os"], std::env::consts::OS);

        assert!(choose(&["nope"], &clock).is_err_and(|e| e.contains("nope")));
        // Every recordable backend is listed by `capabilities`.
        let caps = kf_input::capabilities();
        for (_, b) in backends(0, &Only::default()) {
            assert!(caps.iter().any(|c| c.backend == b.info().backend));
        }
    }

    #[test]
    fn devices_are_mice_without_serial_numbers() {
        let class = Dir::new("sysfs");
        // BTN_LEFT..BTN_EXTRA; KEY_A added: a keyboard.
        for (node, key) in [
            ("event3", "1f0000 0 0 0 0"),
            ("event4", "1f0000 0 0 0 40000000"),
        ] {
            let d = class.0.join(node).join("device");
            fs::create_dir_all(d.join("capabilities")).unwrap();
            fs::create_dir_all(d.join("id")).unwrap();
            fs::write(d.join("capabilities/rel"), "903\n").unwrap();
            fs::write(d.join("capabilities/key"), key).unwrap();
            fs::write(d.join("name"), "Some Mouse\n").unwrap();
            fs::write(d.join("uniq"), "serial-1234\n").unwrap();
            fs::write(d.join("id/vendor"), "258a\n").unwrap();
            fs::write(d.join("id/product"), "2031\n").unwrap();
        }
        assert_eq!(
            devices(&class.0),
            [json!({"name": "Some Mouse", "vendor_id": "258a", "product_id": "2031"})]
        );
        assert_eq!(devices(&class.0.join("missing")), [0; 0]);
        // Only on request.
        let env = Environment {
            include_device: true,
            ..Default::default()
        };
        assert!(
            header("test", vec![], &env).rest["platform"]
                .get("devices")
                .is_some()
        );
    }

    #[test]
    fn gpus_are_cards_with_their_driver() {
        let sys = Dir::new("gpus");
        let drm = sys.0.join("class/drm");
        for (node, uevent) in [
            (
                "card0",
                "DRIVER=nvidia\nPCI_CLASS=30000\nPCI_ID=10DE:2684\n",
            ),
            ("card1", "DRIVER=amdgpu\nPCI_ID=1002:744C\n"),
            ("card0-DP-1", "DEVNAME=dri/card0\n"),
            ("renderD128", "DRIVER=nvidia\nPCI_ID=10DE:2684\n"),
        ] {
            fs::create_dir_all(drm.join(node).join("device")).unwrap();
            fs::write(drm.join(node).join("device/uevent"), uevent).unwrap();
        }
        fs::create_dir_all(sys.0.join("module/nvidia")).unwrap();
        fs::write(sys.0.join("module/nvidia/version"), "615.1\n").unwrap();
        assert_eq!(
            gpus(&sys.0),
            [
                json!({"pci_id": "1002:744C", "driver": "amdgpu", "driver_version": null}),
                json!({"pci_id": "10DE:2684", "driver": "nvidia", "driver_version": "615.1"}),
            ]
        );
        assert_eq!(gpus(&sys.0.join("none")), [0; 0]);
    }

    #[test]
    fn the_environment_names_what_it_lacks() {
        let mut env = Environment::default();
        let lacks = |env: &Environment| {
            let h = header("test", vec![], env);
            let m = h.rest["platform"]["missing"].as_array().unwrap().clone();
            let m: Vec<String> = m.iter().map(|v| v.as_str().unwrap().into()).collect();
            m
        };
        let all = lacks(&env);
        let unread = [
            "gpu",
            "refresh_hz",
            "pointer_accel",
            "mouse_model",
            "firmware",
            "cpi",
            "polling_hz",
        ];
        for f in unread {
            assert!(all.iter().any(|m| m == f), "{f}: {all:?}");
        }
        // Read, or declared.
        env.x11 =
            json!({"refresh_hz": 165.0, "pointer_accel": [{"profile": "flat", "speed": 0.0}]});
        env.declared = [("cpi", "1600"), ("gpu", "none")]
            .map(|(k, v)| (k.into(), v.into()))
            .into();
        let left = lacks(&env);
        for f in ["refresh_hz", "pointer_accel", "cpi", "gpu"] {
            assert!(!left.iter().any(|m| m == f), "{f}: {left:?}");
        }
        assert_eq!(left.len(), all.len() - 4);
        // Nothing read is nothing known.
        env.x11 = json!({"refresh_hz": null, "pointer_accel": []});
        assert_eq!(lacks(&env).len(), all.len() - 2);
        for (name, _) in FIELDS {
            env.declared.insert(name.into(), "x".into());
        }
        assert_eq!(lacks(&env), [""; 0]);
    }

    #[test]
    fn recordings_stay_out_of_git() {
        let t = Dir::new("git");
        let check_out = |p: &Path| check_out(p, &kf_store::new_session_id());
        assert!(check_out(&t.0.join("new/one")).is_ok());
        assert!(check_out(&t.0).is_err(), "exists");
        #[cfg(unix)] // Windows resolves it without looking
        assert!(check_out(&t.0.join("missing/../new")).is_err());
        // A work tree in which nothing is ignored (or git is not installed,
        // or refuses: the answer is the same).
        let tree = t.0.join("tree");
        fs::create_dir_all(tree.join(".git")).unwrap();
        fs::create_dir(tree.join("sub")).unwrap();
        for p in ["new", "sub/new", "sub/../new"] {
            let e = check_out(&tree.join(p)).unwrap_err();
            assert!(e.to_string().contains("git work tree"), "{e}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tree.join("sub"), t.0.join("link")).unwrap();
            assert!(check_out(&t.0.join("link/new")).is_err());
        }
        // A real one that ignores capture/.
        fs::remove_dir(tree.join(".git")).unwrap();
        let init = Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&tree)
            .status();
        if init.is_ok_and(|s| s.success()) {
            fs::write(tree.join(".gitignore"), "capture/\n").unwrap();
            assert!(check_out(&tree.join("capture")).is_ok());
            assert!(check_out(&tree.join("capture/a/b")).is_ok());
            assert!(check_out(&tree.join("other")).is_err());
            // Rules that the log matches, or all but the exported tables, are
            // not enough.
            for rules in [
                "*.kflog\n",
                "raw.*\n",
                "*\n!*/\n!*.parquet\n",
                "x\n",
                "raw.*\n*.json\nderived/input_motion.parquet\n",
                "*.parquet\nraw.*\n*.json\n",
            ] {
                fs::write(tree.join(".gitignore"), rules).unwrap();
                assert!(check_out(&tree.join("other")).is_err(), "{rules}");
            }
            for rules in ["other\n", "other/*\n", "*\n"] {
                fs::write(tree.join(".gitignore"), rules).unwrap();
                assert!(check_out(&tree.join("other")).is_ok(), "{rules}");
            }
        }
    }

    fn declaration(backend: &str) -> SourceDeclaration {
        kf_telemetry::json::from_value(&json!({
            "id": 0, "backend": backend, "input_level": "synthetic", "units": "counts",
            "value_scale": 1, "clock_domain": 0, "receipt_meaning": "app_dequeue",
            "evidence_class": "simulated_truth",
        }))
        .unwrap()
    }

    /// Pushes one motion and is gone, with an error or as a device that was
    /// unplugged.
    struct Dying(kf_input::EndReason);

    impl Capture for Dying {
        fn info(&self) -> CaptureInfo {
            Fake { fail: false }.info()
        }

        fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
            let mut tx = sink.declare(declaration("Dying")).unwrap();
            tx.motion(sink.clock().now(), None, 1, 0, 0);
            tx.end(self.0);
            Ok(Box::new(Dead))
        }
    }

    struct Dead;

    impl StopHandle for Dead {
        fn stop(self: Box<Self>) {}
    }

    #[test]
    fn a_recording_without_a_live_backend_ends_early_and_is_not_ok() {
        use kf_input::EndReason::{DeviceRemoved, Error};
        let t = Dir::new("dying");
        let clock = SessionClock::start();
        let h = header(
            "test",
            choose(&[], &clock).unwrap().1,
            &Environment::default(),
        );
        for (name, reason) in [
            ("error", Error("gone".into())),
            ("unplugged", DeviceRemoved),
        ] {
            let backends: Vec<Box<dyn Capture>> = vec![Box::new(Dying(reason))];
            let (rec, _) = Recording::start(&t.0.join(name), &h, backends, clock).unwrap();
            let start = Instant::now();
            rec.wait(Duration::from_secs(60), 100);
            assert!(start.elapsed() < Duration::from_secs(30), "{name}");
            let (s, ok) = summary(&rec.finish().unwrap()).unwrap();
            assert!(!ok && s["valid"] == true, "{name}: {s:#}");
            assert_eq!(s["session_end"]["end_reason"], CAPTURE_ERROR_END);
            assert_eq!(s["sources"][0]["input_motion"], 1);
        }
        // One of two died: the other goes on, and the end tells.
        let backends: Vec<Box<dyn Capture>> = vec![
            Box::new(Dying(Error("gone".into()))),
            Box::new(Fake { fail: false }),
        ];
        let (rec, _) = Recording::start(&t.0.join("one"), &h, backends, clock).unwrap();
        rec.wait(Duration::from_millis(50), u64::MAX);
        assert!(!rec.recorder.is_finished());
        let (s, ok) = summary(&rec.finish().unwrap()).unwrap();
        assert!(!ok, "{s:#}");
        assert_eq!(s["session_end"]["end_reason"], CAPTURE_ERROR_END);
        assert_eq!(s["sources"][1]["input_motion"], 101);
    }

    /// Pushes 100 motions at the start and one, with a button, at the stop.
    struct Fake {
        fail: bool,
    }

    struct FakeStop(CaptureSink, SourceTx);

    impl Capture for Fake {
        fn info(&self) -> CaptureInfo {
            CaptureInfo {
                backend: "Fake",
                availability: Availability::Available,
                level: InputLevel::Synthetic,
                units: Units::Counts,
                value_scale: ValueScale::X1,
                receipt_meaning: ReceiptMeaning::AppDequeue,
                clock_domains: vec![],
                processing: vec![],
                note: None,
            }
        }

        fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
            if self.fail {
                return Err(CaptureError::Failed("no".into()));
            }
            let mut tx = sink.declare(declaration("Fake")).unwrap();
            for i in 0..100 {
                tx.motion(sink.clock().now(), None, i, 0, 0);
            }
            tx.gap(sink.clock().now(), GapReason::KernelDropped, None);
            Ok(Box::new(FakeStop(sink, tx)))
        }
    }

    impl StopHandle for FakeStop {
        fn stop(self: Box<Self>) {
            let FakeStop(sink, mut tx) = *self;
            let t = sink.clock().now();
            tx.motion(t, None, 7, 7, 0);
            tx.button(t, None, 0, 1);
            sink.annotate(Annotation {
                t_ns: t,
                code: annotation_code::DEVICE_SKIPPED,
                source: None,
                first_seq: 0,
                lost: None,
                text: "skipped".into(),
            });
            tx.end(kf_input::EndReason::DeviceRemoved);
        }
    }

    #[test]
    fn a_recording_is_a_valid_session() {
        let t = Dir::new("record");
        let clock = SessionClock::start();
        let (_, domains) = choose(&[], &clock).unwrap();
        let h = header("test", domains, &Environment::default());
        let out = t.0.join("a/b");
        let two: Vec<Box<dyn Capture>> = vec![
            Box::new(Fake { fail: false }),
            Box::new(Fake { fail: false }),
        ];
        let (rec, sink) = Recording::start(&out, &h, two, clock).unwrap();
        // Ends by the count: the time limit would be an hour.
        rec.wait(Duration::from_secs(3600), 200);
        // A source of the caller's own, still open when the session ends.
        let mut own = sink.declare(declaration("pattern")).unwrap();
        own.motion(clock.now(), None, 1, 1, 0);
        let dir = rec.finish().unwrap();
        drop(own);
        assert_eq!(dir, out.join("sessions").join(&h.session_id));
        let (s, ok) = summary(&dir).unwrap();
        assert!(ok, "{s:#}");
        assert_eq!((&s["valid"], &s["completed"]), (&json!(true), &json!(true)));
        let counts: Vec<_> = s["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| (x["input_motion"].as_u64(), x["input_button"].as_u64()))
            .collect();
        assert_eq!(
            counts,
            [
                (Some(101), Some(1)),
                (Some(101), Some(1)),
                (Some(1), Some(0))
            ]
        );
        let gaps: Vec<_> = s["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| (g["source"].as_u64(), g["reason"].as_str().unwrap()))
            .collect();
        assert_eq!(
            gaps,
            [
                (Some(0), "kernel_dropped"),
                (Some(0), "device_removed"),
                (Some(1), "kernel_dropped"),
                (Some(1), "device_removed")
            ]
        );
        assert_eq!(s["notes"].as_array().unwrap().len(), 2);
        // The header is the one given, and the directory is used once.
        let r = validate(BufReader::new(File::open(dir.join(RAW)).unwrap()));
        assert_eq!(r.header, Some(h.clone()));
        assert!(Recording::start(&out, &h, vec![], clock).is_err());
    }

    #[test]
    fn a_backend_that_cannot_start_leaves_nothing_behind() {
        let t = Dir::new("fail");
        let clock = SessionClock::start();
        let h = header(
            "test",
            choose(&[], &clock).unwrap().1,
            &Environment::default(),
        );
        let both: Vec<Box<dyn Capture>> = vec![
            Box::new(Fake { fail: false }),
            Box::new(Fake { fail: true }),
        ];
        let out = t.0.join("out");
        let e = Recording::start(&out, &h, both, clock).err().unwrap();
        assert_eq!(e.to_string(), "Fake: no");
        assert!(!out.exists());
    }

    #[test]
    fn a_broken_log_is_not_ok() {
        let t = Dir::new("broken");
        let clock = SessionClock::start();
        let h = header(
            "test",
            choose(&[], &clock).unwrap().1,
            &Environment::default(),
        );
        let mut rec = Recorder::new(&h, FlushPolicy::default()).unwrap();
        // No session_end: incomplete.
        fs::write(t.0.join(RAW), rec.cut(Nanos(1))).unwrap();
        let (s, ok) = summary(&t.0).unwrap();
        assert!(!ok);
        assert_eq!(s["completed"], json!(false));
        assert!(!s["issues"].as_array().unwrap().is_empty());
    }
}
