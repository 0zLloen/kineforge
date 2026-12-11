//! `EvdevCapture`: L2 `os_raw_counts` from `/dev/input/event*`
//! (ARCHITECTURE.md §3, STACK_DECISION.md §4, research/notes/input.md §2.1).
//!
//! evdev nodes also carry keystrokes, so a node is opened only if sysfs says
//! the device is a mouse and nothing else, and what was opened is checked
//! again before anything is read. Devices are never grabbed (`EVIOCGRAB` would
//! take the mouse away from the desktop), and access is never widened: a user
//! who wants this backend installs `tools/udev/71-kineforge-mouse.rules`.
//!
//! `t_ns` is taken after each `read` that returned events and shared by them;
//! `src_ts_ns` is the kernel's.
//!
//! The mice present at start are captured, one source each; a mouse plugged in
//! later is not. After `SYN_DROPPED` the button state is not re-read, so a
//! transition lost with the gap stays unknown.

use crate::caps::{
    Availability, Capture, CaptureError, CaptureInfo, StopHandle, processing::INJECTED_TEST_STREAM,
};
use crate::clock::{SessionClock, offset_sample};
use crate::evdev_decode::{Decoder, EVENT_SIZE, Event, is_plain_mouse};
use crate::sink::{CaptureSink, EndReason, SourceTx};
use kf_core::input::{button_state, event_flags};
use kf_core::{
    ClockKind, ClockMeaning, ClockSync, EvidenceClass, GapReason, InputLevel, Nanos,
    ReceiptMeaning, Units, ValueScale,
};
use kf_telemetry::json::{ClockDomain, SourceDeclaration};
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use rustix::fs::{Access, FileType, Mode, OFlags, access, fstat, major, minor};
use rustix::io::Errno;
use rustix::time::{ClockId, clock_gettime};
use serde_json::{Value, json};
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

const BACKEND: &str = "EvdevCapture";
const SYSFS: &str = "/sys/class/input";

/// Captures every mouse whose evdev node this user may read.
#[derive(Clone, Debug, Default)]
pub struct EvdevCapture {
    /// The id the session header gave the `linux_monotonic` domain listed by
    /// [`Capture::info`]. 0 is the session clock: good for probing only.
    pub clock_domain: u16,
    /// Capture only this node (a test device); no other node is opened.
    pub only_node: Option<std::path::PathBuf>,
}

impl Capture for EvdevCapture {
    fn info(&self) -> CaptureInfo {
        let mice = mice();
        let unreadable = mice.iter().filter(|m| !m.readable).count();
        let availability = availability(&mice);
        CaptureInfo {
            backend: BACKEND,
            note: (availability == Availability::Available && unreadable > 0)
                .then(|| format!("{unreadable} more mouse node(s) not readable")),
            availability,
            level: InputLevel::OsRawCounts,
            units: Units::Counts,
            value_scale: ValueScale::X1,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            clock_domains: vec![ClockDomain {
                id: 0,
                kind: ClockKind::LinuxMonotonic,
                coi: None,
                meaning: ClockMeaning::KernelFlush,
                // `struct timeval`: the kernel truncates its ns to µs.
                resolution_ns: 1000,
                // Unknown until sampled ([`monotonic_ns`]).
                offset_to_session_ns: 0,
                offset_uncertainty_ns: crate::caps::OFFSET_UNKNOWN,
                drift_ppm: 0.0,
            }],
            processing: vec![INJECTED_TEST_STREAM],
        }
    }

    fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
        let mice = mice();
        Result::from(availability(&mice))?;
        let domain = self.clock_domain;
        if domain == 0 {
            return Err(failed("evdev: no clock domain id was assigned"));
        }
        // Everything that can fail comes before the first declaration.
        let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC).map_err(failed)?);
        let mut devices = Vec::new();
        for m in mice
            .iter()
            .filter(|m| m.readable && self.only_node.as_ref().is_none_or(|n| *n == m.path))
        {
            let device = open(&m.path).map_err(|e| failed(format!("{}: {e}", m.path.display())))?;
            devices.push(device);
        }
        sink.clock_sync(sync(sink.clock(), domain));
        let (mut fds, mut sources) = (Vec::new(), Vec::new());
        for (fd, uinput) in devices {
            let tx = sink
                .declare(declaration(domain, uinput))
                .map_err(|e| failed(format!("evdev: {e:?}")))?;
            fds.push(fd);
            sources.push(Source {
                tx,
                decoder: Decoder::default(),
                uinput,
            });
        }
        // No further handshake: the kernel has been queueing events since the
        // nodes were opened, so capture runs once the thread exists.
        let wake = stop.clone();
        let thread = Builder::new()
            .name("kf-evdev".into())
            .spawn(move || {
                run(fds, sources, &stop, sink.clock());
                sink.clock_sync(sync(sink.clock(), domain));
            })
            .map_err(failed)?;
        Ok(Box::new(Handle {
            wake,
            thread: Some(thread),
        }))
    }
}

