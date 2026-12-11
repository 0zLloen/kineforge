//! E1 count fidelity with a uinput test mouse (EXPERIMENT_PLAN.md E1, Linux
//! with Xorg): known patterns go into the kernel, `X11RawCapture` (and
//! `EvdevCapture`, if it may read the test mouse) records what comes out, and
//! the fidelity report compares the two.
//!
//! ```text
//! cargo run -p kf-cli --example e1_uinput -- --i-understand --out capture/e1
//! ```
//!
//! Exit code 0, and `"complete": true` in the JSON: every check ran (a
//! mismatch is a result, printed as MISMATCH and in the JSON); 1: aborted, or
//! something could not be tested, such as evdev without access to the test
//! mouse's node (the JSON's `untested` says what); 2: bad command line,
//! nothing was done.
//!
//! # Why the cursor cannot move
//!
//! X moves a cursor for a device only while the device is attached to a master
//! pointer, and a new mouse is attached by default. So:
//!
//! 1. Nothing is written to the test mouse before the X server answered
//!    `XIQueryDevice` with "enabled, `FloatingSlave`" for it. It can be attached
//!    only from its creation until this program detached it, and it is silent
//!    in that time.
//! 2. The X device that is detached is the one with the test mouse's random
//!    name and its kernel node (`Device Node`), so never a real mouse; and if
//!    this X server does not have the test mouse (another server, a remote
//!    display), nothing is emitted at all.
//! 3. [`Gate`] decides: only that answer opens it, any sign that the device is
//!    attached, disabled or gone closes it for good. It is asked again right
//!    before and after every pattern, and everything the server sent
//!    (`XI_HierarchyChanged`; a raw event that a master received from the test
//!    mouse) is read before every single report. Closed means: the device is
//!    destroyed before anything else happens.
//! 4. [`report`] is all that is ever written: relative X and Y. The device
//!    declares a left button, because udev and libinput call it a mouse only
//!    then, but no button or wheel event is ever emitted, so nothing can be
//!    clicked or scrolled even if 1–3 failed.
//! 5. The device lives as long as its file descriptor (the kernel's uinput
//!    destroys it on the last close): dropped on every return and while
//!    unwinding, closed by the kernel on an abort, Ctrl-C or SIGKILL. It is
//!    never re-attached and no X or system setting is changed.
//!
//! # What remains uncertain
//!
//! - That the X server honours the detachment rests on the XI2 protocol (a
//!   floating slave passes no event to a master) and was not measured. The
//!   first pattern is therefore single counts: if the device still moved the
//!   cursor it would be by one count before the master's copy of the raw event
//!   closed the gate (8 ms later).
//! - Whether every X server delivers a floating device's `XI_RawMotion` to a
//!   selection on the root window (H1's does). If not, no X11 events arrive; the
//!   tool then says that E1 cannot be tested over X11 this way, and does not
//!   attach the device.
//! - A program that re-attaches the device between the last look and a report:
//!   the report in flight then would move the cursor by its counts (≤ 127).
//! - Programs that do not get their mice from this X server: an input remapper
//!   that takes every new mouse and re-emits its motion through a device of its
//!   own, or a console mouse daemon on `/dev/input/mice`, would see the motion.
//!   A VT switch disables the device in X, which closes the gate.
//! - Desktop rules that only look at the presence of a mouse (a touchpad that
//!   is off while a mouse is plugged in) apply while the device exists.

#[cfg(target_os = "linux")]
#[allow(dead_code)] // the recorder's other users need the rest
#[path = "../src/capture_session.rs"]
mod capture_session;

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("e1_uinput: unsupported: uinput and XInput 2 need Linux with Xorg");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(target_os = "linux")]
mod linux {
    use crate::capture_session::{
        Environment, Only, Recording, choose_only, fidelity_report, header, summary,
        x11_environment,
    };
    use evdev::uinput::VirtualDevice;
    use evdev::{AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode, RelativeAxisCode};
    use kf_core::{EvidenceClass, InputLevel, ReceiptMeaning, Units, ValueScale};
    use kf_input::caps::processing::INJECTED_TEST_STREAM;
    use kf_input::linux::x11::{X11RawCapture, device_is_floating};
    use kf_input::x11_decode::event_node;
    use kf_input::{Capture, EndReason, SessionClock, SourceTx};
    use kf_sim::rng::Xoshiro256pp;
    use kf_telemetry::json::SourceDeclaration;
    use serde_json::{Value, json};
    use std::error::Error;
    use std::fs::File;
    use std::iter::repeat_n;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::thread;
    use std::time::{Duration, Instant};
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::errors::ReplyError;
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::{
        ConnectionExt as _, DeviceType, EventMask, HierarchyChange, HierarchyChangeData,
        HierarchyChangeDataDetachSlave, HierarchyMask, XIEventMask, XIGetPropertyItems,
    };
    use x11rb::protocol::xproto::{Atom, ConnectionExt as _};
    use x11rb::rust_connection::RustConnection;

    type Res<T> = Result<T, Box<dyn Error>>;

