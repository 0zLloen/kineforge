//! Browser capture decisions without the browser (WEB_PLATFORM_RESEARCH.md
//! §2, DATA_SPECIFICATION.md §3.1, §6.2): what an engine × OS × lock mode
//! reports, which level a lock earned, which events of a dispatch are recorded
//! and how their values are stored. Pure and compiled on every OS; the DOM
//! calls are in `web.rs`. Everything that comes from the page (user agent,
//! error names, event values) is untrusted.

use crate::caps::{Availability, CaptureInfo, processing};
use kf_core::records::annotation_code;
use kf_core::{
    ClockKind, ClockMeaning, EvidenceClass, GapReason, InputLevel, Nanos, ReceiptMeaning, Units,
    ValueScale, input::button, input::event_flags,
};
use kf_telemetry::json::{ClockDomain, SourceDeclaration};
use serde_json::json;

/// `source_declare.backend`.
pub const BACKEND: &str = "WebCapture";

/// One scale for every browser source: it is fixed before the first event and
/// must survive re-locks (§2.3 item 1), and integers are exact at 1024.
pub const VALUE_SCALE: ValueScale = ValueScale::X1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Chromium,
    Gecko,
    WebKit,
    Other,
}

impl Engine {
    pub const fn name(self) -> &'static str {
        match self {
            Engine::Chromium => "chromium",
            Engine::Gecko => "gecko",
            Engine::WebKit => "webkit",
            Engine::Other => "other",
        }
    }
}

/// A page cannot tell X11 from Wayland (both user agents say "X11; Linux"):
/// [`detect`] returns [`Os::Linux`], and an app that knows the session from
/// its user may replace it with the specific variant. Firefox needs that: its
/// units and stamps differ between the two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    MacOs,
    ChromeOs,
    /// X11 or Wayland, unknown which.
    Linux,
    LinuxX11,
    LinuxWayland,
    /// Anything without a source-verified row, such as Android and iPadOS.
    Other,
}

impl Os {
    pub const fn name(self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::MacOs => "macos",
            Os::ChromeOs => "chromeos",
            Os::Linux => "linux",
            Os::LinuxX11 => "linux_x11",
            Os::LinuxWayland => "linux_wayland",
            Os::Other => "other",
        }
    }
}

/// Engine and OS from the user agent string. A spoofed user agent gives wrong
/// units; it cannot give a wrong level ([`Attempt::verdict`] never uses it).
/// iPadOS calls itself "Macintosh", but Macs have no touch points.
pub fn detect(user_agent: &str, max_touch_points: i32) -> (Engine, Os) {
    let has = |s: &str| user_agent.contains(s);
    let engine = if has("Firefox/") {
        Engine::Gecko
    } else if has("Chrome/") {
        Engine::Chromium
    } else if has("AppleWebKit/") {
        Engine::WebKit
    } else {
        Engine::Other
    };
    let os = if ["Android", "iPhone", "iPad", "iPod"].into_iter().any(has) {
        Os::Other
    } else if has("Windows NT") {
        Os::Windows
    } else if has("Macintosh") && max_touch_points <= 1 {
        Os::MacOs
    } else if has("CrOS") {
        Os::ChromeOs
    } else if has("Linux") {
        Os::Linux
    } else {
        Os::Other
    };
    (engine, os)
}

/// What the request asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    /// `requestPointerLock({unadjustedMovement: true})`.
    Unadjusted,
    /// `requestPointerLock()`.
    Adjusted,
}

impl LockMode {
    pub const fn name(self) -> &'static str {
        match self {
            LockMode::Unadjusted => "unadjusted",
            LockMode::Adjusted => "adjusted",
        }
    }

    /// The level a lock of this mode has when it is what it asked for.
    pub const fn level(self) -> InputLevel {
        match self {
            LockMode::Unadjusted => InputLevel::BrowserLockedUnadjusted,
            LockMode::Adjusted => InputLevel::BrowserLocked,
        }
    }
}

/// What `movementX`/`timeStamp` mean for one engine × OS × mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reported {
    pub units: Units,
    /// Which moment `event.timeStamp` marks (same in both modes).
    pub clock_meaning: ClockMeaning,
    /// Grid of the stamp before the page clock coarsens it; 0 = none known.
    pub stamp_grid_ns: i64,
    /// Flags besides the ones every browser source has ([`processing_flags`]).
    flags: &'static [&'static str],
}

