//! `X11RawCapture`: XI2 raw motion and buttons of every pointer device, on an
//! own connection (ARCHITECTURE.md §3, research/notes/input.md §2.4). Raw
//! events are global and need no permission under XI ≥ 2.1; their values are
//! libinput's unaccelerated deltas on Xorg, their times the server's
//! millisecond clock at dispatch. `t_ns` is taken after x11rb handed the event
//! over, so never before it was read. Xwayland is refused: it scales raw values
//! and delivers them only while focused.

use crate::caps::{
    Availability, Capture, CaptureError, CaptureInfo, StopHandle,
    processing::OS_ACCEL_STATE_UNKNOWN,
};
use crate::clock::offset_sample;
use crate::sink::{CaptureSink, EndReason, SourceTx};
use crate::x11_decode::{self as decode, Device, Labels, ServerTime, Valuator};
use kf_core::input::button_state;
use kf_core::records::annotation_code;
use kf_core::{
    Annotation, ClockKind, ClockMeaning, ClockSync, EvidenceClass, InputLevel, Nanos,
    ReceiptMeaning, Units, ValueScale,
};
use kf_telemetry::json::{ClockDomain, SourceDeclaration};
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use rustix::fd::OwnedFd;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, IoSlice};
use std::sync::Arc;
use std::thread::JoinHandle;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ReplyError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::sync::ConnectionExt as _;
use x11rb::protocol::xinput::{
    ConnectionExt as _, DeviceClassData, DeviceType, EventMask, HierarchyInfo, HierarchyMask,
    RawButtonPressEvent, RawMotionEvent, ValuatorMode, XIDeviceInfo, XIEventMask,
    XIGetPropertyItems,
};
use x11rb::protocol::xproto::{Atom, ConnectionExt as _};
use x11rb::rust_connection::{PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

const BACKEND: &str = "X11RawCapture";
/// The server's clock counts milliseconds.
const RESOLUTION_NS: i64 = 1_000_000;
/// `XIAllDevices`.
const ALL_DEVICES: u16 = 0;

/// X11 raw motion capture (`os_unaccelerated`). `clock_domain` is the id the
/// session header gave the domain of [`Capture::info`].
#[derive(Clone, Copy, Debug, Default)]
pub struct X11RawCapture {
    pub clock_domain: u16,
    /// Capture only the X device with this id (a test device); every other
    /// mouse is left alone, not even declared.
    pub only_device: Option<u16>,
}

impl Capture for X11RawCapture {
    fn info(&self) -> CaptureInfo {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let wayland = set("WAYLAND_DISPLAY")
            || std::env::var_os("XDG_SESSION_TYPE").is_some_and(|v| v == "wayland");
        CaptureInfo {
            backend: BACKEND,
            availability: availability(set("DISPLAY"), wayland),
            level: InputLevel::OsUnaccelerated,
            units: Units::OsUnits,
            value_scale: ValueScale::X1024,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            clock_domains: vec![ClockDomain {
                id: 0,
                kind: ClockKind::XServerMs,
                coi: None,
                meaning: ClockMeaning::OsDispatch,
                resolution_ns: RESOLUTION_NS,
                // Not known before capture: `clock_sync` records measure it.
                offset_to_session_ns: 0,
                offset_uncertainty_ns: crate::caps::OFFSET_UNKNOWN,
                drift_ppm: 0.0,
            }],
            processing: vec![OS_ACCEL_STATE_UNKNOWN],
            note: Some(
                "every pointer device the X server knows, whatever has focus; X does not tell a \
                 mouse from a touchpad"
                    .into(),
            ),
        }
    }

    /// The connection is set up on the caller's thread: when this returns,
    /// the server has confirmed the selection and queues events for the
    /// capture thread.
    fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
        let mut capture = X11Thread::open(sink, self.clock_domain, self.only_device)?;
        let wake = eventfd(0, EventfdFlags::CLOEXEC).map_err(|e| failed("eventfd", e))?;
        let wake = Arc::new(wake);
        let thread_wake = wake.clone();
        let thread = std::thread::Builder::new()
            .name("kf-x11-raw".into())
            .spawn(move || capture.run(&thread_wake))
            .map_err(|e| failed("thread", e))?;
        Ok(Box::new(X11Stop { wake, thread }))
    }
}

/// What the environment tells without connecting (a Wayland session's
/// `DISPLAY` is Xwayland). `start` asks the server itself.
fn availability(display: bool, wayland: bool) -> Availability {
    let why = match (display, wayland) {
        (true, false) => return Availability::Available,
        (_, true) => "Wayland session (Xwayland scales raw motion and needs focus)",
        (false, false) => "no X display (DISPLAY is not set)",
    };
    Availability::Unsupported { why: why.into() }
}

fn failed(what: &str, e: impl std::fmt::Display) -> CaptureError {
    CaptureError::Failed(format!("{what}: {e}"))
}

struct X11Stop {
    wake: Arc<OwnedFd>,
    thread: JoinHandle<()>,
}

