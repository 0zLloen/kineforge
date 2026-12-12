//! HID report descriptors and mouse reports (USB HID 1.11 §5.6, §6.2.2).
//! Pure: the Linux hidraw and macOS IOHID backends share it. Descriptors and
//! reports come from devices and are untrusted.
//!
//! The parser follows the Linux HID core (`drivers/hid/hid-core.c`) where
//! the standard is loose, and refuses what it does not need (long items,
//! delimiters): a descriptor that does not parse is a device that is not
//! opened.

use std::collections::BTreeMap;
use std::fmt;

/// Linux limits (`uapi/linux/hid.h`, `linux/hid.h`, `hid-core.c`): they bound
/// the work a hostile descriptor can cause.
const MAX_DESCRIPTOR_BYTES: usize = 4096;
const MAX_REPORT_BITS: u32 = (16384 - 1) * 8;
const MAX_FIELD_BITS: u32 = 256;
const MAX_FIELDS: u32 = 12288;

const PAGE_KEYBOARD: u32 = 0x07;
const PAGE_BUTTON: u32 = 0x09;
/// Full usages: page << 16 | id.
const POINTER: u32 = 0x0001_0001;
const MOUSE: u32 = 0x0001_0002;
const KEYBOARD: u32 = 0x0001_0006;
const KEYPAD: u32 = 0x0001_0007;
const X: u32 = 0x0001_0030;
const Y: u32 = 0x0001_0031;

/// Input item flags (HID 1.11 §6.2.2.5).
const CONSTANT: u32 = 1 << 0;
const VARIABLE: u32 = 1 << 1;
const RELATIVE: u32 = 1 << 2;

/// Why a report descriptor was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidError(&'static str);

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HID report descriptor: {}", self.0)
    }
}

impl std::error::Error for HidError {}

/// What capture needs to know of a report descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    keyboard: bool,
    mouse_reports: Vec<MouseReport>,
}

impl Descriptor {
    /// A keyboard or keypad collection, or an Input item on the keyboard
    /// usage page, exists: such a node is never opened, even when it also
    /// carries a mouse (reading it would read keystrokes). Wider than
    /// needed on purpose (any collection type, constant items too).
    pub fn has_keyboard(&self) -> bool {
        self.keyboard
    }

    /// Every report with relative X and Y in a Mouse or Pointer application
    /// collection.
    pub fn mouse_reports(&self) -> &[MouseReport] {
        &self.mouse_reports
    }
}

/// An axis. Bit offsets count from the first byte of the report as read,
/// which is the ID byte when reports are numbered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub bit_offset: u32,
    /// 1..=32.
    pub bits: u32,
    pub logical_min: i32,
    pub logical_max: i32,
    /// Sign-extended when read: the logical minimum is negative.
    pub signed: bool,
}

/// Buttons 1..=`count` as consecutive bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Buttons {
    pub bit_offset: u32,
    /// 0..=32.
    pub count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseReport {
    /// `None` when the device's reports are not numbered.
    pub report_id: Option<u8>,
    /// Length of the report, its ID byte included.
    pub len_bytes: usize,
    pub x: Field,
    pub y: Field,
    pub buttons: Buttons,
}

/// One decoded report: counts exactly as sent (the kernel's evdev path clamps
/// values outside the logical range; this does not), and button n as bit n − 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidMotion {
    pub dx: i32,
    pub dy: i32,
    pub buttons: u32,
}

/// Global item state (HID 1.11 §6.2.2.7).
#[derive(Clone, Copy, Default)]
struct Global {
    page: u32,
    logical_min: i32,
    logical_max: i32,
    size: u32,
    count: u32,
    /// 0 = none (0 is reserved).
    report_id: u8,
}

/// Local usages, resolved at the Main item they belong to.
#[derive(Clone, Copy)]
struct UsageRange {
    lo: u32,
    hi: u32,
    /// A 4-byte usage carries its own page.
    with_page: bool,
}

impl UsageRange {
    /// Full usages; the page is the one in force at the Main item
    /// (HID 1.11 §6.2.2.8).
    fn resolve(self, page: u32) -> (u32, u32) {
        if self.with_page {
            (self.lo, self.hi)
        } else {
            (page << 16 | self.lo & 0xFFFF, page << 16 | self.hi & 0xFFFF)
        }
    }
}

/// A report of a mouse application collection, being collected.
struct Building {
    application: usize,
    report_id: u8,
    x: Option<Field>,
    y: Option<Field>,
    buttons: Buttons,
}