/// WEB_PLATFORM_RESEARCH.md §2.2–2.4 (research/notes/input.md §6.3, §6.4,
/// §6.6): source-verified rows only. `None` = units unknown; the lock is
/// released rather than recorded under a guessed unit.
pub fn reported(engine: Engine, os: Os, mode: LockMode) -> Option<Reported> {
    use LockMode::{Adjusted, Unadjusted};
    use processing::{DPR_SCALED, FRACTIONAL, ZOOM_SCALED};
    const MS: i64 = 1_000_000;
    const CSS: &[&str] = &[DPR_SCALED, ZOOM_SCALED];
    let row = |units, clock_meaning, stamp_grid_ns, flags| {
        Some(Reported {
            units,
            clock_meaning,
            stamp_grid_ns,
            flags,
        })
    };
    let browser = ClockMeaning::BrowserReceipt;
    let os_side = ClockMeaning::OsDispatch;
    match (engine, os, mode) {
        // Stamped when the browser's UI thread handles the message.
        (Engine::Chromium, Os::Windows, Unadjusted) => row(Units::OsUnits, browser, 0, &[]),
        (Engine::Chromium, Os::Windows, Adjusted) => row(Units::Dip, browser, 0, &[]),
        // NSEvent.timestamp.
        (Engine::Chromium | Engine::Gecko, Os::MacOs, Unadjusted) => {
            row(Units::OsUnits, os_side, 0, &[])
        }
        (Engine::Chromium | Engine::Gecko, Os::MacOs, Adjusted) => {
            row(Units::Points, os_side, 0, &[])
        }
        // The meaning of ChromeOS stamps is unverified: the weakest claim.
        (Engine::Chromium, Os::ChromeOs, Unadjusted) => row(Units::OsUnits, browser, 0, &[]),
        // X server milliseconds.
        (Engine::Chromium, Os::LinuxX11, Adjusted) => row(Units::Dip, os_side, MS, &[]),
        (Engine::Chromium, Os::LinuxWayland, Adjusted) => row(Units::Dip, browser, 0, &[]),
        // X11 or Wayland: the weaker meaning and the coarser grid.
        (Engine::Chromium, Os::Linux, Adjusted) => row(Units::Dip, browser, MS, &[]),
        // GetMessageTime milliseconds.
        (Engine::Gecko, Os::Windows, Unadjusted) => row(Units::OsUnits, os_side, MS, &[]),
        // `Os::Linux` has no row: CSS px and X server stamps on X11, scaled
        // logical px and suspect stamps on Wayland.
        (Engine::Gecko, Os::Windows | Os::LinuxX11, Adjusted) => {
            row(Units::CssPx, os_side, MS, CSS)
        }
        // int32(accelerated logical delta × fractional scale); stamps from
        // the compositor, suspect (µs read as ms).
        (Engine::Gecko, Os::LinuxWayland, Adjusted) => row(
            Units::LogicalPx,
            ClockMeaning::Compositor,
            MS,
            &[DPR_SCALED],
        ),
        // `double` movement.
        (Engine::WebKit, Os::MacOs, Unadjusted) => row(Units::OsUnits, os_side, 0, &[FRACTIONAL]),
        (Engine::WebKit, Os::MacOs, Adjusted) => row(Units::Points, os_side, 0, &[FRACTIONAL]),
        _ => None,
    }
}

/// `processing` of a source. `coalesced` always: browsers may merge events
/// before the page sees any (`pointerrawupdate` self-coalesces under load).
pub fn processing_flags(r: &Reported, level: InputLevel) -> Vec<&'static str> {
    let mut f = vec![processing::COALESCED];
    if level == InputLevel::BrowserLocked {
        f.push(processing::OS_ACCEL_STATE_UNKNOWN);
    }
    f.extend(r.flags);
    f
}

/// One `requestPointerLock` call and the answers to it so far; the Promise and
/// the document's events come in no fixed order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub mode: LockMode,
    /// Whether the call returned a Promise; `None` until it returned.
    pub promise: Option<bool>,
    /// The browser read `unadjustedMovement` from the options object.
    pub option_read: bool,
    /// How the Promise settled, or the error the call threw.
    pub settled: Option<Result<(), String>>,
    /// Our element is the document's pointer lock element.
    pub locked: bool,
    /// `pointerlockerror` fired.
    pub error_event: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pending,
    /// The lock was acquired at this level; `result` describes the attempt.
    Locked {
        level: InputLevel,
        result: String,
    },
    /// No lock; `rejected:<name>`.
    Failed(String),
}

impl Attempt {
    pub fn new(mode: LockMode) -> Attempt {
        Attempt {
            mode,
            promise: None,
            option_read: false,
            settled: None,
            locked: false,
            error_event: false,
        }
    }

    /// `browser_locked_unadjusted` only if a Promise was returned, it resolved
    /// and the browser read the option: older browsers return `undefined` or
    /// ignore the dictionary and grant an accelerated lock. Pending until the
    /// call returned, so an event cannot outrun the Promise check.
    pub fn verdict(&self) -> Verdict {
        let (promise, settled) = match (&self.settled, self.promise) {
            (Some(Err(name)), _) => return Verdict::Failed(format!("rejected:{name}")),
            (_, None) => return Verdict::Pending,
            (s, Some(p)) => (p, s.is_some()),
        };
        // Without a Promise the events are the only answer.
        if !promise && self.error_event && !self.locked {
            return Verdict::Failed("rejected:pointerlockerror".into());
        }
        if !self.locked || (promise && !settled) {
            return Verdict::Pending;
        }
        let (level, result) = match self.mode {
            LockMode::Adjusted if promise => (InputLevel::BrowserLocked, "resolved"),
            LockMode::Adjusted => (InputLevel::BrowserLocked, "locked:NoPromise"),
            LockMode::Unadjusted if !promise => (InputLevel::BrowserLocked, "rejected:NoPromise"),
            LockMode::Unadjusted if !self.option_read => {
                (InputLevel::BrowserLocked, "rejected:OptionIgnored")
            }
            LockMode::Unadjusted => (InputLevel::BrowserLockedUnadjusted, "resolved"),
        };
        Verdict::Locked {
            level,
            result: result.into(),
        }
    }
}