    const USAGE: &str = "usage: e1_uinput --i-understand --out DIR [--include-device]
DIR: new, outside git or ignored; --include-device: GPU and mouse names in the report";

    const PLAN: &str = "\
e1_uinput will, with --i-understand:
  - create a virtual mouse (uinput) and, before it emits anything, detach it from
    the cursor in this X session; without proof of that it is destroyed;
  - emit motion through it for about 15 s (no buttons, no wheel): the cursor should
    not move; Ctrl-C ends it and destroys the device;
  - meanwhile record ONLY the test mouse, into new session bundles in DIR (they stay
    there); other mice are not captured at all;
  - destroy the device and print the fidelity report as JSON.
";

    /// `XIAllDevices`.
    const ALL_DEVICES: u16 = 0;
    /// How long X may take to announce the new mouse.
    const APPEAR: Duration = Duration::from_secs(5);
    /// What a report may need from the kernel to the capture threads.
    const SETTLE: Duration = Duration::from_millis(300);

    pub fn main() -> ExitCode {
        eprintln!("{PLAN}");
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some((out, include_device)) = parse(&args) else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        };
        match run(&out, include_device) {
            Ok((report, complete)) => {
                println!("{report:#}");
                if complete {
                    ExitCode::SUCCESS
                } else {
                    eprintln!("e1_uinput: not every check ran (see above)");
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("e1_uinput: aborted (no test mouse is left): {e}");
                ExitCode::FAILURE
            }
        }
    }

    /// `--out`, but only next to `--i-understand`; whether `--include-device`
    /// is given.
    fn parse(args: &[String]) -> Option<(PathBuf, bool)> {
        let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
        let include_device = args.last() == Some(&"--include-device");
        args.truncate(args.len() - usize::from(include_device));
        match args[..] {
            ["--i-understand", "--out", out] | ["--out", out, "--i-understand"] => {
                Some((out.into(), include_device))
            }
            _ => None,
        }
    }

    /// The test mouse is all that moves: what there is to declare of a mouse.
    fn environment(include_device: bool, x11: Value) -> Environment {
        Environment {
            include_device,
            declared: ["mouse_model", "firmware", "cpi"]
                .map(|k| (k.to_owned(), "none: uinput test mouse".to_owned()))
                .into(),
            x11,
        }
    }

    fn run(out: &Path, include_device: bool) -> Res<(Value, bool)> {
        let conn = connect()?;
        // From here on every return, early or not, drops (destroys) the mouse.
        let name = test_name();
        let mut mouse = create(&name)?;
        let node = mouse.enumerate_dev_nodes_blocking()?.next();
        let node = node.ok_or("the kernel made no event node for the test mouse")??;
        eprintln!("e1_uinput: created {name:?} ({})", node.display());
        let id = wait_for_slave(&conn, &name, &node)?;
        let (gate, moved) = (Gate::Closed, 0);
        let mut watch = Watch {
            conn,
            id,
            gate,
            moved,
        };
        watch.detach()?;
        watch.query()?;
        eprintln!("e1_uinput: X device {} floats", watch.id);
        let env = environment(include_device, x11_environment(Some(watch.id)));
        // Opened, never read: whether the backend may (the user's udev rule).
        let backends: &[&str] = if File::open(&node).is_ok() {
            &["x11", "evdev"]
        } else {
            eprintln!("e1_uinput: NOT TESTED: evdev: {NO_EVDEV}");
            &["x11"]
        };
        let mut done = Vec::new();
        for p in patterns() {
            eprintln!("e1_uinput: {} ({} reports)", p.name, p.reports.len());
            let only = Only {
                x11_device: Some(watch.id),
                evdev_node: Some(node.clone()),
            };
            let (m, dir) = run_pattern(mouse, &mut watch, &p, out, backends, &only, &env)?;
            mouse = m;
            done.push((p, dir, watch.moved));
        }
        drop((mouse, watch));

        conclude(done, backends)
    }

    const NO_EVDEV: &str =
        "no access to the test mouse's event node (tools/udev/71-kineforge-mouse.rules)";

    /// The E1 report of the recorded patterns (with the raw motion events X
    /// announced), and whether every check ran. evdev is the only
    /// `os_raw_counts` path here: without it E1 is not complete.
    fn conclude(done: Vec<(Pattern, PathBuf, u64)>, backends: &[&str]) -> Res<(Value, bool)> {
        let evdev = backends.contains(&"evdev");
        let untested = (!evdev).then(|| json!({"backend": "evdev", "why": NO_EVDEV}));
        let mut complete = evdev;
        let mut results = Vec::new();
        for (p, dir, moved) in done {
            let (_, valid) = summary(&dir)?;
            // Nothing but what this program declared and --include-device.
            let fidelity = fidelity_report(&dir, true)?;
            let (ran, lines) = verdicts(&fidelity, backends, moved);
            complete &= valid && ran;
            eprintln!("e1_uinput: {}: {}", p.name, dir.display());
            for l in lines {
                eprintln!("e1_uinput: {}: {l}", p.name);
            }
            results.push(json!({
                "name": p.name,
                "rate_hz": p.rate_hz,
                "sum": p.sum(),
                "session_valid": valid,
                "xi_raw_motion_seen": moved,
                "fidelity": fidelity,
            }));
        }
        let report = json!({
            "experiment": "E1",
            "complete": complete,
            "backends": backends,
            "untested": untested.into_iter().collect::<Vec<_>>(),
            "patterns": results,
        });
        Ok((report, complete))
    }

