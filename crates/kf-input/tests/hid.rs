//! HID descriptor and report decoding: real descriptors (read from sysfs,
//! `tests/fixtures/*.hex`), hand-computed vectors and a seeded fuzz test.

use kf_input::hid::{
    Buttons, Descriptor, Field, HidMotion, MouseReport, decode_report, parse_descriptor,
};

const MOUSE: &str = include_str!("fixtures/mouse.hex");
const COMBO: &str = include_str!("fixtures/combo_keyboard_mouse.hex");
const RECEIVER_KEYBOARD: &str = include_str!("fixtures/receiver_keyboard.hex");
const BOOT_KEYBOARD: &str = include_str!("fixtures/boot_keyboard.hex");

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn parse(s: &str) -> Descriptor {
    parse_descriptor(&hex(s)).unwrap()
}

fn field(bit_offset: u32, bits: u32, logical_min: i32, logical_max: i32) -> Field {
    Field {
        bit_offset,
        bits,
        logical_min,
        logical_max,
        signed: logical_min < 0,
    }
}

fn motion(dx: i32, dy: i32, buttons: u32) -> Option<HidMotion> {
    Some(HidMotion { dx, dy, buttons })
}

#[test]
fn mouse_interface() {
    let d = parse(MOUSE);
    assert!(!d.has_keyboard());
    // 5 buttons + 3 padding, wheel 8, X 16, Y 16, pan 8, vendor 8 = 64 bits.
    let want = MouseReport {
        report_id: None,
        len_bytes: 8,
        x: field(16, 16, -32768, 32767),
        y: field(32, 16, -32768, 32767),
        buttons: Buttons {
            bit_offset: 0,
            count: 5,
        },
    };
    assert_eq!(d.mouse_reports(), [want]);
    // Padding, wheel, pan and the vendor byte must not leak into the result.
    let r = [0xF2, 0x7F, 0x01, 0x80, 0xFE, 0xFF, 0x81, 0xFF];
    assert_eq!(decode_report(&want, &r), motion(-32767, -2, 0b10010));
    assert_eq!(decode_report(&want, &r[..7]), None);
    assert_eq!(decode_report(&want, &[0; 9]), None);
    assert_eq!(decode_report(&want, &[]), None);
}

/// A node with a keyboard is skipped even when it carries a mouse.
#[test]
fn keyboards_are_recognised_next_to_a_mouse() {
    let d = parse(COMBO);
    assert!(d.has_keyboard());
    // The mouse is there (report 6: ID, 3 buttons + 5 padding, X, Y, wheel).
    let want = MouseReport {
        report_id: Some(6),
        len_bytes: 5,
        x: field(16, 8, -127, 127),
        y: field(24, 8, -127, 127),
        // Five 1-bit fields, but usages only for buttons 1–3.
        buttons: Buttons {
            bit_offset: 8,
            count: 3,
        },
    };
    assert_eq!(d.mouse_reports(), [want]);
    assert_eq!(
        decode_report(&want, &[6, 0x1F, 0x80, 0x7F, 9]),
        motion(-128, 127, 0b111)
    );
    assert_eq!(decode_report(&want, &[5, 0, 1, 1, 0]), None, "another ID");

    for s in [RECEIVER_KEYBOARD, BOOT_KEYBOARD] {
        let d = parse(s);
        assert!(d.has_keyboard() && d.mouse_reports().is_empty());
    }
}

/// Every form of keyboard counts.
#[test]
fn keyboard_forms() {
    let mouse = "05 01 09 02 a1 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 06 c0";
    assert!(!parse(mouse).has_keyboard());
    for keyboard in [
        "05 01 09 06 a1 01 c0",    // keyboard collection
        "05 01 09 07 a1 01 c0",    // keypad collection
        "0b 06 00 01 00 a1 01 c0", // its usage with the page inside
        "09 06 05 01 a1 01 c0",    // page after the usage
        "05 01 09 80 a1 01 05 07 19 00 29 65 75 08 95 06 81 00 c0", // key array elsewhere
        "06 00 ff 09 01 a1 01 05 07 75 08 95 01 81 03 c0", // even constant
        "06 00 ff 09 01 a1 01 0b 04 00 07 00 75 01 95 01 81 02 c0", // usage page 7 inside
    ] {
        let d = parse(&format!("{mouse} {keyboard}"));
        assert!(d.has_keyboard(), "{keyboard}");
        assert_eq!(d.mouse_reports().len(), 1, "{keyboard}");
    }
}