impl StopHandle for X11Stop {
    fn stop(self: Box<Self>) {
        // Never read back, so the wake is sticky. A fresh eventfd cannot
        // refuse a 1, and a panic was reported by the sources' ends.
        let _ = rustix::io::write(&*self.wake, &1u64.to_ne_bytes());
        let _ = self.thread.join();
    }
}

/// The socket as x11rb reads it. x11rb reads until nothing is left, and if it
/// finds the end of the connection there, it drops the packets it has just
/// read. So an end (or error) right after data is held back for one read: what
/// was received before it comes out first.
struct Socket {
    /// Owns the socket; after the connection setup only its stream is used.
    connected: RustConnection,
    /// The last read returned data.
    got_data: Cell<bool>,
}

type X11Connection = RustConnection<Socket>;

/// `connected` must not have sent or read anything since its setup.
fn keeping_the_tail(connected: RustConnection) -> Result<X11Connection, ConnectError> {
    let setup = connected.setup().clone();
    let got_data = Cell::new(false);
    let socket = Socket {
        connected,
        got_data,
    };
    RustConnection::for_connected_stream(socket, setup)
}

impl Stream for Socket {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        self.connected.stream().poll(mode)
    }

    fn read(&self, buf: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        let r = self.connected.stream().read(buf, fds);
        let after_data = self.got_data.replace(matches!(r, Ok(1..)));
        if after_data && !matches!(r, Ok(1..)) {
            return Err(ErrorKind::WouldBlock.into());
        }
        r
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.connected.stream().write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.connected.stream().write_vectored(bufs, fds)
    }
}

/// A slave device that is enabled and attached to no master (its events do
/// not move the cursor).
pub fn device_is_floating(info: &XIDeviceInfo) -> bool {
    info.enabled && info.type_ == DeviceType::FLOATING_SLAVE
}

struct Source {
    tx: SourceTx,
    dev: Device,
}

/// The captured devices: everything that happens to an event once it was
/// received.
#[derive(Default)]
struct Sources {
    by_id: BTreeMap<u16, Source>,
    time: ServerTime,
}

impl Sources {
    fn motion(&mut self, t: Nanos, ev: &RawMotionEvent) {
        let src_ts = self.time.unwrap_ns(ev.time);
        let Some(s) = self.by_id.get_mut(&ev.sourceid) else {
            return;
        };
        let raw = ev.axisvalues_raw.iter();
        let raw = raw.map(|v| i64::from(v.integral) << 32 | i64::from(v.frac));
        if let Some((dx, dy, flags)) =
            decode::motion(&s.dev, ev.deviceid, ev.sourceid, &ev.valuator_mask, raw)
        {
            s.tx.motion(t, Some(src_ts), dx, dy, flags);
        }
    }

    fn button(&mut self, t: Nanos, ev: &RawButtonPressEvent, down: bool) {
        let src_ts = self.time.unwrap_ns(ev.time);
        if ev.deviceid != ev.sourceid {
            return; // the master's copy
        }
        let code = decode::button_code(ev.detail);
        if let (Some(s), Some(code)) = (self.by_id.get_mut(&ev.sourceid), code) {
            let flag = |on, f| if on { f } else { 0 };
            let state = flag(down, button_state::DOWN)
                | flag(s.dev.suspect, button_state::SUSPECT_INJECTED);
            s.tx.button(t, Some(src_ts), code, state);
        }
    }

    /// Ends the sources of removed and disabled devices and returns the ids to
    /// look at: a device is declared once it is enabled (its axes exist by
    /// then), and a re-plugged or re-enabled one is a new source even under
    /// its old id. The server sends nothing from a disabled device (VT switch,
    /// `xinput disable`), button releases included, so a source that went on
    /// over that time would have a hole nothing marks.
    fn hierarchy(&mut self, infos: &[HierarchyInfo]) -> Vec<u16> {
        let mut added = Vec::new();
        for i in infos {
            let has = |m: HierarchyMask| u32::from(i.flags) & u32::from(m) != 0;
            if has(HierarchyMask::SLAVE_REMOVED) || has(HierarchyMask::DEVICE_DISABLED) {
                if let Some(s) = self.by_id.remove(&i.deviceid) {
                    s.tx.end(EndReason::DeviceRemoved);
                }
            } else if (has(HierarchyMask::SLAVE_ADDED) || has(HierarchyMask::DEVICE_ENABLED))
                && !self.by_id.contains_key(&i.deviceid)
            {
                added.push(i.deviceid);
            }
        }
        added
    }

    fn end_all(&mut self, reason: &EndReason) {
        for s in std::mem::take(&mut self.by_id).into_values() {
            s.tx.end(reason.clone());
        }
    }
}

/// The declaration of a device's source (`id` is assigned by the sink), with
/// the device's libinput acceleration when it is declared.
fn declaration(dev: &Device, clock_domain: u16, accel: Option<Value>) -> SourceDeclaration {
    let (level, kind) = if dev.absolute {
        (InputLevel::OsAbsolutePointer, "pointer")
    } else {
        (InputLevel::OsUnaccelerated, "mouse")
    };
    SourceDeclaration {
        id: 0,
        source_rank: None,
        backend: BACKEND.into(),
        input_level: level,
        units: Units::OsUnits,
        value_scale: ValueScale::X1024.get(),
        clock_domain,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::Observed,
        processing: vec![OS_ACCEL_STATE_UNKNOWN.into()],
        rest: [
            ("device", Value::Null),
            ("kind", json!(kind)),
            ("pointer_accel", accel.unwrap_or_default()),
            ("thread_priority", json!(crate::caps::NORMAL_PRIORITY)),
        ]
        .map(|(k, v)| (k.into(), v))
        .into(),
    }
}

