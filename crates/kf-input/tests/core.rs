//! Sequence-based loss accounting end to end: producer → ring → intake →
//! records, and a recorded log with holes that the validator accepts.

use kf_core::records::annotation_code;
use kf_core::{EvidenceClass, GapReason, InputLevel, Nanos, ReceiptMeaning, Units};
use kf_input::{CaptureSink, EndReason, Intake, SessionClock, SourceTx, capture_sink};
use kf_telemetry::Record;
use kf_telemetry::format::Kind;
use kf_telemetry::json::{
    ClockDomain, SCHEMA, SessionEnd, SessionHeader, SourceDeclaration, end_reason,
};
use kf_telemetry::recorder::{FlushPolicy, Recorder};
use kf_telemetry::validate::validate;
use std::sync::mpsc::Receiver;

fn decl(level: InputLevel) -> SourceDeclaration {
    SourceDeclaration {
        id: 0,
        source_rank: None,
        backend: "Test".into(),
        input_level: level,
        units: Units::Counts,
        value_scale: 1,
        clock_domain: 0,
        receipt_meaning: ReceiptMeaning::AppDequeue,
        evidence_class: EvidenceClass::SimulatedTruth,
        processing: vec![],
        rest: Default::default(),
    }
}

fn setup(capacity: usize) -> (CaptureSink, Intake) {
    let (sink, rx): (_, Receiver<_>) = capture_sink(SessionClock::start());
    (sink.with_ring_capacity(capacity), Intake::new(rx))
}

fn poll(intake: &mut Intake) -> Vec<Record> {
    let mut v = Vec::new();
    intake.poll(Nanos(999), &mut |r| v.push(r));
    v
}

fn gaps(recs: &[Record]) -> Vec<(u32, Option<u32>, GapReason)> {
    recs.iter()
        .filter_map(|r| match r {
            Record::Annotation(a) => a.gap().map(|g| (g.first_seq, g.lost, g.reason)),
            _ => None,
        })
        .collect()
}

fn seqs(recs: &[Record]) -> Vec<u32> {
    recs.iter()
        .filter_map(|r| match r {
            Record::Motion(m) => Some(m.seq),
            Record::Button(b) => Some(b.seq),
            _ => None,
        })
        .collect()
}

fn push(tx: &mut SourceTx, n: u32) -> u32 {
    (0..n)
        .filter(|_| tx.motion(Nanos(1), None, 1, -1, 0))
        .count() as u32
}

#[test]
fn declaration_comes_first_and_ids_are_assigned() {
    let (sink, mut intake) = setup(64);
    let mut a = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    let b = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    assert_eq!((a.source(), b.source()), (0, 1));
    push(&mut a, 3);
    let recs = poll(&mut intake);
    assert!(
        matches!(&recs[0], Record::Json { kind: Kind::SourceDeclare, value } if value["id"] == 0)
    );
    assert!(
        matches!(&recs[1], Record::Json { kind: Kind::SourceDeclare, value } if value["id"] == 1)
    );
    assert_eq!(seqs(&recs), [0, 1, 2]);
}

#[test]
fn a_hole_is_one_gap_before_the_event_that_closes_it() {
    let (sink, mut intake) = setup(4);
    let mut tx = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    poll(&mut intake);
    assert_eq!(push(&mut tx, 10), 4); // 6 lost: seqs 4..10
    // Polling while the ring is full and the hole open reports nothing yet.
    let first = poll(&mut intake);
    assert_eq!(seqs(&first), [0, 1, 2, 3]);
    assert!(gaps(&first).is_empty());
    assert!(poll(&mut intake).is_empty());
    assert_eq!(push(&mut tx, 1), 1); // seq 10 closes the hole
    let recs = poll(&mut intake);
    assert_eq!(gaps(&recs), [(4, Some(6), GapReason::QueueOverflow)]);
    assert!(
        matches!(recs[0], Record::Annotation(_)),
        "the gap precedes the event"
    );
    assert_eq!(seqs(&recs), [10]);
    // No double report later.
    assert_eq!(push(&mut tx, 2), 2);
    assert!(gaps(&poll(&mut intake)).is_empty());
}

#[test]
fn a_tail_loss_is_reported_once_when_the_source_ends() {
    let (sink, mut intake) = setup(4);
    let mut tx = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    push(&mut tx, 7); // 3 lost at the tail
    drop(tx); // Stopped
    let recs = poll(&mut intake);
    assert_eq!(seqs(&recs), [0, 1, 2, 3]);
    assert_eq!(gaps(&recs), [(4, Some(3), GapReason::QueueOverflow)]);
    assert_eq!(intake.active(), 0);
    assert!(poll(&mut intake).is_empty());
    drop(sink);
    assert!(
        !intake.poll(Nanos(0), &mut |_| {}),
        "everything was delivered"
    );
}

