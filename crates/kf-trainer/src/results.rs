//! Presentation data for completed sessions. Work that reads recordings or
//! invokes the CLI runs on a single background job, outside the frame path.

use crate::{session::Settings, synthetic};
use kf_core::InputLevel;
use kf_sim::{Attempt, Scenario};
use kf_telemetry::{
    json::{SessionEnd, SessionHeader, end_reason, is_uuid},
    manifest::Manifest,
    replay,
};
use serde_json::Value;
use std::{
    env::{self, consts::EXE_SUFFIX},
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::SystemTime,
};

const RECENT_LIMIT: usize = 8;
const CATALOG_CANDIDATES: usize = 32;
const ANALYSIS_BYTES: u64 = 32 << 20;
const SHOT_DETAIL_LIMIT: usize = 1024;

#[derive(Clone, Debug)]
pub struct RecentResult {
    pub directory: PathBuf,
    pub id: String,
    pub scenario_label: String,
    pub started_at: Option<String>,
    pub score: Option<u64>,
    modified: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AttemptMetrics {
    pub score: Option<u64>,
    pub shots: u64,
    pub hits: u64,
    pub accuracy: Option<f64>,
    pub elapsed_s: Option<f64>,
    pub mean_error_rad: Option<f64>,
    pub time_on_target: Option<f64>,
}

impl AttemptMetrics {
    fn new(attempt: &Attempt, elapsed_ns: i64) -> Self {
        Self {
            score: attempt.score(),
            shots: attempt.shots,
            hits: attempt.hits,
            accuracy: attempt.accuracy(),
            elapsed_s: (elapsed_ns > 0).then_some(elapsed_ns as f64 / 1e9),
            mean_error_rad: attempt.mean_ang_err_rad(),
            time_on_target: attempt.time_on_target(),
        }
    }
}

#[derive(Debug)]
pub struct ResultView {
    pub id: Option<String>,
    pub directory: Option<PathBuf>,
    pub scenario: String,
    pub scenario_label: String,
    pub source: String,
    pub completion: String,
    pub verified: bool,
    pub attempt: Option<AttemptMetrics>,
    pub analysis: Option<Value>,
    pub analysis_error: Option<String>,
}

#[derive(Default)]
pub struct Results {
    pub current: Option<ResultView>,
    pub recent: Vec<RecentResult>,
    pub notice: Option<(String, bool)>,
    pending: Option<Pending>,
    queued_open: Option<PathBuf>,
    selection: u64,
}

struct Pending {
    reply: Receiver<io::Result<Reply>>,
    selection: u64,
}

enum Reply {
    Recent(Vec<RecentResult>),
    Opened(Box<ResultView>, RecentResult),
    Exported(PathBuf),
}

impl Results {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn refresh(&mut self, root: PathBuf) -> bool {
        self.start("Reading local recordings…", move || {
            recent_recordings(&root).map(Reply::Recent)
        })
    }

    pub fn open(&mut self, directory: PathBuf) -> bool {
        self.selection = self.selection.wrapping_add(1);
        if self.busy() {
            self.queued_open = Some(directory);
            self.notice = Some((
                "Opening the saved result after the current task…".into(),
                false,
            ));
            return true;
        }
        self.start("Opening the saved result…", move || {
            open_result(directory)
        })
    }

    pub fn run_scripted(&mut self, root: PathBuf, settings: Settings) -> bool {
        self.start("Running scripted input locally…", move || {
            let directory = synthetic::record(&root, settings, None)?;
            open_result(directory)
        })
    }

    pub fn export(&mut self, directory: PathBuf) -> bool {
        self.start("Exporting the saved session…", move || {
            let destination = export_destination(&directory)?;
            let status = cli()?
                .arg("pack")
                .arg(directory)
                .arg("-o")
                .arg(&destination)
                .output()?;
            if !status.status.success() {
                return Err(command_error("Export", &status.stderr));
            }
            Ok(Reply::Exported(destination))
        })
    }

    pub fn show_practice(
        &mut self,
        scenario: Scenario,
        attempt: Option<&Attempt>,
        elapsed_ns: i64,
    ) {
        self.selection = self.selection.wrapping_add(1);
        self.queued_open = None;
        let attempt = attempt.map(|attempt| AttemptMetrics::new(attempt, elapsed_ns));
        let completion = if attempt.is_some_and(|metrics| metrics.score.is_some()) {
            "Practice complete"
        } else {
            "Practice ended"
        };
        self.current = Some(ResultView {
            id: None,
            directory: None,
            scenario: scenario.id().into(),
            scenario_label: scenario.label().into(),
            source: "Unrecorded mouse practice".into(),
            completion: completion.into(),
            verified: false,
            attempt,
            analysis: None,
            analysis_error: None,
        });
        self.notice = None;
    }