/// `Device Node` says which kernel device feeds an X device; a uinput one may
/// be injected (not uhid, which also carries Bluetooth LE mice). Reads sysfs
/// only.
fn is_virtual(device_node: &[u8]) -> bool {
    decode::event_node(device_node)
        .and_then(|n| std::fs::read_link(format!("/sys/class/input/{n}")).ok())
        .is_some_and(|p| p.to_string_lossy().contains("/devices/virtual/input/"))
}

struct X11Thread {
    conn: X11Connection,
    sink: CaptureSink,
    clock_domain: u16,
    only_device: Option<u16>,
    sources: Sources,
    labels: Labels,
    device_node: Atom,
    xtest_device: Atom,
    /// libinput's acceleration profile and speed.
    accel: [Atom; 2],
    /// The SYNC extension's counter of the server's milliseconds.
    server_time: Option<u32>,
}

impl X11Thread {
    fn open(
        sink: CaptureSink,
        clock_domain: u16,
        only_device: Option<u16>,
    ) -> Result<X11Thread, CaptureError> {
        let (conn, screen) =
            RustConnection::connect(None).map_err(|e| failed("X11 connection", e))?;
        let conn = keeping_the_tail(conn).map_err(|e| failed("X11 connection", e))?;
        let root = conn.setup().roots.get(screen).map(|s| s.root);
        let root = root.ok_or_else(|| failed("X11", "no such screen"))?;
        let x = |e: ReplyError| failed("X11", e);
        let c = |e| x(ReplyError::from(e));
        let xwayland = conn.query_extension(b"XWAYLAND").map_err(c)?;
        if xwayland.reply().map_err(x)?.present {
            return Err(refuse_xwayland());
        }
        let no_xi = || CaptureError::Unsupported("the X server lacks XInput 2.2".into());
        conn.extension_information(x11rb::protocol::xinput::X11_EXTENSION_NAME)
            .map_err(c)?
            .ok_or_else(no_xi)?;
        let v = conn.xinput_xi_query_version(2, 2).map_err(c)?;
        let v = v.reply().map_err(x)?;
        if (v.major_version, v.minor_version) < (2, 2) {
            return Err(no_xi());
        }
        let atom = |name: &str| -> Result<Atom, CaptureError> {
            let r = conn.intern_atom(false, name.as_bytes()).map_err(c)?;
            Ok(r.reply().map_err(x)?.atom)
        };
        let labels = Labels {
            rel_x: atom("Rel X")?,
            rel_y: atom("Rel Y")?,
            abs_x: atom("Abs X")?,
            abs_y: atom("Abs Y")?,
        };
        let (device_node, xtest_device) = (atom("Device Node")?, atom("XTEST Device")?);
        let accel = [
            atom("libinput Accel Profile Enabled")?,
            atom("libinput Accel Speed")?,
        ];
        // Selected before the devices are listed: one plugged in between is
        // announced by a HierarchyChanged.
        let mask = EventMask {
            deviceid: ALL_DEVICES,
            mask: vec![
                XIEventMask::RAW_MOTION
                    | XIEventMask::RAW_BUTTON_PRESS
                    | XIEventMask::RAW_BUTTON_RELEASE
                    | XIEventMask::HIERARCHY,
            ],
        };
        let select = conn.xinput_xi_select_events(root, &[mask]).map_err(c)?;
        select.check().map_err(x)?;
        // Optional: without SYNC there are no clock samples.
        let server_time = server_time_counter(&conn).unwrap_or(None);
        let mut t = X11Thread {
            conn,
            sink,
            clock_domain,
            only_device,
            sources: Sources::default(),
            labels,
            device_node,
            xtest_device,
            accel,
            server_time,
        };
        let all = t.conn.xinput_xi_query_device(ALL_DEVICES).map_err(c)?;
        let infos = all.reply().map_err(x)?.infos;
        // Xwayland older than its XWAYLAND extension (23.1).
        if infos.iter().any(|i| i.name.starts_with(b"xwayland-")) {
            return Err(refuse_xwayland());
        }
        for i in &infos {
            t.add(i).map_err(|e| failed("X11", e))?;
        }
        t.sync_clock();
        Ok(t)
    }