#[derive(Default)]
struct Parser {
    global: Global,
    pushed: Vec<Global>,
    usages: Vec<UsageRange>,
    usage_min: u32,
    /// Open collections: the mouse application in force inside each.
    collections: Vec<Option<usize>>,
    applications: usize,
    /// Input bits per report ID so far.
    bits: BTreeMap<u8, u32>,
    building: Vec<Building>,
    keyboard: bool,
}

/// Parses a report descriptor.
pub fn parse_descriptor(bytes: &[u8]) -> Result<Descriptor, HidError> {
    if bytes.len() > MAX_DESCRIPTOR_BYTES {
        return Err(HidError("too long"));
    }
    let mut p = Parser::default();
    let mut rest = bytes;
    while let Some((&prefix, tail)) = rest.split_first() {
        // Short items only (HID 1.11 §6.2.2.2); 0xFE starts a long item.
        if prefix == 0xFE {
            return Err(HidError("long item"));
        }
        let len = [0, 1, 2, 4][usize::from(prefix & 3)];
        let (data, next) = tail
            .split_at_checked(len)
            .ok_or(HidError("truncated item"))?;
        rest = next;
        let u = data.iter().rev().fold(0, |v, &b| v << 8 | u32::from(b));
        let s = match len {
            1 => i32::from(u as u8 as i8),
            2 => i32::from(u as u16 as i16),
            _ => u as i32,
        };
        let tag = prefix >> 4;
        match prefix >> 2 & 3 {
            0 => p.main(tag, u)?,
            1 => p.global(tag, u, s)?,
            2 => p.local(tag, u, len == 4)?,
            _ => {} // reserved type
        }
    }
    p.finish()
}

impl Parser {
    fn main(&mut self, tag: u8, data: u32) -> Result<(), HidError> {
        match tag {
            0x8 => self.input(data)?,
            0xA => self.begin_collection(data),
            0xC => {
                self.collections
                    .pop()
                    .ok_or(HidError("unbalanced end of collection"))?;
            }
            _ => {} // Output, Feature: not input
        }
        self.usages.clear();
        self.usage_min = 0;
        Ok(())
    }

    fn global(&mut self, tag: u8, u: u32, s: i32) -> Result<(), HidError> {
        let g = &mut self.global;
        match tag {
            0x0 => g.page = u & 0xFFFF,
            0x1 => g.logical_min = s,
            // Unsigned unless the minimum is negative, as in hid-core.c.
            0x2 => g.logical_max = if g.logical_min < 0 { s } else { u as i32 },
            0x7 if u > MAX_FIELD_BITS => return Err(HidError("report size")),
            0x7 => g.size = u,
            0x8 => match u8::try_from(u) {
                Ok(id) if id != 0 => g.report_id = id,
                _ => return Err(HidError("report ID")),
            },
            0x9 if u > MAX_FIELDS => return Err(HidError("report count")),
            0x9 => g.count = u,
            0xA => self.pushed.push(self.global),
            0xB => self.global = self.pushed.pop().ok_or(HidError("unbalanced pop"))?,
            _ => {} // physical range, unit: not used
        }
        Ok(())
    }

    fn local(&mut self, tag: u8, u: u32, with_page: bool) -> Result<(), HidError> {
        match tag {
            0x0 => self.usages.push(UsageRange {
                lo: u,
                hi: u,
                with_page,
            }),
            0x1 => self.usage_min = u,
            0x2 => self.usages.push(UsageRange {
                lo: self.usage_min,
                hi: u,
                with_page,
            }),
            0xA => return Err(HidError("delimiter")),
            _ => {} // designators, strings
        }
        Ok(())
    }

    fn begin_collection(&mut self, kind: u32) {
        let page = self.global.page;
        let usages = || self.usages.iter().map(|u| u.resolve(page));
        self.keyboard |= usages().any(|(lo, hi)| lo <= KEYPAD && hi >= KEYBOARD);
        let current = if kind == 1 {
            // Application (HID 1.11 §6.2.2.6): its usage is the first one.
            self.applications += 1;
            let usage = usages().next().map(|(lo, _)| lo);
            matches!(usage, Some(MOUSE | POINTER)).then_some(self.applications)
        } else {
            self.collections.last().copied().flatten()
        };
        self.collections.push(current);
    }

