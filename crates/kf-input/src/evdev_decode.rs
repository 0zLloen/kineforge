//! Linux evdev without the OS calls: which devices may be opened at all, and
//! the decoder of the `struct input_event` stream (research/notes/input.md
//! §2.1; kernel `include/uapi/linux/input.h`, `Documentation/input/event-codes.rst`).
//!
//! The layout parsed is the 64-bit one (two i64 of time, u16 type, u16 code,
//! i32 value); the backend refuses to run on a 32-bit target.

use kf_core::Nanos;

/// `sizeof(struct input_event)` on 64-bit Linux.
pub const EVENT_SIZE: usize = 24;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
/// `BTN_MOUSE` = `BTN_LEFT`: hid-input reports button n (from 0) of a mouse
/// collection as `BTN_MOUSE + n`, with no limit at `BTN_TASK`.
const BTN_MOUSE: u16 = 0x110;
/// The only key codes a device may have to be captured: the button blocks from
/// `BTN_MISC` to `BTN_WHEEL`. Anything else could carry keystrokes.
const KEYS_ALLOWED: std::ops::RangeInclusive<u16> = 0x100..=0x15f;

/// Button transitions kept for one packet; a real report has a few.
const MAX_BUTTONS: usize = 64;

/// What one evdev packet (everything up to a `SYN_REPORT`) holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The packet held `REL_X` or `REL_Y`. The kernel drops zero-valued axes,
    /// so an absent axis is 0.
    Motion {
        src_ts_ns: Option<Nanos>,
        dx: i32,
        dy: i32,
        /// The packet repeated an axis until the sum left i32.
        clamped: bool,
    },
    /// A button transition; follows the packet's motion.
    Button {
        src_ts_ns: Option<Nanos>,
        /// A `kf_core::button` code; 5 and above are device-specific.
        button: u8,
        down: bool,
    },
    /// The kernel dropped an unknown number of events before the next ones.
    Dropped,
}

/// Decodes the byte stream of one device; holds the packet in progress.
#[derive(Debug, Default)]
pub struct Decoder {
    dx: i64,
    dy: i64,
    moved: bool,
    buttons: Vec<(u8, bool)>,
    /// After `SYN_DROPPED`: everything up to the next `SYN_REPORT` belongs to
    /// a torn packet.
    dropping: bool,
}

impl Decoder {
    /// Decodes what one `read` returned. `false` when the bytes end inside a
    /// struct (the kernel never does that): the stream cannot be trusted.
    #[must_use]
    pub fn feed(&mut self, bytes: &[u8], mut out: impl FnMut(Event)) -> bool {
        let (events, rest) = bytes.as_chunks::<EVENT_SIZE>();
        for e in events {
            self.event(e, &mut out);
        }
        rest.is_empty()
    }

    fn event(&mut self, e: &[u8; EVENT_SIZE], out: &mut impl FnMut(Event)) {
        let code = u16::from_ne_bytes(array(e, 18));
        let value = i32::from_ne_bytes(array(e, 20));
        match (u16::from_ne_bytes(array(e, 16)), code) {
            (EV_SYN, SYN_DROPPED) => self.drop_packet(out),
            (EV_SYN, SYN_REPORT) => {
                if !self.dropping {
                    self.flush(stamp(e), out);
                }
                *self = Decoder {
                    buttons: std::mem::take(&mut self.buttons),
                    ..Decoder::default()
                };
            }
            _ if self.dropping => {}
            (EV_REL, REL_X) => {
                self.dx = self.dx.saturating_add(value.into());
                self.moved = true;
            }
            (EV_REL, REL_Y) => {
                self.dy = self.dy.saturating_add(value.into());
                self.moved = true;
            }
            // 2 is autorepeat, not a transition.
            (EV_KEY, BTN_MOUSE..) if KEYS_ALLOWED.contains(&code) && (0..=1).contains(&value) => {
                if self.buttons.len() == MAX_BUTTONS {
                    self.drop_packet(out);
                } else {
                    self.buttons.push(((code - BTN_MOUSE) as u8, value == 1));
                }
            }
            // Wheel, other axes and keys, scan codes: not captured.
            _ => {}
        }
    }