fn failed(e: impl ToString) -> CaptureError {
    CaptureError::Failed(e.to_string())
}

/// `CLOCK_MONOTONIC` in ns, the clock of this backend's `src_ts_ns`.
pub fn monotonic_ns() -> i64 {
    let t = clock_gettime(ClockId::Monotonic);
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

fn sync(clock: &SessionClock, domain: u16) -> ClockSync {
    let s = offset_sample(clock, 16, monotonic_ns);
    ClockSync {
        t_ns: s.t_ns,
        domain,
        src_ts_ns: Nanos(s.domain_ns),
        uncertainty_ns: s.uncertainty_ns,
    }
}

/// A node whose device is a mouse and nothing else.
struct Mouse {
    path: PathBuf,
    readable: bool,
}

/// Finds the mice without opening any node: sysfs and `access(2)` only.
fn mice() -> Vec<Mouse> {
    let Ok(dir) = fs::read_dir(SYSFS) else {
        return Vec::new();
    };
    let mut mice: Vec<Mouse> = dir
        .flatten()
        .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"event"))
        .filter(|e| is_mouse(&e.path()))
        .map(|e| {
            let path = Path::new("/dev/input").join(e.file_name());
            let readable = access(&path, Access::READ_OK).is_ok();
            Mouse { path, readable }
        })
        .collect();
    // `read_dir` has no order; source ids should not depend on chance.
    mice.sort_by(|a, b| a.path.cmp(&b.path));
    mice
}

/// `class_dir` is a `/sys/class/input/eventN` or `/sys/dev/char/13:M`.
fn is_mouse(class_dir: &Path) -> bool {
    // An unreadable file reads as an empty bitmap: not a mouse.
    let caps = |name: &str| {
        fs::read_to_string(class_dir.join("device/capabilities").join(name)).unwrap_or_default()
    };
    is_plain_mouse(&caps("rel"), &caps("key"))
}

fn availability(mice: &[Mouse]) -> Availability {
    if cfg!(not(target_pointer_width = "64")) {
        return Availability::Unsupported {
            why: "evdev capture needs a 64-bit target (struct input_event layout)".into(),
        };
    }
    if mice.iter().any(|m| m.readable) {
        return Availability::Available;
    }
    match mice.first() {
        Some(m) => Availability::NeedsPermission {
            what: m.path.display().to_string(),
            how: "install tools/udev/71-kineforge-mouse.rules (it opens the listed mouse to the \
                  active desktop user, nodes with keyboard keys excluded; edit its ids for another \
                  mouse), then reload the udev rules and reconnect the mouse"
                .into(),
        },
        None => Availability::Unsupported {
            why: "no evdev device that is a mouse without keyboard keys".into(),
        },
    }
}

/// Opens a node and makes sure it is (still) a plain mouse before it is used;
/// also says whether the device was made with uinput.
fn open(path: &Path) -> Result<(OwnedFd, bool), String> {
    let text = |e: Errno| e.to_string();
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(text)?;
    // The number may have been reassigned, to a keyboard even, since `mice`
    // looked: ask sysfs about the device this fd is.
    let st = fstat(&fd).map_err(text)?;
    let sysfs = format!("/sys/dev/char/{}:{}", major(st.st_rdev), minor(st.st_rdev));
    let sysfs = Path::new(&sysfs);
    if FileType::from_raw_mode(st.st_mode) != FileType::CharacterDevice || !is_mouse(sysfs) {
        return Err("changed while being opened: no longer a plain mouse".into());
    }
    // uinput devices have no parent. (Bluetooth LE mice are virtual too, but
    // under misc/uhid: they are real devices.)
    let uinput = fs::canonicalize(sysfs)
        .map_err(|e| e.to_string())?
        .starts_with("/sys/devices/virtual/input");
    set_monotonic_clock(&fd).map_err(text)?;
    Ok((fd, uinput))
}

