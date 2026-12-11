//! `HidrawCapture` (ARCHITECTURE.md §3): mouse input reports from
//! `/dev/hidraw*`, level `device_report`. Reading does not take the mouse
//! from the system: the kernel gives hidraw and hid-input the same report.
//!
//! Nodes are chosen by report descriptor, read from sysfs without touching
//! the device. A node whose descriptor has any keyboard is never opened, even
//! when it also carries a mouse. hidraw reports have no timestamp: `t_ns` is
//! taken after each `read` that returned a report (so never before the report
//! arrived), `src_ts_ns` is absent (DATA_SPECIFICATION.md §2.1).

use crate::caps::{Availability, Capture, CaptureError, CaptureInfo, StopHandle};
use crate::clock::SessionClock;
use crate::hid::{MouseReport, decode_report, parse_descriptor};
use crate::sink::{CaptureSink, EndReason, SourceTx};
use kf_core::input::{button_state, event_flags};
use kf_core::records::annotation_code;
use kf_core::{
    Annotation, EvidenceClass, GapReason, InputLevel, Nanos, ReceiptMeaning, Units, ValueScale,
};
use kf_telemetry::json::SourceDeclaration;
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::{Access, FileType, Mode, OFlags, access, fstat, major, minor, open};
use rustix::io::{Errno, read, retry_on_intr, write};
use serde_json::json;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::thread::JoinHandle;

const BACKEND: &str = "HidrawCapture";

/// What the kernel queues per open file (`drivers/hid/hidraw.c`,
/// `HIDRAW_BUFFER_SIZE` 64, one slot always free). When it is full the kernel
/// drops the newest report without a trace.
const KERNEL_QUEUE: usize = 63;

/// The mouse nodes found at probing time.
pub struct HidrawCapture {
    /// `hidrawN` and whether this user may read it.
    nodes: Vec<(String, bool)>,
    /// Mouse nodes left out because they also carry a keyboard.
    with_keyboard: usize,
}

impl HidrawCapture {
    /// Looks for mouse nodes: sysfs and `access(2)` only.
    pub fn probe() -> HidrawCapture {
        HidrawCapture::probe_in(Path::new("/sys/class/hidraw"), Path::new("/dev"))
    }

    fn probe_in(class: &Path, dev: &Path) -> HidrawCapture {
        let mut found = HidrawCapture {
            nodes: Vec::new(),
            with_keyboard: 0,
        };
        // No such class: a kernel or container without hidraw, no nodes.
        for entry in std::fs::read_dir(class).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let descriptor = entry.path().join("device/report_descriptor");
            let Ok(d) = std::fs::read(descriptor)
                .map_err(drop)
                .and_then(|b| parse_descriptor(&b).map_err(drop))
            else {
                continue;
            };
            if d.mouse_reports().is_empty() {
                continue;
            }
            if d.has_keyboard() {
                found.with_keyboard += 1;
            } else {
                let readable = access(dev.join(&name), Access::READ_OK).is_ok();
                found.nodes.push((name, readable));
            }
        }
        found.nodes.sort();
        found
    }
}

impl Capture for HidrawCapture {
    fn info(&self) -> CaptureInfo {
        let mut note = String::from(
            "global (no focus needed); HID-BPF programs could rewrite reports before hidraw and are not detected",
        );
        if self.with_keyboard > 0 {
            note += &format!(
                "; {} mouse node(s) skipped because they also carry a keyboard",
                self.with_keyboard
            );
        }
        let unreadable = self.nodes.iter().filter(|n| !n.1);
        let unreadable: Vec<_> = unreadable.map(|n| format!("/dev/{}", n.0)).collect();
        let availability = if self.nodes.is_empty() {
            Availability::Unsupported {
                why: "no hidraw node carries a relative mouse without a keyboard".into(),
            }
        } else if self.nodes.iter().any(|n| n.1) {
            if !unreadable.is_empty() {
                // A count: the note is reported (`kf-cli capture caps`), paths are not.
                note += &format!("; {} more mouse node(s) not readable", unreadable.len());
            }
            Availability::Available
        } else {
            Availability::NeedsPermission {
                what: unreadable.join(", "),
                how: "install a udev rule that gives you read access to the mouse's hidraw node (KineForge never changes permissions)".into(),
            }
        };
        CaptureInfo {
            backend: BACKEND,
            availability,
            level: InputLevel::DeviceReport,
            units: Units::Counts,
            value_scale: ValueScale::X1,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            clock_domains: Vec::new(),
            processing: Vec::new(),
            note: Some(note),
        }
    }

