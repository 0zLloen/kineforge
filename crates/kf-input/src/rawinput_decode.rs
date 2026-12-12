//! Windows Raw Input without the OS calls, compiled and tested on every host:
//! the walk over a `GetRawInputBuffer` result, the mapping of one `RAWMOUSE`
//! packet to events, the filter-driver check and the source declarations
//! (DATA_SPECIFICATION.md §3.1, §6.2; ARCHITECTURE.md §3).
//!
//! Every mouse packet gives one motion record, zero deltas included (a packet
//! with only a button or wheel change is still a report), then its button
//! transitions. Wheel data is not captured. `MOUSE_VIRTUAL_DESKTOP` (which
//! display area an absolute position spans) is not recorded: absolute packets
//! are never applied.

use crate::caps::processing;
use crate::sink::SourceTx;
use kf_core::input::{button, button_state, event_flags};
use kf_core::{EvidenceClass, InputLevel, Nanos, ReceiptMeaning, Units};
use kf_telemetry::json::SourceDeclaration;
use serde_json::json;
use std::collections::BTreeMap;

pub const BACKEND: &str = "RawInputCapture";

/// `RAWINPUTHEADER` on 64-bit Windows: `dwType u32, dwSize u32, hDevice u64,
/// wParam u64`. windows.rs asserts these layouts against windows-sys.
pub const HEADER_SIZE: usize = 24;
/// `RAWMOUSE`: `usFlags u16, pad u16, usButtonFlags u16, usButtonData u16,
/// ulRawButtons u32, lLastX i32, lLastY i32, ulExtraInformation u32`.
pub const MOUSE_SIZE: usize = 24;

pub const RIM_TYPEMOUSE: u32 = 0;
pub const RIM_INPUTSINK: u8 = 1;
/// The only motion bit to test: `MOUSE_MOVE_RELATIVE` is 0, so testing it is
/// always true (winit #2884, TECH_STACK_RESEARCH.md §3.1).
pub const MOUSE_MOVE_ABSOLUTE: u16 = 0x01;

/// (down bit, up bit, button) of `usButtonFlags`. X1/X2 are `RI_MOUSE_BUTTON_4`
/// and `_5`; `usButtonData` only holds wheel deltas.
pub const BUTTONS: [(u16, u16, u8); 5] = [
    (0x0001, 0x0002, button::LEFT),
    (0x0004, 0x0008, button::RIGHT),
    (0x0010, 0x0020, button::MIDDLE),
    (0x0040, 0x0080, button::BACK),
    (0x0100, 0x0200, button::FORWARD),
];

/// `ulExtraInformation` of mouse packets made from pen or touch input
/// ("Distinguishing Pen Input from Mouse and Touch", Microsoft Learn).
const PEN_SIGNATURE: u32 = 0xFF51_5700;
const PEN_SIGNATURE_MASK: u32 = 0xFFFF_FF00;

/// One mouse packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawMouse {
    /// `hDevice`; 0 when the packet came from no device (`SendInput`,
    /// precision touchpad).
    pub device: u64,
    /// Delivered as `RIM_INPUTSINK`.
    pub background: bool,
    pub flags: u16,
    pub button_flags: u16,
    pub x: i32,
    pub y: i32,
    pub extra: u32,
}

impl RawMouse {
    fn parse(header: &[u8; HEADER_SIZE], mouse: &[u8; MOUSE_SIZE]) -> RawMouse {
        let device = u64::from(u32_at(header, 8)) | u64::from(u32_at(header, 12)) << 32;
        RawMouse {
            device,
            // GET_RAWINPUT_CODE_WPARAM: the low byte of wParam.
            background: header[16] == RIM_INPUTSINK,
            flags: u32_at(mouse, 0) as u16,
            button_flags: u32_at(mouse, 4) as u16,
            x: u32_at(mouse, 12) as i32,
            y: u32_at(mouse, 16) as i32,
            extra: u32_at(mouse, 20),
        }
    }

