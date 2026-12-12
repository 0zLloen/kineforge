//! Native capture routing. The capture backend, recorder, and main loop each
//! own their side of the queues. The recorder logs every input before it can
//! reach the simulation, and cuts groups only between complete frames.

use crate::session::{
    FrameMessage, Recording, Run, Settings, control, initial_controls, session_domain,
};
use kf_core::records::{annotation_code, control_action, control_reason};
use kf_core::{Gap, GapReason, InputEvent, InputLevel, Nanos, Units, ValueScale};
use kf_input::{Capture, Intake, SessionClock, StopHandle, capture_sink};
use kf_sim::{SimConfig, TrialState};
use kf_telemetry::Record;
use kf_telemetry::format::Kind;
use kf_telemetry::json::{ClockDomain, SourceDeclaration, end_reason, from_value};
use rtrb::{Consumer, Producer, RingBuffer};
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicBool, AtomicI64,
    Ordering::{Acquire, Release},
};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const FRAMES: usize = 128;
const SIM_EVENTS: usize = 1 << 14;

pub fn backend(device: u16) -> io::Result<Box<dyn Capture>> {
    #[cfg(target_os = "linux")]
    {
        let backend = kf_input::linux::x11::X11RawCapture {
            clock_domain: 1,
            only_device: Some(device),
        };
        match backend.info().availability {
            kf_input::Availability::Available => Ok(Box::new(backend)),
            kf_input::Availability::Unsupported { why } => Err(io::Error::other(why)),
            kf_input::Availability::NeedsPermission { how, .. } => Err(io::Error::other(how)),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device;
        Err(io::Error::other(
            "Live recording in this build requires Linux X11.",
        ))
    }
}

pub(crate) fn data_root() -> io::Result<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    #[cfg(target_os = "windows")]
    let data = data.or_else(|| {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    });
    let home = std::env::var_os("HOME").map(PathBuf::from);
    data.or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|path| path.join(".local/share"))
    })
    .map(|path| path.join("kineforge"))
    .ok_or_else(|| io::Error::other("No local user data directory is available."))
}

struct CaptureGuard(Option<Box<dyn StopHandle>>);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.stop();
        }
    }
}

struct Status {
    ready: AtomicBool,
    input_cutoff: AtomicI64,
    stop: AtomicBool,
    end_reason: OnceLock<&'static str>,
    capture_lost: AtomicBool,
    sim_overflow: AtomicBool,
    frame_overflow: AtomicBool,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            ready: AtomicBool::new(false),
            input_cutoff: AtomicI64::new(i64::MAX),
            stop: AtomicBool::new(false),
            end_reason: OnceLock::new(),
            capture_lost: AtomicBool::new(false),
            sim_overflow: AtomicBool::new(false),
            frame_overflow: AtomicBool::new(false),
        }
    }
}

pub struct Live {
    pub clock: SessionClock,
    pub run: Run,
    worker: Option<JoinHandle<io::Result<Option<PathBuf>>>>,
    status: Arc<Status>,
    input: Consumer<InputEvent>,
    lookahead: Option<InputEvent>,
    events: Vec<InputEvent>,
    frames: Producer<FrameMessage>,
    pool: Consumer<FrameMessage>,
    repeat_trial: bool,
}

impl Live {
    pub fn start(
        device: u16,
        settings: Settings,
        render: Value,
        experiment: Option<kf_sim::experiment::ExperimentLink>,
    ) -> io::Result<Self> {
        Self::start_capture(backend(device)?, data_root()?, settings, render, experiment)
    }

    pub fn start_benchmark(root: PathBuf, settings: Settings, render: Value) -> io::Result<Self> {
        Self::start_capture(
            Box::new(crate::synthetic::BenchmarkCapture(settings)),
            root,
            settings,
            render,
            None,
        )
    }