/// `unadjusted_movement` of a source: the result of the unadjusted request of
/// this acquisition, made by the attempt itself or (`earlier`) before it.
pub fn unadjusted_movement(mode: LockMode, result: &str, earlier: Option<&str>) -> String {
    match mode {
        LockMode::Unadjusted => result,
        LockMode::Adjusted => earlier.unwrap_or("not_requested"),
    }
    .into()
}

/// Text of a lock annotation: both attempts with their results.
pub fn attempts_text(mode: LockMode, result: &str, earlier: Option<&str>) -> String {
    match earlier {
        Some(e) => format!("unadjusted={e} {}={result}", mode.name()),
        None => format!("{}={result}", mode.name()),
    }
}

/// A DOMException name fit for a log record.
pub fn error_name(name: Option<&str>) -> String {
    name.filter(|n| {
        (1..=64).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
    .unwrap_or("UnknownError")
    .into()
}

/// The one motion event type of a session (§2.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionEvent {
    PointerRawUpdate,
    PointerMove,
}

impl MotionEvent {
    pub const fn name(self) -> &'static str {
        match self {
            MotionEvent::PointerRawUpdate => "pointerrawupdate",
            MotionEvent::PointerMove => "pointermove",
        }
    }
}

/// Decided before the session: `pointerrawupdate` only where it exists and a
/// probe saw it deliver movement (Firefox 140–147 fire it with zeros); with no
/// probe data, `pointermove`, whose coalesced list holds the same events.
pub fn motion_event(raw_supported: bool, raw_moved: bool) -> MotionEvent {
    if raw_supported && raw_moved {
        MotionEvent::PointerRawUpdate
    } else {
        MotionEvent::PointerMove
    }
}

/// `movementX/Y` and `timeStamp` of one event as the browser gave them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawMotion {
    pub dx: f64,
    pub dy: f64,
    pub stamp_ms: f64,
}

/// The fields of one motion record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionRecord {
    pub src_ts_ns: Option<Nanos>,
    pub dx: i32,
    pub dy: i32,
    pub flags: u16,
}

/// The records of one dispatched event: its leaves (§2.8) that moved. A
/// parent's movement is the sum of its children, so recording both would
/// count motion twice; a list of one holds only the event itself.
pub fn motion_records<'a>(
    event: &'a RawMotion,
    coalesced: &'a [RawMotion],
    trusted: bool,
) -> impl Iterator<Item = MotionRecord> + 'a {
    let injected = if trusted {
        0
    } else {
        event_flags::SUSPECT_INJECTED
    };
    let (leaves, flags) = if coalesced.len() > 1 {
        (coalesced, injected | event_flags::COALESCED)
    } else {
        (std::slice::from_ref(event), injected)
    };
    leaves
        .iter()
        .filter(|m| m.dx != 0.0 || m.dy != 0.0)
        .map(move |m| {
            let ((dx, cx), (dy, cy)) = (scale(m.dx), scale(m.dy));
            let clamped = if cx || cy { event_flags::CLAMPED } else { 0 };
            MotionRecord {
                src_ts_ns: stamp_ns(m.stamp_ms),
                dx,
                dy,
                flags: flags | clamped,
            }
        })
}

/// A movement × [`VALUE_SCALE`], rounded; `true` = not representable (clamped;
/// a NaN is 0).
pub fn scale(movement: f64) -> (i32, bool) {
    let v = (movement * f64::from(VALUE_SCALE.get())).round();
    (v as i32, f64::from(v as i32) != v)
}

/// A page clock reading (ms) in nanoseconds, unit-converted only; `None` if it
/// is not a time an `i64` can hold.
pub fn stamp_ns(ms: f64) -> Option<Nanos> {
    let ns = (ms * 1e6).round();
    // Both bounds are exact; `i64::MIN` itself is the "no stamp" sentinel.
    (ns.abs() < 9_223_372_036_854_775_808.0).then_some(Nanos(ns as i64))
}

/// DOM `MouseEvent.button` → `kf_core::button` code: DOM has 1 = middle,
/// 2 = right. Others are device-specific and keep their number.
pub fn dom_button(b: i32) -> Option<u8> {
    Some(match b {
        0 => button::LEFT,
        1 => button::MIDDLE,
        2 => button::RIGHT,
        3 => button::BACK,
        4 => button::FORWARD,
        _ => u8::try_from(b).ok()?,
    })
}

/// Page events recorded as annotations (§2.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageEvent {
    LockAcquired,
    LockLost,
    LockError,
    Hidden,
    Visible,
    Blur,
    Focus,
}