    fn flush(&mut self, src_ts_ns: Option<Nanos>, out: &mut impl FnMut(Event)) {
        if self.moved {
            let narrow = |v: i64| v.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
            let (dx, dy) = (narrow(self.dx), narrow(self.dy));
            out(Event::Motion {
                src_ts_ns,
                dx,
                dy,
                clamped: (i64::from(dx), i64::from(dy)) != (self.dx, self.dy),
            });
        }
        for (button, down) in self.buttons.drain(..) {
            out(Event::Button {
                src_ts_ns,
                button,
                down,
            });
        }
    }

    /// Forgets the packet in progress and skips the rest of it.
    fn drop_packet(&mut self, out: &mut impl FnMut(Event)) {
        self.buttons.clear();
        if !self.dropping {
            self.dropping = true;
            out(Event::Dropped);
        }
    }
}

/// `tv_sec` and `tv_usec` in ns, on whatever clock the fd uses. `None` when
/// they do not fit (no kernel stamp does that).
fn stamp(e: &[u8; EVENT_SIZE]) -> Option<Nanos> {
    let sec = i64::from_ne_bytes(array(e, 0));
    let usec = i64::from_ne_bytes(array(e, 8));
    sec.checked_mul(1_000_000_000)?
        .checked_add(usec.checked_mul(1_000)?)
        .map(Nanos)
}

fn array<const N: usize>(e: &[u8; EVENT_SIZE], at: usize) -> [u8; N] {
    e[at..at + N].try_into().expect("slice of N bytes")
}

/// Whether a device with these sysfs capabilities (the text of
/// `capabilities/rel` and `capabilities/key`) is a mouse and nothing else: it
/// has X, Y and a left button, and no key that is not a button. Text that does
/// not parse is not a mouse.
pub fn is_plain_mouse(rel: &str, key: &str) -> bool {
    let (Some(rel), Some(key)) = (bitmap(rel), bitmap(key)) else {
        return false;
    };
    let has = |bits: &[u64], n: u16| {
        bits.get(usize::from(n / 64))
            .is_some_and(|w| w >> (n % 64) & 1 == 1)
    };
    has(&rel, REL_X)
        && has(&rel, REL_Y)
        && has(&key, BTN_MOUSE)
        && (0..key.len() * 64).all(|n| {
            key[n / 64] >> (n % 64) & 1 == 0
                || u16::try_from(n).is_ok_and(|n| KEYS_ALLOWED.contains(&n))
        })
}

