//! KineForge input capture (ARCHITECTURE.md §3, layer 2): one thread per
//! native backend, a wait-free ring per source, sequence-based loss
//! accounting, and the intake that turns captured events into log records.
//! Nothing on the capture path blocks, and every stream is labelled with its
//! layer (L1–L7), units, scale, clock and what may have processed it
//! (DATA_SPECIFICATION.md §3).
//!
//! Wheel input is not captured yet: its unit is unspecified
//! (DATA_SPECIFICATION.md §6.2).

pub mod analysis;
pub mod caps;
pub mod clock;
pub mod evdev_decode;
pub mod hid;
pub mod intake;
pub mod iohid_decode;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(all(feature = "odd-hid", not(target_arch = "wasm32")))]
pub mod odd;
pub mod rawinput_decode;
pub mod ring;
pub mod sink;
pub mod wayland_decode;
#[cfg(target_arch = "wasm32")]
pub mod web;
pub mod web_decode;
#[cfg(windows)]
pub mod windows;
pub mod x11_decode;

pub use caps::{Availability, CaptureError, CaptureInfo, capabilities};
#[cfg(not(target_arch = "wasm32"))]
pub use caps::{Capture, StopHandle};
pub use clock::SessionClock;
pub use intake::Intake;
pub use sink::{CaptureSink, EndReason, SideMsg, SourceTx, capture_sink};