    pub fn poll(&mut self) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let reply = match pending.reply.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("The results worker stopped.")),
        };
        let still_selected = pending.selection == self.selection;
        self.pending = None;
        match reply {
            Ok(Reply::Recent(recent)) => {
                self.recent = recent;
                if still_selected {
                    self.notice = None;
                }
            }
            Ok(Reply::Opened(view, recent)) => {
                self.recent.retain(|entry| entry.id != recent.id);
                self.recent.insert(0, recent);
                sort_recent(&mut self.recent);
                self.recent.truncate(RECENT_LIMIT);
                if still_selected {
                    self.current = Some(*view);
                    self.notice = None;
                }
            }
            Ok(Reply::Exported(path)) => {
                self.notice = Some((format!("Exported to {}", path.display()), false));
            }
            Err(error) if still_selected => self.notice = Some((error.to_string(), true)),
            Err(_) => {}
        }
        if let Some(directory) = self.queued_open.take() {
            self.open(directory);
        }
        true
    }

    fn start(
        &mut self,
        notice: &str,
        work: impl FnOnce() -> io::Result<Reply> + Send + 'static,
    ) -> bool {
        if self.busy() {
            return false;
        }
        let (send, reply) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("kf-trainer-results".into())
            .spawn(move || {
                let _ = send.send(work());
            }) {
            Ok(_) => {
                self.pending = Some(Pending {
                    reply,
                    selection: self.selection,
                });
                self.notice = Some((notice.into(), false));
                true
            }
            Err(error) => {
                self.notice = Some((format!("Could not start the results worker. {error}"), true));
                false
            }
        }
    }
}

fn export_destination(directory: &Path) -> io::Result<PathBuf> {
    let id = directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|id| is_uuid(id));
    let root = directory
        .parent()
        .filter(|parent| parent.ends_with("sessions"))
        .and_then(Path::parent);
    let (Some(id), Some(root)) = (id, root) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Expected a saved KineForge session directory.",
        ));
    };
    let exports = root.join("exports");
    fs::create_dir_all(&exports)?;
    let destination = exports.join(format!("{id}.kfz"));
    Ok(if destination.exists() {
        exports.join(format!("{id}-{}.kfz", kf_store::new_session_id()))
    } else {
        destination
    })
}

fn scenario_label(id: &str) -> String {
    Scenario::from_id(id).map_or_else(|| id.into(), |scenario| scenario.label().into())
}

fn manifest(directory: &Path) -> io::Result<Manifest> {
    Manifest::from_log(kf_store::session_stream(directory)?)
}

fn recorded_identity(
    manifest: &Manifest,
    directory: &Path,
) -> io::Result<(SessionHeader, SessionEnd)> {
    let header: SessionHeader = serde_json::from_value(manifest.header.clone())?;
    if !header.schema.starts_with(kf_telemetry::json::SCHEMA_PREFIX)
        || !is_uuid(&header.session_id)
        || directory.file_name().and_then(|name| name.to_str()) != Some(&header.session_id)
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Invalid session identity.",
        ));
    }
    let end = manifest.session_end.clone().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            "This session has no committed end. Recover it before opening results.",
        )
    })?;
    Ok((header, serde_json::from_value(end)?))
}

fn scenario_id(header: &SessionHeader) -> &str {
    header
        .rest
        .get("scenario")
        .and_then(|scenario| scenario["id"].as_str())
        .unwrap_or("Unknown scenario")
}

fn source_label(manifest: &Manifest, header: &SessionHeader) -> &'static str {
    let source = header.simulation.as_ref().and_then(|simulation| {
        manifest
            .sources
            .iter()
            .find(|source| source["id"].as_u64() == Some(u64::from(simulation.input_source)))
    });
    let level = source
        .and_then(|source| source["input_level"].as_str())
        .and_then(|value| value.parse::<InputLevel>().ok());
    match level {
        Some(InputLevel::Synthetic) => "Scripted input",
        Some(InputLevel::DeviceReport) => "Device report",
        Some(InputLevel::OsRawCounts) => "OS raw counts",
        Some(InputLevel::OsUnaccelerated) => "Unaccelerated OS input",
        Some(InputLevel::OsAbsolutePointer) => "OS absolute pointer input",
        Some(InputLevel::OsPointer) => "OS pointer input",
        Some(InputLevel::BrowserLockedUnadjusted) => "Unadjusted Pointer Lock",
        Some(InputLevel::BrowserLocked) => "Adjusted Pointer Lock",
        Some(InputLevel::BrowserUnlocked) => "Browser pointer input",
        Some(InputLevel::Replayed) => "Replayed input",
        None => "Input source unavailable",
    }
}