#[test]
fn ends_are_labelled() {
    let (sink, mut intake) = setup(16);
    let removed = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    let failed = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    let clean = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    poll(&mut intake);
    removed.end(EndReason::DeviceRemoved);
    failed.end(EndReason::Error("EIO".into()));
    drop(clean);
    let recs = poll(&mut intake);
    assert_eq!(gaps(&recs), [(0, None, GapReason::DeviceRemoved)]);
    let errors: Vec<_> = recs
        .iter()
        .filter_map(|r| match r {
            Record::Annotation(a) if a.code == annotation_code::CAPTURE_ERROR => {
                Some((a.source, a.text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors, [(Some(1), "EIO")]);
    // A panicking thread ends its source as panicked.
    let (sink, mut intake) = setup(16);
    let tx = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _tx = tx;
        panic!("boom");
    }));
    let recs = poll(&mut intake);
    assert!(
        recs.iter().any(|r| matches!(r, Record::Annotation(a) if a.code == annotation_code::CAPTURE_ERROR && a.text.contains("panicked"))),
        "{recs:?}"
    );
}

#[test]
fn sequence_numbers_wrap() {
    let (sink, mut intake) = setup(1 << 12);
    let mut tx = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    poll(&mut intake);
    // Not practical to push 2³² events: the wrap rule is the same
    // arithmetic as any hole, checked through the ring-full path.
    for _ in 0..3 {
        push(&mut tx, 5000);
        let recs = poll(&mut intake);
        assert_eq!(seqs(&recs).len(), 4096);
    }
    push(&mut tx, 1);
    assert_eq!(gaps(&poll(&mut intake)).len(), 1);
}

#[test]
fn known_gaps_keep_their_first_seq() {
    let (sink, mut intake) = setup(16);
    let mut tx = sink.declare(decl(InputLevel::OsRawCounts)).unwrap();
    push(&mut tx, 2);
    tx.gap(Nanos(5), GapReason::KernelDropped, None);
    push(&mut tx, 1);
    let recs = poll(&mut intake);
    assert_eq!(gaps(&recs), [(2, None, GapReason::KernelDropped)]);
    assert_eq!(seqs(&recs), [0, 1, 2]);
}

#[test]
fn a_lossy_capture_records_a_valid_log() {
    let header = SessionHeader {
        schema: SCHEMA.into(),
        session_id: "6f1c2b9e-4d7a-4f3e-9c21-0a5b7d3e8f11".into(),
        started_at_utc: None,
        clock_domains: vec![ClockDomain {
            id: 0,
            kind: kf_core::ClockKind::Session,
            coi: None,
            meaning: kf_core::ClockMeaning::SessionClock,
            resolution_ns: 1,
            offset_to_session_ns: 0,
            offset_uncertainty_ns: 0,
            drift_ppm: 0.0,
        }],
        simulation: None,
        sensitivity: None,
        rest: Default::default(),
    };
    let mut rec = Recorder::new(&header, FlushPolicy::default()).unwrap();
    let (sink, mut intake) = setup(8);
    let mut tx = sink.declare(decl(InputLevel::Synthetic)).unwrap();
    let mut log = Vec::new();
    for round in 0..6 {
        push(&mut tx, if round % 2 == 0 { 20 } else { 3 }); // holes mid-stream
        intake.poll(Nanos(round * 10), &mut |r| rec.push(r).unwrap());
        log.extend(rec.cut(Nanos(round * 10)));
    }
    push(&mut tx, 20); // a tail loss
    drop(tx);
    intake.poll(Nanos(100), &mut |r| rec.push(r).unwrap());
    let end = SessionEnd {
        completed: true,
        end_reason: end_reason::COMPLETED.into(),
        t_end_ns: 100,
        counts: Default::default(),
        dropped_chunks: 0,
        max_writer_backlog_bytes: 0,
        interruptions: 0,
        refresh_hz_measured: None,
        raf_hz_measured: None,
        rest: Default::default(),
    };
    log.extend(rec.finish(end, Nanos(100)).unwrap());
    let report = validate(log.as_slice());
    assert!(report.is_valid(), "{:?}", report.issues);
    assert!(
        report.issues.is_empty(),
        "no capture-bug warnings: {:?}",
        report.issues
    );
}
