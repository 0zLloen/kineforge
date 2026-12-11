//! What a capture backend offers and whether it can run here
//! (ARCHITECTURE.md §3). Probing has no side effects: sysfs and
//! `access(2)`-style checks only, never opening an input device, never
//! triggering a permission prompt, never changing a setting.

use kf_core::{InputLevel, ReceiptMeaning, Units, ValueScale};
use kf_telemetry::json::ClockDomain;
use std::fmt;

/// Whether a backend can capture on this machine now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    Available,
    /// The user would have to grant access; `how` says what they would do.
    NeedsPermission {
        what: String,
        how: String,
    },
    /// This platform, session or device cannot.
    Unsupported {
        why: String,
    },
}

/// Description of one backend, fixed before it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureInfo {
    /// `source_declare.backend`, e.g. `X11RawCapture`.
    pub backend: &'static str,
    pub availability: Availability,
    /// The level its relative sources declare (the validator and E1 decide
    /// whether a path earns it; contamination checks may downgrade it).
    pub level: InputLevel,
    pub units: Units,
    pub value_scale: ValueScale,
    pub receipt_meaning: ReceiptMeaning,
    /// Every clock domain its sources may declare, `id` left 0: the session
    /// header lists them before the first chunk and assigns the ids.
    pub clock_domains: Vec<ClockDomain>,
    /// Processing flags ([`processing`]) its sources may carry.
    pub processing: Vec<&'static str>,
    /// Anything a user or a report should know.
    pub note: Option<String>,
}

/// Every backend of this platform, also those that cannot run here and why.
/// Like each backend's `info`, it opens nothing and changes nothing.
pub fn capabilities() -> Vec<CaptureInfo> {
    #[cfg(target_os = "linux")]
    return vec![
        crate::linux::hidraw::HidrawCapture::probe().info(),
        crate::linux::evdev::EvdevCapture::default().info(),
        crate::linux::x11::X11RawCapture::default().info(),
        wayland(),
    ];
    #[cfg(windows)]
    return vec![crate::windows::RawInputCapture.info()];
    #[cfg(target_os = "macos")]
    return vec![crate::macos::IoHidCapture::default().info()];
    // Nothing to list where the page offers no environment (a worker).
    #[cfg(target_arch = "wasm32")]
    return crate::web::capabilities(&crate::SessionClock::start()).unwrap_or_default();
    #[cfg(not(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_arch = "wasm32"
    )))]
    return Vec::new();
}

/// `zwp_relative_pointer_v1` gives a client its own surface's motion only:
/// there is no capture without a window.
#[cfg(target_os = "linux")]
fn wayland() -> CaptureInfo {
    use kf_core::{ClockKind, ClockMeaning};
    CaptureInfo {
        backend: "WaylandRelativeCapture",
        availability: Availability::Unsupported {
            why: "needs the trainer's window (X-R6)".into(),
        },
        level: InputLevel::OsUnaccelerated,
        units: Units::OsUnits,
        value_scale: ValueScale::X256,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        clock_domains: vec![ClockDomain {
            id: 0,
            kind: ClockKind::WaylandUtime,
            coi: None,
            meaning: ClockMeaning::Compositor,
            resolution_ns: 1000,
            offset_to_session_ns: 0,
            offset_uncertainty_ns: OFFSET_UNKNOWN,
            drift_ppm: 0.0,
        }],
        processing: Vec::new(),
        note: None,
    }
}

/// `thread_priority` of a source whose capture thread runs at the normal
/// priority: raising it through rtkit or `nice` (ARCHITECTURE.md §3) is not
/// attempted in M6 and the declaration says so.
pub const NORMAL_PRIORITY: &str = "normal (real-time priority not attempted)";

/// `offset_uncertainty_ns` of a clock domain whose offset is not measured
/// yet; the recorder fills it from [`crate::clock::offset_sample`].
pub const OFFSET_UNKNOWN: i64 = i64::MAX;

/// The documented `processing` flags (DATA_SPECIFICATION.md §3.1): constants,
/// because the validator cannot catch a misspelled free-form string.
pub mod processing {
    pub const OS_ACCEL_OFF_VERIFIED: &str = "os_accel_off_verified";
    pub const OS_ACCEL_STATE_UNKNOWN: &str = "os_accel_state_unknown";
    pub const ROTATION_APPLIED: &str = "rotation_applied";
    pub const DPR_SCALED: &str = "dpr_scaled";
    pub const ZOOM_SCALED: &str = "zoom_scaled";
    pub const COALESCED: &str = "coalesced";
    pub const FRACTIONAL: &str = "fractional";
    pub const BACKGROUND_THROTTLED: &str = "background_throttled";
    pub const FILTER_DRIVER_SUSPECTED: &str = "filter_driver_suspected";
    pub const INJECTED_TEST_STREAM: &str = "injected_test_stream";
    pub const HID_BPF_PRESENT: &str = "hid_bpf_present";
    pub const LIBINPUT_PLUGINS_POSSIBLE: &str = "libinput_plugins_possible";
    pub const APPROX_GAIN_TIMING: &str = "approx_gain_timing";
}

/// Why a backend could not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    NeedsPermission { what: String, how: String },
    Unsupported(String),
    Failed(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::NeedsPermission { what, how } => write!(f, "no access to {what}: {how}"),
            CaptureError::Unsupported(why) => write!(f, "unsupported: {why}"),
            CaptureError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<Availability> for Result<(), CaptureError> {
    fn from(a: Availability) -> Self {
        match a {
            Availability::Available => Ok(()),
            Availability::NeedsPermission { what, how } => {
                Err(CaptureError::NeedsPermission { what, how })
            }
            Availability::Unsupported { why } => Err(CaptureError::Unsupported(why)),
        }
    }
}

/// A native capture backend.
#[cfg(not(target_arch = "wasm32"))]
pub trait Capture: Send {
    fn info(&self) -> CaptureInfo;
    /// Starts capturing on its own thread; returns after the thread reported
    /// that it is capturing (or why it is not).
    fn start(
        self: Box<Self>,
        sink: crate::sink::CaptureSink,
    ) -> Result<Box<dyn StopHandle>, CaptureError>;
}

/// Stops a running backend.
#[cfg(not(target_arch = "wasm32"))]
pub trait StopHandle: Send {
    /// Wakes the thread and waits for it to finish. A capture failure is
    /// reported through the sources' ends, not here.
    fn stop(self: Box<Self>);
}
