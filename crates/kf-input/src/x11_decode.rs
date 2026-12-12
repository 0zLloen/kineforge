//! Pure decoding of X Input 2 raw events (research/notes/input.md §2.4): which
//! valuators of a device are X and Y, the motion of one raw event, button
//! codes and server timestamps. No connection, no OS calls; every input comes
//! from the X server and is treated as untrusted.

use kf_core::Nanos;
use kf_core::input::{button, event_flags};

/// One valuator class of an `XIQueryDevice` reply.
#[derive(Clone, Copy, Debug)]
pub struct Valuator {
    pub number: u16,
    /// Atom of the axis label.
    pub label: u32,
    /// Any mode other than Relative.
    pub absolute: bool,
}

/// Atoms of the axis labels of interest.
#[derive(Clone, Copy, Debug)]
pub struct Labels {
    pub rel_x: u32,
    pub rel_y: u32,
    pub abs_x: u32,
    pub abs_y: u32,
}

/// What decoding needs to know about a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    /// Valuator numbers.
    pub x: u16,
    pub y: u16,
    /// Its values are coordinates, never deltas (`os_absolute_pointer`).
    pub absolute: bool,
    /// A virtual device: its events are flagged.
    pub suspect: bool,
}

impl Device {
    /// Finds the X and Y axes by label and mode; `None` for a device without
    /// both (keyboards, scroll-only interfaces, touchscreens).
    pub fn new(valuators: &[Valuator], l: &Labels, suspect: bool) -> Option<Device> {
        let pair = |xs: &[u32], ys: &[u32], absolute| {
            let find = |labels: &[u32]| {
                let mut m = valuators.iter().filter(|v| v.absolute == absolute);
                m.find(|v| labels.contains(&v.label)).map(|v| v.number)
            };
            Some(Device {
                x: find(xs)?,
                y: find(ys)?,
                absolute,
                suspect,
            })
        };
        // A relative device switched to Absolute mode keeps its "Rel" labels.
        pair(&[l.rel_x], &[l.rel_y], false)
            .or_else(|| pair(&[l.abs_x, l.rel_x], &[l.abs_y, l.rel_y], true))
    }
}

/// `dx`, `dy` (units × 1024) and event flags of one `XI_RawMotion`, or `None`
/// if it carries no X or Y value. Only the slave's own copy counts
/// (`deviceid == sourceid`): the server sends a second one for the master.
/// `raw` is `axisvalues_raw` as signed 32.32 fixed point, one value per set
/// bit of `mask`.
pub fn motion(
    dev: &Device,
    deviceid: u16,
    sourceid: u16,
    mask: &[u32],
    raw: impl ExactSizeIterator<Item = i64> + Clone,
) -> Option<(i32, i32, u16)> {
    let set: usize = mask.iter().map(|w| w.count_ones() as usize).sum();
    if deviceid != sourceid || raw.len() != set {
        return None;
    }
    let value = |number: u16| {
        let word = usize::from(number / 32);
        let bit = 1u32 << (number % 32);
        let w = *mask.get(word)?;
        if w & bit == 0 {
            return None;
        }
        let below = mask[..word].iter().map(|w| w.count_ones() as usize);
        raw.clone()
            .nth(below.sum::<usize>() + (w & (bit - 1)).count_ones() as usize)
    };
    let (x, y) = (value(dev.x), value(dev.y));
    if x.is_none() && y.is_none() {
        return None;
    }
    let (dx, clamped_x) = scale(x.unwrap_or(0));
    let (dy, clamped_y) = scale(y.unwrap_or(0));
    let flag = |on, f| if on { f } else { 0 };
    let flags = flag(dev.absolute, event_flags::ABSOLUTE)
        | flag(dev.suspect, event_flags::SUSPECT_INJECTED)
        | flag(clamped_x || clamped_y, event_flags::CLAMPED);
    Some((dx, dy, flags))
}

/// Signed 32.32 fixed point × 1024, rounded to nearest (ties away from zero,
/// so left and right quantise alike); `true` if it had to be clamped.
fn scale(v: i64) -> (i32, bool) {
    let m = ((v.unsigned_abs() + (1 << 21)) >> 22) as i64; // ≤ 2^41
    let s = if v < 0 { -m } else { m };
    let c = s.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    (c as i32, c != s)
}

