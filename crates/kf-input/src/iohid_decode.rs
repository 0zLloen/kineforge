//! macOS IOHID without the OS calls, compiled and tested on every host: which
//! devices may be opened, the time conversion, the mapping of reports to
//! events and the source declaration (DATA_SPECIFICATION.md §2.1, §3.1, §6.2).
//!
//! **Numbered reports.** An input report callback gets the report ID as an
//! argument (0 when the device does not number its reports), and the buffer of
//! a numbered report starts with the same ID byte, as with Linux hidraw
//! (hidapi relies on it on both). The argument selects the report and the
//! length is checked with the ID byte included, so an OS that stripped it
//! would give counted malformed reports, never shifted counts.

use crate::hid::{MouseReport, decode_report, parse_descriptor};
use crate::sink::SourceTx;
use kf_core::{EvidenceClass, InputLevel, Nanos, ReceiptMeaning, Units, ValueScale};
use kf_telemetry::json::SourceDeclaration;
use serde_json::json;

pub const BACKEND: &str = "IoHidCapture";

/// Generic Desktop keyboard and keypad, as (usage page, usage).
const KEYS: [(i64, i64); 2] = [(1, 6), (1, 7)];

/// `mach_timebase_info`: one tick is `numer`/`denom` ns (1/1 on Intel, 125/3
/// on Apple silicon).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timebase {
    pub numer: u32,
    pub denom: u32,
}

impl Timebase {
    /// AbsoluteTime ticks in ns, rounded down; `None` when it does not fit
    /// (or for a timebase of denominator 0).
    pub fn ns(self, ticks: u64) -> Option<i64> {
        let ns = (u128::from(ticks) * u128::from(self.numer)).checked_div(self.denom.into())?;
        i64::try_from(ns).ok()
    }

    /// One tick in ns, rounded up (a resolution is never understated).
    pub fn resolution_ns(self) -> i64 {
        self.numer.div_ceil(self.denom.max(1)).into()
    }
}

/// The mouse reports of a device that may be opened, or why it may not be.
/// Both its `DeviceUsagePairs` (`None` when they cannot be read) and its report
/// descriptor must be free of keyboards: reading such a device would read
/// keystrokes.
pub fn select(
    usage_pairs: Option<&[(i64, i64)]>,
    descriptor: &[u8],
) -> Result<Vec<MouseReport>, String> {
    let pairs = usage_pairs.ok_or("its usages cannot be read")?;
    let d = parse_descriptor(descriptor).map_err(|e| e.to_string())?;
    if d.has_keyboard() || pairs.iter().any(|p| KEYS.contains(p)) {
        return Err("it also carries a keyboard".into());
    }
    if d.mouse_reports().is_empty() {
        return Err("it has no report with relative X and Y".into());
    }
    Ok(d.mouse_reports().to_vec())
}

/// The mouse reports of one device and its button state.
pub struct Reports {
    reports: Vec<MouseReport>,
    /// Per report: the buttons of the previous one (`None` before the first).
    buttons: Vec<Option<u32>>,
    /// Input reports that were not usable (failed, or of the wrong length).
    pub malformed: u64,
}

impl Reports {
    pub fn new(reports: Vec<MouseReport>) -> Reports {
        Reports {
            buttons: vec![None; reports.len()],
            reports,
            malformed: 0,
        }
    }

    /// Records one report: its motion (zeros included), then the buttons that
    /// changed (DATA_SPECIFICATION.md §6.2).
    pub fn emit(
        &mut self,
        t_ns: Nanos,
        src_ts_ns: Option<Nanos>,
        report_id: u32,
        bytes: &[u8],
        tx: &mut SourceTx,
    ) {
        let of_this_id = |r: &MouseReport| r.report_id.map_or(0, u32::from) == report_id;
        let Some(i) = self.reports.iter().position(of_this_id) else {
            return; // another report of this device, e.g. media keys
        };
        let r = &self.reports[i];
        let Some(m) = decode_report(r, bytes) else {
            self.malformed += 1;
            return;
        };
        tx.motion(t_ns, src_ts_ns, m.dx, m.dy, 0);
        // HID button n (from 1) is button code n − 1 (§6.7).
        if let Some(previous) = self.buttons[i].replace(m.buttons) {
            for b in 0..r.buttons.count as u8 {
                let (was, is) = (previous >> b & 1, m.buttons >> b & 1);
                if was != is {
                    tx.button(t_ns, src_ts_ns, b, is as u8);
                }
            }
        }
    }
}