/// The kernel prints a bitmap as hexadecimal 64-bit words, most significant
/// first, without leading zero words (`input_print_bitmap`).
fn bitmap(text: &str) -> Option<Vec<u64>> {
    text.split_ascii_whitespace()
        .rev()
        .map(|w| u64::from_str_radix(w, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BTN_SIDE: u16 = 0x113;
    const BTN_EXTRA: u16 = 0x114;
    const BTN_FORWARD: u16 = 0x115;
    const BTN_TASK: u16 = 0x117;
    const REL_WHEEL: u16 = 0x08;
    const EV_MSC: u16 = 0x04;

    /// One struct at 5 s + `usec` µs.
    fn ev(usec: i64, ty: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
        raw(5, usec, ty, code, value)
    }

    fn raw(sec: i64, usec: i64, ty: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
        let mut b = [0; EVENT_SIZE];
        b[..8].copy_from_slice(&sec.to_ne_bytes());
        b[8..16].copy_from_slice(&usec.to_ne_bytes());
        b[16..18].copy_from_slice(&ty.to_ne_bytes());
        b[18..20].copy_from_slice(&code.to_ne_bytes());
        b[20..].copy_from_slice(&value.to_ne_bytes());
        b
    }

    fn decode_with(d: &mut Decoder, bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        assert_eq!(
            d.feed(bytes, |e| out.push(e)),
            bytes.len().is_multiple_of(EVENT_SIZE)
        );
        out
    }

    fn decode(events: &[[u8; EVENT_SIZE]]) -> Vec<Event> {
        decode_with(&mut Decoder::default(), events.as_flattened())
    }

    fn motion(usec: i64, dx: i32, dy: i32) -> Event {
        Event::Motion {
            src_ts_ns: Some(Nanos(5_000_000_000 + usec * 1_000)),
            dx,
            dy,
            clamped: false,
        }
    }

    fn button(usec: i64, button: u8, down: bool) -> Event {
        Event::Button {
            src_ts_ns: Some(Nanos(5_000_000_000 + usec * 1_000)),
            button,
            down,
        }
    }

    /// Byte for byte as a little-endian kernel writes it: 2 s + 3 µs, REL_X −2.
    #[test]
    #[cfg(target_endian = "little")]
    fn literal_bytes() {
        #[rustfmt::skip]
        let bytes = [
            2, 0, 0, 0, 0, 0, 0, 0,  3, 0, 0, 0, 0, 0, 0, 0,  2, 0, 0, 0,  0xFE, 0xFF, 0xFF, 0xFF,
            2, 0, 0, 0, 0, 0, 0, 0,  3, 0, 0, 0, 0, 0, 0, 0,  0, 0, 0, 0,  0, 0, 0, 0,
        ];
        assert_eq!(
            decode_with(&mut Decoder::default(), &bytes),
            [Event::Motion {
                src_ts_ns: Some(Nanos(2_000_003_000)),
                dx: -2,
                dy: 0,
                clamped: false
            }]
        );
    }

    #[test]
    fn one_motion_per_packet() {
        assert_eq!(
            decode(&[
                ev(0, EV_REL, REL_X, 3),
                ev(0, EV_REL, REL_Y, -4),
                ev(0, EV_SYN, SYN_REPORT, 0),
                // Zero axes are absent from the stream.
                ev(1000, EV_REL, REL_Y, 7),
                ev(1000, EV_SYN, SYN_REPORT, 0),
                ev(2125, EV_REL, REL_X, -32768),
                ev(2125, EV_SYN, SYN_REPORT, 0),
                // Nothing of ours: no event.
                ev(3000, EV_REL, REL_WHEEL, 1),
                ev(3000, EV_SYN, SYN_REPORT, 0),
                ev(3500, EV_SYN, SYN_REPORT, 0),
                // The wheel does not leak into the next packet's motion.
                ev(4000, EV_REL, REL_WHEEL, -1),
                ev(4000, EV_REL, REL_X, 1),
                ev(4000, EV_SYN, SYN_REPORT, 0),
            ]),
            [
                motion(0, 3, -4),
                motion(1000, 0, 7),
                motion(2125, -32768, 0),
                motion(4000, 1, 0),
            ]
        );
    }

    #[test]
    fn buttons_follow_motion() {
        assert_eq!(
            decode(&[
                // hid-input reports buttons before axes (with MSC_SCAN).
                ev(0, EV_MSC, 4, 0x90001),
                ev(0, EV_KEY, BTN_LEFT, 1),
                ev(0, EV_KEY, BTN_RIGHT, 1),
                ev(0, EV_REL, REL_X, 2),
                ev(0, EV_SYN, SYN_REPORT, 0),
                ev(1, EV_KEY, BTN_LEFT, 0),
                ev(1, EV_SYN, SYN_REPORT, 0),
                ev(2, EV_KEY, BTN_MIDDLE, 1),
                ev(2, EV_KEY, BTN_SIDE, 1),
                ev(2, EV_KEY, BTN_EXTRA, 1),
                ev(2, EV_KEY, BTN_FORWARD, 1),
                ev(2, EV_KEY, BTN_TASK, 1),
                // The 9th button of a mouse collection, and the last allowed code.
                ev(2, EV_KEY, 0x118, 1),
                ev(2, EV_KEY, 0x15f, 1),
                ev(2, EV_SYN, SYN_REPORT, 0),
                // Autorepeat, a keyboard key, BTN_MISC and a code past the range.
                ev(3, EV_KEY, BTN_LEFT, 2),
                ev(3, EV_KEY, 30, 1),
                ev(3, EV_KEY, 0x100, 1),
                ev(3, EV_KEY, 0x160, 1),
                ev(3, EV_SYN, SYN_REPORT, 0),
            ]),
            [
                motion(0, 2, 0),
                button(0, 0, true),
                button(0, 1, true),
                button(1, 0, false),
                button(2, 2, true),
                button(2, 3, true),
                button(2, 4, true),
                button(2, 5, true),
                button(2, 7, true),
                button(2, 8, true),
                button(2, 0x4f, true),
            ]
        );
    }

    #[test]
    fn syn_dropped_discards_up_to_the_next_report() {
        // Overflow while a packet was being read: its start is in our buffer,
        // the kernel queue restarts mid-packet.
        assert_eq!(
            decode(&[
                ev(0, EV_REL, REL_X, 100),
                ev(0, EV_KEY, BTN_LEFT, 1),
                ev(9, EV_SYN, SYN_DROPPED, 0),
                ev(9, EV_REL, REL_Y, 100),
                ev(9, EV_KEY, BTN_LEFT, 0),
                ev(9, EV_SYN, SYN_DROPPED, 0), // still the same loss
                ev(9, EV_SYN, SYN_REPORT, 0),
                ev(10, EV_REL, REL_Y, 1),
                ev(10, EV_SYN, SYN_REPORT, 0),
                ev(11, EV_SYN, SYN_DROPPED, 0), // a second loss
                ev(11, EV_SYN, SYN_REPORT, 0),
                ev(12, EV_KEY, BTN_LEFT, 1),
                ev(12, EV_SYN, SYN_REPORT, 0),
            ]),
            [
                Event::Dropped,
                motion(10, 0, 1),
                Event::Dropped,
                button(12, 0, true),
            ]
        );
    }

    #[test]
    fn a_packet_may_span_reads() {
        let mut d = Decoder::default();
        assert_eq!(decode_with(&mut d, &ev(0, EV_REL, REL_X, 1)), []);
        assert_eq!(decode_with(&mut d, &ev(0, EV_REL, REL_Y, 2)), []);
        assert_eq!(
            decode_with(&mut d, &ev(0, EV_SYN, SYN_REPORT, 0)),
            [motion(0, 1, 2)]
        );
        // A torn struct is reported, after the whole ones were decoded.
        let mut bytes = ev(1, EV_REL, REL_X, 1).to_vec();
        bytes.extend(&ev(1, EV_SYN, SYN_REPORT, 0)[..23]);
        assert_eq!(decode_with(&mut d, &bytes), []);
    }

    #[test]
    fn stamps_are_monotonic_and_exact() {
        let stream: Vec<_> = (0..4000)
            .flat_map(|i| {
                // 8 kHz across a second boundary.
                let us = 4_999_500_000 + i * 125;
                let (s, us) = (us / 1_000_000, us % 1_000_000);
                [
                    raw(s, us, EV_REL, REL_X, 1),
                    raw(s, us, EV_SYN, SYN_REPORT, 0),
                ]
            })
            .collect();
        let stamps: Vec<i64> = decode(&stream)
            .iter()
            .map(|e| match e {
                Event::Motion {
                    src_ts_ns: Some(t), ..
                } => t.0,
                e => panic!("{e:?}"),
            })
            .collect();
        assert_eq!(stamps.len(), 4000);
        assert_eq!(stamps[0], 4_999_500_000_000);
        assert!(stamps.windows(2).all(|w| w[1] - w[0] == 125_000));
        // Not representable: no stamp rather than a wrapped one.
        for (sec, usec) in [(i64::MAX, 0), (9_223_372_036, 854_776), (0, i64::MIN)] {
            assert_eq!(stamp(&raw(sec, usec, 0, 0, 0)), None);
        }
        assert_eq!(
            stamp(&raw(9_223_372_036, 854_775, 0, 0, 0)),
            Some(Nanos(9_223_372_036_854_775_000))
        );
    }

    #[test]
    fn sums_that_leave_i32_are_clamped_and_say_so() {
        assert_eq!(
            decode(&[
                ev(0, EV_REL, REL_X, i32::MAX),
                ev(0, EV_REL, REL_X, 1),
                ev(0, EV_REL, REL_Y, i32::MIN),
                ev(0, EV_SYN, SYN_REPORT, 0),
            ]),
            [Event::Motion {
                src_ts_ns: Some(Nanos(5_000_000_000)),
                dx: i32::MAX,
                dy: i32::MIN,
                clamped: true
            }]
        );
    }

    /// Mouse interfaces pass; anything with a key, or without X/Y/left, does not.
    #[test]
    fn plain_mouse_filter() {
        // A 5-button USB mouse as sysfs prints it (words 4..=0; 0x1f0000 =
        // bits 16..=20 of word 4 = 0x110..=0x114).
        assert!(is_plain_mouse("1943\n", "1f0000 0 0 0 0\n"));
        assert!(is_plain_mouse("3", "ff0000 0 0 0 0"));
        // A uinput mouse with only the left button.
        assert!(is_plain_mouse("3", "10000 0 0 0 0"));
        // A keyboard whose second interface also has a mouse collection.
        assert!(!is_plain_mouse(
            "1943",
            "3f00733fff 0 0 483ffff17aff32d bfd4444600000000 70001 130ff38b17d007 \
             ffe77bfad941dffd 81beffcd01cfffff febffbffdffffffe"
        ));
        // One keyboard key (KEY_A = 30), one key just below and just above.
        assert!(!is_plain_mouse("3", "10000 0 0 0 40000000"));
        assert!(!is_plain_mouse("3", "10000 8000000000000000 0 0 0"));
        assert!(!is_plain_mouse("3", "100000000 10000 0 0 0 0"));
        // The allowed range's ends: 0x100 (word 4 bit 0), 0x15f (word 5 bit 31).
        assert!(is_plain_mouse("3", "80000000 10001 0 0 0 0"));
        // Missing X, Y or left; nothing; garbage.
        assert!(!is_plain_mouse("2", "10000 0 0 0 0"));
        assert!(!is_plain_mouse("1", "10000 0 0 0 0"));
        assert!(!is_plain_mouse("3", "20000 0 0 0 0"));
        assert!(!is_plain_mouse("", ""));
        assert!(!is_plain_mouse("3", "0"));
        assert!(!is_plain_mouse("3", "10000 0 0 x 0"));
        assert!(!is_plain_mouse("3", "1ffffffffffffffff 10000 0 0 0 0"));
    }

    /// xorshift64*: deterministic, no dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// What the stream must decode to, worked out packet by packet instead of
    /// event by event.
    fn reference(bytes: &[u8]) -> Vec<Event> {
        let u16_at = |e: &[u8], i| u16::from_ne_bytes([e[i], e[i + 1]]);
        let i32_at = |e: &[u8], i| i32::from_ne_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]);
        let events: Vec<&[u8]> = bytes
            .as_chunks::<EVENT_SIZE>()
            .0
            .iter()
            .map(|e| &e[..])
            .collect();
        let is = |e: &[u8], ty, code| u16_at(e, 16) == ty && u16_at(e, 18) == code;
        let mut out = Vec::new();
        for packet in events.split_inclusive(|e| is(e, EV_SYN, SYN_REPORT)) {
            let end = packet[packet.len() - 1];
            let buttons: Vec<(u8, bool)> = packet
                .iter()
                .filter(|e| u16_at(e, 16) == EV_KEY && (0x110..=0x15f).contains(&u16_at(e, 18)))
                .filter(|e| matches!(i32_at(e, 20), 0 | 1))
                .map(|e| ((u16_at(e, 18) - 0x110) as u8, i32_at(e, 20) == 1))
                .collect();
            if packet.iter().any(|e| is(e, EV_SYN, SYN_DROPPED)) || buttons.len() > MAX_BUTTONS {
                out.push(Event::Dropped);
                continue;
            }
            if !is(end, EV_SYN, SYN_REPORT) {
                continue;
            }
            let ns = i128::from(i64::from_ne_bytes(end[..8].try_into().unwrap())) * 1_000_000_000
                + i128::from(i64::from_ne_bytes(end[8..16].try_into().unwrap())) * 1_000;
            let src_ts_ns = i64::try_from(ns).ok().map(Nanos);
            let sum = |code| -> Option<i64> {
                let mut v = packet.iter().filter(|e| is(e, EV_REL, code)).peekable();
                v.peek()?;
                Some(v.map(|e| i64::from(i32_at(e, 20))).sum())
            };
            let (x, y) = (sum(REL_X), sum(REL_Y));
            if x.is_some() || y.is_some() {
                let narrow = |v: Option<i64>| i32::try_from(v.unwrap_or(0));
                let sat = |v: Option<i64>| {
                    narrow(v).unwrap_or(if v > Some(0) { i32::MAX } else { i32::MIN })
                };
                out.push(Event::Motion {
                    src_ts_ns,
                    dx: sat(x),
                    dy: sat(y),
                    clamped: narrow(x).is_err() || narrow(y).is_err(),
                });
            }
            out.extend(buttons.iter().map(|&(button, down)| Event::Button {
                src_ts_ns,
                button,
                down,
            }));
        }
        out
    }

    /// Arbitrary bytes, and near-valid streams, decode like the reference and
    /// do not depend on how reads split them.
    #[test]
    fn fuzz_decoder() {
        let mut rng = Rng(0x6b66_0000_ed01);
        let (mut motions, mut dropped) = (0, 0);
        for round in 0..10_000u32 {
            let n = rng.below(400) as usize;
            let mut bytes = Vec::with_capacity(n * EVENT_SIZE);
            for _ in 0..n {
                let mut e = [0u8; EVENT_SIZE];
                e.fill_with(|| rng.next() as u8);
                // A third of the rounds stay random bytes; the others look
                // like events, some of them with long packets.
                if round % 3 != 0 {
                    let (ty, code) = match rng.below(if round % 3 == 1 { 12 } else { 120 }) {
                        0 | 1 => (EV_SYN, SYN_REPORT),
                        2 => (EV_REL, REL_X),
                        3 => (EV_REL, REL_Y),
                        4 => (EV_KEY, rng.below(0x200) as u16),
                        5 if rng.below(8) == 0 => (EV_SYN, SYN_DROPPED),
                        6 => (EV_SYN, rng.below(5) as u16),
                        7 => (EV_REL, rng.below(16) as u16),
                        _ => (EV_KEY, 0x10f + rng.below(0x54) as u16),
                    };
                    let value = if rng.below(4) == 0 {
                        rng.next() as i32
                    } else {
                        rng.below(3) as i32
                    };
                    let sec = rng.next() as i64 >> rng.below(64);
                    let usec = rng.below(1_000_000) as i64;
                    e = raw(sec, usec, ty, code, value);
                }
                bytes.extend(e);
            }
            let want = reference(&bytes);
            assert_eq!(decode_with(&mut Decoder::default(), &bytes), want);
            let mut d = Decoder::default();
            let mut got = Vec::new();
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let len = (1 + rng.below(64) as usize) * EVENT_SIZE;
                let (head, tail) = rest.split_at(len.min(rest.len()));
                got.extend(decode_with(&mut d, head));
                rest = tail;
            }
            assert_eq!(got, want);
            // A torn tail is refused and changes nothing before it.
            bytes.extend(std::iter::repeat_n(0xA5, 1 + rng.below(23) as usize));
            assert_eq!(decode_with(&mut Decoder::default(), &bytes), want);
            for e in want {
                match e {
                    Event::Motion { .. } => motions += 1,
                    Event::Dropped => dropped += 1,
                    Event::Button { button, .. } => assert!(button <= 0x4f),
                }
            }
        }
        // The generator reaches what it is meant to test.
        assert!(motions > 10_000 && dropped > 1_000, "{motions} {dropped}");
    }

    /// Random capability bitmaps, printed as the kernel does, against the rule
    /// applied to the bit numbers; and arbitrary text.
    #[test]
    fn fuzz_plain_mouse_filter() {
        fn print(bits: &[u16]) -> String {
            let words = bits.iter().map(|b| usize::from(b / 64) + 1).max();
            let mut w = vec![0u64; words.unwrap_or(1)];
            for b in bits {
                w[usize::from(b / 64)] |= 1 << (b % 64);
            }
            let hex: Vec<String> = w.iter().rev().map(|w| format!("{w:x}")).collect();
            hex.join(" ") + "\n"
        }
        let mut rng = Rng(0x6b66_0000_ed02);
        let mut accepted = 0;
        for _ in 0..20_000 {
            let rel: Vec<u16> = (0..rng.below(5)).map(|_| rng.below(3) as u16).collect();
            let mut key: Vec<u16> = (0..rng.below(6))
                .map(|_| 0x100 + rng.below(0x62) as u16)
                .collect();
            if rng.below(4) > 0 {
                key.push(BTN_LEFT);
            }
            if rng.below(8) == 0 {
                key.push(rng.below(0x300) as u16);
            }
            let want = rel.contains(&REL_X)
                && rel.contains(&REL_Y)
                && key.contains(&BTN_LEFT)
                && key.iter().all(|k| (0x100..0x160).contains(k));
            assert_eq!(
                is_plain_mouse(&print(&rel), &print(&key)),
                want,
                "{rel:?} {key:?}"
            );
            accepted += u32::from(want);
            let mut text = [0u8; 40];
            text.fill_with(|| b"0123456789abcdef  \n+-xg\xff"[rng.below(24) as usize]);
            is_plain_mouse("3", &String::from_utf8_lossy(&text));
        }
        assert!(accepted > 1_000, "{accepted}");
    }
}