/// `kf_core::button` code of a raw button's `detail`: X counts 1 left,
/// 2 middle, 3 right, 8 back, 9 forward; 4–7 are scroll emulation (not
/// captured); from 10 on device-specific (10 → 5).
pub fn button_code(detail: u32) -> Option<u8> {
    match detail {
        1 => Some(button::LEFT),
        2 => Some(button::MIDDLE),
        3 => Some(button::RIGHT),
        8 => Some(button::BACK),
        9 => Some(button::FORWARD),
        10.. => u8::try_from(detail - 5).ok(),
        _ => None,
    }
}

/// Unwraps the server's 32-bit millisecond time (wraps every 49.7 days;
/// DATA_SPECIFICATION.md §2.1). One per connection: every device of a server
/// shares its clock. Steps are read as signed, so small steps back are kept.
/// Ceiling: stamps more than 24.8 days apart are ambiguous.
#[derive(Default)]
pub struct ServerTime {
    last_ms: Option<i64>,
}

impl ServerTime {
    /// Nanoseconds since the server's millisecond counter was last zero
    /// before the first stamp.
    pub fn unwrap_ns(&mut self, ms: u32) -> Nanos {
        let v = match self.last_ms {
            None => i64::from(ms),
            Some(l) => l.wrapping_add(i64::from(ms.wrapping_sub(l as u32) as i32)),
        };
        self.last_ms = Some(v);
        Nanos(v.saturating_mul(1_000_000))
    }
}

/// An XTEST device, by name or by its "XTEST Device" property.
pub fn is_xtest(name: &[u8], property: &[u8]) -> bool {
    name.windows(5).any(|w| w == b"XTEST") || property.first().is_some_and(|&b| b != 0)
}