pub fn declaration(clock_domain: u16) -> SourceDeclaration {
    let rest = [
        ("kind", json!("mouse")),
        // Identity only on opt-in (DATA_SPECIFICATION.md §12).
        ("device", json!(null)),
        ("thread_priority", json!(crate::caps::NORMAL_PRIORITY)),
        // Buttons already held when capture starts give no record: the first
        // report only sets what later ones are compared with.
        ("button_baseline", json!(true)),
    ];
    SourceDeclaration {
        id: 0, // assigned by the sink
        source_rank: None,
        backend: BACKEND.into(),
        input_level: InputLevel::DeviceReport,
        units: Units::Counts,
        value_scale: ValueScale::X1.get(),
        clock_domain,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::Observed,
        processing: Vec::new(),
        rest: rest.map(|(k, v)| (k.into(), v)).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intake, SessionClock, capture_sink};
    use kf_telemetry::Record;

    const MOUSE: &str = include_str!("../tests/fixtures/mouse.hex");
    const COMBO: &str = include_str!("../tests/fixtures/combo_keyboard_mouse.hex");
    const BOOT_KEYBOARD: &str = include_str!("../tests/fixtures/boot_keyboard.hex");

    fn bytes(hex: &str) -> Vec<u8> {
        hex.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn ticks_become_ns() {
        // Apple silicon: 24 MHz, 41 2/3 ns per tick.
        let m1 = Timebase {
            numer: 125,
            denom: 3,
        };
        for (ticks, ns) in [
            (0, 0),
            (1, 41),
            (2, 83),
            (3, 125),
            (24_000_000, 1_000_000_000),
        ] {
            assert_eq!(m1.ns(ticks), Some(ns));
        }
        // The product (2.5e19) does not fit 64 bits, the result does.
        let big = 200_000_000_000_000_000;
        assert_eq!(m1.ns(big), Some(8_333_333_333_333_333_333));
        assert_eq!(m1.ns(u64::MAX), None);
        assert_eq!(m1.resolution_ns(), 42);

        let intel = Timebase { numer: 1, denom: 1 };
        assert_eq!(intel.ns(123_456_789), Some(123_456_789));
        assert_eq!(intel.ns(i64::MAX as u64), Some(i64::MAX));
        assert_eq!(intel.ns(i64::MAX as u64 + 1), None);
        assert_eq!(intel.resolution_ns(), 1);

        assert_eq!(Timebase::default().ns(5), None);
        assert_eq!(Timebase::default().resolution_ns(), 0);
    }

    #[test]
    fn only_mice_without_a_keyboard_are_selected() {
        let mouse = bytes(MOUSE);
        let ok = select(Some(&[(1, 2), (1, 1), (12, 1)]), &mouse).unwrap();
        assert_eq!((ok.len(), ok[0].report_id, ok[0].len_bytes), (1, None, 8));
        // Either the usages or the descriptor is enough to refuse.
        for pairs in [&[(1, 2), (1, 6)], &[(1, 7), (1, 2)]] {
            assert!(select(Some(pairs), &mouse).is_err());
        }
        for descriptor in [COMBO, BOOT_KEYBOARD] {
            assert!(select(Some(&[(1, 2)]), &bytes(descriptor)).is_err());
        }
        // So is not knowing.
        assert!(select(None, &mouse).is_err());
        assert!(select(Some(&[(1, 2)]), &mouse[..mouse.len() - 1]).is_err());
        assert!(select(Some(&[(1, 2)]), &[]).is_err());
    }

    /// (seq, dx, dy) of motions and (seq, button, state) of buttons, after
    /// feeding (report ID, report); and the malformed count. Every record must
    /// carry its report's stamps: t = 100 + n, src = 10 n.
    fn emitted(reports: Vec<MouseReport>, input: &[(u32, &[u8])]) -> (Vec<String>, u64) {
        let (sink, side) = capture_sink(SessionClock::start());
        let mut tx = sink.declare(declaration(3)).unwrap();
        let mut state = Reports::new(reports);
        for (n, (id, bytes)) in (0..).zip(input) {
            state.emit(Nanos(100 + n), Some(Nanos(10 * n)), *id, bytes, &mut tx);
        }
        let mut out = Vec::new();
        Intake::new(side).poll(Nanos(0), &mut |r| {
            let (t, src, text) = match r {
                Record::Motion(m) => {
                    assert_eq!(m.flags, 0);
                    (
                        m.t_ns.0,
                        m.src_ts_ns,
                        format!("{} {} {}", m.seq, m.dx, m.dy),
                    )
                }
                Record::Button(b) => {
                    let text = format!("{} b{}={}", b.seq, b.button, b.state);
                    (b.t_ns.0, b.src_ts_ns, text)
                }
                _ => return,
            };
            assert_eq!(src, Some(Nanos(10 * (t - 100))));
            out.push(text);
        });
        (out, state.malformed)
    }

    /// Motion per report (zeros included), then button changes; the first
    /// report is the baseline; a wrong length is counted, never decoded.
    #[test]
    fn reports_become_records() {
        // Buttons, wheel, X (i16), Y (i16), pan, vendor.
        let held = [0x01, 0, 0x05, 0, 0xFD, 0xFF, 0, 0];
        let rest = [0; 8];
        let right_back = [0x0A, 1, 0xFF, 0xFF, 0x00, 0x80, 0, 1];
        let reports = select(Some(&[(1, 2)]), &bytes(MOUSE)).unwrap();
        let (out, malformed) = emitted(
            reports,
            &[
                (0, &held),
                (0, &rest),
                (0, &right_back),
                (0, &rest[..7]),
                (0, &[0; 9]),
                (0, &[]),
                (0, &right_back),
            ],
        );
        assert_eq!(
            out,
            [
                "0 5 -3",
                "1 0 0",
                "2 b0=0",
                "3 -1 -32768",
                "4 b1=1",
                "5 b3=1",
                "6 -1 -32768"
            ]
        );
        assert_eq!(malformed, 3);
    }

    /// The buffer of a numbered report starts with its ID; a buffer without
    /// it is refused, and other reports of the device are ignored.
    #[test]
    fn numbered_reports() {
        // Only the combo's mouse collection (report 6: buttons, X, Y, wheel)
        // is used here: `select` refuses such a device.
        let d = parse_descriptor(&bytes(COMBO)).unwrap();
        let (out, malformed) = emitted(
            d.mouse_reports().to_vec(),
            &[
                (6, &[6, 0, 1, 0xFE, 0]),
                (3, &[3, 0xE9, 0x00]),
                (6, &[0, 1, 0xFE, 0]),
                (6, &[3, 0, 1, 0xFE, 0]),
                (6, &[6, 1, 0, 0, 0]),
            ],
        );
        assert_eq!(out, ["0 1 -2", "1 0 0", "2 b0=1"]);
        assert_eq!(malformed, 2);
    }

    #[test]
    fn declares_device_reports() {
        let d = declaration(3);
        assert_eq!(d.input_level, InputLevel::DeviceReport);
        assert_eq!((d.units, d.value_scale), (Units::Counts, 1));
        assert_eq!(d.clock_domain, 3);
        assert_eq!(d.rest["device"], json!(null));
        assert_eq!(d.rest["button_baseline"], json!(true));
    }
}