/// `EVIOCSCLOCKID(CLOCK_MONOTONIC)` for this fd only; the default would be
/// `CLOCK_REALTIME`. If events were already queued the kernel replaces them by
/// a `SYN_DROPPED`, which the decoder reports as a gap.
#[allow(unsafe_code)]
fn set_monotonic_clock(fd: &OwnedFd) -> rustix::io::Result<()> {
    use rustix::ioctl::{Setter, ioctl, opcode};
    use std::ffi::c_int;
    // <linux/input.h>: #define EVIOCSCLOCKID _IOW('E', 0xa0, int)
    const EVIOCSCLOCKID: rustix::ioctl::Opcode = opcode::write::<c_int>(b'E', 0xa0);
    const CLOCK_MONOTONIC: c_int = ClockId::Monotonic as c_int;
    // SAFETY: the opcode is the one the header defines, and evdev answers it
    // by copying 4 bytes (`copy_from_user(&i, p, sizeof(unsigned int))`) from
    // the pointer, which `Setter` points at a live, initialised `c_int` for
    // the whole call; the kernel writes nothing to user memory and keeps no
    // pointer. Any other driver behind the fd rejects the number (`ENOTTY`),
    // and the caller checked that the fd is an input device. The only effect
    // is the clock of this fd's own event stamps.
    unsafe { ioctl(fd, Setter::<EVIOCSCLOCKID, c_int>::new(CLOCK_MONOTONIC)) }
}

fn declaration(clock_domain: u16, uinput: bool) -> SourceDeclaration {
    let rest = [
        ("kind", json!("mouse")),
        // Identity only on opt-in (DATA_SPECIFICATION.md §12).
        ("device", Value::Null),
        ("thread_priority", json!(crate::caps::NORMAL_PRIORITY)),
    ];
    SourceDeclaration {
        id: 0, // assigned by the sink
        source_rank: None,
        backend: BACKEND.into(),
        input_level: InputLevel::OsRawCounts,
        units: Units::Counts,
        value_scale: ValueScale::X1.get(),
        clock_domain,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::Observed,
        processing: uinput
            .then(|| INJECTED_TEST_STREAM.into())
            .into_iter()
            .collect(),
        rest: rest.map(|(k, v)| (k.into(), v)).into(),
    }
}

struct Source {
    tx: SourceTx,
    decoder: Decoder,
    uinput: bool,
}

impl Source {
    /// Reads until the kernel queue is empty; the reason when the device is
    /// finished.
    fn drain(
        &mut self,
        fd: &OwnedFd,
        ready: PollFlags,
        clock: &SessionClock,
        buf: &mut [u8],
    ) -> Option<EndReason> {
        loop {
            match rustix::io::read(fd, &mut *buf) {
                // evdev answers ENODEV, never 0, once the device is gone.
                Ok(0) | Err(Errno::NODEV) => return Some(EndReason::DeviceRemoved),
                Ok(n) => {
                    let t_ns = clock.now();
                    if !self.push(t_ns, &buf[..n]) {
                        return Some(EndReason::Error("evdev: torn input_event".into()));
                    }
                    if n < buf.len() {
                        break;
                    }
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Err(e) => return Some(EndReason::Error(format!("evdev: read: {e}"))),
            }
        }
        // POLLERR and POLLHUP mean unplugged or revoked.
        (!ready.difference(PollFlags::IN).is_empty()).then_some(EndReason::DeviceRemoved)
    }

    fn push(&mut self, t_ns: Nanos, bytes: &[u8]) -> bool {
        let Source {
            tx,
            decoder,
            uinput,
        } = self;
        decoder.feed(bytes, |e| match e {
            Event::Motion {
                src_ts_ns,
                dx,
                dy,
                clamped,
            } => {
                let mut flags = 0;
                if *uinput {
                    flags |= event_flags::SUSPECT_INJECTED;
                }
                if clamped {
                    flags |= event_flags::CLAMPED;
                }
                tx.motion(t_ns, src_ts_ns, dx, dy, flags);
            }
            Event::Button {
                src_ts_ns,
                button,
                down,
            } => {
                let mut state = 0;
                if down {
                    state |= button_state::DOWN;
                }
                if *uinput {
                    state |= button_state::SUSPECT_INJECTED;
                }
                tx.button(t_ns, src_ts_ns, button, state);
            }
            Event::Dropped => tx.gap(t_ns, GapReason::KernelDropped, None),
        })
    }
}

/// The capture thread: `fds[i]` feeds `sources[i]` until the device goes or
/// `stop` becomes readable (it is never read, so a wake is never lost).
fn run(mut fds: Vec<OwnedFd>, mut sources: Vec<Source>, stop: &OwnedFd, clock: &SessionClock) {
    let mut buf = [0; 64 * EVENT_SIZE];
    while !fds.is_empty() {
        let mut polls: Vec<PollFd> = fds
            .iter()
            .chain([stop])
            .map(|fd| PollFd::new(fd, PollFlags::IN))
            .collect();
        let (i, reason) = 'wait: loop {
            match poll(&mut polls, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => {
                    for s in sources {
                        s.tx.end(EndReason::Error(format!("evdev: poll: {e}")));
                    }
                    return;
                }
            }
            for (i, s) in sources.iter_mut().enumerate() {
                let ready = polls[i].revents();
                if !ready.is_empty()
                    && let Some(reason) = s.drain(&fds[i], ready, clock, &mut buf)
                {
                    break 'wait (i, reason);
                }
            }
            // Checked after the devices: what they had queued is kept.
            if !polls[fds.len()].revents().is_empty() {
                return; // dropping the sources ends them as stopped
            }
        };
        fds.remove(i);
        sources.remove(i).tx.end(reason);
    }
}