/// The sysfs name (`event7`) in a "Device Node" property (`/dev/input/event7`);
/// anything else is refused, so it is safe as a path component.
pub fn event_node(property: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(property).ok()?.trim_end_matches('\0');
    let name = s.strip_prefix("/dev/input/")?;
    let n = name.strip_prefix("event")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: Labels = Labels {
        rel_x: 100,
        rel_y: 101,
        abs_x: 102,
        abs_y: 103,
    };
    const MOUSE: Device = Device {
        x: 0,
        y: 1,
        absolute: false,
        suspect: false,
    };

    fn valuators(v: &[(u16, u32, bool)]) -> Vec<Valuator> {
        let f = |&(number, label, absolute)| Valuator {
            number,
            label,
            absolute,
        };
        v.iter().map(f).collect()
    }

    /// 32.32 fixed point of `i + num/den`.
    fn fp(i: i64, num: i64, den: i64) -> i64 {
        (i << 32) + (num << 32) / den
    }

    fn decode(dev: &Device, mask: &[u32], raw: &[i64]) -> Option<(i32, i32, u16)> {
        motion(dev, 11, 11, mask, raw.iter().copied())
    }

    #[test]
    fn motion_vectors() {
        // Integer counts are exact × 1024, negative included.
        assert_eq!(
            decode(&MOUSE, &[0b11], &[fp(3, 0, 1), fp(-2, 0, 1)]),
            Some((3072, -2048, 0))
        );
        // One axis only: the other is 0.
        assert_eq!(
            decode(&MOUSE, &[0b01], &[fp(-1, 0, 1)]),
            Some((-1024, 0, 0))
        );
        assert_eq!(
            decode(&MOUSE, &[0b10], &[fp(127, 0, 1)]),
            Some((0, 130_048, 0))
        );
        // Motion with scroll bits set too: X and Y come first.
        assert_eq!(
            decode(&MOUSE, &[0b1111], &[1 << 32, 2 << 32, 15 << 32, 120 << 32]),
            Some((1024, 2048, 0))
        );
        // −1.5 is integral −2, frac 0x8000_0000 on the wire.
        let wire = (-2i64 << 32) | 0x8000_0000;
        assert_eq!(
            decode(&MOUSE, &[0b11], &[wire, fp(0, 1, 2)]),
            Some((-1536, 512, 0))
        );
        // Rounding: 1/3 → 341.33, −1/3 → −341.33; ±1/2048 (a tie) → ±1.
        assert_eq!(
            decode(&MOUSE, &[0b11], &[fp(0, 1, 3), fp(0, -1, 3)]),
            Some((341, -341, 0))
        );
        assert_eq!(
            decode(&MOUSE, &[0b11], &[fp(0, 1, 2048), fp(0, -1, 2048)]),
            Some((1, -1, 0))
        );
    }

    #[test]
    fn only_the_slave_copy_counts() {
        let raw = [1i64 << 32];
        let it = || raw.iter().copied();
        let copies = [(11, 11), (2, 11)]; // slave, then master with sourceid 11
        let n = copies
            .iter()
            .filter(|&&(d, s)| motion(&MOUSE, d, s, &[1], it()).is_some());
        assert_eq!(n.count(), 1);
    }

    #[test]
    fn no_axis_no_motion() {
        // Scroll-only (valuators 2, 3), empty, and no mask at all.
        assert_eq!(decode(&MOUSE, &[0b1100], &[15 << 32, 15 << 32]), None);
        assert_eq!(decode(&MOUSE, &[0], &[]), None);
        assert_eq!(decode(&MOUSE, &[], &[]), None);
        // A value count that disagrees with the mask is never decoded.
        assert_eq!(decode(&MOUSE, &[0b11], &[1 << 32]), None);
        assert_eq!(decode(&MOUSE, &[0b01], &[1 << 32, 1 << 32]), None);
        // An axis set to an explicit 0 is an event.
        assert_eq!(decode(&MOUSE, &[0b01], &[0]), Some((0, 0, 0)));
    }

    #[test]
    fn values_are_indexed_by_set_bits_below() {
        // X = 1, Y = 33: bits 0, 1, 31, 33, 34 set → X is value 1, Y value 3.
        let dev = Device {
            x: 1,
            y: 33,
            ..MOUSE
        };
        let raw: Vec<i64> = (10..15).map(|v: i64| v << 32).collect();
        assert_eq!(
            decode(&dev, &[1 | 1 << 1 | 1 << 31, 1 << 1 | 1 << 2], &raw),
            Some((11 * 1024, 13 * 1024, 0))
        );
    }

    #[test]
    fn clamping_is_flagged() {
        use event_flags::CLAMPED;
        // 2^21 units × 1024 = 2^31: one too many; −2^21 just fits.
        assert_eq!(
            decode(&MOUSE, &[0b11], &[1 << 53, -(1 << 53)]),
            Some((i32::MAX, i32::MIN, CLAMPED))
        );
        assert_eq!(
            decode(&MOUSE, &[0b11], &[0, -(1 << 53)]),
            Some((0, i32::MIN, 0))
        );
        assert_eq!(
            decode(&MOUSE, &[0b11], &[i64::MIN, i64::MAX]),
            Some((i32::MIN, i32::MAX, CLAMPED))
        );
    }

    #[test]
    fn axes_come_from_labels_and_mode() {
        let dev = |v: &[(u16, u32, bool)]| Device::new(&valuators(v), &L, false);
        // A mouse with scroll axes (label 7), listed out of order.
        assert_eq!(
            dev(&[(2, 7, false), (1, 101, false), (0, 100, false)]),
            Some(MOUSE)
        );
        // Swapped numbers follow the labels.
        assert_eq!(
            dev(&[(0, 101, false), (1, 100, false)]),
            Some(Device {
                x: 1,
                y: 0,
                ..MOUSE
            })
        );
        let abs = Device {
            absolute: true,
            ..MOUSE
        };
        assert_eq!(dev(&[(0, 102, true), (1, 103, true)]), Some(abs));
        // A relative device switched to absolute mode is never read as deltas,
        // and neither is one with a single axis switched.
        assert_eq!(dev(&[(0, 100, true), (1, 101, true)]), Some(abs));
        assert_eq!(dev(&[(0, 100, true), (1, 101, false)]), None);
        // Relative valuators that are only labelled absolute, one axis, none.
        assert_eq!(dev(&[(0, 102, false), (1, 103, false)]), None);
        assert_eq!(dev(&[(0, 100, false)]), None);
        assert_eq!(dev(&[]), None);
    }

    #[test]
    fn device_flags_reach_every_motion() {
        use event_flags::{ABSOLUTE, SUSPECT_INJECTED};
        let dev = Device {
            absolute: true,
            suspect: true,
            ..MOUSE
        };
        assert_eq!(
            decode(&dev, &[0b11], &[32767 << 32, 5 << 32]),
            Some((32767 * 1024, 5120, ABSOLUTE | SUSPECT_INJECTED))
        );
    }

    #[test]
    fn button_codes() {
        let got: Vec<_> = (0..=11).map(button_code).collect();
        let (l, m, r) = (Some(0), Some(2), Some(1));
        let n = None;
        assert_eq!(
            got,
            [n, l, m, r, n, n, n, n, Some(3), Some(4), Some(5), Some(6)]
        );
        assert_eq!(button_code(260), Some(255));
        assert_eq!(button_code(261), None);
        assert_eq!(button_code(u32::MAX), None);
    }

    /// Two devices interleaved across the wrap share one unwrapper.
    #[test]
    fn server_time_wraps_once() {
        const W: i64 = 1 << 32;
        let mut t = ServerTime::default();
        let stamps = [
            (u32::MAX - 15, W - 16), // device A
            (u32::MAX, W - 1),       // device B
            (4, W + 4),              // A, wrapped
            (u32::MAX, W - 1),       // B, a step back over the wrap
            (6, W + 6),
            (u32::MAX / 2, W + W / 2 - 1),
            (u32::MAX - 1, 2 * W - 2),
            (0, 2 * W),
        ];
        for (ms, want) in stamps {
            assert_eq!(t.unwrap_ns(ms), Nanos(want * 1_000_000));
        }
        // Adversarial stamps saturate instead of overflowing.
        let mut t = ServerTime::default();
        for i in 0..100_000u32 {
            t.unwrap_ns(i.wrapping_mul(0x7FFF_FFFF));
        }
    }

    #[test]
    fn device_properties() {
        assert!(is_xtest(b"Virtual core XTEST pointer", b""));
        assert!(is_xtest(b"renamed", &[1]));
        assert!(!is_xtest(b"Glorious Series One", &[0]));
        assert!(!is_xtest(b"", b""));
        assert_eq!(event_node(b"/dev/input/event7\0"), Some("event7"));
        assert_eq!(event_node(b"/dev/input/event12"), Some("event12"));
        for bad in [
            &b""[..],
            b"/dev/input/event",
            b"/dev/input/../event7",
            b"/dev/input/event7/../../x",
            b"/dev/input/event7\0x",
            b"/dev/hidraw1",
            b"event7",
            b"\xFF\xFE",
        ] {
            assert_eq!(event_node(bad), None, "{bad:?}");
        }
    }

    /// Arbitrary masks, values and axis numbers against a reference decoder
    /// (seeded; nothing may panic).
    #[test]
    fn fuzz_masks_and_values() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut rng = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut decoded = 0;
        for _ in 0..200_000 {
            let mask: Vec<u32> = (0..rng() % 5)
                .map(|_| (rng() & rng() >> 32 & rng() >> 16) as u32)
                .collect();
            let bits: Vec<u32> = (0..mask.len() as u32 * 32)
                .filter(|b| mask[*b as usize / 32] >> (b % 32) & 1 == 1)
                .collect();
            let miscount = rng() % 8 == 0;
            let n = bits.len() + usize::from(miscount);
            let raw: Vec<i64> = (0..n).map(|_| (rng() as i64) >> (rng() % 64)).collect();
            let axis = |r: u64| {
                if r.is_multiple_of(16) {
                    (r >> 8) as u16
                } else {
                    (r >> 8) as u16 % 170
                }
            };
            let dev = Device {
                x: axis(rng()),
                y: axis(rng()),
                absolute: rng() % 2 == 0,
                suspect: rng() % 2 == 0,
            };
            let got = decode(&dev, &mask, &raw);
            let at = |axis: u16| {
                let i = bits.iter().position(|&b| b == u32::from(axis))?;
                Some(raw[i])
            };
            let (x, y) = (at(dev.x), at(dev.y));
            if miscount || (x.is_none() && y.is_none()) {
                assert_eq!(got, None);
                continue;
            }
            decoded += 1;
            let (dx, dy, flags) = got.expect("an axis is present");
            for (d, v) in [(dx, x), (dy, y)] {
                let v = i128::from(v.unwrap_or(0));
                let err = i128::from(d) * (1 << 22) - v;
                if flags & event_flags::CLAMPED == 0 {
                    assert!(err.abs() <= 1 << 21, "{d} for {v}");
                }
            }
            assert_eq!(flags & event_flags::ABSOLUTE != 0, dev.absolute);
            assert_eq!(flags & event_flags::SUSPECT_INJECTED != 0, dev.suspect);
            button_code(rng() as u32);
        }
        assert!(decoded > 10_000, "{decoded}");
    }
}