    /// Opens and checks every readable mouse node, then captures them on one
    /// thread. The kernel queues reports from the open on, so this needs no
    /// further handshake: an error here is the reason it is not capturing.
    fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
        Result::from(self.info().availability)?;
        let opened = self
            .nodes
            .iter()
            .filter(|n| n.1)
            .map(|n| open_node(&Path::new("/dev").join(&n.0), Path::new("/sys/dev/char")))
            .collect::<Result<Vec<_>, _>>()?;
        let failed = |what: &str, e: &dyn std::fmt::Display| {
            CaptureError::Failed(format!("{BACKEND}: {what}: {e}"))
        };
        let wake = eventfd(0, EventfdFlags::CLOEXEC).map_err(|e| failed("eventfd", &e))?;
        let stop = wake.try_clone().map_err(|e| failed("eventfd", &e))?;
        let (mut fds, mut nodes) = (Vec::new(), Vec::new());
        for (fd, reports, suspect) in opened {
            let tx = sink
                .declare(declaration())
                .map_err(|e| CaptureError::Failed(format!("{BACKEND}: {e:?}")))?;
            fds.push(fd);
            nodes.push(Node::new(reports, suspect, tx));
        }
        let thread = std::thread::Builder::new()
            .name("kf-hidraw".into())
            .spawn(move || run(&fds, nodes, &stop, &sink))
            .map_err(|e| failed("thread", &e))?;
        Ok(Box::new(Running { wake, thread }))
    }
}

struct Running {
    wake: OwnedFd,
    thread: JoinHandle<()>,
}

impl StopHandle for Running {
    fn stop(self: Box<Self>) {
        // Cannot block: the counter is far from full. A panic of the thread
        // was reported by its sources' ends.
        let _ = write(&self.wake, &1u64.to_ne_bytes());
        let _ = self.thread.join();
    }
}

fn declaration() -> SourceDeclaration {
    let rest = [
        ("kind", json!("mouse")),
        ("device", json!(null)),
        ("thread_priority", json!(crate::caps::NORMAL_PRIORITY)),
        // Buttons already held when capture starts give no record: the first
        // report only sets what later ones are compared with.
        ("button_baseline", json!(true)),
    ];
    SourceDeclaration {
        id: 0,
        source_rank: None,
        backend: BACKEND.into(),
        input_level: InputLevel::DeviceReport,
        units: Units::Counts,
        value_scale: ValueScale::X1.get(),
        clock_domain: 0,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::Observed,
        processing: Vec::new(),
        rest: rest.map(|(k, v)| (k.into(), v)).into(),
    }
}

/// Opens a node and re-checks, before reading from it, that what was opened
/// is a mouse without a keyboard: node numbers move when devices come and go.
fn open_node(
    dev: &Path,
    sys_char: &Path,
) -> Result<(OwnedFd, Vec<MouseReport>, bool), CaptureError> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    let fd = open(dev, flags, Mode::empty()).map_err(|e| match e {
        Errno::ACCESS | Errno::PERM => CaptureError::NeedsPermission {
            what: dev.display().to_string(),
            how: "the access seen while probing is gone; probe again".into(),
        },
        e => CaptureError::Failed(format!("{}: {e}", dev.display())),
    })?;
    let (reports, suspect) = check_opened(&fd, sys_char)
        .map_err(|why| CaptureError::Failed(format!("{}: {why}", dev.display())))?;
    Ok((fd, reports, suspect))
}