impl PageEvent {
    /// Annotation code (DATA_SPECIFICATION.md §6.7).
    pub const fn code(self) -> u16 {
        match self {
            PageEvent::LockAcquired => annotation_code::POINTER_LOCK_ACQUIRED,
            PageEvent::LockLost => GapReason::PointerLockLost.code(),
            PageEvent::LockError => annotation_code::POINTER_LOCK_ERROR,
            PageEvent::Hidden => GapReason::VisibilityHidden.code(),
            PageEvent::Visible => annotation_code::VISIBILITY_VISIBLE,
            PageEvent::Blur => GapReason::FocusLost.code(),
            PageEvent::Focus => annotation_code::FOCUS_GAINED,
        }
    }
}

/// Smallest step `now` (ms) shows over a bounded busy loop, in ns: the page
/// clock's resolution (§2.4). 100 ms when it never stepped.
pub fn clock_resolution_ns(mut now: impl FnMut() -> f64) -> i64 {
    let (mut min, mut steps) = (f64::INFINITY, 0);
    let mut prev = now();
    for _ in 0..200_000 {
        let t = now();
        if t > prev {
            min = min.min(t - prev);
            steps += 1;
            if steps == 8 {
                break;
            }
        }
        prev = t;
    }
    if steps == 0 {
        100_000_000
    } else {
        (min * 1e6).round() as i64
    }
}

/// What the page can be asked before any lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Environment {
    pub engine: Engine,
    pub os: Os,
    /// `crossOriginIsolated`.
    pub coi: bool,
    /// `Element.requestPointerLock` exists.
    pub pointer_lock: bool,
    /// Measured page clock resolution ([`clock_resolution_ns`]).
    pub resolution_ns: i64,
    /// Page clock → session clock.
    pub offset_ns: i64,
    pub offset_uncertainty_ns: i64,
}

impl Environment {
    /// The capture path of `mode` here. Whether an unadjusted request succeeds
    /// is known only by making one.
    pub fn capture_info(&self, mode: LockMode) -> CaptureInfo {
        let r = reported(self.engine, self.os, mode);
        let availability = if !self.pointer_lock {
            Availability::Unsupported {
                why: "this browser has no Pointer Lock".into(),
            }
        } else if r.is_none() {
            Availability::Unsupported {
                why: format!(
                    "no verified meaning of {} movement in {} on {}",
                    mode.name(),
                    self.engine.name(),
                    self.os.name()
                ),
            }
        } else {
            Availability::Available
        };
        CaptureInfo {
            backend: BACKEND,
            availability,
            level: mode.level(),
            // Meaningless without a row, where the path is unsupported.
            units: r.map_or(Units::OsUnits, |r| r.units),
            value_scale: VALUE_SCALE,
            receipt_meaning: ReceiptMeaning::DomCallback,
            clock_domains: r.map(|r| self.clock_domain(&r)).into_iter().collect(),
            processing: r.map_or(vec![], |r| processing_flags(&r, mode.level())),
            note: (self.os == Os::Linux).then(|| {
                "X11 or Wayland is not visible to a page: Chromium stamps have the weaker \
                 meaning of the two, and Firefox units are unknown until the app says which"
                    .into()
            }),
        }
    }

    fn clock_domain(&self, r: &Reported) -> ClockDomain {
        ClockDomain {
            id: 0,
            kind: ClockKind::BrowserPerf,
            coi: Some(self.coi),
            meaning: r.clock_meaning,
            resolution_ns: self.resolution_ns.max(r.stamp_grid_ns),
            offset_to_session_ns: self.offset_ns,
            offset_uncertainty_ns: self.offset_uncertainty_ns,
            drift_ppm: 0.0,
        }
    }

