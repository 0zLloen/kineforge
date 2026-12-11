//! A wait-free single-producer single-consumer ring of packed input events
//! (ARCHITECTURE.md §3: nothing on the capture path ever blocks). Safe Rust:
//! the slots are atomics written with Relaxed stores and published by the
//! Release store of `tail`; a full ring makes `push` return `false` at once
//! (no spinning, no allocation after creation).

use kf_core::{Button, InputEvent, Motion, Nanos, SourceId};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};

/// `src_ts_ns` absent (DATA_SPECIFICATION.md §2.1 sentinel).
const NO_STAMP: i64 = i64::MIN;

const KIND_MOTION: u64 = 0;
const KIND_BUTTON: u64 = 1;

/// Capacity of a source ring: ≥ 2 s at 8 kHz.
pub const DEFAULT_CAPACITY: usize = 1 << 14;

struct Shared {
    slots: Box<[[AtomicU64; 4]]>,
    mask: usize,
    /// Next slot to read (owned by the consumer).
    head: AtomicUsize,
    /// Next slot to write (owned by the producer).
    tail: AtomicUsize,
}

/// The producer half; not `Clone`, methods take `&mut self`.
pub struct RingTx(Arc<Shared>);
/// The consumer half; not `Clone`, methods take `&mut self`.
pub struct RingRx(Arc<Shared>);