fn completion_label(end: &SessionEnd) -> &'static str {
    match end.end_reason.as_str() {
        end_reason::STORAGE_ERROR => "Storage interrupted",
        end_reason::RECOVERED => "Recovered recording",
        "focus_lost" => "Focus lost",
        "visibility_hidden" => "Window hidden",
        "context_lost" => "Graphics interrupted",
        "capture_error" | end_reason::INPUT_LEVEL_CHANGED => "Input interrupted",
        _ if end.completed => "Session saved",
        _ => "Session ended",
    }
}

fn verified_attempt(directory: &Path) -> io::Result<Option<AttemptMetrics>> {
    let replayed =
        replay::replay(kf_store::session_stream(directory)?).map_err(io::Error::other)?;
    let report = replayed.report;
    if !report.identical() {
        return Err(io::Error::other(
            report
                .error
                .as_deref()
                .unwrap_or("The replay differed from the saved session."),
        ));
    }
    let attempt = report.current.as_ref().or_else(|| report.attempts.last());
    Ok(attempt.map(|attempt| AttemptMetrics::new(attempt, attempt.duration_ns)))
}

fn open_result(directory: PathBuf) -> io::Result<Reply> {
    let manifest = manifest(&directory)?;
    let (header, end) = recorded_identity(&manifest, &directory)?;
    let scenario = scenario_id(&header);
    let attempt = verified_attempt(&directory);
    let verified = attempt.is_ok();
    let analysis = if matches!(
        scenario,
        "flick.static" | "tracking.smooth" | "tracking.reactive"
    ) {
        analyze(&directory).map(Some)
    } else {
        Ok(None)
    };
    let analysis_error = analysis
        .as_ref()
        .err()
        .or_else(|| attempt.as_ref().err())
        .map(ToString::to_string);
    let attempt = attempt.ok().flatten();
    let recent = RecentResult {
        modified: fs::metadata(&directory)
            .and_then(|metadata| metadata.modified())
            .ok(),
        directory: directory.clone(),
        id: header.session_id.clone(),
        scenario_label: scenario_label(scenario),
        started_at: header.started_at_utc.clone(),
        score: attempt.and_then(|attempt| attempt.score),
    };
    let view = ResultView {
        id: Some(header.session_id.clone()),
        directory: Some(directory),
        scenario: scenario.into(),
        scenario_label: recent.scenario_label.clone(),
        source: source_label(&manifest, &header).into(),
        completion: completion_label(&end).into(),
        verified,
        attempt,
        analysis: analysis.ok().flatten(),
        analysis_error,
    };
    Ok(Reply::Opened(Box::new(view), recent))
}

fn sort_recent(recent: &mut [RecentResult]) {
    recent.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| right.started_at.cmp(&left.started_at))
            .then_with(|| right.id.cmp(&left.id))
    });
}

fn recent_recordings(root: &Path) -> io::Result<Vec<RecentResult>> {
    let entries = match fs::read_dir(root.join("sessions")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !entry.file_name().to_str().is_some_and(is_uuid)
        {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok();
        let candidate = (modified, entry.path());
        let index = candidates.partition_point(|other| other > &candidate);
        if index < CATALOG_CANDIDATES {
            candidates.insert(index, candidate);
            if candidates.len() > CATALOG_CANDIDATES {
                candidates.pop();
            }
        }
    }
    let mut recent = Vec::new();
    for (modified, directory) in candidates {
        let cached = File::open(directory.join(kf_store::MANIFEST))
            .ok()
            .and_then(|file| serde_json::from_reader::<_, Manifest>(file.take(2 << 20)).ok());
        let manifest = if directory.join(kf_store::SIDECAR).is_file()
            || cached
                .as_ref()
                .is_none_or(|manifest| manifest.session_end.is_none())
        {
            manifest(&directory).ok()
        } else {
            cached
        };
        if let Some((header, _)) = manifest
            .as_ref()
            .and_then(|manifest| recorded_identity(manifest, &directory).ok())
        {
            recent.push(RecentResult {
                directory,
                id: header.session_id.clone(),
                scenario_label: scenario_label(scenario_id(&header)),
                started_at: header.started_at_utc,
                score: None,
                modified,
            });
        }
    }
    sort_recent(&mut recent);
    recent.truncate(RECENT_LIMIT);
    for result in &mut recent {
        result.score = verified_attempt(&result.directory)
            .ok()
            .flatten()
            .and_then(|attempt| attempt.score);
    }
    Ok(recent)
}

fn cli() -> io::Result<Command> {
    let path = env::current_exe()?.with_file_name(format!("kf-cli{EXE_SUFFIX}"));
    if !path.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "Install or build kf-cli alongside the trainer for detailed analysis and export.",
        ));
    }
    Ok(Command::new(path))
}