/// Packed 12-bit axes: bit offsets, byte boundaries and sign extension.
#[test]
fn packed_axes() {
    // Report 2: 16 buttons, X and Y 12 bits each, wheel.
    let d = parse(
        "05 01 09 02 a1 01 85 02 09 01 a1 00 05 09 19 01 29 10 15 00 25 01 75 01 95 10 81 02 \
         05 01 16 01 f8 26 ff 07 75 0c 95 02 09 30 09 31 81 06 \
         15 81 25 7f 75 08 95 01 09 38 81 06 c0 c0",
    );
    let [r] = d.mouse_reports() else {
        panic!("{d:?}")
    };
    assert_eq!(r.len_bytes, 1 + 2 + 3 + 1);
    assert_eq!(r.x, field(24, 12, -2047, 2047));
    assert_eq!(r.y, field(36, 12, -2047, 2047));
    assert_eq!((r.buttons.bit_offset, r.buttons.count), (8, 16));
    // X = 0xFFE = −2, Y = 0x001 = 1.
    assert_eq!(
        decode_report(r, &[2, 0x01, 0x80, 0xFE, 0x1F, 0x00, 0]),
        motion(-2, 1, 0x8001)
    );
    // X = 0x7FF = 2047, Y = 0x800 = −2048 (outside the logical range: kept).
    assert_eq!(
        decode_report(r, &[2, 0, 0, 0xFF, 0x07, 0x80, 0]),
        motion(2047, -2048, 0)
    );
}

#[test]
fn unsigned_and_wide_axes() {
    let axes = |min: &str, size: &str| {
        parse(&format!(
            "05 01 09 01 a1 01 09 30 09 31 {min} 75 {size} 95 02 81 06 c0"
        ))
        .mouse_reports()[0]
    };
    // Logical minimum 0: no sign extension.
    let r = axes("15 00 26 ff 00", "08");
    assert_eq!(r.buttons.count, 0);
    assert_eq!(decode_report(&r, &[0xFF, 0x80]), motion(255, 128, 0));
    let wide = [0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0x80];
    let r = axes("17 00 00 00 80 27 ff ff ff 7f", "20");
    assert_eq!(decode_report(&r, &wide), motion(-1, i32::MIN, 0));
    // Unsigned 32-bit values that do not fit are refused, not wrapped.
    let r = axes("15 00 27 ff ff ff 7f", "20");
    assert_eq!(decode_report(&r, &wide), None);
}

/// Not a mouse report: what is missing is in the name.
#[test]
fn not_mouse_reports() {
    for (what, s) in [
        (
            "absolute",
            "05 01 09 02 a1 01 09 30 09 31 15 00 26 ff 7f 75 10 95 02 81 02 c0",
        ),
        (
            "array",
            "05 01 09 02 a1 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 04 c0",
        ),
        (
            "constant",
            "05 01 09 02 a1 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 07 c0",
        ),
        (
            "no Y",
            "05 01 09 02 a1 01 09 30 15 81 25 7f 75 08 95 01 81 06 c0",
        ),
        (
            "joystick",
            "05 01 09 04 a1 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 06 c0",
        ),
        (
            "physical collection only",
            "05 01 09 02 a1 00 09 30 09 31 15 81 25 7f 75 08 95 02 81 06 c0",
        ),
        (
            "other application inside",
            "05 01 09 02 a1 01 09 04 a1 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 06 c0 c0",
        ),
        (
            "outside a collection",
            "05 01 09 30 09 31 15 81 25 7f 75 08 95 02 81 06",
        ),
        (
            "X and Y in different reports",
            "05 01 09 02 a1 01 15 81 25 7f 75 08 95 01 85 01 09 30 81 06 85 02 09 31 81 06 c0",
        ),
        (
            "X and Y in different collections",
            "05 01 15 81 25 7f 75 08 95 01 09 02 a1 01 09 30 81 06 c0 09 02 a1 01 09 31 81 06 c0",
        ),
        (
            "ID-less in a numbered device",
            "05 01 09 02 a1 01 15 81 25 7f 75 08 95 02 09 30 09 31 81 06 85 02 95 01 09 38 81 06 c0",
        ),
    ] {
        assert_eq!(parse(s).mouse_reports(), [], "{what}");
    }
}

#[test]
fn global_state_is_pushed_and_popped() {
    let d = parse(
        "05 01 09 02 a1 01 15 81 25 7f 75 08 95 02 a4 75 10 95 01 81 03 b4 09 30 09 31 81 06 c0",
    );
    assert_eq!(d.mouse_reports()[0].x, field(16, 8, -127, 127));
    assert_eq!(d.mouse_reports()[0].len_bytes, 4);
}