    fn start_capture(
        backend: Box<dyn Capture>,
        root: PathBuf,
        settings: Settings,
        render: Value,
        experiment: Option<kf_sim::experiment::ExperimentLink>,
    ) -> io::Result<Self> {
        let info = backend.info();
        let expected = (info.level, info.units, info.value_scale);
        let repeat_trial = info.level == InputLevel::Synthetic;
        let clock = SessionClock::start();
        let cfg = settings.sim_config(info.value_scale);
        let run = Run::new(cfg.clone())?;
        let (sink, side) = capture_sink(clock);
        let (input_tx, input) = RingBuffer::new(SIM_EVENTS);
        let (frames, frames_rx) = RingBuffer::new(FRAMES);
        let (mut pool_tx, pool) = RingBuffer::new(FRAMES);
        for _ in 0..FRAMES {
            pool_tx
                .push(FrameMessage::buffered())
                .expect("initial frame pool capacity");
        }
        let status = Arc::new(Status::default());
        let worker_status = status.clone();
        let domains = std::iter::once(session_domain())
            .chain(
                info.clock_domains
                    .into_iter()
                    .enumerate()
                    .map(|(index, mut domain)| {
                        domain.id = (index + 1) as u16;
                        domain
                    }),
            )
            .collect();
        let worker = thread::Builder::new()
            .name("kf-trainer-recorder".into())
            .spawn(move || {
                if !repeat_trial {
                    create_private_root(&root)?;
                }
                if worker_status.input_cutoff.load(Acquire) != i64::MAX {
                    return Ok(None);
                }
                let capture = CaptureGuard(Some(backend.start(sink).map_err(io::Error::other)?));
                Worker {
                    input: input_tx,
                    frames: frames_rx,
                    pool: pool_tx,
                    clock,
                    status: worker_status,
                    startup: Some(Startup {
                        root,
                        cfg,
                        settings,
                        domains,
                        render,
                        expected,
                        experiment,
                    }),
                    pending: Vec::new(),
                    recording: None,
                }
                .run(Intake::new(side), Some(capture))
            })?;
        Ok(Self {
            clock,
            run,
            worker: Some(worker),
            status,
            input,
            lookahead: None,
            events: Vec::with_capacity(SIM_EVENTS + 1),
            frames,
            pool,
            repeat_trial,
        })
    }

    pub fn ready(&self) -> bool {
        self.status.ready.load(Acquire)
    }