    /// The declaration of one lock acquisition; `None` if the units of what
    /// was acquired are not known. `clock_domain` is the id the session header
    /// gave this path's domain.
    pub fn declaration(
        &self,
        level: InputLevel,
        unadjusted_movement: &str,
        motion_event: MotionEvent,
        device_pixel_ratio: f64,
        clock_domain: u16,
    ) -> Option<SourceDeclaration> {
        let mode = if level == InputLevel::BrowserLockedUnadjusted {
            LockMode::Unadjusted
        } else {
            LockMode::Adjusted
        };
        let r = reported(self.engine, self.os, mode)?;
        let rest = [
            ("kind", json!("mouse")),
            ("device", json!(null)),
            ("unadjusted_movement", json!(unadjusted_movement)),
            ("motion_event", json!(motion_event.name())),
            ("device_pixel_ratio", json!(device_pixel_ratio)),
            // A page cannot read its zoom; it is part of the ratio above.
            ("page_zoom", json!(null)),
            ("thread_priority", json!(null)),
            ("browser_engine", json!(self.engine.name())),
            ("browser_os", json!(self.os.name())),
            ("browser_basis", json!("user_agent")),
        ];
        Some(SourceDeclaration {
            id: 0,
            source_rank: None,
            backend: BACKEND.into(),
            input_level: level,
            units: r.units,
            value_scale: VALUE_SCALE.get(),
            clock_domain,
            receipt_meaning: ReceiptMeaning::DomCallback,
            evidence_class: EvidenceClass::Observed,
            processing: processing_flags(&r, level)
                .into_iter()
                .map(String::from)
                .collect(),
            rest: rest.map(|(k, v)| (k.to_string(), v)).into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kf_telemetry::json::{from_value, to_value};

    const UA_CHROME_LINUX: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, \
                                   like Gecko) Chrome/156.0.0.0 Safari/537.36";

    #[test]
    fn engines_and_systems() {
        let cases = [
            (UA_CHROME_LINUX, 0, Engine::Chromium, Os::Linux),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
                 Gecko) Chrome/156.0.0.0 Safari/537.36 Edg/156.0.0.0",
                10,
                Engine::Chromium,
                Os::Windows,
            ),
            (
                "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like \
                 Gecko) Chrome/156.0.0.0 Safari/537.36",
                0,
                Engine::Chromium,
                Os::ChromeOs,
            ),
            (
                "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/156.0.0.0 Mobile Safari/537.36",
                5,
                Engine::Chromium,
                Os::Other,
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64; rv:159.0) Gecko/20100101 Firefox/159.0",
                0,
                Engine::Gecko,
                Os::Linux,
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, \
                 like Gecko) Version/26.0 Safari/605.1.15",
                0,
                Engine::WebKit,
                Os::MacOs,
            ),
            // iPadOS asks for desktop pages as a Mac with touch points.
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, \
                 like Gecko) Version/26.0 Safari/605.1.15",
                5,
                Engine::WebKit,
                Os::Other,
            ),
            // WebKitGTK.
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) \
                 Version/26.0 Safari/605.1.15",
                0,
                Engine::WebKit,
                Os::Linux,
            ),
            ("", 0, Engine::Other, Os::Other),
        ];
        for (ua, touch, engine, os) in cases {
            assert_eq!(detect(ua, touch), (engine, os), "{ua}");
        }
    }

    /// Every row of WEB_PLATFORM_RESEARCH.md §2.2–2.4 that is known, and no
    /// other: engine, OS, mode, units, meaning, stamp grid (ns), flags.
    #[test]
    fn units_and_stamps_per_engine_os_and_mode() {
        let expected = "\
chromium windows unadjusted os_units browser_receipt 0 coalesced
chromium windows adjusted dip browser_receipt 0 coalesced,os_accel_state_unknown
chromium macos unadjusted os_units os_dispatch 0 coalesced
chromium macos adjusted points os_dispatch 0 coalesced,os_accel_state_unknown
chromium chromeos unadjusted os_units browser_receipt 0 coalesced
chromium linux adjusted dip browser_receipt 1000000 coalesced,os_accel_state_unknown
chromium linux_x11 adjusted dip os_dispatch 1000000 coalesced,os_accel_state_unknown
chromium linux_wayland adjusted dip browser_receipt 0 coalesced,os_accel_state_unknown
gecko windows unadjusted os_units os_dispatch 1000000 coalesced
gecko windows adjusted css_px os_dispatch 1000000 coalesced,os_accel_state_unknown,dpr_scaled,zoom_scaled
gecko macos unadjusted os_units os_dispatch 0 coalesced
gecko macos adjusted points os_dispatch 0 coalesced,os_accel_state_unknown
gecko linux_x11 adjusted css_px os_dispatch 1000000 coalesced,os_accel_state_unknown,dpr_scaled,zoom_scaled
gecko linux_wayland adjusted logical_px compositor 1000000 coalesced,os_accel_state_unknown,dpr_scaled
webkit macos unadjusted os_units os_dispatch 0 coalesced,fractional
webkit macos adjusted points os_dispatch 0 coalesced,os_accel_state_unknown,fractional
";
        let mut rows = String::new();
        for e in [
            Engine::Chromium,
            Engine::Gecko,
            Engine::WebKit,
            Engine::Other,
        ] {
            for o in [
                Os::Windows,
                Os::MacOs,
                Os::ChromeOs,
                Os::Linux,
                Os::LinuxX11,
                Os::LinuxWayland,
                Os::Other,
            ] {
                for m in [LockMode::Unadjusted, LockMode::Adjusted] {
                    let Some(r) = reported(e, o, m) else { continue };
                    rows += &format!(
                        "{} {} {} {} {} {} {}\n",
                        e.name(),
                        o.name(),
                        m.name(),
                        r.units,
                        r.clock_meaning,
                        r.stamp_grid_ns,
                        processing_flags(&r, m.level()).join(",")
                    );
                }
            }
        }
        assert_eq!(rows, expected);
    }

    #[test]
    fn unadjusted_needs_promise_resolution_and_a_read_option() {
        use InputLevel::{BrowserLocked, BrowserLockedUnadjusted};
        let ok = Attempt {
            promise: Some(true),
            option_read: true,
            settled: Some(Ok(())),
            locked: true,
            ..Attempt::new(LockMode::Unadjusted)
        };
        let locked = |level, result: &str| Verdict::Locked {
            level,
            result: result.into(),
        };
        assert_eq!(ok.verdict(), locked(BrowserLockedUnadjusted, "resolved"));
        // Each condition alone takes the label away.
        let a = Attempt {
            promise: Some(false),
            settled: None,
            ..ok.clone()
        };
        assert_eq!(a.verdict(), locked(BrowserLocked, "rejected:NoPromise"));
        let a = Attempt {
            option_read: false,
            ..ok.clone()
        };
        assert_eq!(a.verdict(), locked(BrowserLocked, "rejected:OptionIgnored"));
        let a = Attempt {
            settled: Some(Err("NotSupportedError".into())),
            ..ok.clone()
        };
        assert_eq!(
            a.verdict(),
            Verdict::Failed("rejected:NotSupportedError".into())
        );
        // An adjusted request is never more than browser_locked.
        for (promise, settled, result) in [
            (true, Some(Ok(())), "resolved"),
            (false, None, "locked:NoPromise"),
        ] {
            let a = Attempt {
                promise: Some(promise),
                settled,
                locked: true,
                option_read: true,
                ..Attempt::new(LockMode::Adjusted)
            };
            assert_eq!(a.verdict(), locked(BrowserLocked, result));
        }
    }

    #[test]
    fn attempts_wait_for_every_answer_in_any_order() {
        let new = Attempt::new(LockMode::Unadjusted);
        assert_eq!(new.verdict(), Verdict::Pending);
        // The lock event may come while the call has not returned, or before
        // the Promise settles, or after.
        let mut a = new.clone();
        a.locked = true;
        assert_eq!(a.verdict(), Verdict::Pending);
        (a.promise, a.option_read) = (Some(true), true);
        assert_eq!(a.verdict(), Verdict::Pending);
        a.settled = Some(Ok(()));
        assert!(matches!(a.verdict(), Verdict::Locked { .. }));
        a.locked = false;
        assert_eq!(a.verdict(), Verdict::Pending);
        // A Promise's rejection names the error; the event does not outrun it.
        let mut a = Attempt {
            promise: Some(true),
            error_event: true,
            ..new.clone()
        };
        assert_eq!(a.verdict(), Verdict::Pending);
        a.settled = Some(Err("SecurityError".into()));
        assert_eq!(
            a.verdict(),
            Verdict::Failed("rejected:SecurityError".into())
        );
        // Without a Promise the event is the answer.
        let a = Attempt {
            promise: Some(false),
            error_event: true,
            ..new.clone()
        };
        assert_eq!(
            a.verdict(),
            Verdict::Failed("rejected:pointerlockerror".into())
        );
        // The call threw.
        let a = Attempt {
            promise: Some(false),
            settled: Some(Err("TypeError".into())),
            ..new
        };
        assert_eq!(a.verdict(), Verdict::Failed("rejected:TypeError".into()));
    }

    #[test]
    fn attempt_results_are_recorded() {
        use LockMode::{Adjusted, Unadjusted};
        let no = Some("rejected:NotSupportedError");
        assert_eq!(
            unadjusted_movement(Adjusted, "resolved", no),
            "rejected:NotSupportedError"
        );
        assert_eq!(
            unadjusted_movement(Adjusted, "resolved", None),
            "not_requested"
        );
        assert_eq!(unadjusted_movement(Unadjusted, "resolved", no), "resolved");
        assert_eq!(
            attempts_text(Adjusted, "resolved", no),
            "unadjusted=rejected:NotSupportedError adjusted=resolved"
        );
        assert_eq!(
            attempts_text(Unadjusted, "rejected:SecurityError", None),
            "unadjusted=rejected:SecurityError"
        );
        assert_eq!(error_name(Some("NotSupportedError")), "NotSupportedError");
        let long = "a".repeat(65);
        for bad in [None, Some(""), Some("a b"), Some("é"), Some(&long[..])] {
            assert_eq!(error_name(bad), "UnknownError");
        }
    }

    #[test]
    fn event_type_needs_support_and_observed_movement() {
        use MotionEvent::{PointerMove, PointerRawUpdate};
        assert_eq!(motion_event(true, true), PointerRawUpdate);
        // Firefox 140-147, or nothing probed.
        assert_eq!(motion_event(true, false), PointerMove);
        assert_eq!(motion_event(false, false), PointerMove);
        assert_eq!(motion_event(false, true), PointerMove);
    }

    #[test]
    fn values_scale_by_1024() {
        assert_eq!(scale(1.0), (1024, false));
        assert_eq!(scale(-3.0), (-3072, false));
        assert_eq!(scale(0.5), (512, false));
        assert_eq!(scale(-0.25), (-256, false));
        // 0.1 × 1024 = 102.4.
        assert_eq!(scale(0.1), (102, false));
        // Half of one step rounds away from zero.
        assert_eq!(scale(0.5 / 1024.0), (1, false));
        // ±2^31: the largest value that fits and the first that does not.
        assert_eq!(scale(2_097_151.999_023_437_5), (i32::MAX, false));
        assert_eq!(scale(2_097_152.0), (i32::MAX, true));
        assert_eq!(scale(-2_097_152.0), (i32::MIN, false));
        assert_eq!(scale(-2_097_153.0), (i32::MIN, true));
        assert_eq!(scale(f64::INFINITY), (i32::MAX, true));
        assert_eq!(scale(f64::NAN), (0, true));
    }

    #[test]
    fn stamps_convert_milliseconds_only() {
        assert_eq!(stamp_ns(0.0), Some(Nanos(0)));
        // 100 µs and 5 µs grids.
        assert_eq!(stamp_ns(1834512.3), Some(Nanos(1_834_512_300_000)));
        assert_eq!(stamp_ns(12.005), Some(Nanos(12_005_000)));
        assert_eq!(stamp_ns(-1.0), Some(Nanos(-1_000_000)));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e13, -1e13] {
            assert_eq!(stamp_ns(bad), None);
        }
    }

    fn raw(dx: f64, dy: f64, stamp_ms: f64) -> RawMotion {
        RawMotion { dx, dy, stamp_ms }
    }

    fn records(event: RawMotion, list: &[RawMotion], trusted: bool) -> Vec<MotionRecord> {
        motion_records(&event, list, trusted).collect()
    }

    #[test]
    fn only_moving_leaves_are_recorded() {
        let rec = |ms: i64, dx, dy, flags| MotionRecord {
            src_ts_ns: Some(Nanos(ms * 1_000_000)),
            dx,
            dy,
            flags,
        };
        let parent = raw(3.0, -1.0, 12.0);
        // No list, or a list of only the event itself: the event.
        assert_eq!(records(parent, &[], true), [rec(12, 3072, -1024, 0)]);
        assert_eq!(records(parent, &[parent], true), [rec(12, 3072, -1024, 0)]);
        // The children, not their sum; a child without movement is nothing.
        let list = [
            raw(1.0, 0.0, 10.0),
            raw(0.0, 0.0, 11.0),
            raw(2.0, -1.0, 12.0),
        ];
        assert_eq!(
            records(parent, &list, true),
            [rec(10, 1024, 0, 1), rec(12, 2048, -1024, 1)]
        );
        assert_eq!(records(raw(0.0, -0.0, 1.0), &[], true), []);
        // A page-made event is kept and marked; so is an impossible value.
        assert_eq!(records(parent, &[], false), [rec(12, 3072, -1024, 8)]);
        assert_eq!(
            records(raw(f64::NAN, 4e9, 12.0), &[], true),
            [rec(12, 0, i32::MAX, 16)]
        );
        assert_eq!(
            records(raw(1.0, 0.0, f64::NAN), &[], true)[0].src_ts_ns,
            None
        );
    }

    #[test]
    fn dom_buttons_map_to_codes() {
        assert_eq!([0, 1, 2, 3, 4].map(dom_button), [0, 2, 1, 3, 4].map(Some));
        assert_eq!([5, 255].map(dom_button), [Some(5), Some(255)]);
        assert_eq!([-1, 256, i32::MIN].map(dom_button), [None; 3]);
    }

    #[test]
    fn page_events_use_the_spec_codes() {
        use PageEvent::*;
        assert_eq!(
            [
                LockAcquired,
                LockLost,
                LockError,
                Hidden,
                Visible,
                Blur,
                Focus
            ]
            .map(PageEvent::code),
            [0x0102, 0x0005, 0x0107, 0x0007, 0x0101, 0x0006, 0x0100]
        );
    }

    #[test]
    fn clock_resolution_is_the_smallest_step() {
        // Reads 0.0, 0.0, 0.1, 0.1, 0.2, …; one jittered step of 0.05.
        let mut n = 0u32;
        let ns = clock_resolution_ns(|| {
            n += 1;
            let t = f64::from(n / 2) * 0.1;
            if n == 6 { t - 0.05 } else { t }
        });
        assert_eq!(ns, 50_000);
        // It runs backwards or stands still: no step, and it ends.
        let mut t = 0.0;
        let back = || {
            t -= 1.0;
            t
        };
        assert_eq!(clock_resolution_ns(back), 100_000_000);
        assert_eq!(clock_resolution_ns(|| 7.0), 100_000_000);
    }

    fn env(engine: Engine, os: Os) -> Environment {
        Environment {
            engine,
            os,
            coi: true,
            pointer_lock: true,
            resolution_ns: 5000,
            offset_ns: -1_834_512_000,
            offset_uncertainty_ns: 5000,
        }
    }

    #[test]
    fn declaration_of_a_chromium_x11_lock() {
        let d = env(Engine::Chromium, Os::LinuxX11)
            .declaration(
                InputLevel::BrowserLocked,
                "rejected:NotSupportedError",
                MotionEvent::PointerRawUpdate,
                1.25,
                1,
            )
            .unwrap();
        let v = to_value(&d);
        assert_eq!(
            v,
            serde_json::json!({
                "id": 0, "device": null, "kind": "mouse", "backend": "WebCapture",
                "input_level": "browser_locked", "units": "dip", "value_scale": 1024,
                "processing": ["coalesced", "os_accel_state_unknown"], "clock_domain": 1,
                "receipt_meaning": "dom_callback", "evidence_class": "observed",
                "unadjusted_movement": "rejected:NotSupportedError",
                "motion_event": "pointerrawupdate", "device_pixel_ratio": 1.25,
                "page_zoom": null, "thread_priority": null,
                "browser_engine": "chromium", "browser_os": "linux_x11",
                "browser_basis": "user_agent",
            })
        );
        assert_eq!(from_value::<SourceDeclaration>(&v).unwrap(), d);
        // Units follow the level obtained, not the one asked for.
        let e = env(Engine::Chromium, Os::Windows);
        let units = |l| {
            e.declaration(l, "", MotionEvent::PointerMove, 1.0, 1)
                .unwrap()
                .units
        };
        assert_eq!(units(InputLevel::BrowserLockedUnadjusted), Units::OsUnits);
        assert_eq!(units(InputLevel::BrowserLocked), Units::Dip);
        let linux = env(Engine::Chromium, Os::Linux);
        assert!(
            linux
                .declaration(
                    InputLevel::BrowserLockedUnadjusted,
                    "",
                    MotionEvent::PointerMove,
                    1.0,
                    1
                )
                .is_none()
        );
    }

    #[test]
    fn capture_info_is_honest_about_the_environment() {
        let e = env(Engine::Chromium, Os::LinuxX11);
        let i = e.capture_info(LockMode::Adjusted);
        assert_eq!(i.availability, Availability::Available);
        assert_eq!((i.level, i.units), (InputLevel::BrowserLocked, Units::Dip));
        let d = &i.clock_domains[0];
        assert_eq!(
            (d.kind, d.coi, d.meaning),
            (ClockKind::BrowserPerf, Some(true), ClockMeaning::OsDispatch)
        );
        // X server milliseconds under a 5 µs page clock.
        assert_eq!(
            (d.resolution_ns, d.offset_to_session_ns),
            (1_000_000, -1_834_512_000)
        );
        assert_eq!(i.note, None);
        // Linux rejects unadjusted movement; an unknown engine is refused.
        for (e, m) in [
            (e, LockMode::Unadjusted),
            (env(Engine::Other, Os::Windows), LockMode::Adjusted),
            (
                Environment {
                    pointer_lock: false,
                    ..e
                },
                LockMode::Adjusted,
            ),
        ] {
            let i = e.capture_info(m);
            assert!(matches!(i.availability, Availability::Unsupported { .. }));
        }
        // Firefox on Linux: no label until the app knows X11 from Wayland.
        for (os, units) in [
            (Os::Linux, None),
            (Os::LinuxX11, Some(Units::CssPx)),
            (Os::LinuxWayland, Some(Units::LogicalPx)),
        ] {
            let e = env(Engine::Gecko, os);
            let i = e.capture_info(LockMode::Adjusted);
            let d = e.declaration(
                InputLevel::BrowserLocked,
                "not_requested",
                MotionEvent::PointerMove,
                1.0,
                1,
            );
            assert_eq!(d.map(|d| d.units), units, "{os:?}");
            let available = i.availability == Availability::Available;
            assert_eq!(available, units.is_some(), "{os:?}");
            assert_eq!(i.clock_domains.is_empty(), units.is_none(), "{os:?}");
            assert_eq!(i.note.is_some(), os == Os::Linux, "{os:?}");
        }
    }

    /// Anything a page may hand over (strings, numbers) is accepted or
    /// refused, never a panic or a value outside its field.
    #[test]
    fn fuzz_untrusted_page_values() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let words = [
            "Firefox/",
            "Chrome/",
            "AppleWebKit/",
            "Macintosh",
            "Windows NT",
            "CrOS",
            "Linux",
            "Android",
            "iPad",
            "\u{0}",
            "é",
            " ",
        ];
        for _ in 0..200_000 {
            let mut s = String::new();
            for _ in 0..next() % 6 {
                s.push_str(words[(next() % words.len() as u64) as usize]);
                s.extend(char::from_u32(next() as u32 % 0x11_0000));
            }
            let (engine, os) = detect(&s, next() as i32);
            for m in [LockMode::Unadjusted, LockMode::Adjusted] {
                let r = reported(engine, os, m);
                if os == Os::Other || engine == Engine::Other {
                    assert_eq!(r, None);
                }
            }
            let name = error_name(Some(&s));
            assert!((1..=64).contains(&name.len()) && name.is_ascii());

            // Any bit pattern, or a plausible size.
            let mut num = || {
                let bits = next();
                if bits & 1 == 0 {
                    f64::from_bits(bits)
                } else {
                    f64::from(bits as i32) / 3000.0
                }
            };
            let mut raw = || RawMotion {
                dx: num(),
                dy: num(),
                stamp_ms: num(),
            };
            let (event, list) = (raw(), [raw(), raw(), raw()]);
            let n = (s.len() % 4).min(list.len());
            for r in motion_records(&event, &list[..n], true) {
                assert_ne!(r.src_ts_ns, Some(Nanos(i64::MIN)));
                assert_eq!(
                    r.flags & !(event_flags::COALESCED | event_flags::CLAMPED),
                    0
                );
                assert_eq!(r.flags & event_flags::COALESCED != 0, n > 1);
            }
            for v in [event.dx, event.dy] {
                let (q, clamped) = scale(v);
                // Within half a step of the value, unless it is marked.
                let err = f64::from(q) / 1024.0 - v;
                assert!(clamped || err.abs() <= 0.5 / 1024.0, "{v} {q}");
            }
            let b = next() as i32 % 1000;
            assert_eq!(dom_button(b).is_some(), (0..=255).contains(&b));
        }
    }
}