    /// Coordinates, not deltas: these packets go to their own source.
    pub fn absolute(&self) -> bool {
        self.flags & MOUSE_MOVE_ABSOLUTE != 0
    }

    fn suspect_injected(&self) -> bool {
        self.device == 0 || self.extra & PEN_SIGNATURE_MASK == PEN_SIGNATURE
    }

    /// Pushes the packet's motion and then its button transitions, all with
    /// the drain's receipt time. Both bits of one button in one packet leave
    /// their order unknown: down is taken first. A full ring is the sink's
    /// business (the event keeps its seq).
    pub fn emit(&self, t_ns: Nanos, tx: &mut SourceTx) {
        let mut flags = 0;
        let mut state = 0;
        if self.background {
            flags |= event_flags::BACKGROUND;
            state |= button_state::BACKGROUND;
        }
        if self.suspect_injected() {
            flags |= event_flags::SUSPECT_INJECTED;
            state |= button_state::SUSPECT_INJECTED;
        }
        if self.absolute() {
            flags |= event_flags::ABSOLUTE;
        }
        tx.motion(t_ns, None, self.x, self.y, flags);
        for (down, up, button) in BUTTONS {
            if self.button_flags & down != 0 {
                tx.button(t_ns, None, button, state | button_state::DOWN);
            }
            if self.button_flags & up != 0 {
                tx.button(t_ns, None, button, state);
            }
        }
    }
}