    /// What a fidelity report says about the test mouse: whether every backend
    /// delivered something of it, and the lines to print. Its sources are the
    /// ones with injected events.
    fn verdicts(report: &Value, backends: &[&str], moved: u64) -> (bool, Vec<String>) {
        let (mut ran, mut lines) = (true, Vec::new());
        for b in backends {
            let backend = match *b {
                "x11" => "X11RawCapture",
                _ => "EvdevCapture",
            };
            let sources = report["sources"].as_array().into_iter().flatten();
            let of_test = |s: &&Value| {
                s["backend"] == backend && s["suspect_injected"].as_u64().is_some_and(|n| n > 0)
            };
            let Some(s) = sources.into_iter().find(of_test) else {
                ran = false;
                lines.push(format!(
                    "NOT TESTED: {backend} has no event of the test mouse"
                ));
                if *b == "x11" && moved == 0 {
                    lines.push(
                        "the server delivers no XI_RawMotion of a floating device to the root \
                         selection: E1 over X11 is not testable this way (the device is not \
                         re-attached to make it work)"
                            .into(),
                    );
                }
                continue;
            };
            let f = &s["fidelity"];
            let verdict = match s["verdict"].as_str() {
                Some("equal") => "equal",
                Some("mismatch") => "MISMATCH",
                _ => {
                    ran = false;
                    lines.push(format!(
                        "NOT TESTED: {backend}: {}, {}",
                        s["verdict"], s["caveats"]
                    ));
                    continue;
                }
            };
            lines.push(format!(
                "{backend}: {verdict} ({} of {} reports, error {})",
                f["captured"], f["emitted"], f["cumulative_error"]
            ));
        }
        (ran, lines)
    }

    // ------------------------------------------------------------ the pattern

    /// Seed of everything random in the patterns.
    const SEED: u64 = 0x4b46_4531; // "KFE1"

    struct Pattern {
        name: &'static str,
        rate_hz: u32,
        reports: Vec<(i32, i32)>,
    }

    impl Pattern {
        fn sum(&self) -> (i64, i64) {
            let add = |s: (i64, i64), r: &(i32, i32)| (s.0 + i64::from(r.0), s.1 + i64::from(r.1));
            self.reports.iter().fold((0, 0), add)
        }
    }

    /// Motion only; no all-zero report (the kernel drops those). The sums are
    /// not zero, so that a missing or scaled axis shows in them. Single counts
    /// come first: the least that could happen if the device were attached.
    fn patterns() -> Vec<Pattern> {
        const DIRECTIONS: [(i32, i32); 8] = [
            (1, 0),
            (1, 1),
            (0, 1),
            (-1, 1),
            (-1, 0),
            (-1, -1),
            (0, -1),
            (1, -1),
        ];
        // Direction i (i + 1) × `times`.
        let steps = |size: i32, times: usize| -> Vec<(i32, i32)> {
            let step = |(i, &(x, y)): (usize, &(i32, i32))| {
                repeat_n((x * size, y * size), (i + 1) * times)
            };
            DIRECTIONS.iter().enumerate().flat_map(step).collect()
        };
        // Four diagonals of different lengths.
        let diagonals = (1..=31)
            .flat_map(|m| [(m, m), (2 * m, -2 * m), (-3 * m, 3 * m), (-4 * m, -4 * m)])
            .collect();
        // A circle: both axes sinusoidal, 1.25 turns of 1000 reports.
        let at = |i: i32| {
            let angle = std::f64::consts::TAU * f64::from(i) / 1000.0;
            let x = libm::round(3000.0 * libm::sin(angle)) as i32;
            let y = libm::round(3000.0 * (1.0 - libm::cos(angle))) as i32;
            (x, y)
        };
        let circle = (1..=1250)
            .map(|i| (at(i - 1), at(i)))
            .map(|(a, b)| (b.0 - a.0, b.1 - a.1))
            .collect();
        let mut rng = Xoshiro256pp::from_seed(SEED);
        let mut random = || rng.below(41) as i32 - 20;
        let walk = std::iter::repeat_with(|| (random(), random()))
            .filter(|&r| r != (0, 0))
            .take(2000)
            .collect();
        // One second each; neighbours differ, so a lost one shows as such.
        let burst = |n: i32| (0..n).map(|i| (1 + i % 7, -(1 + i % 5))).collect();
        [
            ("unit_steps", 125, steps(1, 8)),
            ("single_127", 125, steps(127, 1)),
            ("diagonals", 125, diagonals),
            ("sinusoid", 500, circle),
            ("random_walk", 1000, walk),
            ("burst_125", 125, burst(125)),
            ("burst_500", 500, burst(500)),
            ("burst_1000", 1000, burst(1000)),
        ]
        .map(|(name, rate_hz, reports)| Pattern {
            name,
            rate_hz,
            reports,
        })
        .into()
    }