/// The mouse reports of the device behind `fd`, and whether it is a virtual
/// one, so that its events are flagged (DATA_SPECIFICATION.md §6.2). uhid
/// devices are not: user space feeds Bluetooth LE mice through it as well.
fn check_opened(fd: &OwnedFd, sys_char: &Path) -> Result<(Vec<MouseReport>, bool), String> {
    let st = fstat(fd).map_err(|e| e.to_string())?;
    if FileType::from_raw_mode(st.st_mode) != FileType::CharacterDevice {
        return Err("not a device node".into());
    }
    let dir = sys_char.join(format!("{}:{}", major(st.st_rdev), minor(st.st_rdev)));
    let bytes = std::fs::read(dir.join("device/report_descriptor"))
        .map_err(|e| format!("no report descriptor: {e}"))?;
    let d = parse_descriptor(&bytes).map_err(|e| e.to_string())?;
    if d.has_keyboard() || d.mouse_reports().is_empty() {
        return Err("no longer a mouse without a keyboard".into());
    }
    let real = std::fs::canonicalize(&dir).map_err(|e| e.to_string())?;
    // uhid carries Bluetooth LE mice as well as injected devices, so it alone
    // is no reason to suspect injection.
    let suspect = real.starts_with("/sys/devices/virtual") && !is_uhid(&real);
    Ok((d.mouse_reports().to_vec(), suspect))
}

fn is_uhid(path: &Path) -> bool {
    path.starts_with("/sys/devices/virtual/misc/uhid")
}

/// One open node and its source.
struct Node {
    reports: Vec<MouseReport>,
    /// Per report: the buttons of the previous one (`None` before the first).
    buttons: Vec<Option<u32>>,
    suspect: bool,
    /// Mouse reports that do not fit the descriptor (wrong length).
    malformed: u64,
    /// Reports read since the kernel queue was last seen empty.
    backlog: usize,
    buf: Vec<u8>,
    tx: SourceTx,
}

impl Node {
    fn new(reports: Vec<MouseReport>, suspect: bool, tx: SourceTx) -> Node {
        // One byte more than needed, so that a longer report (which the
        // kernel would cut to the buffer) is seen to be longer.
        let len = reports.iter().map(|r| r.len_bytes).max().unwrap_or(0) + 1;
        Node {
            buttons: vec![None; reports.len()],
            reports,
            suspect,
            malformed: 0,
            backlog: 0,
            buf: vec![0; len],
            tx,
        }
    }

    /// Records one report: its motion (zeros included), then the buttons that
    /// changed (DATA_SPECIFICATION.md §6.2).
    fn report(&mut self, len: usize, t_ns: Nanos) {
        let bytes = &self.buf[..len];
        let of_this_id = |r: &MouseReport| r.report_id.is_none_or(|id| bytes.first() == Some(&id));
        let Some(i) = self.reports.iter().position(of_this_id) else {
            return; // another report of this node, e.g. media keys
        };
        let r = &self.reports[i];
        let Some(m) = decode_report(r, bytes) else {
            self.malformed += 1;
            return;
        };
        let (flags, state) = if self.suspect {
            (
                event_flags::SUSPECT_INJECTED,
                button_state::SUSPECT_INJECTED,
            )
        } else {
            (0, 0)
        };
        self.tx.motion(t_ns, None, m.dx, m.dy, flags);
        // HID button n (from 1) is button code n − 1 (§6.7).
        if let Some(previous) = self.buttons[i].replace(m.buttons) {
            for b in 0..r.buttons.count as u8 {
                let (was, is) = (previous >> b & 1, m.buttons >> b & 1);
                if was != is {
                    self.tx.button(t_ns, None, b, state | is as u8);
                }
            }
        }
    }

    /// Reads what is queued (bounded, so that no device can keep the thread
    /// from the others or from stopping). `Some` when the source ended.
    fn drain(&mut self, fd: impl AsFd, clock: &SessionClock) -> Option<EndReason> {
        for _ in 0..=KERNEL_QUEUE {
            match retry_on_intr(|| read(&fd, &mut self.buf[..])) {
                Ok(0) | Err(Errno::IO | Errno::NODEV) => return Some(EndReason::DeviceRemoved),
                Ok(len) => {
                    let t_ns = clock.now();
                    self.report(len, t_ns);
                    self.backlog += 1;
                    if self.backlog.is_multiple_of(KERNEL_QUEUE) {
                        // The queue may have been full: what was dropped came
                        // after this many reports.
                        self.tx.gap(t_ns, GapReason::KernelDropped, None);
                    }
                }
                Err(Errno::AGAIN) => {
                    self.backlog_over(clock.now());
                    return None;
                }
                Err(e) => return Some(EndReason::Error(format!("read: {e}"))),
            }
        }
        None
    }

