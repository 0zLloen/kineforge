//! The producer side of capture (ARCHITECTURE.md §3). A backend thread owns a
//! [`CaptureSink`], declares each source once and pushes its events through
//! the [`SourceTx`] it gets back. Pushing never blocks: an event that does
//! not fit its ring is dropped, but it still takes a sequence number, so the
//! consumer sees the hole.
//!
//! Receipt times are stamped by the backend after the read, drain or handler
//! entry that returned the event, and passed in; events of one read share one
//! (DATA_SPECIFICATION.md §2.1 `receipt_meaning`).

use crate::clock::SessionClock;
use crate::ring::{self, RingRx, RingTx};
use kf_core::{Annotation, Button, ClockSync, GapReason, InputEvent, Motion, Nanos, SourceId};
use kf_telemetry::json::SourceDeclaration;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};

/// Why a source ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// Stopped on request.
    Stopped,
    /// The device disappeared.
    DeviceRemoved,
    /// The backend failed.
    Error(String),
    /// The capture thread panicked.
    Panicked,
}

/// A message on the never-dropped side channel (declarations, ends, gaps of
/// known cause, annotations, clock samples; a handful per session).
pub enum SideMsg {
    /// A source and the consumer half of its ring; sent in one message, so
    /// the consumer never reads an event before its declaration.
    Declare {
        decl: SourceDeclaration,
        ring: RingRx,
    },
    /// A source ended; `next_seq` is the seq the next event would have had,
    /// which gives the loss at the tail of the stream.
    Ended {
        source: SourceId,
        next_seq: u32,
        reason: EndReason,
    },
    /// A loss the backend knows (not one the ring shows as a seq jump), such
    /// as evdev `SYN_DROPPED`: `first_seq` is the seq of the next event.
    Gap {
        t_ns: Nanos,
        source: SourceId,
        first_seq: u32,
        lost: Option<u32>,
        reason: GapReason,
    },
    Annotation(Annotation),
    ClockSync(ClockSync),
}

/// A source could not be declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclareError {
    /// All 0xFFFE ids are in use.
    TooManySources,
    /// The consumer is gone.
    ConsumerGone,
}

/// Hands out sources; cheap to clone, one per backend.
#[derive(Clone)]
pub struct CaptureSink {
    side: Sender<SideMsg>,
    next_id: Arc<AtomicU32>,
    clock: SessionClock,
    ring_capacity: usize,
}

/// Creates a sink and the consumer's end of its side channel.
pub fn capture_sink(clock: SessionClock) -> (CaptureSink, Receiver<SideMsg>) {
    let (side, rx) = channel();
    let sink = CaptureSink {
        side,
        next_id: Arc::new(AtomicU32::new(0)),
        clock,
        ring_capacity: ring::DEFAULT_CAPACITY,
    };
    (sink, rx)
}

impl CaptureSink {
    /// Uses rings of `n` slots for sources declared from now on.
    pub fn with_ring_capacity(mut self, n: usize) -> CaptureSink {
        self.ring_capacity = n;
        self
    }

    pub fn clock(&self) -> &SessionClock {
        &self.clock
    }

    /// Declares a source (its id is assigned here; `source_rank` defaults to
    /// it) and returns the producer half of its ring.
    pub fn declare(&self, mut decl: SourceDeclaration) -> Result<SourceTx, DeclareError> {
        let id = self.next_id.fetch_add(1, Relaxed);
        let source = SourceId::try_from(id)
            .ok()
            .filter(|&s| s != u16::MAX)
            .ok_or(DeclareError::TooManySources)?;
        decl.id = source;
        let (tx, rx) = ring::ring(self.ring_capacity);
        self.side
            .send(SideMsg::Declare { decl, ring: rx })
            .map_err(|_| DeclareError::ConsumerGone)?;
        Ok(SourceTx {
            ring: tx,
            side: self.side.clone(),
            source,
            next_seq: 0,
            ended: false,
        })
    }

    /// Sends an annotation (session-wide, or of one source).
    pub fn annotate(&self, a: Annotation) {
        // The consumer may be gone at shutdown: nothing to record then.
        let _ = self.side.send(SideMsg::Annotation(a));
    }

    /// Records one relation between a clock domain and the session clock.
    pub fn clock_sync(&self, s: ClockSync) {
        let _ = self.side.send(SideMsg::ClockSync(s));
    }
}

/// The producer half of one source. Not `Clone` and `&mut self` throughout:
/// one thread assigns sequence numbers and pushes. Dropping it tells the
/// consumer the source ended ([`EndReason::Panicked`] while unwinding).
pub struct SourceTx {
    ring: RingTx,
    side: Sender<SideMsg>,
    source: SourceId,
    next_seq: u32,
    ended: bool,
}

impl SourceTx {
    pub fn source(&self) -> SourceId {
        self.source
    }

    /// The seq the next event will get.
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Pushes a relative motion record; `false` when the ring was full (the
    /// event is lost and its seq is the hole the consumer will report).
    pub fn motion(
        &mut self,
        t_ns: Nanos,
        src_ts_ns: Option<Nanos>,
        dx: i32,
        dy: i32,
        flags: u16,
    ) -> bool {
        let seq = self.take_seq();
        self.ring.push(&InputEvent::Motion(Motion {
            t_ns,
            src_ts_ns,
            dx,
            dy,
            seq,
            source: self.source,
            flags,
        }))
    }

    /// Pushes a button transition (a `kf_core::button` code and
    /// `button_state` bits).
    pub fn button(&mut self, t_ns: Nanos, src_ts_ns: Option<Nanos>, button: u8, state: u8) -> bool {
        let seq = self.take_seq();
        self.ring.push(&InputEvent::Button(Button {
            t_ns,
            src_ts_ns,
            seq,
            source: self.source,
            button,
            state,
        }))
    }

    /// A loss the backend knows about before this point.
    pub fn gap(&mut self, t_ns: Nanos, reason: GapReason, lost: Option<u32>) {
        let _ = self.side.send(SideMsg::Gap {
            t_ns,
            source: self.source,
            first_seq: self.next_seq,
            lost,
            reason,
        });
    }

    /// Ends the source with `reason`.
    pub fn end(mut self, reason: EndReason) {
        self.send_end(reason);
    }

    fn take_seq(&mut self) -> u32 {
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        seq
    }

    fn send_end(&mut self, reason: EndReason) {
        if !self.ended {
            self.ended = true;
            let _ = self.side.send(SideMsg::Ended {
                source: self.source,
                next_seq: self.next_seq,
                reason,
            });
        }
    }
}

impl Drop for SourceTx {
    fn drop(&mut self) {
        let reason = if std::thread::panicking() {
            EndReason::Panicked
        } else {
            EndReason::Stopped
        };
        self.send_end(reason);
    }
}