    /// Declares a source for an enabled slave (or floating) device with X and
    /// Y axes.
    fn add(&mut self, info: &XIDeviceInfo) -> Result<(), String> {
        let slave = [DeviceType::SLAVE_POINTER, DeviceType::FLOATING_SLAVE].contains(&info.type_);
        let wanted = self.only_device.is_none_or(|d| d == info.deviceid);
        if !info.enabled || !slave || !wanted || self.sources.by_id.contains_key(&info.deviceid) {
            return Ok(());
        }
        let valuators: Vec<Valuator> = info
            .classes
            .iter()
            .filter_map(|c| match &c.data {
                DeviceClassData::Valuator(v) => Some(Valuator {
                    number: v.number,
                    label: v.label,
                    absolute: v.mode != ValuatorMode::RELATIVE,
                }),
                _ => None,
            })
            .collect();
        let suspect = is_virtual(&self.property(info.deviceid, self.device_node)?);
        let Some(dev) = Device::new(&valuators, &self.labels, suspect) else {
            return Ok(());
        };
        if decode::is_xtest(
            &info.name,
            &self.property(info.deviceid, self.xtest_device)?,
        ) {
            let text = format!(
                "not captured: X device {} is an XTEST device",
                info.deviceid
            );
            self.note(annotation_code::DEVICE_SKIPPED, text);
            return Ok(());
        }
        let [profile, speed] = self.accel.map(|a| self.items(info.deviceid, a));
        let accel = super::environment::accel(&profile?, &speed?);
        let decl = declaration(&dev, self.clock_domain, accel);
        let tx = self.sink.declare(decl);
        let tx = tx.map_err(|e| format!("declaring a source: {e:?}"))?;
        self.sources.by_id.insert(info.deviceid, Source { tx, dev });
        Ok(())
    }

    fn query_and_add(&mut self, id: u16) -> Result<(), String> {
        let c = self.conn.xinput_xi_query_device(id);
        let r = c.map_err(ReplyError::from).and_then(|c| c.reply());
        for i in present(r)?.iter().flat_map(|r| &r.infos) {
            self.add(i)?;
        }
        Ok(())
    }

    /// The first bytes of an 8-bit device property; empty if there is none
    /// (or the device is gone).
    fn property(&self, device: u16, property: Atom) -> Result<Vec<u8>, String> {
        Ok(match self.items(device, property)? {
            XIGetPropertyItems::Data8(b) => b,
            _ => Vec::new(),
        })
    }

    /// A device property's first values; empty 8-bit ones if there is none.
    fn items(&self, device: u16, property: Atom) -> Result<XIGetPropertyItems, String> {
        let any_type = 0u32;
        let c = self
            .conn
            .xinput_xi_get_property(device, false, property, any_type, 0, 64);
        let r = present(c.map_err(ReplyError::from).and_then(|c| c.reply()))?;
        Ok(r.map_or(XIGetPropertyItems::Data8(Vec::new()), |r| r.items))
    }

    /// Runs until the stop wake or a failure; the sources end on every path
    /// (as `Panicked` while unwinding).
    fn run(&mut self, wake: &OwnedFd) {
        match self.capture(wake) {
            Ok(()) => {
                self.sync_clock();
                self.sources.end_all(&EndReason::Stopped);
            }
            Err(text) => {
                if self.sources.by_id.is_empty() {
                    self.note(annotation_code::CAPTURE_ERROR, text);
                } else {
                    self.sources.end_all(&EndReason::Error(text));
                }
            }
        }
    }