    /// The end of a backlog. One longer than the queue may have filled it
    /// anywhere from its 63rd report on, so a second hole may lie after the
    /// last gap: the reports since then are closed off by one more.
    fn backlog_over(&mut self, t_ns: Nanos) {
        let n = std::mem::take(&mut self.backlog);
        if n > KERNEL_QUEUE && !n.is_multiple_of(KERNEL_QUEUE) {
            self.tx.gap(t_ns, GapReason::KernelDropped, None);
        }
    }

    fn end(mut self, reason: EndReason, sink: &CaptureSink) {
        let t_ns = sink.clock().now();
        self.backlog_over(t_ns);
        if self.malformed > 0 {
            sink.annotate(Annotation {
                t_ns,
                code: annotation_code::CAPTURE_ERROR,
                source: Some(self.tx.source()),
                first_seq: self.tx.next_seq(),
                lost: None,
                text: format!(
                    "{} mouse reports that do not fit the descriptor skipped",
                    self.malformed
                ),
            });
        }
        self.tx.end(reason);
    }
}

/// The capture thread: `fds[i]` is the file of `nodes[i]` (`polls[0]` is
/// `stop`, `polls[i + 1]` node i, also after removals). A panic ends every
/// source as panicked (`SourceTx`'s drop).
fn run(fds: &[OwnedFd], mut nodes: Vec<Node>, stop: &OwnedFd, sink: &CaptureSink) {
    let mut polls: Vec<PollFd> = std::iter::once(stop)
        .chain(fds)
        .map(|fd| PollFd::new(fd, PollFlags::IN))
        .collect();
    let gone = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
    while !nodes.is_empty() {
        // A node's backlog may have ended with the drain's last read: look
        // again at once, so that it ends when its queue was empty.
        let now = Timespec::default();
        let timeout = nodes.iter().any(|n| n.backlog > 0).then_some(&now);
        let stop = match poll(&mut polls, timeout) {
            Err(Errno::INTR) => continue,
            Err(e) => Some(EndReason::Error(format!("poll: {e}"))),
            Ok(_) if !polls[0].revents().is_empty() => Some(EndReason::Stopped),
            Ok(_) => None,
        };
        for i in (0..nodes.len()).rev() {
            let events = polls[i + 1].revents();
            if events.is_empty() {
                nodes[i].backlog_over(sink.clock().now());
                continue;
            }
            // What was queued before the device went away is still read.
            let ended = nodes[i].drain(&polls[i + 1], sink.clock());
            let hung_up = events.intersects(gone).then_some(EndReason::DeviceRemoved);
            if let Some(reason) = ended.or(hung_up) {
                polls.remove(i + 1);
                nodes.remove(i).end(reason, sink);
            }
        }
        // Checked after the nodes: what they had queued is kept.
        if let Some(reason) = stop {
            for n in nodes {
                n.end(reason.clone(), sink);
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::capture_sink;
    use crate::{Intake, SessionClock};
    use kf_core::{Button, Motion};
    use kf_telemetry::Record;
    use std::fs;
    use std::os::unix::net::UnixDatagram;
    use std::path::PathBuf;

    const MOUSE: &str = include_str!("../../tests/fixtures/mouse.hex");
    const COMBO: &str = include_str!("../../tests/fixtures/combo_keyboard_mouse.hex");
    const BOOT_KEYBOARD: &str = include_str!("../../tests/fixtures/boot_keyboard.hex");

    fn bytes(hex: &str) -> Vec<u8> {
        hex.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    /// A temporary directory, removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("kf-hidraw-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }

        /// A sysfs-like `<node>/device/report_descriptor`.
        fn node(&self, node: &str, descriptor: &[u8]) {
            let d = self.0.join(node).join("device");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("report_descriptor"), descriptor).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A session with one mouse node fed by datagrams, which like hidraw
    /// give one report per `read`.
    struct Rig {
        device: UnixDatagram,
        wake: OwnedFd,
        thread: JoinHandle<()>,
        intake: Intake,
    }

    fn rig(descriptor: &str, suspect: bool, queued: &[&[u8]]) -> Rig {
        rig_with(descriptor, suspect, queued, false)
    }

    /// `stopped`: the stop wake comes before the thread's first look.
    fn rig_with(descriptor: &str, suspect: bool, queued: &[&[u8]], stopped: bool) -> Rig {
        let (sink, side) = capture_sink(SessionClock::start());
        let reports = parse_descriptor(&bytes(descriptor)).unwrap();
        let reports = reports.mouse_reports().to_vec();
        let tx = sink.declare(declaration()).unwrap();
        let (device, node) = UnixDatagram::pair().unwrap();
        node.set_nonblocking(true).unwrap();
        for r in queued {
            device.send(r).unwrap();
        }
        let wake = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let stop = wake.try_clone().unwrap();
        if stopped {
            write(&wake, &1u64.to_ne_bytes()).unwrap();
        }
        let fds = [OwnedFd::from(node)];
        let nodes = vec![Node::new(reports, suspect, tx)];
        let thread = std::thread::spawn(move || run(&fds, nodes, &stop, &sink));
        Rig {
            device,
            wake,
            thread,
            intake: Intake::new(side),
        }
    }

    impl Rig {
        fn records(&mut self) -> Vec<Record> {
            let mut v = Vec::new();
            self.intake.poll(Nanos(0), &mut |r| v.push(r));
            v
        }
    }

    fn motions(recs: &[Record]) -> Vec<&Motion> {
        recs.iter()
            .filter_map(|r| match r {
                Record::Motion(m) => Some(m),
                _ => None,
            })
            .collect()
    }

    fn buttons(recs: &[Record]) -> Vec<&Button> {
        recs.iter()
            .filter_map(|r| match r {
                Record::Button(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    fn gaps(recs: &[Record]) -> Vec<(u32, GapReason)> {
        recs.iter()
            .filter_map(|r| match r {
                Record::Annotation(a) => a.gap().map(|g| (g.first_seq, g.reason)),
                _ => None,
            })
            .collect()
    }

    /// Buttons, wheel, X (i16), Y (i16), pan, vendor: the mouse fixture.
    const HELD: [u8; 8] = [0x01, 0, 0x05, 0, 0xFD, 0xFF, 0, 0];
    const REST: [u8; 8] = [0x00, 0, 0, 0, 0, 0, 0, 0];
    const RIGHT_BACK: [u8; 8] = [0x0A, 1, 0xFF, 0xFF, 0x00, 0x80, 0, 1];

    #[test]
    fn probing_selects_mice_without_a_keyboard() {
        let class = Dir::new("class");
        let dev = Dir::new("dev");
        class.node("hidraw7", &bytes(MOUSE));
        class.node("hidraw10", &bytes(COMBO));
        class.node("hidraw4", &bytes(BOOT_KEYBOARD));
        class.node("hidraw5", &[0xFE, 1, 2, 3]);
        fs::create_dir_all(class.0.join("hidraw6")).unwrap();
        fs::write(dev.0.join("hidraw10"), []).unwrap();

        let found = HidrawCapture::probe_in(&class.0, &dev.0);
        assert_eq!(found.nodes, [("hidraw7".to_string(), false)]);
        assert_eq!(found.with_keyboard, 1);
        let Availability::NeedsPermission { what, .. } = found.info().availability else {
            panic!("{:?}", found.info())
        };
        assert_eq!(what, "/dev/hidraw7");
        // Not readable: refused before anything is opened.
        let (sink, _side) = capture_sink(SessionClock::start());
        assert!(matches!(
            Box::new(found).start(sink),
            Err(CaptureError::NeedsPermission { .. })
        ));

        fs::write(dev.0.join("hidraw7"), []).unwrap();
        let found = HidrawCapture::probe_in(&class.0, &dev.0);
        assert_eq!(found.nodes, [("hidraw7".to_string(), true)]);
        assert_eq!(found.info().availability, Availability::Available);
        assert!(found.info().note.unwrap().contains("1 mouse node(s)"));

        let none = HidrawCapture::probe_in(&dev.0.join("missing"), &dev.0);
        assert!(matches!(
            none.info().availability,
            Availability::Unsupported { .. }
        ));
    }

    /// The descriptor of what was opened decides, not the one seen before.
    #[test]
    fn the_opened_node_is_checked_again() {
        let sys = Dir::new("char");
        let null: OwnedFd = fs::File::open("/dev/null").unwrap().into(); // 1:3
        assert!(check_opened(&null, &sys.0).is_err());
        sys.node("1:3", &bytes(COMBO));
        assert!(check_opened(&null, &sys.0).is_err());
        sys.node("1:3", &bytes(BOOT_KEYBOARD));
        assert!(check_opened(&null, &sys.0).is_err());
        sys.node("1:3", &bytes(MOUSE));
        let (reports, suspect) = check_opened(&null, &sys.0).unwrap();
        assert_eq!((reports.len(), suspect), (1, false));
        let file: OwnedFd = fs::File::open(sys.0.join("1:3/device/report_descriptor"))
            .unwrap()
            .into();
        assert!(check_opened(&file, &sys.0).is_err(), "not a device");
        assert!(matches!(
            open_node(Path::new("/dev/null"), &sys.0.join("missing")),
            Err(CaptureError::Failed(_))
        ));
    }

    /// Motion per report (zeros included), then button changes; the first
    /// report is the baseline; a wrong length is counted, never decoded.
    #[test]
    fn reports_become_records_until_the_device_goes() {
        let queued: [&[u8]; 6] = [&HELD, &REST, &RIGHT_BACK, &REST[..7], &[0; 12], &RIGHT_BACK];
        let rig = rig(MOUSE, false, &queued);
        rig.device.send(&[]).unwrap(); // read() = 0: gone
        rig.thread.join().unwrap();
        let mut intake = rig.intake;
        let mut recs = Vec::new();
        assert!(!intake.poll(Nanos(0), &mut |r| recs.push(r)));

        let m = motions(&recs);
        let seen: Vec<_> = m.iter().map(|m| (m.seq, m.dx, m.dy, m.flags)).collect();
        assert_eq!(
            seen,
            [
                (0, 5, -3, 0),
                (1, 0, 0, 0),
                (3, -1, -32768, 0),
                (6, -1, -32768, 0)
            ]
        );
        assert!(m.iter().all(|m| m.src_ts_ns.is_none()));
        assert!(m.is_sorted_by_key(|x| x.t_ns));
        let b: Vec<_> = buttons(&recs)
            .iter()
            .map(|b| (b.seq, b.button, b.state))
            .collect();
        // The held left button gives no down, but its release a record.
        assert_eq!(b, [(2, 0, 0), (4, 1, 1), (5, 3, 1)]);
        assert_eq!(gaps(&recs), [(7, GapReason::DeviceRemoved)]);
        let skipped = recs.iter().any(|r| {
            matches!(r, Record::Annotation(a) if a.code == annotation_code::CAPTURE_ERROR
                && a.text == "2 mouse reports that do not fit the descriptor skipped")
        });
        assert!(skipped, "{recs:?}");
    }

    #[test]
    fn stopping_wakes_an_idle_thread_and_is_sticky() {
        let mut rig = rig(MOUSE, true, &[]);
        rig.device.send(&HELD).unwrap();
        rig.device.send(&REST).unwrap();
        let mut recs = Vec::new();
        while motions(&recs).len() < 2 || buttons(&recs).is_empty() {
            recs.extend(rig.records());
            std::thread::yield_now();
        }
        // A virtual device: every event is marked.
        assert!(
            motions(&recs)
                .iter()
                .all(|m| m.flags == event_flags::SUSPECT_INJECTED)
        );
        assert_eq!(buttons(&recs)[0].state, button_state::SUSPECT_INJECTED);
        let running = Box::new(Running {
            wake: rig.wake,
            thread: rig.thread,
        });
        running.stop();
        let mut recs = Vec::new();
        assert!(!rig.intake.poll(Nanos(0), &mut |r| recs.push(r)));
        assert!(recs.is_empty(), "stopped, nothing lost: {recs:?}");
    }

    /// 63 reports in one drain: the kernel's queue may have overflowed, after
    /// the 63rd (seq 62).
    #[test]
    fn a_full_kernel_queue_is_a_gap() {
        for (queued, want) in [(62, None), (63, Some((63, GapReason::KernelDropped)))] {
            let reports = vec![&REST[..]; queued];
            let rig = rig(MOUSE, false, &reports);
            rig.device.send(&[]).unwrap();
            rig.thread.join().unwrap();
            let mut intake = rig.intake;
            let mut recs = Vec::new();
            intake.poll(Nanos(0), &mut |r| recs.push(r));
            assert_eq!(motions(&recs).len(), queued);
            let dropped: Vec<_> = gaps(&recs)
                .into_iter()
                .filter(|g| g.1 == GapReason::KernelDropped)
                .collect();
            assert_eq!(dropped, want.into_iter().collect::<Vec<_>>());
        }
    }

    /// What was queued when the stop came is recorded, a possible overflow
    /// included; only what came later is not.
    #[test]
    fn stopping_keeps_what_is_queued() {
        let dropped = |first_seq| (first_seq, GapReason::KernelDropped);
        for (queued, want) in [(40, vec![]), (63, vec![dropped(63)])] {
            let mut rig = rig_with(MOUSE, false, &vec![&REST[..]; queued], true);
            rig.thread.join().unwrap();
            let mut recs = Vec::new();
            assert!(!rig.intake.poll(Nanos(0), &mut |r| recs.push(r)));
            assert_eq!((motions(&recs).len(), gaps(&recs)), (queued, want));
        }
    }

    /// The overflow count runs on until the queue was seen empty, not from
    /// drain to drain (of at most 64 reads).
    #[test]
    fn a_backlog_longer_than_one_drain_is_counted_through() {
        let (sink, side) = capture_sink(SessionClock::start());
        let mut intake = Intake::new(side);
        let reports = parse_descriptor(&bytes(MOUSE)).unwrap();
        let tx = sink.declare(declaration()).unwrap();
        let mut node = Node::new(reports.mouse_reports().to_vec(), false, tx);
        let (device, fd) = UnixDatagram::pair().unwrap();
        fd.set_nonblocking(true).unwrap();
        let send = |n: usize| (0..n).for_each(|_| assert_eq!(device.send(&REST).unwrap(), 8));
        let mut gaps_after = |node: &mut Node, drains: usize| {
            for _ in 0..drains {
                assert_eq!(node.drain(&fd, sink.clock()), None);
            }
            let mut recs = Vec::new();
            intake.poll(Nanos(0), &mut |r| recs.push(r));
            gaps(&recs).iter().map(|g| g.0).collect::<Vec<_>>()
        };
        // Full, and full again before it was seen empty.
        send(64);
        assert_eq!(gaps_after(&mut node, 1), [63]);
        send(62);
        assert_eq!(gaps_after(&mut node, 1), [126]);
        // Seen empty, so 62 more cannot have been a full queue.
        send(62);
        assert_eq!(gaps_after(&mut node, 1), [0u32; 0]);
        // 70: a hole may lie after the 63rd or any later one.
        send(70);
        assert_eq!(gaps_after(&mut node, 2), [188 + 63, 188 + 70]);
        // Ending closes a backlog whose last reads were not the last queued.
        send(64);
        assert_eq!(gaps_after(&mut node, 1), [258 + 63]);
        node.end(EndReason::Stopped, &sink);
        let mut recs = Vec::new();
        intake.poll(Nanos(0), &mut |r| recs.push(r));
        assert_eq!(gaps(&recs), [(258 + 64, GapReason::KernelDropped)]);
    }

    /// A drain that reads all there is without seeing the queue empty ends the
    /// backlog then, not at the next movement.
    #[test]
    fn a_backlog_ends_when_the_mouse_stops() {
        let mut rig = rig(MOUSE, false, &vec![&REST[..]; 64]);
        let mut recs = Vec::new();
        let until = |n: usize, rig: &mut Rig, recs: &mut Vec<Record>| {
            while motions(recs).len() < n {
                recs.extend(rig.records());
                std::thread::yield_now();
            }
        };
        until(64, &mut rig, &mut recs);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // 62 reports cannot have been a full queue.
        for _ in 0..62 {
            assert_eq!(rig.device.send(&REST).unwrap(), 8);
        }
        until(126, &mut rig, &mut recs);
        Box::new(Running {
            wake: rig.wake,
            thread: rig.thread,
        })
        .stop();
        rig.intake.poll(Nanos(0), &mut |r| recs.push(r));
        assert_eq!(
            gaps(&recs),
            [
                (63, GapReason::KernelDropped),
                (64, GapReason::KernelDropped)
            ]
        );
    }

    /// A report that arrives during a drain is not stamped with the time
    /// before it.
    #[test]
    fn no_report_is_received_before_it_was_sent() {
        let (sink, side) = capture_sink(SessionClock::start());
        let clock = *sink.clock();
        let reports = parse_descriptor(&bytes(MOUSE)).unwrap();
        let tx = sink.declare(declaration()).unwrap();
        let (device, node) = UnixDatagram::pair().unwrap();
        node.set_nonblocking(true).unwrap();
        let wake = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let fds = [OwnedFd::from(node)];
        let nodes = vec![Node::new(reports.mouse_reports().to_vec(), false, tx)];
        let thread = std::thread::spawn(move || run(&fds, nodes, &wake, &sink));
        let mut sent = Vec::new();
        for _ in 0..10_000 {
            sent.push(clock.now());
            device.send(&REST).unwrap();
        }
        device.send(&[]).unwrap();
        thread.join().unwrap();
        let mut recs = Vec::new();
        Intake::new(side).poll(Nanos(0), &mut |r| recs.push(r));
        let m = motions(&recs);
        assert_eq!(m.len(), sent.len());
        let early = m.iter().zip(&sent).filter(|(m, sent)| m.t_ns < **sent);
        assert_eq!(early.count(), 0);
    }

    /// A node with numbered reports: other reports are ignored, and buttons
    /// are compared per report.
    #[test]
    fn other_reports_of_the_node_are_ignored() {
        // Only the combo's mouse collection is used here: the selection rule
        // keeps such a node from ever being opened.
        let queued: [&[u8]; 4] = [
            &[6, 0, 1, 0xFE, 0],
            &[3, 0xE9, 0x00],
            &[6, 1, 0, 0, 0],
            &[6, 1, 0, 0],
        ];
        let rig = rig(COMBO, false, &queued);
        rig.device.send(&[]).unwrap();
        rig.thread.join().unwrap();
        let mut intake = rig.intake;
        let mut recs = Vec::new();
        intake.poll(Nanos(0), &mut |r| recs.push(r));
        let m: Vec<_> = motions(&recs).iter().map(|m| (m.dx, m.dy)).collect();
        assert_eq!(m, [(1, -2), (0, 0)]);
        let b: Vec<_> = buttons(&recs).iter().map(|b| (b.button, b.state)).collect();
        assert_eq!(b, [(0, 1)]);
    }

    /// Two nodes on one thread: one going away leaves the other working.
    #[test]
    fn nodes_end_independently() {
        let (sink, side) = capture_sink(SessionClock::start());
        let mut intake = Intake::new(side);
        let reports = parse_descriptor(&bytes(MOUSE)).unwrap();
        let (a, node_a) = UnixDatagram::pair().unwrap();
        let (b, node_b) = UnixDatagram::pair().unwrap();
        let mut fds = Vec::new();
        let mut nodes = Vec::new();
        for n in [node_a, node_b] {
            n.set_nonblocking(true).unwrap();
            fds.push(OwnedFd::from(n));
            let tx = sink.declare(declaration()).unwrap();
            nodes.push(Node::new(reports.mouse_reports().to_vec(), false, tx));
        }
        let wake = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let stop = wake.try_clone().unwrap();
        let thread = std::thread::spawn(move || run(&fds, nodes, &stop, &sink));
        a.send(&[]).unwrap();
        let mut recs = Vec::new();
        let mut poll_until = |done: &dyn Fn(&[Record]) -> bool, recs: &mut Vec<Record>| {
            while !done(recs) {
                intake.poll(Nanos(0), &mut |r| recs.push(r));
                std::thread::yield_now();
            }
        };
        poll_until(&|r| !gaps(r).is_empty(), &mut recs);
        b.send(&HELD).unwrap();
        poll_until(&|r| !motions(r).is_empty(), &mut recs);
        assert_eq!(gaps(&recs), [(0, GapReason::DeviceRemoved)]);
        assert_eq!(motions(&recs)[0].source, 1);
        Box::new(Running { wake, thread }).stop();
    }
}