fn command_error(operation: &str, stderr: &[u8]) -> io::Error {
    let error = String::from_utf8_lossy(stderr);
    let detail = error
        .lines()
        .next()
        .unwrap_or("The session tool did not finish.");
    io::Error::other(format!("{operation} failed. {detail}"))
}

fn analyze(directory: &Path) -> io::Result<Value> {
    let mut child = cli()?
        .arg("analyze")
        .arg(directory)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("analysis stdout is piped")
        .take(ANALYSIS_BYTES + 1)
        .read_to_end(&mut stdout);
    if read.is_err() || stdout.len() as u64 > ANALYSIS_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        read?;
        return Err(io::Error::other(
            "The recorded analysis is too large to display here. Open it with kf-cli.",
        ));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(command_error("Analysis", &output.stderr));
    }
    let mut report: Value = serde_json::from_slice(&stdout)?;
    if let Some(shots) = report.get_mut("shots").and_then(Value::as_array_mut) {
        shots.truncate(SHOT_DETAIL_LIMIT);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path =
                env::temp_dir().join(format!("kf-results-test-{}", kf_store::new_session_id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saved_result_and_catalog_use_verified_scripted_data() {
        let scratch = Scratch::new();
        let directory = synthetic::record(&scratch.0, Settings::default(), None).unwrap();
        let Reply::Opened(view, recent) = open_result(directory.clone()).unwrap() else {
            panic!("expected a saved result");
        };
        assert!(view.verified);
        assert_eq!(view.id.as_deref(), Some(recent.id.as_str()));
        assert_eq!(view.directory.as_ref(), Some(&directory));
        assert_eq!(view.source, "Scripted input");
        assert!(view.attempt.unwrap().score.is_some());
        let saved = recent_recordings(&scratch.0).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].score, recent.score);

        // Native logs have no started_at_utc. Recency follows the local
        // directory's modification time even when UUID sorting is opposite.
        assert!(saved[0].started_at.is_none());
        let mut older = saved[0].clone();
        older.modified = Some(SystemTime::UNIX_EPOCH);
        let mut newer = older.clone();
        newer.id.clear();
        newer.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(60));
        let mut entries = [older, newer];
        sort_recent(&mut entries);
        assert!(entries[0].id.is_empty());

        let first = export_destination(&directory).unwrap();
        assert_eq!(first.parent(), Some(scratch.0.join("exports").as_path()));
        fs::write(&first, b"existing export").unwrap();
        let second = export_destination(&directory).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(first).unwrap(), b"existing export");
    }

    #[test]
    fn latest_recording_open_waits_for_current_worker() {
        let scratch = Scratch::new();
        let directory = synthetic::record(&scratch.0, Settings::default(), None).unwrap();
        let (release, wait) = mpsc::sync_channel(1);
        let mut results = Results::default();
        assert!(results.start("Test worker", move || {
            wait.recv().unwrap();
            Ok(Reply::Recent(Vec::new()))
        }));
        assert!(results.open(scratch.0.join("not-the-latest")));
        assert!(results.open(directory.clone()));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while results.busy() && Instant::now() < deadline {
            results.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!results.busy());
        assert_eq!(results.current.unwrap().directory, Some(directory));
    }

    #[test]
    fn unrecorded_practice_does_not_create_history() {
        let scratch = Scratch::new();
        let directory = synthetic::record(&scratch.0, Settings::default(), None).unwrap();
        let replayed = replay::replay(kf_store::session_stream(&directory).unwrap()).unwrap();
        let attempt = replayed.report.attempts.last().unwrap();
        let mut results = Results::default();
        results.show_practice(
            Settings::default().scenario,
            Some(attempt),
            attempt.duration_ns,
        );
        let view = results.current.unwrap();
        assert_eq!(view.source, "Unrecorded mouse practice");
        assert_eq!(view.attempt.unwrap().score, attempt.score());
        assert!(view.directory.is_none() && view.id.is_none() && view.analysis.is_none());
        assert!(results.recent.is_empty());
    }
}