    pub fn problem(&self) -> Option<(u16, &'static str)> {
        if self.status.sim_overflow.load(Acquire) {
            Some((
                control_reason::SIM_QUEUE_OVERFLOW,
                "The simulation input queue overflowed.",
            ))
        } else if self.status.capture_lost.load(Acquire) {
            Some((
                control_reason::INPUT_LEVEL_CHANGED,
                "The selected input source disconnected.",
            ))
        } else if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            Some((control_reason::STORAGE_ERROR, "The recorder stopped."))
        } else if !self.ready() && self.clock.now().0 > 3_000_000_000 {
            Some((
                control_reason::INPUT_LEVEL_CHANGED,
                "The selected input backend did not declare its source.",
            ))
        } else {
            None
        }
    }

    pub fn frame(&mut self, start: Nanos, end: Option<u16>) -> io::Result<Option<FrameMessage>> {
        if !self.ready() || self.status.frame_overflow.load(Acquire) {
            return Ok(None);
        }
        let Ok(mut msg) = self.pool.pop() else {
            self.status.frame_overflow.store(true, Release);
            return Err(io::Error::other("The frame recording queue overflowed."));
        };
        let cutoff = self.clock.now();
        take_input(
            &mut self.input,
            &mut self.lookahead,
            &mut self.events,
            cutoff,
        );
        let initial = initial_controls(cutoff);
        let closing = end.map(|reason| {
            [
                control(cutoff, control_action::ABORT_TRIAL, reason),
                control(cutoff, control_action::END, reason),
            ]
        });
        let restart = [control(
            cutoff,
            control_action::RESTART_TRIAL,
            control_reason::SCENARIO_COMPLETE,
        )];
        let controls = if let Some(closing) = &closing {
            if end != Some(control_reason::EXPERIMENT_SCHEDULE)
                && matches!(self.run.sim.trial_state(), TrialState::Running { .. })
            {
                closing.as_slice()
            } else {
                &closing[1..]
            }
        } else if self.run.next_frame == 0 {
            initial.as_slice()
        } else if self.repeat_trial && self.done() {
            restart.as_slice()
        } else {
            &[]
        };
        self.run.step(
            start,
            cutoff,
            controls,
            self.events.iter().copied(),
            &mut msg,
        )?;
        if end.is_some() {
            msg.skip_render();
        }
        Ok(Some(msg))
    }

    pub fn submit(&mut self, message: FrameMessage) -> io::Result<()> {
        self.frames.push(message).map_err(|_| {
            self.status.frame_overflow.store(true, Release);
            io::Error::other("The frame recording queue overflowed.")
        })
    }

    pub fn done(&self) -> bool {
        matches!(self.run.sim.trial_state(), TrialState::Done)
    }

    pub fn seal_input(&self) {
        let _ = self.status.input_cutoff.compare_exchange(
            i64::MAX,
            self.clock.now().0,
            Release,
            Acquire,
        );
    }

    pub fn finish(mut self, reason: u16) -> io::Result<Option<PathBuf>> {
        self.seal_input();
        let _ = self.status.end_reason.set(match reason {
            control_reason::SCENARIO_COMPLETE | control_reason::EXPERIMENT_SCHEDULE => {
                end_reason::COMPLETED
            }
            control_reason::FOCUS_LOST => "focus_lost",
            control_reason::VISIBILITY_HIDDEN => "visibility_hidden",
            control_reason::CONTEXT_LOST => "context_lost",
            control_reason::INPUT_LEVEL_CHANGED => "capture_error",
            control_reason::STORAGE_ERROR => end_reason::STORAGE_ERROR,
            _ => "aborted",
        });
        self.status.stop.store(true, Release);
        self.worker
            .take()
            .expect("worker already finished")
            .join()
            .map_err(|_| io::Error::other("The recorder thread panicked."))?
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.seal_input();
        self.status.stop.store(true, Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) fn take_input(
    input: &mut Consumer<InputEvent>,
    lookahead: &mut Option<InputEvent>,
    events: &mut Vec<InputEvent>,
    cutoff: Nanos,
) {
    events.clear();
    while let Some(event) = lookahead.take().or_else(|| input.pop().ok()) {
        if event_time(event) > cutoff {
            *lookahead = Some(event);
            break;
        }
        events.push(event);
    }
}

pub(crate) fn event_for_source(record: &Record, source: u16) -> Option<InputEvent> {
    match record {
        Record::Motion(m) if m.source == source => Some(InputEvent::Motion(*m)),
        Record::Button(b) if b.source == source => Some(InputEvent::Button(*b)),
        _ => None,
    }
}

fn event_time(event: InputEvent) -> Nanos {
    match event {
        InputEvent::Motion(m) => m.t_ns,
        InputEvent::Button(b) => b.t_ns,
        InputEvent::Wheel(w) => w.t_ns,
        InputEvent::Gap(g) => g.t_ns,
    }
}

fn gap_for_event(event: InputEvent) -> Gap {
    let (source, seq) = match event {
        InputEvent::Motion(m) => (m.source, m.seq),
        InputEvent::Button(b) => (b.source, b.seq),
        _ => unreachable!("only motion and buttons are routed"),
    };
    Gap {
        t_ns: event_time(event),
        source: Some(source),
        first_seq: seq,
        lost: Some(1),
        reason: GapReason::SimQueueOverflow,
    }
}

struct Startup {
    root: PathBuf,
    cfg: SimConfig,
    settings: Settings,
    domains: Vec<ClockDomain>,
    render: Value,
    expected: (InputLevel, Units, ValueScale),
    experiment: Option<kf_sim::experiment::ExperimentLink>,
}

struct Worker {
    input: Producer<InputEvent>,
    frames: Consumer<FrameMessage>,
    pool: Producer<FrameMessage>,
    clock: SessionClock,
    status: Arc<Status>,
    startup: Option<Startup>,
    pending: Vec<Record>,
    recording: Option<Recording>,
}

impl Worker {
    fn run(
        mut self,
        mut intake: Intake,
        mut capture: Option<CaptureGuard>,
    ) -> io::Result<Option<PathBuf>> {
        let mut records = Vec::new();
        loop {
            // Stop is set after the app submits its last frame. Join the
            // input producer before polling so the final pass sees both tails.
            let stop = self.status.stop.load(Acquire);
            if stop || self.status.input_cutoff.load(Acquire) != i64::MAX {
                drop(capture.take());
            }
            let now = self.clock.now();
            let open = intake.poll(now, &mut |record| records.push(record));
            for record in records.drain(..) {
                self.route(record, stop)?;
            }
            if (!open || (self.recording.is_some() && intake.active() == 0))
                && self.status.input_cutoff.load(Acquire) == i64::MAX
            {
                self.status.capture_lost.store(true, Release);
            }
            if let Some(recording) = &mut self.recording {
                while let Ok(message) = self.frames.pop() {
                    let recycled = recording.frame(message, self.clock.now())?;
                    self.pool.push(recycled).expect("frame belongs to pool");
                }
                if !recording.flush_if_due(self.clock.now()) {
                    return self.finish(end_reason::STORAGE_ERROR);
                }
            }
            if stop {
                let reason = if self.status.frame_overflow.load(Acquire) {
                    if let Some(recording) = &mut self.recording {
                        recording.push(Record::Annotation(
                            Gap {
                                t_ns: now,
                                source: None,
                                first_seq: 0,
                                lost: Some(1),
                                reason: GapReason::RecordQueueOverflow,
                            }
                            .into(),
                        ))?;
                    }
                    "record_queue_overflow"
                } else if self.status.sim_overflow.load(Acquire) {
                    "sim_queue_overflow"
                } else if self.status.capture_lost.load(Acquire) {
                    "capture_error"
                } else {
                    self.status.end_reason.get().copied().unwrap_or("aborted")
                };
                return self.finish(reason);
            }
            thread::sleep(Duration::from_micros(500));
        }
    }

    fn route(&mut self, record: Record, stop: bool) -> io::Result<()> {
        let cutoff = self.status.input_cutoff.load(Acquire);
        let event = event_for_source(&record, 0);
        if event.is_some_and(|event| event_time(event).0 > cutoff)
            || matches!(&record, Record::Annotation(a) if a.t_ns.0 > cutoff && a.code == GapReason::QueueOverflow.code())
        {
            return Ok(());
        }
        if self.startup.is_some() {
            if cutoff != i64::MAX {
                return Ok(());
            }
            let Record::Json {
                kind: Kind::SourceDeclare,
                value,
            } = &record
            else {
                if self.pending.len() == 512 {
                    return Err(io::Error::other("No relative source declaration arrived."));
                }
                self.pending.push(record);
                return Ok(());
            };
            let source: SourceDeclaration = from_value(value).map_err(io::Error::other)?;
            let startup = self.startup.take().expect("known startup state");
            let (level, units, scale) = startup.expected;
            if source.id != startup.cfg.driving_source
                || source.input_level != level
                || source.units != units
                || source.scale() != Some(scale)
            {
                return Err(io::Error::other(
                    "Input source declaration does not match the selected backend's relative format.",
                ));
            }
            let mut recording = Recording::new(
                &startup.root,
                &startup.cfg,
                startup.settings,
                startup.domains,
                Some(startup.render),
                startup.experiment,
            )?;
            for pending in self.pending.drain(..) {
                recording.push(pending)?;
            }
            self.recording = Some(recording);
        }
        if matches!(&record, Record::Annotation(a) if a.code == annotation_code::CAPTURE_ERROR || a.code == GapReason::DeviceRemoved.code())
        {
            self.status.capture_lost.store(true, Release);
        }
        let recording = self
            .recording
            .as_mut()
            .expect("source declaration processed");
        recording.push(record)?;
        self.status.ready.store(true, Release);
        if let Some(event) = event {
            let overflowed = self.status.sim_overflow.load(Acquire);
            if overflowed || (!stop && self.input.push(event).is_err()) {
                recording.push(Record::Annotation(gap_for_event(event).into()))?;
                self.status.sim_overflow.store(true, Release);
            }
        }
        Ok(())
    }

    fn finish(self, reason: &str) -> io::Result<Option<PathBuf>> {
        self.recording
            .map(|recording| recording.finish(self.clock.now(), reason))
            .transpose()
    }
}

fn create_private_root(path: &std::path::Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(format!(
                "{} must be a private directory with owner-only permissions.",
                path.display()
            )));
        }
        for parent in path.canonicalize()?.ancestors() {
            if parent.join(".git").try_exists()? {
                return Err(io::Error::other(format!(
                    "The live recording directory is inside the Git working tree at {}. Set XDG_DATA_HOME to a private location outside that tree.",
                    parent.display(),
                )));
            }
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kf_core::{EvidenceClass, Motion, ReceiptMeaning};
    use kf_telemetry::{GroupReader, json::to_value};

    #[test]
    fn recorder_keeps_overflowed_motion_and_excludes_motion_after_seal() {
        let root = std::env::temp_dir().join(format!("kf-route-{}", kf_store::new_session_id()));
        let (input, mut consumer) = RingBuffer::new(1);
        let (_, frames) = RingBuffer::new(1);
        let (pool, _) = RingBuffer::new(1);
        let status = Arc::new(Status::default());
        let settings = Settings::default();
        let mut worker = Worker {
            input,
            frames,
            pool,
            clock: SessionClock::start(),
            status: status.clone(),
            startup: Some(Startup {
                root: root.clone(),
                cfg: settings.sim_config(ValueScale::X1024),
                settings,
                domains: vec![session_domain()],
                render: Value::Null,
                experiment: None,
                expected: (
                    InputLevel::OsUnaccelerated,
                    Units::OsUnits,
                    ValueScale::X1024,
                ),
            }),
            pending: Vec::new(),
            recording: None,
        };
        worker
            .route(
                Record::Json {
                    kind: Kind::SourceDeclare,
                    value: to_value(&SourceDeclaration {
                        id: 0,
                        source_rank: None,
                        backend: "SyntheticTest".into(),
                        input_level: InputLevel::OsUnaccelerated,
                        units: Units::OsUnits,
                        value_scale: 1024,
                        clock_domain: 0,
                        receipt_meaning: ReceiptMeaning::AppDequeue,
                        evidence_class: EvidenceClass::SimulatedTruth,
                        processing: vec!["injected_test_stream".into()],
                        rest: Default::default(),
                    }),
                },
                false,
            )
            .unwrap();
        let motion = |seq| {
            Record::Motion(Motion {
                t_ns: Nanos(i64::from(seq) + 1),
                src_ts_ns: None,
                dx: 1024,
                dy: 0,
                seq,
                source: 0,
                flags: 0,
            })
        };
        worker.route(motion(0), false).unwrap();
        worker.route(motion(1), false).unwrap();
        status.input_cutoff.store(2, Release);
        worker.route(motion(2), false).unwrap();
        assert!(status.sim_overflow.load(Acquire));
        assert!(matches!(consumer.pop(), Ok(InputEvent::Motion(m)) if m.seq == 0));
        assert!(consumer.pop().is_err());
        let path = worker.finish("sim_queue_overflow").unwrap().unwrap();
        let reader = GroupReader::new(kf_store::session_stream(&path).unwrap()).unwrap();
        let mut sequences = Vec::new();
        let mut gaps = Vec::new();
        for group in reader {
            for record in group.records() {
                match record {
                    Record::Motion(m) => sequences.push(m.seq),
                    Record::Annotation(a) if a.code == GapReason::SimQueueOverflow.code() => {
                        gaps.push((a.first_seq, a.lost));
                    }
                    _ => {}
                }
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(sequences, [0, 1]);
        assert_eq!(gaps, [(1, Some(1))]);
    }
}