    fn input(&mut self, flags: u32) -> Result<(), HidError> {
        let g = self.global;
        let usages = || self.usages.iter().map(|u| u.resolve(g.page));
        self.keyboard |= g.page == PAGE_KEYBOARD
            || usages().any(|(lo, hi)| (lo >> 16..=hi >> 16).contains(&PAGE_KEYBOARD));

        let bits = self.bits.entry(g.report_id).or_default();
        let start = *bits;
        *bits += g.size * g.count; // ≤ 256 × 12 288
        if *bits > MAX_REPORT_BITS {
            return Err(HidError("report too long"));
        }

        let Some(application) = self.collections.last().copied().flatten() else {
            return Ok(());
        };
        if flags & CONSTANT != 0 || flags & VARIABLE == 0 || !(1..=32).contains(&g.size) {
            return Ok(());
        }
        let relative = flags & RELATIVE != 0;
        let known = self
            .building
            .iter()
            .position(|b| (b.application, b.report_id) == (application, g.report_id));
        let at = known.unwrap_or_else(|| {
            self.building.push(Building {
                application,
                report_id: g.report_id,
                x: None,
                y: None,
                buttons: Buttons::default(),
            });
            self.building.len() - 1
        });
        let b = &mut self.building[at];
        // Fields beyond the listed usages repeat the last one (hid-core.c,
        // hid_add_field): never a further axis or button, so they are padding.
        let each = usages().flat_map(|(lo, hi)| lo..=hi);
        for (usage, i) in each.zip(0..g.count) {
            let bit_offset = start + i * g.size;
            let axis = Field {
                bit_offset,
                bits: g.size,
                logical_min: g.logical_min,
                logical_max: g.logical_max,
                signed: g.logical_min < 0,
            };
            let n = &mut b.buttons;
            match usage {
                X if relative => b.x = b.x.or(Some(axis)),
                Y if relative => b.y = b.y.or(Some(axis)),
                _ if usage >> 16 == PAGE_BUTTON && g.size == 1 && !relative => {
                    if n.count == 0 && usage & 0xFFFF == 1 {
                        *n = Buttons {
                            bit_offset,
                            count: 1,
                        };
                    } else if n.count > 0
                        && n.count < 32
                        && usage & 0xFFFF == n.count + 1
                        && bit_offset == n.bit_offset + n.count
                    {
                        n.count += 1;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Descriptor, HidError> {
        if !self.collections.is_empty() {
            return Err(HidError("unclosed collection"));
        }
        // With numbered reports every report starts with its ID byte (HID
        // 1.11 §5.6); fields declared before the first ID cannot be told
        // apart and are dropped.
        let numbered = self.bits.keys().any(|&id| id != 0);
        let shift = if numbered { 8 } else { 0 };
        let mut mouse_reports: Vec<MouseReport> = self
            .building
            .iter()
            .filter(|b| !numbered || b.report_id != 0)
            .filter_map(|b| {
                let field = |f: Field| Field {
                    bit_offset: f.bit_offset + shift,
                    ..f
                };
                let bits = self.bits.get(&b.report_id).copied().unwrap_or(0) + shift;
                Some(MouseReport {
                    report_id: numbered.then_some(b.report_id),
                    len_bytes: bits.div_ceil(8) as usize,
                    x: field(b.x?),
                    y: field(b.y?),
                    buttons: Buttons {
                        bit_offset: b.buttons.bit_offset + shift,
                        ..b.buttons
                    },
                })
            })
            .collect();
        mouse_reports.sort_by_key(|r| (r.report_id, r.x.bit_offset));
        Ok(Descriptor {
            keyboard: self.keyboard,
            mouse_reports,
        })
    }
}

/// Decodes a report read from the device. `None` when it is not this report:
/// another ID, or a length that is not the descriptor's.
pub fn decode_report(r: &MouseReport, bytes: &[u8]) -> Option<HidMotion> {
    if bytes.len() != r.len_bytes || r.report_id.is_some_and(|id| bytes.first() != Some(&id)) {
        return None;
    }
    Some(HidMotion {
        dx: axis(&r.x, bytes)?,
        dy: axis(&r.y, bytes)?,
        buttons: bits(bytes, r.buttons.bit_offset, r.buttons.count)? as u32,
    })
}

/// Fails only for an unsigned 32-bit value that does not fit `i32`.
fn axis(f: &Field, bytes: &[u8]) -> Option<i32> {
    let raw = bits(bytes, f.bit_offset, f.bits)?;
    let unused = 64 - f.bits;
    let value = if f.signed {
        ((raw << unused) as i64) >> unused
    } else {
        raw as i64
    };
    i32::try_from(value).ok()
}

/// `n` ≤ 32 bits at `offset`, least significant first (HID 1.11 §5.8).
fn bits(bytes: &[u8], offset: u32, n: u32) -> Option<u64> {
    let (first, end) = (offset / 8, (offset + n).div_ceil(8));
    let span = bytes.get(first as usize..end as usize)?;
    let v = span.iter().rev().fold(0, |v, &b| v << 8 | u64::from(b));
    Some(v >> (offset % 8) & ((1 << n) - 1))
}
