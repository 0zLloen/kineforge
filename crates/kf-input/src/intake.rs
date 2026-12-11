//! The consumer side of capture: turns the side channel and the rings into
//! log records in an order the recorder accepts (DATA_SPECIFICATION.md §6):
//! a source's declaration first, its events in `seq` order, and exactly one
//! gap annotation per hole, before the event that closes it. A hole at the
//! end of a source (nothing arrived after it) is reported when the source
//! ends; a killed process therefore leaves a tail loss unreported.

use crate::ring::RingRx;
use crate::sink::{EndReason, SideMsg};
use kf_core::records::annotation_code;
use kf_core::{Annotation, Gap, GapReason, InputEvent, Nanos, SourceId};
use kf_telemetry::Record;
use kf_telemetry::format::Kind;
use kf_telemetry::json::{SourceDeclaration, to_value};
use std::sync::mpsc::{Receiver, TryRecvError};

struct Source {
    id: SourceId,
    ring: RingRx,
    /// Seq the next event should have.
    expected: u32,
    ended: Option<(u32, EndReason)>,
    /// Its end has been reported.
    done: bool,
}

/// Drains the capture side of a session into records.
pub struct Intake {
    side: Receiver<SideMsg>,
    sources: Vec<Source>,
}

impl Intake {
    pub fn new(side: Receiver<SideMsg>) -> Intake {
        Intake {
            side,
            sources: Vec::new(),
        }
    }

    /// Sources declared so far that have not ended.
    pub fn active(&self) -> usize {
        self.sources.iter().filter(|s| !s.done).count()
    }

    /// Passes everything received so far to `out` (`now` stamps gaps that
    /// have no event to date them). Returns `false` once every producer is
    /// gone and everything was delivered.
    pub fn poll(&mut self, now: Nanos, out: &mut dyn FnMut(Record)) -> bool {
        // Side channel first: a source's declaration precedes its events. An
        // `Ended` read here comes after every event of that source was
        // pushed, so its ring is complete when it is drained below.
        let mut open = true;
        loop {
            match self.side.try_recv() {
                Ok(m) => self.side_msg(m, out),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        for s in &mut self.sources {
            if !s.done {
                drain(s, now, out);
            }
        }
        // A finished source's ring (512 KiB) is not needed any more.
        self.sources.retain(|s| !s.done);
        open || !self.sources.is_empty()
    }

    fn side_msg(&mut self, m: SideMsg, out: &mut dyn FnMut(Record)) {
        match m {
            SideMsg::Declare { decl, ring } => {
                out(declaration(&decl));
                self.sources.push(Source {
                    id: decl.id,
                    ring,
                    expected: 0,
                    ended: None,
                    done: false,
                });
            }
            SideMsg::Ended {
                source,
                next_seq,
                reason,
            } => {
                if let Some(s) = self.sources.iter_mut().find(|s| s.id == source) {
                    s.ended = Some((next_seq, reason));
                }
            }
            SideMsg::Gap {
                t_ns,
                source,
                first_seq,
                lost,
                reason,
            } => out(gap(t_ns, source, first_seq, lost, reason)),
            SideMsg::Annotation(a) => out(Record::Annotation(a)),
            SideMsg::ClockSync(c) => out(Record::ClockSync(c)),
        }
    }
}

fn declaration(decl: &SourceDeclaration) -> Record {
    Record::Json {
        kind: Kind::SourceDeclare,
        value: to_value(decl),
    }
}

fn gap(
    t_ns: Nanos,
    source: SourceId,
    first_seq: u32,
    lost: Option<u32>,
    reason: GapReason,
) -> Record {
    Record::Annotation(Annotation::from(Gap {
        t_ns,
        source: Some(source),
        first_seq,
        lost,
        reason,
    }))
}

fn drain(s: &mut Source, now: Nanos, out: &mut dyn FnMut(Record)) {
    while let Some(ev) = s.ring.pop(s.id) {
        let (t_ns, seq) = match &ev {
            InputEvent::Motion(m) => (m.t_ns, m.seq),
            InputEvent::Button(b) => (b.t_ns, b.seq),
            InputEvent::Wheel(w) => (w.t_ns, w.seq),
            InputEvent::Gap(_) => continue,
        };
        let lost = seq.wrapping_sub(s.expected);
        if lost != 0 {
            out(gap(
                t_ns,
                s.id,
                s.expected,
                Some(lost),
                GapReason::QueueOverflow,
            ));
        }
        s.expected = seq.wrapping_add(1);
        out(match ev {
            InputEvent::Motion(m) => Record::Motion(m),
            InputEvent::Button(b) => Record::Button(b),
            InputEvent::Wheel(w) => Record::Wheel(w),
            InputEvent::Gap(_) => continue,
        });
    }
    let Some((next_seq, reason)) = s.ended.take() else {
        return;
    };
    let lost = next_seq.wrapping_sub(s.expected);
    if lost != 0 {
        out(gap(
            now,
            s.id,
            s.expected,
            Some(lost),
            GapReason::QueueOverflow,
        ));
        s.expected = next_seq;
    }
    s.done = true;
    let (code, text) = match reason {
        EndReason::Stopped => return,
        EndReason::DeviceRemoved => {
            out(gap(now, s.id, next_seq, None, GapReason::DeviceRemoved));
            return;
        }
        EndReason::Error(text) => (annotation_code::CAPTURE_ERROR, text),
        EndReason::Panicked => (
            annotation_code::CAPTURE_ERROR,
            "capture thread panicked".into(),
        ),
    };
    out(Record::Annotation(Annotation {
        t_ns: now,
        code,
        source: Some(s.id),
        first_seq: next_seq,
        lost: None,
        text,
    }));
}