/// Creates a ring of at least `capacity` slots (rounded up to a power of two).
pub fn ring(capacity: usize) -> (RingTx, RingRx) {
    let cap = capacity.max(2).next_power_of_two();
    let slots = (0..cap)
        .map(|_| [0u64; 4].map(AtomicU64::new))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let shared = Arc::new(Shared {
        slots,
        mask: cap - 1,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (RingTx(shared.clone()), RingRx(shared))
}

impl RingTx {
    /// Appends an event, or returns `false` when the ring is full.
    pub fn push(&mut self, ev: &InputEvent) -> bool {
        let Some(words) = pack(ev) else { return false };
        let s = &*self.0;
        let tail = s.tail.load(Relaxed);
        if tail.wrapping_sub(s.head.load(Acquire)) > s.mask {
            return false;
        }
        for (slot, w) in s.slots[tail & s.mask].iter().zip(words) {
            slot.store(w, Relaxed);
        }
        s.tail.store(tail.wrapping_add(1), Release);
        true
    }
}

impl RingRx {
    /// The oldest event, if any. `source` is the ring's source id.
    pub fn pop(&mut self, source: SourceId) -> Option<InputEvent> {
        let s = &*self.0;
        let head = s.head.load(Relaxed);
        if head == s.tail.load(Acquire) {
            return None;
        }
        let mut w = [0u64; 4];
        for (o, slot) in w.iter_mut().zip(&s.slots[head & s.mask]) {
            *o = slot.load(Relaxed);
        }
        s.head.store(head.wrapping_add(1), Release);
        Some(unpack(w, source))
    }
}

/// w0 = t_ns; w1 = src_ts_ns (`i64::MIN` = none); w2 = payload; w3 = seq |
/// kind << 32 | flags << 40. `None` for events this ring does not carry
/// (wheel: not captured in M6; gaps travel on the side channel).
fn pack(ev: &InputEvent) -> Option<[u64; 4]> {
    let meta =
        |seq: u32, kind: u64, flags: u16| u64::from(seq) | kind << 32 | u64::from(flags) << 40;
    let stamp = |s: Option<Nanos>| s.map_or(NO_STAMP, |n| n.0) as u64;
    Some(match ev {
        InputEvent::Motion(m) => [
            m.t_ns.0 as u64,
            stamp(m.src_ts_ns),
            u64::from(m.dx as u32) | u64::from(m.dy as u32) << 32,
            meta(m.seq, KIND_MOTION, m.flags),
        ],
        InputEvent::Button(b) => [
            b.t_ns.0 as u64,
            stamp(b.src_ts_ns),
            u64::from(b.button) | u64::from(b.state) << 8,
            meta(b.seq, KIND_BUTTON, 0),
        ],
        InputEvent::Wheel(_) | InputEvent::Gap(_) => return None,
    })
}

fn unpack(w: [u64; 4], source: SourceId) -> InputEvent {
    let t_ns = Nanos(w[0] as i64);
    let src = w[1] as i64;
    let src_ts_ns = (src != NO_STAMP).then_some(Nanos(src));
    let seq = w[3] as u32;
    let flags = (w[3] >> 40) as u16;
    if (w[3] >> 32) & 0xFF == KIND_BUTTON {
        InputEvent::Button(Button {
            t_ns,
            src_ts_ns,
            seq,
            source,
            button: w[2] as u8,
            state: (w[2] >> 8) as u8,
        })
    } else {
        InputEvent::Motion(Motion {
            t_ns,
            src_ts_ns,
            dx: w[2] as u32 as i32,
            dy: (w[2] >> 32) as u32 as i32,
            seq,
            source,
            flags,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(seq: u32, dx: i32, dy: i32, src: Option<i64>) -> InputEvent {
        InputEvent::Motion(Motion {
            t_ns: Nanos(i64::from(seq) * 3 - 7),
            src_ts_ns: src.map(Nanos),
            dx,
            dy,
            seq,
            source: 4,
            flags: 0x8001,
        })
    }

    #[test]
    fn events_round_trip() {
        let (mut tx, mut rx) = ring(8);
        let evs = [
            motion(0, i32::MIN, i32::MAX, None),
            motion(u32::MAX, -1, 0, Some(-5)),
            motion(7, 0, 0, Some(i64::MAX)),
            InputEvent::Button(Button {
                t_ns: Nanos(i64::MIN + 1),
                src_ts_ns: Some(Nanos(9)),
                seq: 8,
                source: 4,
                button: 255,
                state: 0x0F,
            }),
        ];
        for e in &evs {
            assert!(tx.push(e));
        }
        for e in &evs {
            assert_eq!(rx.pop(4).as_ref(), Some(e));
        }
        assert_eq!(rx.pop(4), None);
    }

    #[test]
    fn full_ring_refuses_and_recovers() {
        let (mut tx, mut rx) = ring(4);
        for i in 0..4 {
            assert!(tx.push(&motion(i, 1, 1, None)));
        }
        assert!(!tx.push(&motion(4, 1, 1, None)));
        assert!(rx.pop(4).is_some());
        assert!(tx.push(&motion(5, 1, 1, None)));
        // Positions wrap many times around the slots.
        for i in 0..1000u32 {
            while rx.pop(4).is_some() {}
            assert!(tx.push(&motion(100 + i, i as i32, -1, None)));
        }
    }

    /// Producer and consumer threads: whatever is not refused arrives once,
    /// in order, bit for bit.
    #[test]
    fn concurrent_order_and_integrity() {
        let (mut tx, mut rx) = ring(64);
        const N: u32 = 200_000;
        let t = std::thread::spawn(move || {
            let mut sent = Vec::new();
            for i in 0..N {
                let ev = motion(i, i as i32, -(i as i32), Some(i64::from(i) * 11));
                if tx.push(&ev) {
                    sent.push(i);
                } else {
                    std::thread::yield_now();
                }
            }
            sent
        });
        let mut got = Vec::new();
        let mut check = |ev: InputEvent| {
            let InputEvent::Motion(m) = ev else {
                panic!("{ev:?}")
            };
            assert_eq!((m.dx, m.dy), (m.seq as i32, -(m.seq as i32)));
            assert_eq!(m.src_ts_ns, Some(Nanos(i64::from(m.seq) * 11)));
            got.push(m.seq);
        };
        loop {
            // Read the flag before popping: a ring found empty after the
            // producer finished is empty for good.
            let finished = t.is_finished();
            match rx.pop(4) {
                Some(ev) => check(ev),
                None if finished => break,
                None => std::thread::yield_now(),
            }
        }
        let sent = t.join().unwrap();
        assert_eq!(got, sent);
    }
}