fn u32_at(b: &[u8; 24], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Passes the mouse packets among the `count` `RAWINPUT` blocks at the start
/// of `buf` to `each`, in order; other types are skipped. `NEXTRAWINPUTBLOCK`
/// is a C macro: the next block starts `dwSize` bytes on, rounded up to 8
/// (`buf` itself must be 8-aligned, as `GetRawInputBuffer` requires). Stops
/// with an error at the first block that does not fit, or at `each`'s error.
pub fn walk(
    buf: &[u8],
    count: u32,
    mut each: impl FnMut(RawMouse) -> Result<(), String>,
) -> Result<(), String> {
    let mut rest = buf;
    for i in 0..count {
        let bad = || format!("raw input block {i} of {count} does not fit its buffer");
        let header = rest.first_chunk::<HEADER_SIZE>().ok_or_else(bad)?;
        let size = usize::try_from(u32_at(header, 4)).map_err(|_| bad())?;
        let body = rest
            .get(..size)
            .and_then(|b| b.get(HEADER_SIZE..))
            .ok_or_else(bad)?;
        if u32_at(header, 0) == RIM_TYPEMOUSE {
            let mouse = body.first_chunk::<MOUSE_SIZE>().ok_or_else(bad)?;
            each(RawMouse::parse(header, mouse))?;
        }
        // `size` ≤ rest.len(), so rounding cannot overflow; the last block's
        // padding may lie past the end.
        rest = rest.get(size.next_multiple_of(8)..).unwrap_or(&[]);
    }
    Ok(())
}

/// The filter-driver lists found for a device, by name; `None` = not read.
pub type Filters = BTreeMap<&'static str, Option<Vec<String>>>;

pub const CLASS_UPPER: &str = "mouse_class_upper";
pub const CLASS_LOWER: &str = "mouse_class_lower";
pub const DEVICE_UPPER: &str = "device_upper";
pub const DEVICE_LOWER: &str = "device_lower";

/// The registry key of a Raw Input device (`RIDI_DEVICENAME`, such as
/// `\\?\HID#VID_046D&PID_C53F#8&1a2b&0&0000#{378de44c-…}`) below
/// `HKEY_LOCAL_MACHINE`; `None` for a name of any other form.
pub fn device_key(name: &str) -> Option<String> {
    let path = name
        .strip_prefix(r"\\?\")
        .or_else(|| name.strip_prefix(r"\??\"))?;
    let parts: Vec<&str> = path.split('#').collect();
    let [enumerator, device, instance, _interface] = parts[..] else {
        return None;
    };
    [enumerator, device, instance]
        .iter()
        .all(|p| !p.is_empty() && !p.contains(['\\', '/', '\0']))
        .then(|| format!(r"SYSTEM\CurrentControlSet\Enum\{enumerator}\{device}\{instance}"))
}

/// The strings of a `REG_MULTI_SZ`. Anything after an embedded empty string is
/// kept too: an unexpected entry must not hide behind one.
pub fn multi_sz(words: &[u16]) -> Vec<String> {
    words
        .split(|&w| w == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Whether a filter driver may sit in the mouse's stack: true unless all four
/// lists were read, the class list names `mouclass` and no list names
/// anything else. Exactly which filters Windows installs by default is
/// unverified (research/notes/input.md §1), so anything unknown counts.
pub fn filter_suspected(f: &Filters) -> bool {
    let lists = [CLASS_UPPER, CLASS_LOWER, DEVICE_UPPER, DEVICE_LOWER];
    let read = |k| f.get(k).and_then(|l| l.as_ref());
    let is_mouclass = |n: &String| n.eq_ignore_ascii_case("mouclass");
    let clean = lists
        .iter()
        .all(|k| read(*k).is_some_and(|l| l.iter().all(is_mouclass)))
        && read(CLASS_UPPER).is_some_and(|l| !l.is_empty());
    !clean
}

/// Facts about the capture thread and system, the same for every source.
#[derive(Clone, Copy, Debug)]
pub struct Host {
    /// As read back with `GetThreadPriority`.
    pub thread_priority: i32,
    /// `SM_REMOTESESSION`.
    pub remote_session: bool,
    /// Ticks per second of the counter behind `t_ns`.
    pub qpc_frequency_hz: i64,
}

/// The declaration of a device's relative or absolute source.
/// `os_raw_counts` needs a real device, a clean [`Filters`] probe and a local
/// session (in a remote one the mouse's stack is on another machine, where
/// nothing can be read). `background_throttled` is always present: the
/// registration is `RIDEV_INPUTSINK`, and Windows 11 coalesces background
/// delivery; the packets concerned carry the `BACKGROUND` flag.
pub fn declaration(
    device: u64,
    absolute: bool,
    filters: &Filters,
    host: &Host,
) -> SourceDeclaration {
    let suspected = device == 0 || host.remote_session || filter_suspected(filters);
    let (input_level, units) = if absolute {
        (InputLevel::OsAbsolutePointer, Units::Abs65535)
    } else if suspected {
        (InputLevel::OsUnaccelerated, Units::OsUnits)
    } else {
        (InputLevel::OsRawCounts, Units::Counts)
    };
    let mut flags = vec![processing::BACKGROUND_THROTTLED.to_owned()];
    if suspected {
        flags.push(processing::FILTER_DRIVER_SUSPECTED.to_owned());
    }
    let thread_priority = match host.thread_priority {
        15 => "time_critical".to_owned(),
        0 => "normal".to_owned(),
        p => format!("win32:{p}"),
    };
    let rest = [
        ("kind", json!("mouse")),
        ("device", json!(null)),
        ("thread_priority", json!(thread_priority)),
        (
            "os_config",
            json!({
                "filter_drivers": filters,
                "remote_session": host.remote_session,
                "qpc_frequency_hz": host.qpc_frequency_hz,
            }),
        ),
    ];
    SourceDeclaration {
        id: 0,
        source_rank: None,
        backend: BACKEND.into(),
        input_level,
        units,
        value_scale: 1,
        clock_domain: 0,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::Observed,
        processing: flags,
        rest: rest.map(|(k, v)| (k.to_owned(), v)).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intake, SessionClock, capture_sink};
    use kf_telemetry::Record;

    /// hDevice 0x0000_0001_0002_0003, background, left down + X2 up + wheel,
    /// dx −3, dy +258, pen signature. Every byte is written by hand.
    #[rustfmt::skip]
    const MOUSE_BLOCK: [u8; 48] = [
        0, 0, 0, 0,  48, 0, 0, 0,  3, 0, 2, 0, 1, 0, 0, 0,  1, 0, 0, 0, 0, 0, 0, 0,
        0x00, 0x00, 0xEE, 0xEE,  0x01, 0x06,  0x88, 0xFF,  0xAA, 0xAA, 0xAA, 0xAA,
        0xFD, 0xFF, 0xFF, 0xFF,  0x02, 0x01, 0, 0,  0x80, 0x57, 0x51, 0xFF,
    ];
    const MOUSE: RawMouse = RawMouse {
        device: 0x1_0002_0003,
        background: true,
        flags: 0,
        button_flags: 0x0601,
        x: -3,
        y: 258,
        extra: 0xFF51_5780,
    };

    /// A block of another type (keyboard 1, HID 2) with `size` bytes, padded
    /// to the next block.
    fn other_block(kind: u8, size: u8) -> Vec<u8> {
        let mut b = vec![0x5A; usize::from(size).next_multiple_of(8)];
        b[..8].copy_from_slice(&[kind, 0, 0, 0, size, 0, 0, 0]);
        b
    }

    fn collect(buf: &[u8], count: u32) -> (Vec<RawMouse>, Result<(), String>) {
        let mut v = Vec::new();
        let r = walk(buf, count, |m| {
            v.push(m);
            Ok(())
        });
        (v, r)
    }

    #[test]
    fn walks_mixed_blocks() {
        let mut buf = MOUSE_BLOCK.to_vec();
        buf.extend(other_block(1, 40));
        buf.extend(other_block(2, 37)); // next block at 40, not 37
        buf.extend(MOUSE_BLOCK);
        buf.extend([0xFF; 64]); // the unused end of the buffer
        assert_eq!(collect(&buf, 4), (vec![MOUSE, MOUSE], Ok(())));
        assert_eq!(collect(&buf, 1), (vec![MOUSE], Ok(())));
        assert_eq!(collect(&[], 0), (vec![], Ok(())));
        // A larger RAWMOUSE (a later Windows) is stepped over by dwSize.
        let mut wide = MOUSE_BLOCK.to_vec();
        wide[4] = 52;
        wide.extend([0; 8]);
        wide.extend(MOUSE_BLOCK);
        assert_eq!(collect(&wide, 2), (vec![MOUSE, MOUSE], Ok(())));
        // The last block's padding need not be inside the buffer.
        assert_eq!(collect(&other_block(2, 37)[..37], 1), (vec![], Ok(())));
        // An error of the consumer stops the walk.
        let mut n = 0;
        let r = walk(&buf, 4, |_| {
            n += 1;
            Err("stop".into())
        });
        assert_eq!((n, r), (1, Err("stop".into())));
    }

    #[test]
    fn truncated_buffers_are_errors() {
        let two = [MOUSE_BLOCK, MOUSE_BLOCK].concat();
        for len in 0..two.len() {
            let (got, r) = collect(&two[..len], 2);
            assert_eq!(got, vec![MOUSE; len / 48], "{len}");
            assert!(r.is_err(), "{len}");
        }
        assert!(
            collect(&two, 3).1.is_err(),
            "more blocks claimed than present"
        );
        // dwSize: zero, below the header, below RAWMOUSE, past the end, huge.
        for size in [0, 1, 23, 24, 47, 97, u32::MAX] {
            let mut b = two.clone();
            b[4..8].copy_from_slice(&size.to_le_bytes());
            let (got, r) = collect(&b, 2);
            assert_eq!(got, vec![], "{size}");
            assert!(r.is_err(), "{size}");
        }
        // The smallest legal block of another type has no body.
        assert_eq!(collect(&other_block(2, 24), 1), (vec![], Ok(())));
    }

    /// xorshift64.
    fn rng() -> impl FnMut() -> u64 {
        let mut s = 0x5eed_0001_u64;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    /// Random and mutated buffers: no panic, no endless loop, never more
    /// packets than blocks fit.
    #[test]
    fn fuzz_walk() {
        let mut next = rng();
        let (mut ok, mut err) = (0u32, 0u32);
        for round in 0..200_000u32 {
            let mut buf = vec![0u8; (next() % 400) as usize];
            if round % 2 == 0 {
                buf.fill_with(|| next() as u8);
            } else {
                for (d, s) in buf.iter_mut().zip(MOUSE_BLOCK.iter().cycle()) {
                    *d = *s;
                }
                for _ in 0..next() % 4 {
                    let n = buf.len().max(1) as u64;
                    if let Some(b) = buf.get_mut((next() % n) as usize) {
                        *b = next() as u8;
                    }
                }
            }
            let count = if next().is_multiple_of(16) {
                u32::MAX
            } else {
                (next() % 10) as u32
            };
            let (got, r) = collect(&buf, count);
            assert!(got.len() <= buf.len() / 48 && got.len() as u64 <= u64::from(count));
            *(if r.is_ok() { &mut ok } else { &mut err }) += 1;
        }
        assert!(ok > 1000 && err > 1000, "{ok} {err}");
    }

    /// The records of `packets` pushed to one source.
    fn records(packets: &[RawMouse]) -> Vec<Record> {
        let (sink, rx) = capture_sink(SessionClock::start());
        let mut tx = sink
            .declare(declaration(
                1,
                false,
                &clean(),
                &Host {
                    thread_priority: 15,
                    remote_session: false,
                    qpc_frequency_hz: 10_000_000,
                },
            ))
            .unwrap();
        for p in packets {
            p.emit(Nanos(77), &mut tx);
        }
        let mut out = Vec::new();
        Intake::new(rx).poll(Nanos(99), &mut |r| out.push(r));
        assert!(matches!(out.remove(0), Record::Json { .. }));
        out
    }

    /// (x, y, flags) of motions and (button, state) of buttons, seq order.
    #[derive(Debug, PartialEq)]
    enum Got {
        M(i32, i32, u16),
        B(u8, u8),
    }

    fn got(packets: &[RawMouse]) -> Vec<Got> {
        records(packets)
            .into_iter()
            .enumerate()
            .map(|(i, r)| match r {
                Record::Motion(m) => {
                    assert_eq!(
                        (m.t_ns, m.src_ts_ns, m.seq),
                        (Nanos(77), None, i as u32),
                        "{m:?}"
                    );
                    Got::M(m.dx, m.dy, m.flags)
                }
                Record::Button(b) => {
                    assert_eq!(
                        (b.t_ns, b.src_ts_ns, b.seq),
                        (Nanos(77), None, i as u32),
                        "{b:?}"
                    );
                    Got::B(b.button, b.state)
                }
                r => panic!("{r:?}"),
            })
            .collect()
    }

    fn packet(flags: u16, button_flags: u16, x: i32, y: i32) -> RawMouse {
        RawMouse {
            device: 5,
            background: false,
            flags,
            button_flags,
            x,
            y,
            extra: 0,
        }
    }

    #[test]
    fn packets_map_to_motion_then_buttons() {
        use Got::{B, M};
        assert_eq!(
            got(&[MOUSE]),
            [M(-3, 258, 2 | 8), B(0, 1 | 2 | 4), B(4, 2 | 4)]
        );
        assert_eq!(
            got(&[packet(0, 0, i32::MIN, i32::MAX)]),
            [M(i32::MIN, i32::MAX, 0)]
        );
        // Not MOUSE_MOVE_ABSOLUTE: virtual desktop, attributes, no-coalesce.
        assert_eq!(got(&[packet(0x0E, 0, 1, -1)]), [M(1, -1, 0)]);
        // Wheel only: a report, but no wheel record.
        assert_eq!(got(&[packet(0, 0x0C00, 0, 0)]), [M(0, 0, 0)]);
        // All ten button bits: down before up, left/right/middle/X1/X2.
        let all: Vec<Got> = std::iter::once(M(0, 0, 0))
            .chain((0..5).flat_map(|b| [B(b, 1), B(b, 0)]))
            .collect();
        assert_eq!(got(&[packet(0, 0x03FF, 0, 0)]), all);
        for (bit, b, state) in [
            (0x0001, 0, 1),
            (0x0002, 0, 0),
            (0x0004, 1, 1),
            (0x0008, 1, 0),
            (0x0010, 2, 1),
            (0x0020, 2, 0),
            (0x0040, 3, 1),
            (0x0080, 3, 0),
            (0x0100, 4, 1),
            (0x0200, 4, 0),
        ] {
            assert_eq!(got(&[packet(0, bit, 7, 0)]), [M(7, 0, 0), B(b, state)]);
        }
        // Absolute position (with a button), and two packets in a row.
        let abs = packet(0x03, 0x0001, 65_535, 32_768);
        assert!(abs.absolute() && !packet(0x02, 0, 0, 0).absolute());
        assert_eq!(
            got(&[abs, packet(0, 0, 1, 2)]),
            [M(65_535, 32_768, 4), B(0, 1), M(1, 2, 0)]
        );
        // No device.
        let injected = RawMouse {
            device: 0,
            ..packet(0, 0x0002, 4, 4)
        };
        assert_eq!(got(&[injected]), [M(4, 4, 8), B(0, 4)]);
        // The low byte of the pen signature varies; other values do not match.
        for (extra, flags) in [
            (0xFF51_5700, 8),
            (0xFF51_57FF, 8),
            (0xFF51_5600, 0),
            (0x5157_00FF, 0),
        ] {
            let p = RawMouse {
                extra,
                ..packet(0, 0, 1, 1)
            };
            assert_eq!(got(&[p]), [M(1, 1, flags)], "{extra:#x}");
        }
    }

    fn clean() -> Filters {
        Filters::from([
            (CLASS_UPPER, Some(vec!["mouclass".into()])),
            (CLASS_LOWER, Some(vec![])),
            (DEVICE_UPPER, Some(vec![])),
            (DEVICE_LOWER, Some(vec![])),
        ])
    }

    #[test]
    fn filter_lists() {
        assert!(!filter_suspected(&clean()));
        let with = |k, v: Option<&[&str]>| {
            let mut f = clean();
            f.insert(k, v.map(|l| l.iter().map(|s| s.to_string()).collect()));
            filter_suspected(&f)
        };
        assert!(!with(CLASS_UPPER, Some(&["MouClass"])));
        assert!(!with(DEVICE_UPPER, Some(&["mouclass"])));
        assert!(with(CLASS_UPPER, Some(&["rawaccel", "mouclass"])));
        assert!(
            with(CLASS_UPPER, Some(&[])),
            "no mouclass: not a layout we know"
        );
        for k in [CLASS_UPPER, CLASS_LOWER, DEVICE_UPPER, DEVICE_LOWER] {
            assert!(with(k, None), "{k} not read");
            assert!(with(k, Some(&["mouclass2"])), "{k}");
            let mut f = clean();
            f.remove(k);
            assert!(filter_suspected(&f), "{k} missing");
        }
        assert!(filter_suspected(&Filters::new()));
    }

    #[test]
    fn declarations_claim_counts_only_when_clean() {
        let host = Host {
            thread_priority: 15,
            remote_session: false,
            qpc_frequency_hz: 10_000_000,
        };
        let d = declaration(5, false, &clean(), &host);
        assert_eq!(
            (d.input_level, d.units, d.value_scale, d.clock_domain),
            (InputLevel::OsRawCounts, Units::Counts, 1, 0)
        );
        assert_eq!(d.processing, ["background_throttled"]);
        assert_eq!(
            serde_json::to_value(&d).unwrap(),
            json!({
                "id": 0, "backend": "RawInputCapture", "input_level": "os_raw_counts",
                "units": "counts", "value_scale": 1, "clock_domain": 0,
                "receipt_meaning": "app_dequeue", "evidence_class": "observed",
                "processing": ["background_throttled"],
                "kind": "mouse", "device": null, "thread_priority": "time_critical",
                "os_config": {
                    "filter_drivers": {
                        "mouse_class_upper": ["mouclass"], "mouse_class_lower": [],
                        "device_upper": [], "device_lower": []
                    },
                    "remote_session": false, "qpc_frequency_hz": 10_000_000
                }
            })
        );
        let mut filtered = clean();
        filtered.insert(CLASS_UPPER, Some(vec!["rawaccel".into()]));
        let remote = Host {
            remote_session: true,
            thread_priority: 2,
            ..host
        };
        for (device, filters, host) in [
            (0, &clean(), &host),
            (5, &filtered, &host),
            (5, &Filters::new(), &host),
            (5, &clean(), &remote),
        ] {
            let d = declaration(device, false, filters, host);
            assert_eq!(
                (d.input_level, d.units),
                (InputLevel::OsUnaccelerated, Units::OsUnits)
            );
            assert_eq!(
                d.processing,
                ["background_throttled", "filter_driver_suspected"]
            );
            let a = declaration(device, true, filters, host);
            assert_eq!(
                (a.input_level, a.units),
                (InputLevel::OsAbsolutePointer, Units::Abs65535)
            );
        }
        let d = declaration(5, true, &clean(), &remote);
        assert_eq!(d.rest["thread_priority"], "win32:2");
        assert_eq!(d.rest["os_config"]["remote_session"], true);
    }

    #[test]
    fn device_names_and_multi_sz() {
        let key = r"SYSTEM\CurrentControlSet\Enum\HID\VID_046D&PID_C53F&MI_01&Col01\9&1a2b&0&0000";
        for prefix in [r"\\?\", r"\??\"] {
            let name = format!(
                "{prefix}HID#VID_046D&PID_C53F&MI_01&Col01#9&1a2b&0&0000#{{378de44c-56ef-11d1-bc8c-00a0c91405dd}}"
            );
            assert_eq!(device_key(&name).as_deref(), Some(key));
        }
        for bad in [
            "",
            r"\\?\",
            r"\\?\HID#A#B",
            r"\\?\HID#A#B#{x}#C",
            r"\\?\##B#{x}",
            r"\\?\HID#..\A#B#{x}",
            r"HID#A#B#{x}",
        ] {
            assert_eq!(device_key(bad), None, "{bad}");
        }
        let words = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(multi_sz(&words("mouclass\0\0")), ["mouclass"]);
        assert_eq!(multi_sz(&words("a\0b")), ["a", "b"]); // unterminated
        assert_eq!(
            multi_sz(&words("mouclass\0\0hidden\0")),
            ["mouclass", "hidden"]
        );
        assert_eq!(multi_sz(&words("\0\0")), Vec::<String>::new());
        // Invalid UTF-16 still gives an entry, which is not mouclass.
        assert_eq!(multi_sz(&[0xD800, 0]), ["\u{FFFD}"]);
    }

    /// Random device names and registry data: a key always has exactly
    /// six non-empty components, and no entry is lost or empty.
    #[test]
    fn fuzz_device_names_and_multi_sz() {
        let mut next = rng();
        let alphabet: Vec<u16> = "##&aH\\0{é/\0".encode_utf16().chain([0xD800]).collect();
        let mut keys = 0;
        for _ in 0..100_000 {
            let words: Vec<u16> = (0..next() % 12)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let name = format!(r"\\?\{}", String::from_utf16_lossy(&words));
            if let Some(k) = device_key(&name) {
                keys += 1;
                let parts: Vec<&str> = k.split('\\').collect();
                assert_eq!(parts.len(), 6, "{k}");
                assert!(parts.iter().all(|p| !p.is_empty()), "{k}");
            }
            let list = multi_sz(&words);
            assert!(list.iter().all(|s| !s.is_empty()));
            assert_eq!(list.is_empty(), words.iter().all(|&w| w == 0));
        }
        assert!(keys > 100, "{keys}");
    }
}