/// Two mouse reports of one device (a fine one and a boot-like one).
#[test]
fn several_mouse_reports() {
    let d = parse(
        "05 01 09 02 a1 01 85 03 15 81 25 7f 75 08 95 02 09 30 09 31 81 06 \
         85 02 16 01 80 26 ff 7f 75 10 95 02 09 30 09 31 81 06 c0",
    );
    let ids: Vec<_> = d
        .mouse_reports()
        .iter()
        .map(|r| (r.report_id, r.len_bytes))
        .collect();
    assert_eq!(ids, [(Some(2), 5), (Some(3), 3)]);
}

#[test]
fn refused_descriptors() {
    for (what, s) in [
        ("truncated data", "05 01 09 02 a1 01 26 ff"),
        ("unclosed collection", "05 01 09 02 a1 01"),
        ("end without collection", "c0"),
        ("pop without push", "b4"),
        ("long item", "fe 01 10 00"),
        ("delimiter", "a9 01"),
        ("report ID 0", "85 00"),
        ("report ID 256", "86 00 01"),
        ("report size 257", "76 01 01"),
        ("report count", "96 01 30"),
        // 12 288 × 256 bits: longer than any report the kernel takes.
        ("report too long", "a1 01 76 00 01 96 00 30 81 02 c0"),
    ] {
        assert!(parse_descriptor(&hex(s)).is_err(), "{what}");
    }
    assert!(parse_descriptor(&[0x05; 4097]).is_err());
    assert_eq!(parse("").mouse_reports(), []);
    let huge =
        "05 01 09 02 a1 01 17 00 00 00 80 27 ff ff ff ff 18 2b ff ff ff ff 75 01 96 00 30 81 06 c0";
    assert_eq!(parse(huge).mouse_reports(), []);
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Seeded fuzz: mutated and random descriptors never panic, whatever they
/// give is consistent, and reports of any length and content decode or are
/// refused.
#[test]
fn fuzz_descriptors_and_reports() {
    let mut rng = Rng(0x6b66_6869);
    let seeds: Vec<Vec<u8>> = [MOUSE, COMBO, RECEIVER_KEYBOARD, BOOT_KEYBOARD]
        .iter()
        .map(|s| hex(s))
        .collect();
    let (mut parsed, mut mice) = (0u32, 0u32);
    for round in 0..60_000 {
        let mut d = seeds[rng.below(seeds.len())].clone();
        if round % 8 == 0 {
            d = (0..rng.below(200)).map(|_| rng.next() as u8).collect();
        } else {
            for _ in 0..=rng.below(6) {
                let at = rng.below(d.len());
                match rng.below(4) {
                    0 => d[at] = rng.next() as u8,
                    1 => d[at] ^= 1 << rng.below(8),
                    2 if d.len() > 1 => drop(d.remove(at)),
                    _ => d.insert(at, rng.next() as u8),
                }
            }
        }
        let Ok(desc) = parse_descriptor(&d) else {
            continue;
        };
        parsed += 1;
        for r in desc.mouse_reports() {
            mice += 1;
            let end = r.len_bytes * 8;
            for f in [r.x, r.y] {
                assert!((1..=32).contains(&f.bits), "{r:?}");
                assert!((f.bit_offset + f.bits) as usize <= end, "{r:?}");
                assert_eq!(f.signed, f.logical_min < 0);
            }
            assert!(r.buttons.count <= 32, "{r:?}");
            assert!(
                (r.buttons.bit_offset + r.buttons.count) as usize <= end,
                "{r:?}"
            );
            assert_ne!(r.report_id, Some(0));
            let mut report: Vec<u8> = (0..r.len_bytes).map(|_| rng.next() as u8).collect();
            if let Some(id) = r.report_id {
                report[0] = id;
            }
            if let Some(m) = decode_report(r, &report) {
                for (f, v) in [(r.x, m.dx), (r.y, m.dy)] {
                    assert_eq!(v as u32 & mask(f.bits), reference(&report, f), "{r:?}");
                    assert!(f.signed || v >= 0);
                }
            }
            report.truncate(rng.below(r.len_bytes + 1));
            if report.len() != r.len_bytes {
                assert_eq!(decode_report(r, &report), None);
            }
        }
    }
    assert!(
        parsed > 3_000 && mice > 1_000,
        "{parsed} parsed, {mice} mice"
    );
}

fn mask(bits: u32) -> u32 {
    u32::MAX >> (32 - bits)
}

/// The field bit by bit.
fn reference(report: &[u8], f: Field) -> u32 {
    (0..f.bits).fold(0, |v, i| {
        let at = f.bit_offset + i;
        v | u32::from(report[at as usize / 8] >> (at % 8) & 1) << i
    })
}