    fn capture(&mut self, wake: &OwnedFd) -> Result<(), String> {
        let mut stop = false;
        loop {
            let mut failure = None;
            // Also takes what x11rb queued while it waited for a reply.
            while let Some(ev) = self.conn.poll_for_event().map_err(|e| e.to_string())? {
                // Not before: asking for an event also reads the socket.
                let t = self.sink.clock().now();
                match ev {
                    Event::XinputRawMotion(e) => self.sources.motion(t, &e),
                    Event::XinputRawButtonPress(e) => self.sources.button(t, &e, true),
                    Event::XinputRawButtonRelease(e) => self.sources.button(t, &e, false),
                    Event::XinputHierarchy(e) => {
                        for id in self.sources.hierarchy(&e.infos) {
                            if let Err(text) = self.query_and_add(id) {
                                failure = Some(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(text) = failure {
                return Err(text); // after what had arrived by then
            }
            if stop {
                return Ok(()); // after what had arrived by then
            }
            let mut fds = [
                PollFd::new(self.conn.stream().connected.stream(), PollFlags::IN),
                PollFd::new(wake, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(format!("poll: {e}")),
            }
            stop = !fds[1].revents().is_empty();
        }
    }

    /// Records the server clock against the session clock
    /// (DATA_SPECIFICATION.md §2.1): the bracket plus one server tick, since
    /// the counter is truncated to milliseconds.
    fn sync_clock(&mut self) {
        let Some(counter) = self.server_time else {
            return;
        };
        let (conn, time) = (&self.conn, &mut self.sources.time);
        let mut ok = true;
        let s = offset_sample(self.sink.clock(), 8, || {
            let c = conn.sync_query_counter(counter).map_err(ReplyError::from);
            match c.and_then(|c| c.reply()) {
                Ok(r) => time.unwrap_ns(r.counter_value.lo).0,
                Err(_) => {
                    ok = false;
                    0
                }
            }
        });
        if ok {
            self.sink.clock_sync(ClockSync {
                t_ns: s.t_ns,
                domain: self.clock_domain,
                src_ts_ns: Nanos(s.domain_ns),
                uncertainty_ns: s.uncertainty_ns + RESOLUTION_NS,
            });
        }
    }

    fn note(&self, code: u16, text: String) {
        self.sink.annotate(Annotation {
            t_ns: self.sink.clock().now(),
            code,
            source: None,
            first_seq: 0,
            lost: None,
            text,
        });
    }
}

fn refuse_xwayland() -> CaptureError {
    CaptureError::Unsupported("Xwayland scales raw motion and needs focus".into())
}

/// `None` when the server answered with an error: the device is gone.
fn present<T>(r: Result<T, ReplyError>) -> Result<Option<T>, String> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn server_time_counter(conn: &X11Connection) -> Result<Option<u32>, ReplyOrIdError> {
    conn.sync_initialize(3, 1)?.reply()?;
    let counters = conn.sync_list_system_counters()?.reply()?.counters;
    let c = counters.iter().find(|c| c.name == b"SERVERTIME");
    Ok(c.map(|c| c.counter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intake, SessionClock, capture_sink};
    use kf_core::input::event_flags;
    use kf_core::{GapReason, Motion};
    use kf_telemetry::Record;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use x11rb::protocol::xinput::{
        Fp3232, HIERARCHY_EVENT, HierarchyEvent, RAW_MOTION_EVENT, X11_EXTENSION_NAME,
    };
    use x11rb::protocol::xproto::{GE_GENERIC_EVENT, Setup};
    use x11rb::rust_connection::DefaultStream;
    use x11rb::x11_utils::{Serialize, TryParse};

    const MOUSE: Device = Device {
        x: 0,
        y: 1,
        absolute: false,
        suspect: false,
    };

    fn setup() -> (CaptureSink, Intake) {
        let (sink, rx) = capture_sink(SessionClock::start());
        (sink.with_ring_capacity(64), Intake::new(rx))
    }

    fn add(s: &mut Sources, sink: &CaptureSink, id: u16, dev: Device) {
        let tx = sink.declare(declaration(&dev, 1, None)).unwrap();
        s.by_id.insert(id, Source { tx, dev });
    }

    fn poll_all(intake: &mut Intake) -> Vec<Record> {
        let mut v = Vec::new();
        intake.poll(Nanos(999), &mut |r| v.push(r));
        v
    }

    fn motions(recs: &[Record]) -> Vec<Motion> {
        let f = |r: &Record| match r {
            Record::Motion(m) => Some(*m),
            _ => None,
        };
        recs.iter().filter_map(f).collect()
    }

    /// A raw event of X and Y counts; the accelerated values differ.
    fn raw(deviceid: u16, sourceid: u16, time: u32, mask: u32, v: &[i32]) -> RawMotionEvent {
        let fp = |integral| Fp3232 { integral, frac: 0 };
        RawMotionEvent {
            deviceid,
            sourceid,
            time,
            valuator_mask: vec![mask],
            axisvalues: v.iter().map(|v| fp(v * 9)).collect(),
            axisvalues_raw: v.iter().map(|v| fp(*v)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn events_become_records_of_their_device() {
        let (sink, mut intake) = setup();
        let mut s = Sources::default();
        add(&mut s, &sink, 11, MOUSE);
        let suspect = true;
        add(&mut s, &sink, 12, Device { suspect, ..MOUSE });
        let absolute = true;
        add(&mut s, &sink, 13, Device { absolute, ..MOUSE });
        let t = Nanos(77);
        // Slave copy, then the master's: one motion.
        s.motion(t, &raw(11, 11, u32::MAX, 0b11, &[3, -2]));
        s.motion(t, &raw(2, 11, u32::MAX, 0b11, &[3, -2]));
        // Another device after the server clock wrapped, then the first.
        s.motion(t, &raw(12, 12, 1, 0b01, &[-1]));
        s.motion(t, &raw(11, 11, 2, 0b10, &[7]));
        s.motion(t, &raw(13, 13, 2, 0b11, &[500, 600]));
        // Scroll only; a device that was never declared.
        s.motion(t, &raw(11, 11, 2, 0b1100, &[15, 15]));
        s.motion(t, &raw(40, 40, 2, 0b11, &[1, 1]));
        // Middle down (its master copy ignored), scroll emulation, up.
        let button = |deviceid, sourceid, detail| RawButtonPressEvent {
            detail,
            ..raw(deviceid, sourceid, 3, 0, &[])
        };
        s.button(t, &button(12, 12, 2), true);
        s.button(t, &button(2, 12, 2), true);
        s.button(t, &button(12, 12, 4), true);
        s.button(t, &button(12, 12, 2), false);

        let recs = poll_all(&mut intake);
        let got: Vec<_> = motions(&recs)
            .iter()
            .map(|m| (m.source, m.seq, m.dx, m.dy, m.flags, m.src_ts_ns.unwrap().0))
            .collect();
        const MS: i64 = 1_000_000;
        const W: i64 = 1 << 32;
        assert_eq!(
            got,
            [
                (0, 0, 3072, -2048, 0, (W - 1) * MS),
                (0, 1, 0, 7168, 0, (W + 2) * MS),
                (1, 0, -1024, 0, event_flags::SUSPECT_INJECTED, (W + 1) * MS),
                (2, 0, 512_000, 614_400, event_flags::ABSOLUTE, (W + 2) * MS),
            ]
        );
        assert!(motions(&recs).iter().all(|m| m.t_ns == t));
        let buttons: Vec<_> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Button(b) => Some((b.source, b.seq, b.button, b.state)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, [(1, 1, 2, 0b101), (1, 2, 2, 0b100)]);
    }

    #[test]
    fn declarations() {
        let flat = json!({"profile": "flat", "speed": 0.0});
        let d = declaration(&MOUSE, 3, Some(flat.clone()));
        assert_eq!(d.input_level, InputLevel::OsUnaccelerated);
        assert_eq!((d.units, d.value_scale), (Units::OsUnits, 1024));
        assert_eq!(d.clock_domain, 3);
        assert_eq!(d.processing, ["os_accel_state_unknown"]);
        assert_eq!(d.rest["device"], Value::Null);
        assert_eq!(d.rest["pointer_accel"], flat);
        assert_eq!(d.rest["thread_priority"], crate::caps::NORMAL_PRIORITY);
        let absolute = true;
        let d = declaration(&Device { absolute, ..MOUSE }, 3, None);
        assert_eq!(d.input_level, InputLevel::OsAbsolutePointer);
        assert_eq!(d.rest["pointer_accel"], Value::Null);
        assert_eq!(availability(true, false), Availability::Available);
        for (display, wayland) in [(true, true), (false, true), (false, false)] {
            let a = availability(display, wayland);
            assert!(matches!(a, Availability::Unsupported { .. }));
        }
    }

    fn info(deviceid: u16, flags: HierarchyMask) -> HierarchyInfo {
        HierarchyInfo {
            deviceid,
            flags,
            ..Default::default()
        }
    }

    #[test]
    fn removal_ends_a_source_and_a_replug_is_a_new_one() {
        let (sink, mut intake) = setup();
        let mut s = Sources::default();
        add(&mut s, &sink, 11, MOUSE);
        s.motion(Nanos(1), &raw(11, 11, 5, 0b11, &[1, 1]));
        // Disabled and enabled again (VT switch): the same.
        let vt = [
            info(11, HierarchyMask::DEVICE_DISABLED),
            info(11, HierarchyMask::DEVICE_ENABLED),
        ];
        assert_eq!(s.hierarchy(&vt), [11]);
        add(&mut s, &sink, 11, MOUSE);
        s.motion(Nanos(2), &raw(11, 11, 6, 0b11, &[4, 4]));
        // Unplugged (which disables it first), re-plugged under the same id; a
        // stranger removed.
        assert_eq!(
            s.hierarchy(&[info(11, HierarchyMask::DEVICE_DISABLED)]),
            [0u16; 0]
        );
        assert_eq!(
            s.hierarchy(&[info(30, HierarchyMask::SLAVE_REMOVED)]),
            [0u16; 0]
        );
        assert_eq!(
            s.hierarchy(&[info(11, HierarchyMask::SLAVE_REMOVED)]),
            [0u16; 0]
        );
        s.motion(Nanos(2), &raw(11, 11, 6, 0b11, &[9, 9])); // not captured
        assert_eq!(s.hierarchy(&[info(11, HierarchyMask::SLAVE_ADDED)]), [11]);
        assert_eq!(
            s.hierarchy(&[info(11, HierarchyMask::DEVICE_ENABLED)]),
            [11]
        );
        add(&mut s, &sink, 11, MOUSE);
        s.motion(Nanos(3), &raw(11, 11, 7, 0b11, &[2, 2]));
        let recs = poll_all(&mut intake);
        let got: Vec<_> = motions(&recs).iter().map(|m| (m.source, m.dx)).collect();
        assert_eq!(got, [(0, 1024), (1, 4096), (2, 2048)]);
        let gaps: Vec<_> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Annotation(a) => a.gap(),
                _ => None,
            })
            .map(|g| (g.source, g.first_seq, g.reason))
            .collect();
        let removed = |source| (Some(source), 1, GapReason::DeviceRemoved);
        assert_eq!(gaps, [removed(0), removed(1)]);
    }

    #[test]
    fn floating_devices() {
        let mut i = XIDeviceInfo {
            deviceid: 9,
            type_: DeviceType::FLOATING_SLAVE,
            attachment: 0,
            enabled: true,
            name: Vec::new(),
            classes: Vec::new(),
        };
        assert!(device_is_floating(&i));
        i.enabled = false;
        assert!(!device_is_floating(&i));
        (i.enabled, i.type_) = (true, DeviceType::SLAVE_POINTER);
        assert!(!device_is_floating(&i));
    }

    /// The XI extension's major opcode on the socket pairs below.
    const XI: u8 = 131;

    /// A server's end of a socket pair and what the thread runs on the other
    /// (no server, no requests but the one for the extension).
    fn connected(sink: &CaptureSink) -> (UnixStream, X11Thread) {
        let setup = Setup {
            resource_id_mask: 0xFF,
            ..Default::default()
        };
        let (mut server, client) = UnixStream::pair().unwrap();
        let stream = DefaultStream::from_unix_stream(client).unwrap().0;
        let conn = RustConnection::for_connected_stream(stream, setup).unwrap();
        let conn = keeping_the_tail(conn).unwrap();
        let mut reply = [0; 32]; // sequence 1, present
        (reply[0], reply[8], reply[9]) = (1, 1, XI);
        reply[2..4].copy_from_slice(&1u16.to_ne_bytes());
        server.write_all(&reply).unwrap();
        conn.extension_information(X11_EXTENSION_NAME)
            .unwrap()
            .unwrap();
        assert!(server.read(&mut [0; 64]).unwrap() < 64);
        let mut t = X11Thread {
            conn,
            sink: sink.clone(),
            clock_domain: 1,
            only_device: None,
            sources: Sources::default(),
            labels: Labels {
                rel_x: 1,
                rel_y: 2,
                abs_x: 3,
                abs_y: 4,
            },
            device_node: 5,
            xtest_device: 6,
            accel: [7, 8],
            server_time: None,
        };
        add(&mut t.sources, sink, 11, MOUSE);
        (server, t)
    }

    /// `add` reads a device's acceleration into its declaration: one that
    /// libinput drives (flat, 0.5) and one it does not.
    #[test]
    fn a_device_is_declared_with_its_acceleration() {
        use kf_telemetry::format::Kind;
        use x11rb::protocol::xinput::{
            DeviceClass, DeviceClassDataValuator, XI_GET_PROPERTY_REQUEST, XI_QUERY_DEVICE_REQUEST,
            XIGetPropertyReply, XIQueryDeviceReply,
        };
        let (sink, rx) = capture_sink(SessionClock::start());
        let (mut server, mut t) = connected(&sink);
        let valuator = |number, label| DeviceClass {
            len: 11,
            sourceid: 0,
            data: DeviceClassData::Valuator(DeviceClassDataValuator {
                number,
                label,
                min: Fp3232::default(),
                max: Fp3232::default(),
                value: Fp3232::default(),
                resolution: 1,
                mode: ValuatorMode::RELATIVE,
            }),
        };
        let query = move |deviceid| XIQueryDeviceReply {
            sequence: 0,
            length: 0,
            infos: vec![XIDeviceInfo {
                deviceid,
                type_: DeviceType::SLAVE_POINTER,
                attachment: 2,
                enabled: true,
                name: b"mouse".to_vec(),
                classes: vec![valuator(0, 1), valuator(1, 2)],
            }],
        };
        // Device 30's profile (atom 7) and speed (atom 8); nothing else has
        // a value.
        let property = |device, atom| {
            let items = match (device, atom) {
                (30, 7) => XIGetPropertyItems::Data8(vec![0, 1, 0]),
                (30, 8) => XIGetPropertyItems::Data32(vec![0.5f32.to_bits()]),
                _ => XIGetPropertyItems::Data8(Vec::new()),
            };
            let num_items = match &items {
                XIGetPropertyItems::Data8(v) => v.len() as u32,
                _ => 1,
            };
            let (type_, bytes_after) = (0, 0);
            XIGetPropertyReply {
                sequence: 0,
                length: 0,
                type_,
                bytes_after,
                num_items,
                items,
            }
        };
        // Answers each request as a server would: two devices, five each.
        let answer = std::thread::spawn(move || {
            for sequence in 2..12u16 {
                let mut head = [0; 4];
                server.read_exact(&mut head).unwrap();
                let words = usize::from(u16::from_ne_bytes([head[2], head[3]]));
                let mut body = vec![0; words * 4 - 4];
                server.read_exact(&mut body).unwrap();
                let device = u16::from_ne_bytes([body[0], body[1]]);
                let mut r = match head[1] {
                    XI_QUERY_DEVICE_REQUEST => query(device).serialize(),
                    XI_GET_PROPERTY_REQUEST => {
                        let atom = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                        property(device, atom).serialize()
                    }
                    other => panic!("request {other}"),
                };
                r[2..4].copy_from_slice(&sequence.to_ne_bytes());
                r.resize(r.len().next_multiple_of(4), 0);
                let words = (r.len() as u32 - 32) / 4;
                r[4..8].copy_from_slice(&words.to_ne_bytes());
                server.write_all(&r).unwrap();
            }
            server
        });
        t.query_and_add(30).unwrap();
        t.query_and_add(31).unwrap();
        drop(answer.join().unwrap());
        let accel: Vec<_> = poll_all(&mut Intake::new(rx))
            .into_iter()
            .filter_map(|r| match r {
                Record::Json {
                    kind: Kind::SourceDeclare,
                    value,
                } => Some(value["pointer_accel"].clone()),
                _ => None,
            })
            .collect();
        let flat = json!({"profile": "flat", "speed": 0.5});
        // The first is the harness's own source.
        assert_eq!(accel, [Value::Null, flat, Value::Null]);
    }

    fn spawn(mut t: X11Thread) -> (Arc<OwnedFd>, std::thread::JoinHandle<()>) {
        let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC).unwrap());
        let thread_wake = wake.clone();
        (wake, std::thread::spawn(move || t.run(&thread_wake)))
    }

    /// A generic event as the server sends it.
    fn wire(event_type: u16, mut body: Vec<u8>) -> Vec<u8> {
        (body[0], body[1]) = (GE_GENERIC_EVENT, XI);
        body.resize(body.len().next_multiple_of(4).max(32), 0);
        let words = (body.len() as u32 - 32) / 4;
        body[2..4].copy_from_slice(&1u16.to_ne_bytes());
        body[4..8].copy_from_slice(&words.to_ne_bytes());
        body[8..10].copy_from_slice(&event_type.to_ne_bytes());
        body
    }

    fn wire_motion(dx: i32) -> Vec<u8> {
        let e = raw(11, 11, 5, 0b11, &[dx, 0]);
        wire(RAW_MOTION_EVENT, e.serialize())
    }

    #[test]
    fn stop_wakes_an_idle_thread_and_a_dead_connection_ends_its_sources() {
        let errors = |recs: &[Record]| {
            let f = |r: &Record| match r {
                Record::Annotation(a) => Some((a.code, a.source)),
                _ => None,
            };
            recs.iter().filter_map(f).collect::<Vec<_>>()
        };
        let (sink, mut intake) = setup();
        let (_server, t) = connected(&sink);
        let (wake, thread) = spawn(t);
        Box::new(X11Stop { wake, thread }).stop();
        assert_eq!(errors(&poll_all(&mut intake)), []);
        assert_eq!(intake.active(), 0);

        let (server, t) = connected(&sink);
        let (_wake, thread) = spawn(t);
        drop(server);
        thread.join().unwrap();
        assert_eq!(
            errors(&poll_all(&mut intake)),
            [(annotation_code::CAPTURE_ERROR, Some(1))]
        );
        assert_eq!(intake.active(), 0);
    }

    /// Everything the server sent before the connection ended is recorded,
    /// also what is read together with the end and what is queued when a
    /// query of the thread's own fails.
    #[test]
    fn events_read_together_with_the_end_are_kept() {
        let (sink, rx) = capture_sink(SessionClock::start());
        let (mut server, mut t) = connected(&sink);
        let added = HierarchyEvent {
            infos: vec![info(30, HierarchyMask::SLAVE_ADDED)],
            ..Default::default()
        };
        let mut sent: Vec<u8> = (0..50).flat_map(wire_motion).collect();
        sent.extend(wire(HIERARCHY_EVENT, added.serialize()));
        sent.extend((50..100).flat_map(wire_motion));
        server.write_all(&sent).unwrap();
        drop(server);
        t.run(&eventfd(0, EventfdFlags::CLOEXEC).unwrap());
        let recs = poll_all(&mut Intake::new(rx));
        let got: Vec<_> = motions(&recs).iter().map(|m| m.dx / 1024).collect();
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        assert!(matches!(
            recs.last(),
            Some(Record::Annotation(a))
                if a.code == annotation_code::CAPTURE_ERROR && a.first_seq == 100
        ));
    }

    /// An event that arrives while others are read is not stamped with the
    /// time before it.
    #[test]
    fn no_event_is_received_before_it_was_sent() {
        let (sink, rx) = capture_sink(SessionClock::start());
        let (mut server, t) = connected(&sink);
        let (_wake, thread) = spawn(t);
        let mut sent = Vec::new();
        for i in 0..10_000 {
            sent.push(sink.clock().now());
            server.write_all(&wire_motion(i)).unwrap();
        }
        drop(server);
        thread.join().unwrap();
        let recs = poll_all(&mut Intake::new(rx));
        let m = motions(&recs);
        assert_eq!(m.len(), sent.len());
        let early = m.iter().zip(&sent).filter(|(m, sent)| m.t_ns < **sent);
        assert_eq!(early.count(), 0);
    }

    /// Arbitrary wire bytes through x11rb's event parsers and the handlers
    /// (seeded; nothing may panic).
    #[test]
    fn fuzz_wire_events() {
        let mut s = 0xD1B5_4A32_D192_ED03u64;
        let mut rng = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (sink, mut intake) = setup();
        let mut sources = Sources::default();
        let mut emitted = 0;
        for round in 0..100_000 {
            if round % 64 == 0 {
                add(&mut sources, &sink, (rng() % 4) as u16, MOUSE);
            }
            let len = (rng() % 160) as usize;
            let mut b: Vec<u8> = (0..len).map(|_| rng() as u8).collect();
            // Small lengths, ids, counts and masks, so that some packets parse
            // (length u32 at 4, deviceid 10, sourceid 20, count 22, mask 32).
            for (at, width, max) in [(4, 4, 4), (10, 2, 4), (20, 2, 4), (22, 2, 3), (32, 4, 16)] {
                if b.len() >= at + width && rng() % 8 != 0 {
                    b[at..at + width].fill(0);
                    b[at] = (rng() % max) as u8;
                }
            }
            if let Ok((e, _)) = RawMotionEvent::try_parse(&b) {
                sources.motion(Nanos(round), &e);
                sources.button(Nanos(round), &e, rng() % 2 == 0);
            }
            if let Ok((e, _)) = HierarchyEvent::try_parse(&b) {
                sources.hierarchy(&e.infos);
            }
            emitted += motions(&poll_all(&mut intake)).len();
        }
        assert!(emitted > 100, "{emitted}");
    }
}