    /// The pattern's source: the truth the captured ones are compared with.
    fn declaration(p: &Pattern) -> SourceDeclaration {
        SourceDeclaration {
            id: 0, // assigned by the sink
            source_rank: None,
            backend: "e1_uinput".into(),
            input_level: InputLevel::Synthetic,
            units: Units::Counts,
            value_scale: ValueScale::X1.get(),
            clock_domain: 0,
            // Stamped by this program, right before the write.
            receipt_meaning: ReceiptMeaning::AppDequeue,
            evidence_class: EvidenceClass::SimulatedTruth,
            processing: vec![INJECTED_TEST_STREAM.into()],
            rest: [
                ("device", Value::Null),
                (
                    "pattern",
                    json!({"seed": SEED, "name": p.name, "rate_hz": p.rate_hz, "reports": p.reports}),
                ),
            ]
            .map(|(k, v)| (k.into(), v))
            .into(),
        }
    }

    // --------------------------------------------------------- the test mouse

    /// Unique, so that the X device is found for certain; the start is what
    /// tools/udev/71-kineforge-mouse.rules matches.
    fn test_name() -> String {
        format!("KineForge test mouse {}", kf_store::new_session_id())
    }

    /// Creates the mouse. Dropping it closes its only file descriptor
    /// (close-on-exec), which makes the kernel destroy the device.
    fn create(name: &str) -> Res<VirtualDevice> {
        let device = VirtualDevice::builder()
            .map_err(|e| format!("/dev/uinput: {e}"))?
            .name(name)
            // No vendor: neither udev's hardware database nor libinput's quirks
            // know it.
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0, 0, 0))
            .with_relative_axes(&AttributeSet::from_iter([
                RelativeAxisCode::REL_X,
                RelativeAxisCode::REL_Y,
            ]))?
            // Never emitted: see `report`.
            .with_keys(&AttributeSet::from_iter([KeyCode::BTN_LEFT]))?
            .build()?;
        Ok(device)
    }

    /// One mouse report, and all that is ever written to the device (`emit`
    /// adds the SYN_REPORT). Zero stamps: the kernel stamps.
    fn report(dx: i32, dy: i32) -> [InputEvent; 2] {
        let rel = |axis: RelativeAxisCode, v| InputEvent::new(EventType::RELATIVE.0, axis.0, v);
        [
            rel(RelativeAxisCode::REL_X, dx),
            rel(RelativeAxisCode::REL_Y, dy),
        ]
    }

    /// Records and emits one pattern. Takes the mouse by value: when this
    /// fails, the device is destroyed.
    fn run_pattern(
        mut mouse: VirtualDevice,
        watch: &mut Watch,
        p: &Pattern,
        out: &Path,
        backends: &[&str],
        only: &Only,
        env: &Environment,
    ) -> Res<(VirtualDevice, PathBuf)> {
        watch.moved = 0;
        let clock = SessionClock::start();
        let (chosen, domains) = choose_only(backends, &clock, only)?;
        let mut env = env.clone();
        env.declared
            .insert("polling_hz".into(), p.rate_hz.to_string());
        let header = header("kf-cli example e1_uinput", domains, &env);
        // One bundle per pattern: the fidelity report compares with one.
        let (rec, sink) = Recording::start(&out.join(p.name), &header, chosen, clock)?;
        let mut tx = sink.declare(declaration(p));
        let emitted = match &mut tx {
            Ok(tx) => emit(&mut mouse, watch, tx, &clock, p),
            Err(e) => Err(format!("declaring the pattern: {e:?}").into()),
        };
        // First of all on failure: no device (the closure that owns it is
        // dropped uncalled). Then the recording is closed, with the reason in
        // it.
        let mouse = emitted.map(|()| mouse);
        if let Ok(tx) = tx {
            tx.end(match &mouse {
                Ok(_) => EndReason::Stopped,
                Err(e) => EndReason::Error(format!("pattern aborted: {e}")),
            });
        }
        let dir = rec.finish()?;
        Ok((mouse?, dir))
    }

    /// Emits the pattern at its rate, and nothing once the gate closed.
    fn emit(
        mouse: &mut VirtualDevice,
        watch: &mut Watch,
        tx: &mut SourceTx,
        clock: &SessionClock,
        p: &Pattern,
    ) -> Res<()> {
        watch.query()?;
        let start = Instant::now();
        let period = Duration::from_secs(1) / p.rate_hz;
        for (i, &(dx, dy)) in (0u32..).zip(&p.reports) {
            wait_until(start + period * i);
            watch.still_floating()?;
            let t = clock.now();
            mouse.emit(&report(dx, dy))?;
            tx.motion(t, None, dx, dy, 0);
        }
        thread::sleep(SETTLE);
        // Proves the state the last reports were emitted in, and counts their
        // raw events.
        watch.query()
    }

    /// Sleeps, and spins for the last bit, which a sleep would overshoot.
    fn wait_until(t: Instant) {
        const SPIN: Duration = Duration::from_micros(300);
        loop {
            let left = t.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            } else if left > SPIN {
                thread::sleep(left - SPIN);
            } else {
                std::hint::spin_loop();
            }
        }
    }

    // --------------------------------------------------------------- the gate

    /// One thing the X server said about the test mouse.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fact {
        /// The answer to `XIQueryDevice`: enabled and `FloatingSlave`, or
        /// anything else (also that there is no such device).
        Queried { floating: bool },
        /// `XI_HierarchyChanged`: the device still floats and is enabled, and
        /// was not attached, disabled or removed in between; or anything else.
        Hierarchy { floating: bool },
        /// `XI_RawMotion` of it, delivered for the device itself or for a
        /// master, which it must then be attached to.
        Motion { own: bool },
    }

    /// Whether anything may be emitted.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Gate {
        /// Not yet: the device is (or may be) attached.
        Closed,
        Open,
        /// Never again.
        Aborted(&'static str),
    }

    impl Gate {
        fn step(self, fact: Fact) -> Gate {
            match (self, fact) {
                (Gate::Aborted(_), _) => self,
                (_, Fact::Motion { own: false }) => {
                    Gate::Aborted("a master pointer received its motion: it is attached")
                }
                (_, Fact::Queried { floating: false }) => {
                    Gate::Aborted("X does not list it as enabled and floating")
                }
                (_, Fact::Queried { floating: true }) => Gate::Open,
                // Its own arrival and detachment are announced while closed,
                // and only a query opens.
                (Gate::Closed, _) => Gate::Closed,
                (Gate::Open, Fact::Hierarchy { floating: false }) => {
                    Gate::Aborted("it is no longer floating (or was not for a moment)")
                }
                (Gate::Open, _) => Gate::Open,
            }
        }

        fn check(self) -> Result<(), &'static str> {
            match self {
                Gate::Open => Ok(()),
                Gate::Closed => Err("the test mouse was not verified to float"),
                Gate::Aborted(why) => Err(why),
            }
        }
    }

    /// What an event says about X device `id`.
    fn fact(id: u16, ev: &Event) -> Option<Fact> {
        match ev {
            Event::XinputHierarchy(e) => {
                let left = [
                    HierarchyMask::SLAVE_REMOVED,
                    HierarchyMask::SLAVE_ATTACHED,
                    HierarchyMask::DEVICE_DISABLED,
                ];
                // Every event lists every device: one that is not there is gone.
                let floating = e.infos.iter().any(|i| {
                    i.deviceid == id
                        && i.enabled
                        && i.type_ == DeviceType::FLOATING_SLAVE
                        && !left.iter().any(|&m| u32::from(i.flags) & u32::from(m) != 0)
                });
                Some(Fact::Hierarchy { floating })
            }
            Event::XinputRawMotion(e) if e.sourceid == id => Some(Fact::Motion {
                own: e.deviceid == id,
            }),
            _ => None,
        }
    }

    // ------------------------------------------------------------------- X11

    /// Connects, refuses what the test cannot work on, and selects the events
    /// the gate needs (before the device exists, so none can be missed).
    fn connect() -> Res<RustConnection> {
        // DISPLAY is set, and this is not a Wayland session.
        Result::from(X11RawCapture::default().info().availability)?;
        let (conn, screen) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen].root;
        if conn.query_extension(b"XWAYLAND")?.reply()?.present {
            return Err("this is Xwayland, not an X server with devices".into());
        }
        conn.extension_information(x11rb::protocol::xinput::X11_EXTENSION_NAME)?
            .ok_or("the X server has no XInput")?;
        let v = conn.xinput_xi_query_version(2, 2)?.reply()?;
        if (v.major_version, v.minor_version) < (2, 2) {
            return Err("the X server lacks XInput 2.2".into());
        }
        // Xwayland older than its XWAYLAND extension (23.1).
        let infos = conn.xinput_xi_query_device(ALL_DEVICES)?.reply()?.infos;
        if infos.iter().any(|i| i.name.starts_with(b"xwayland-")) {
            return Err("this is Xwayland, not an X server with devices".into());
        }
        let mask = EventMask {
            deviceid: ALL_DEVICES,
            mask: vec![XIEventMask::HIERARCHY | XIEventMask::RAW_MOTION],
        };
        conn.xinput_xi_select_events(root, &[mask])?.check()?;
        Ok(conn)
    }

    /// The X device that is the test mouse, and what is known about it.
    struct Watch {
        conn: RustConnection,
        id: u16,
        gate: Gate,
        /// Raw motion events of the device itself.
        moved: u64,
    }

    /// Waits for the enabled slave pointer with this name and kernel node.
    fn wait_for_slave(conn: &RustConnection, name: &str, node: &Path) -> Res<u16> {
        let property = conn.intern_atom(false, b"Device Node")?.reply()?.atom;
        let start = Instant::now();
        while start.elapsed() < APPEAR {
            for i in conn.xinput_xi_query_device(ALL_DEVICES)?.reply()?.infos {
                if i.enabled
                    && i.type_ == DeviceType::SLAVE_POINTER
                    && i.name == name.as_bytes()
                    && event_node(&device_property(conn, i.deviceid, property)?)
                        .is_some_and(|n| node == Path::new("/dev/input").join(n))
                {
                    return Ok(i.deviceid);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(format!(
            "no slave pointer {name:?} with node {} in this X session after {APPEAR:?}",
            node.display()
        )
        .into())
    }

    /// An 8-bit device property; empty if there is none (or no device).
    fn device_property(conn: &RustConnection, device: u16, property: Atom) -> Res<Vec<u8>> {
        let any_type = 0u32;
        let cookie = conn.xinput_xi_get_property(device, false, property, any_type, 0, 64)?;
        match cookie.reply().map(|r| r.items) {
            Ok(XIGetPropertyItems::Data8(b)) => Ok(b),
            Ok(_) | Err(ReplyError::X11Error(_)) => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    impl Watch {
        /// `XIChangeHierarchy` DetachSlave, confirmed by the server. That the
        /// device floats is for `query` to prove.
        fn detach(&self) -> Res<()> {
            let deviceid = self.id;
            let change = HierarchyChange {
                len: 2, // in 4-byte units
                data: HierarchyChangeData::DetachSlave(HierarchyChangeDataDetachSlave { deviceid }),
            };
            self.conn.xinput_xi_change_hierarchy(&[change])?.check()?;
            Ok(())
        }

        /// Asks the server and takes everything it has announced.
        fn query(&mut self) -> Res<()> {
            // First what is older than the answer.
            self.take_events()?;
            let floating = match self.conn.xinput_xi_query_device(self.id)?.reply() {
                Ok(r) => r
                    .infos
                    .iter()
                    .any(|i| i.deviceid == self.id && device_is_floating(i)),
                Err(ReplyError::X11Error(_)) => false, // no such device
                Err(e) => return Err(e.into()),
            };
            self.gate = self.gate.step(Fact::Queried { floating });
            self.still_floating()
        }

        /// Takes everything the server has announced; an error closes.
        fn still_floating(&mut self) -> Res<()> {
            self.take_events()?;
            Ok(self.gate.check()?)
        }

        fn take_events(&mut self) -> Res<()> {
            while let Some(ev) = self.conn.poll_for_event()? {
                if let Some(f) = fact(self.id, &ev) {
                    self.gate = self.gate.step(f);
                    self.moved += u64::from(f == Fact::Motion { own: true });
                }
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::capture_session::choose;
        use kf_core::input::event_flags::SUSPECT_INJECTED;
        use std::collections::BTreeSet;
        use x11rb::protocol::xinput::{HierarchyEvent, HierarchyInfo, RawMotionEvent};

        #[test]
        fn nothing_happens_without_consent() {
            let parse = |a: &[&str]| parse(&a.iter().map(ToString::to_string).collect::<Vec<_>>());
            let out = |include_device| Some((PathBuf::from("x"), include_device));
            assert_eq!(parse(&["--i-understand", "--out", "x"]), out(false));
            assert_eq!(parse(&["--out", "x", "--i-understand"]), out(false));
            assert_eq!(
                parse(&["--i-understand", "--out", "x", "--include-device"]),
                out(true)
            );
            for bad in [
                &[][..],
                &["--out", "x"],
                &["--i-understand"],
                &["--i-understand", "--out"],
                &["--i-understand", "--out", "--include-device"],
                &["--out", "x", "--include-device"],
                &["--out", "--i-understand"],
                &["--i-understand", "--out", "x", "--force"],
            ] {
                assert_eq!(parse(bad), None, "{bad:?}");
            }
        }

        #[test]
        fn patterns_are_known() {
            let p = patterns();
            let got: Vec<_> = p
                .iter()
                .map(|p| (p.name, p.rate_hz, p.reports.len(), p.sum()))
                .collect();
            assert_eq!(
                got,
                [
                    ("unit_steps", 125, 288, (-32, -96)),
                    ("single_127", 125, 36, (-508, -1524)),
                    ("diagonals", 125, 124, (-1984, -992)),
                    ("sinusoid", 500, 1250, (3000, 3000)),
                    ("random_walk", 1000, 2000, (-457, -357)),
                    ("burst_125", 125, 125, (497, -375)),
                    ("burst_500", 500, 500, (1994, -1500)),
                    ("burst_1000", 1000, 1000, (3997, -3000)),
                ]
            );
            for p in &p {
                let ok = |&(x, y): &(i32, i32)| (x, y) != (0, 0) && x.abs().max(y.abs()) <= 127;
                assert!(p.reports.iter().all(ok), "{}", p.name);
            }
            // All 8 directions.
            let seen: BTreeSet<_> = p[0].reports.iter().collect();
            assert_eq!(seen.len(), 8);
            // Seeded: the same every time.
            assert!(p[4].reports == patterns()[4].reports);
        }

        #[test]
        fn names_are_unique_and_fit() {
            let (a, b) = (test_name(), test_name());
            assert_ne!(a, b);
            // What the udev rule matches; uinput's limit of 80 with the NUL.
            assert!(a.starts_with("KineForge test mouse "));
            assert!(a.len() < 79);
        }

        #[test]
        fn a_report_is_motion_only() {
            let r = report(-3, 127);
            let got = r.map(|e| (e.event_type(), e.code(), e.value()));
            assert_eq!(
                got,
                [(EventType::RELATIVE, 0, -3), (EventType::RELATIVE, 1, 127)]
            );
            // The kernel's uinput replaces a zero stamp by its own.
            assert!(r.iter().all(|e| e.timestamp() == std::time::UNIX_EPOCH));
        }

        fn gate(facts: &[Fact]) -> Gate {
            facts.iter().fold(Gate::Closed, |g, &f| g.step(f))
        }

        #[test]
        fn only_a_floating_device_opens_the_gate_and_any_doubt_closes_it() {
            const YES: Fact = Fact::Queried { floating: true };
            const NO: Fact = Fact::Queried { floating: false };
            const CHANGED: Fact = Fact::Hierarchy { floating: false };
            const OTHER: Fact = Fact::Hierarchy { floating: true };
            const OWN: Fact = Fact::Motion { own: true };
            const MASTER: Fact = Fact::Motion { own: false };
            // Nothing but the query's answer opens it.
            for facts in [&[][..], &[OTHER], &[OWN], &[CHANGED, OTHER]] {
                assert_eq!(gate(facts), Gate::Closed, "{facts:?}");
                assert!(gate(facts).check().is_err());
            }
            // The device's own arrival and detachment come before the query;
            // other devices, its own events and more queries change nothing.
            for facts in [&[YES][..], &[CHANGED, OTHER, YES], &[YES, OTHER, OWN, YES]] {
                assert_eq!(gate(facts), Gate::Open, "{facts:?}");
                assert_eq!(gate(facts).check(), Ok(()));
            }
            // Attached, disabled, gone: for good, whatever is said later.
            for facts in [
                &[NO][..],
                &[MASTER],
                &[YES, NO],
                &[YES, CHANGED],
                &[YES, OWN, MASTER],
            ] {
                for after in [&[][..], &[YES], &[OTHER, YES, OWN]] {
                    let g = gate(&[facts, after].concat());
                    assert!(matches!(g, Gate::Aborted(_)), "{facts:?} {after:?}");
                    assert!(g.check().is_err());
                }
            }
        }

        fn hierarchy(infos: &[(u16, DeviceType, bool, HierarchyMask)]) -> Event {
            let info = |&(deviceid, type_, enabled, flags): &_| HierarchyInfo {
                deviceid,
                type_,
                enabled,
                flags,
                ..Default::default()
            };
            Event::XinputHierarchy(HierarchyEvent {
                infos: infos.iter().map(info).collect(),
                ..Default::default()
            })
        }

        #[test]
        fn facts_are_read_from_events() {
            const NONE: HierarchyMask = HierarchyMask::SLAVE_DETACHED;
            let of = |infos: &[_]| fact(9, &hierarchy(infos));
            let floating = DeviceType::FLOATING_SLAVE;
            let mouse = (2, DeviceType::SLAVE_POINTER, true, NONE);
            let yes = Some(Fact::Hierarchy { floating: true });
            let no = Some(Fact::Hierarchy { floating: false });
            assert_eq!(of(&[mouse, (9, floating, true, NONE)]), yes);
            // Another device was removed.
            let other = (11, floating, false, HierarchyMask::SLAVE_REMOVED);
            assert_eq!(of(&[other, (9, floating, true, NONE)]), yes);
            for info in [
                (9, DeviceType::SLAVE_POINTER, true, NONE),
                (9, floating, false, NONE),
                (9, floating, true, HierarchyMask::SLAVE_REMOVED),
                (9, floating, true, HierarchyMask::SLAVE_ATTACHED),
                (9, floating, true, HierarchyMask::DEVICE_DISABLED),
                (8, floating, true, NONE),
            ] {
                assert_eq!(of(&[mouse, info]), no, "{info:?}");
            }
            let motion = |deviceid, sourceid| {
                Event::XinputRawMotion(RawMotionEvent {
                    deviceid,
                    sourceid,
                    ..Default::default()
                })
            };
            assert_eq!(fact(9, &motion(9, 9)), Some(Fact::Motion { own: true }));
            assert_eq!(fact(9, &motion(2, 9)), Some(Fact::Motion { own: false }));
            assert_eq!(fact(9, &motion(2, 11)), None);
            assert_eq!(fact(9, &motion(11, 11)), None);
        }

        #[test]
        fn verdicts_hide_nothing() {
            let source = |backend, injected, verdict| {
                json!({
                    "backend": backend, "suspect_injected": injected, "verdict": verdict,
                    "caveats": ["why"], "fidelity": {
                        "captured": 3, "emitted": 4, "cumulative_error": [1, 0],
                    },
                })
            };
            let both = &["x11", "evdev"][..];
            let r = json!({"sources": [
                source("X11RawCapture", 0, "mismatch"), // the real mouse
                source("X11RawCapture", 3, "equal"),
                source("EvdevCapture", 3, "mismatch"),
            ]});
            let (ran, lines) = verdicts(&r, both, 3);
            assert!(ran);
            assert!(lines[0].contains("X11RawCapture: equal"), "{lines:?}");
            assert!(lines[1].contains("EvdevCapture: MISMATCH"), "{lines:?}");
            // What the recording lacks is not the path's mismatch.
            for verdict in ["inconclusive", "aborted"] {
                let r = json!({"sources": [source("X11RawCapture", 3, verdict)]});
                let (ran, lines) = verdicts(&r, &["x11"], 3);
                assert!(!ran);
                assert!(lines[0].starts_with("NOT TESTED"), "{lines:?}");
                assert!(lines[0].contains("why"), "{lines:?}");
            }
            // Nothing of the test mouse arrived.
            let r = json!({"sources": [source("X11RawCapture", 0, "mismatch")]});
            let (ran, lines) = verdicts(&r, &["x11"], 0);
            assert!(!ran);
            assert!(lines[1].contains("not testable this way"), "{lines:?}");
            let (ran, lines) = verdicts(&r, both, 5);
            assert!(!ran);
            assert_eq!(lines.len(), 2);
        }

        /// A bundle with the pattern, of which `emitted` reports were emitted,
        /// and with what two backends captured of it; without a device.
        fn record(name: &str, p: &Pattern, emitted: usize) -> PathBuf {
            let pid = std::process::id();
            let out = std::env::temp_dir().join(format!("kf-e1-{pid}-{name}"));
            let _ = std::fs::remove_dir_all(&out);
            let clock = SessionClock::start();
            let env = environment(false, Value::Null);
            let header = header("test", choose(&[], &clock).unwrap().1, &env);
            let (rec, sink) = Recording::start(&out, &header, vec![], clock).unwrap();
            let captured = |backend: &str| {
                let mut d = declaration(p);
                d.backend = backend.into();
                d.input_level = InputLevel::OsRawCounts;
                d.evidence_class = EvidenceClass::Observed;
                d.rest.remove("pattern");
                sink.declare(d).unwrap()
            };
            let mut tx = sink.declare(declaration(p)).unwrap();
            let mut of = ["X11RawCapture", "EvdevCapture"].map(captured);
            for &(dx, dy) in &p.reports[..emitted] {
                assert!(tx.motion(clock.now(), None, dx, dy, 0));
                for tx in &mut of {
                    tx.motion(clock.now(), None, dx, dy, SUSPECT_INJECTED);
                }
            }
            tx.end(if emitted == p.reports.len() {
                EndReason::Stopped
            } else {
                EndReason::Error("pattern aborted".into())
            });
            drop(of);
            rec.finish().unwrap()
        }

        fn remove(dir: &Path) {
            std::fs::remove_dir_all(dir.ancestors().nth(2).unwrap()).unwrap();
        }

        #[test]
        fn a_pattern_source_is_recorded_and_found() {
            let p = &patterns()[4]; // the largest declaration
            let n = p.reports.len();
            let dir = record("whole", p, n);
            let (s, ok) = summary(&dir).unwrap();
            assert!(ok, "{s:#}");
            assert_eq!(s["sources"][0]["input_motion"], n);
            let r = fidelity_report(&dir, true).unwrap();
            let want = json!({
                "source": 0, "name": p.name, "seed": SEED,
                "reports": n, "emitted": n, "aborted": false,
            });
            assert_eq!(r["pattern"], want);
            assert_eq!(r["sources"][0]["verdict"], "equal");
            assert_eq!(
                r["environment"]["declared"]["mouse_model"],
                "none: uinput test mouse"
            );

            remove(&dir);

            // Aborted: it says so, and nothing is called lost.
            let dir = record("part", p, 100);
            let (s, ok) = summary(&dir).unwrap();
            assert!(!ok, "{s:#}");
            let r = fidelity_report(&dir, true).unwrap();
            assert_eq!(r["pattern"]["aborted"], true);
            assert_eq!(r["session"]["end_reason"], "capture_error");
            let source = &r["sources"][0];
            assert_eq!(source["verdict"], "aborted");
            assert_eq!(source["fidelity"]["emitted"], 100);
            assert_eq!(source["fidelity"]["cumulative_error"], json!([0, 0]));
            remove(&dir);
        }

        #[test]
        fn e1_is_not_complete_without_evdev_and_tells_no_path() {
            let pattern = || patterns().swap_remove(5);
            let dir = record("report", &pattern(), pattern().reports.len());
            let done = || vec![(pattern(), dir.clone(), 125)];
            let (r, complete) = conclude(done(), &["x11"]).unwrap();
            assert!(!complete);
            assert_eq!(r["complete"], false);
            assert_eq!(r["untested"][0]["backend"], "evdev");
            let (r, complete) = conclude(done(), &["x11", "evdev"]).unwrap();
            assert!(complete, "{r:#}");
            assert_eq!(r["complete"], true);
            assert_eq!(r["untested"], json!([]));
            // It is meant to be shared.
            let text = r.to_string();
            let id = dir.file_name().unwrap().to_str().unwrap();
            let root = dir.ancestors().nth(2).unwrap().to_str().unwrap();
            assert!(!text.contains(id) && !text.contains(root), "{text}");
            remove(&dir);
        }
    }
}