struct Handle {
    wake: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl StopHandle for Handle {
    /// Dropping does it, so a handle that is lost does not leave a thread
    /// reading the mouse.
    fn stop(self: Box<Self>) {}
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Cannot fail or block: the only write to a fresh counter.
        let _ = rustix::io::write(&*self.wake, &1u64.to_ne_bytes());
        if let Some(t) = self.thread.take() {
            // A panic was reported by the sources as they were dropped.
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::Intake;
    use crate::sink::capture_sink;
    use kf_telemetry::Record;
    use std::io::{PipeWriter, Write, pipe};

    fn ev(usec: i64, ty: u16, code: u16, value: i32) -> Vec<u8> {
        [
            &7i64.to_ne_bytes()[..],
            &usec.to_ne_bytes(),
            &ty.to_ne_bytes(),
            &code.to_ne_bytes(),
            &value.to_ne_bytes(),
        ]
        .concat()
    }

    struct Rig {
        sink: CaptureSink,
        intake: Intake,
        fds: Vec<OwnedFd>,
        sources: Vec<Source>,
        stop: OwnedFd,
    }

    /// Pipes in place of nodes: the thread loop without a device.
    fn rig() -> Rig {
        let (sink, rx) = capture_sink(SessionClock::start());
        Rig {
            sink,
            intake: Intake::new(rx),
            fds: vec![],
            sources: vec![],
            stop: eventfd(0, EventfdFlags::CLOEXEC).unwrap(),
        }
    }

    impl Rig {
        fn add(&mut self, uinput: bool) -> PipeWriter {
            let (r, w) = pipe().unwrap();
            rustix::io::ioctl_fionbio(&r, true).unwrap();
            self.fds.push(r.into());
            self.sources.push(Source {
                tx: self.sink.declare(declaration(1, uinput)).unwrap(),
                decoder: Decoder::default(),
                uinput,
            });
            w
        }

        fn stop(&self) {
            rustix::io::write(&self.stop, &1u64.to_ne_bytes()).unwrap();
        }

        /// Runs to the end; the records without the declarations.
        fn finish(mut self) -> Vec<Record> {
            run(self.fds, self.sources, &self.stop, self.sink.clock());
            let mut recs = Vec::new();
            drop(self.sink);
            while self.intake.poll(Nanos(1 << 60), &mut |r| recs.push(r)) {}
            recs.retain(|r| !matches!(r, Record::Json { .. }));
            recs
        }
    }

    /// The gap annotations: (source, first_seq, lost, reason).
    fn gaps(recs: &[Record]) -> Vec<(Option<u16>, u32, Option<u32>, GapReason)> {
        recs.iter()
            .filter_map(|r| match r {
                Record::Annotation(a) => a.gap(),
                _ => None,
            })
            .map(|g| (g.source, g.first_seq, g.lost, g.reason))
            .collect()
    }

    #[test]
    fn a_device_is_read_until_it_is_removed() {
        let mut r = rig();
        let mut w = r.add(false);
        let bytes = [
            ev(10, 1, 0x110, 1), // left down, reported before the motion
            ev(10, 2, 0, 3),
            ev(10, 0, 0, 0),
            ev(20, 0, 3, 0), // SYN_DROPPED
            ev(20, 2, 0, 99),
            ev(20, 0, 0, 0),
            ev(30, 2, 1, -5),
            ev(30, 1, 0x110, 0),
            ev(30, 0, 0, 0),
        ];
        w.write_all(&bytes.concat()).unwrap();
        drop(w);
        let recs = r.finish();
        let src = |usec: i64| Some(Nanos(7_000_000_000 + usec * 1000));
        let mut t = Vec::new();
        let mut got = Vec::new();
        for rec in &recs {
            match rec {
                Record::Motion(m) => {
                    t.push(m.t_ns);
                    got.push((m.seq, m.src_ts_ns, (m.dx, m.dy), m.flags));
                }
                Record::Button(b) => {
                    t.push(b.t_ns);
                    got.push((b.seq, b.src_ts_ns, (b.button.into(), 0), b.state.into()));
                }
                _ => {}
            }
        }
        assert_eq!(
            got,
            [
                (0, src(10), (3, 0), 0),
                (1, src(10), (0, 0), button_state::DOWN.into()),
                (2, src(30), (0, -5), 0),
                (3, src(30), (0, 0), 0),
            ]
        );
        assert!(t.iter().all(|x| *x == t[0]), "one stamp per read: {t:?}");
        assert_eq!(
            gaps(&recs),
            [
                (Some(0), 2, None, GapReason::KernelDropped),
                (Some(0), 4, None, GapReason::DeviceRemoved),
            ]
        );
    }

    #[test]
    fn stop_keeps_what_is_queued_and_other_devices_keep_running() {
        let mut r = rig();
        let (mut a, mut b) = (r.add(false), r.add(true));
        a.write_all(&[ev(0, 2, 0, 1), ev(0, 0, 0, 0)].concat())
            .unwrap();
        drop(a); // removed first
        b.write_all(&[ev(5, 2, 1, 2), ev(5, 1, 0x113, 1), ev(5, 0, 0, 0)].concat())
            .unwrap();
        r.stop();
        let recs = r.finish();
        let from = |s: u16| {
            recs.iter()
                .filter(move |r| match r {
                    Record::Motion(m) => m.source == s,
                    Record::Button(b) => b.source == s,
                    _ => false,
                })
                .collect::<Vec<_>>()
        };
        assert!(matches!(from(0)[..], [Record::Motion(m)] if m.dx == 1 && m.flags == 0));
        // The uinput device's records are marked.
        let [Record::Motion(m), Record::Button(k)] = from(1)[..] else {
            panic!("{recs:?}")
        };
        assert_eq!((m.dx, m.dy, m.flags), (0, 2, event_flags::SUSPECT_INJECTED));
        assert_eq!(
            (k.button, k.state),
            (3, button_state::DOWN | button_state::SUSPECT_INJECTED)
        );
        // Only the removed one has a gap; the stopped one ends silently.
        assert_eq!(gaps(&recs), [(Some(0), 1, None, GapReason::DeviceRemoved)]);
    }

    #[test]
    fn a_torn_struct_ends_the_source_with_an_error() {
        let mut r = rig();
        let mut w = r.add(false);
        w.write_all(&[ev(0, 2, 0, 1), ev(0, 0, 0, 0)].concat()[..47])
            .unwrap();
        let recs = r.finish();
        assert!(
            matches!(&recs[..], [Record::Annotation(a)] if a.text.contains("torn")),
            "{recs:?}"
        );
        drop(w);
    }

    /// More than one buffer in one drain, and a stop from another thread.
    #[test]
    fn a_long_queue_is_drained_and_a_sleeping_thread_wakes() {
        let mut r = rig();
        let mut w = r.add(false);
        let packet = [ev(0, 2, 0, 1), ev(0, 0, 0, 0)].concat();
        w.write_all(&packet.repeat(500)).unwrap();
        let (fds, sources, clock) = (r.fds, r.sources, *r.sink.clock());
        let wake = Arc::new(r.stop);
        let stop = wake.clone();
        let thread = std::thread::spawn(move || run(fds, sources, &stop, &clock));
        let handle = Box::new(Handle {
            wake,
            thread: Some(thread),
        });
        let mut motions = 0;
        while motions < 500 {
            r.intake.poll(Nanos(0), &mut |rec| {
                motions += u32::from(matches!(rec, Record::Motion(m) if m.dx == 1));
            });
            std::thread::yield_now();
        }
        handle.stop(); // returns: the thread saw the wake
        drop(w);
        r.intake.poll(Nanos(0), &mut |rec| panic!("{rec:?}"));
        assert_eq!((motions, r.intake.active()), (500, 0));
    }

    #[test]
    fn ioctl_number_is_the_headers() {
        // _IOW('E', 0xa0, int) on the asm-generic layout:
        // 1 << 30 | 4 << 16 | 0x45 << 8 | 0xa0. MIPS, PowerPC and SPARC differ,
        // which is why the code does not hard-code it.
        #[cfg(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        ))]
        assert_eq!(
            rustix::ioctl::opcode::write::<std::ffi::c_int>(b'E', 0xa0),
            0x4004_45a0
        );
        assert_eq!(ClockId::Monotonic as i32, 1);
    }

    #[test]
    fn availability_from_the_nodes_found() {
        let node = |n: u32, readable| Mouse {
            path: format!("/dev/input/event{n}").into(),
            readable,
        };
        assert!(matches!(
            availability(&[]),
            Availability::Unsupported { why } if why.contains("mouse")
        ));
        assert!(matches!(
            availability(&[node(7, false)]),
            Availability::NeedsPermission { what, how }
                if what == "/dev/input/event7" && how.contains("71-kineforge-mouse.rules")
        ));
        assert_eq!(
            availability(&[node(3, false), node(7, true)]),
            Availability::Available
        );
    }

    /// The rule opens no node this backend would refuse for its keys
    /// (`is_plain_mouse`), and grants nothing but the ACL.
    #[test]
    fn the_udev_rule_excludes_keys() {
        let rules = include_str!("../../../../tools/udev/71-kineforge-mouse.rules");
        let rules = rules
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        let mut n = 0;
        for rule in rules {
            n += 1;
            for part in [
                r#"KERNEL=="event*""#,
                r#"ENV{ID_INPUT_MOUSE}=="1""#,
                r#"ENV{ID_INPUT_KEY}!="1""#,
                r#"ENV{ID_INPUT_KEYBOARD}!="1""#,
            ] {
                assert!(rule.contains(part), "{part} in {rule}");
            }
            assert!(!rule.contains("MODE") && !rule.contains("GROUP"), "{rule}");
        }
        assert_eq!(n, 2);
    }

    /// Probing works on any machine, with or without mice or permission.
    #[test]
    fn info_declares_the_path() {
        let i = EvdevCapture::default().info();
        assert_eq!(
            (i.backend, i.level, i.units, i.value_scale),
            (
                "EvdevCapture",
                InputLevel::OsRawCounts,
                Units::Counts,
                ValueScale::X1
            )
        );
        let [c] = &i.clock_domains[..] else {
            panic!("{i:?}")
        };
        assert_eq!(
            (c.kind, c.meaning, c.resolution_ns),
            (ClockKind::LinuxMonotonic, ClockMeaning::KernelFlush, 1000)
        );
        // What it declares is what it announces.
        for uinput in [false, true] {
            let d = declaration(9, uinput);
            assert_eq!(
                (d.input_level, d.units, d.value_scale),
                (i.level, i.units, 1)
            );
            assert_eq!((d.clock_domain, d.receipt_meaning), (9, i.receipt_meaning));
            assert!(d.processing.iter().all(|p| i.processing.contains(&&**p)));
            assert_eq!(d.processing.is_empty(), !uinput);
            assert_eq!(d.rest["kind"], "mouse");
            assert!(d.rest["device"].is_null());
        }
    }

    /// `Instant` is CLOCK_MONOTONIC on Linux: the offset does not move.
    #[test]
    fn clock_sync_brackets_the_monotonic_clock() {
        let clock = SessionClock::start();
        let (a, b) = (sync(&clock, 4), sync(&clock, 4));
        assert_eq!((a.domain, b.domain), (4, 4));
        let offset = |s: &ClockSync| s.t_ns.0 - s.src_ts_ns.0;
        assert!((offset(&a) - offset(&b)).abs() <= a.uncertainty_ns + b.uncertainty_ns);
    }
}
