use super::{FrameMessage, Run, Settings, header, initial_controls, session_domain};
use crate::live::{event_for_source, take_input};
use crate::synthetic::declaration;
use kf_core::input::{button, button_state};
use kf_core::{FrameTiming, Nanos, ValueScale};
use kf_input::{Intake, SessionClock, capture_sink};
use kf_sim::{Scenario, SimRecord, TrialState};
use kf_telemetry::{FlushPolicy, Recorder};
use rtrb::RingBuffer;
use std::hint::black_box;

const FRAME_NS: i64 = 6_060_606;
const WARMUP: i64 = 360;
const FRAMES: i64 = 4_950;

#[test]
fn n5_steady_state_allocations() {
    let control = allocation_counter::measure(|| drop(black_box(Box::new(1_u8))));
    assert_eq!(
        control.count_total, 1,
        "allocation counter positive control"
    );
    check_steady_frames(1_000, 1);
    check_steady_frames(8_000, 3);
}

fn check_steady_frames(hz: i64, concurrent: u32) {
    let settings = Settings::default();
    let mut cfg = settings.sim_config(ValueScale::X1);
    let Scenario::StaticFlick(ref mut flick) = cfg.scenario else {
        unreachable!("allocation fixture uses static flick");
    };
    flick.concurrent = concurrent;
    let header = header(
        &cfg,
        settings,
        kf_store::new_session_id(),
        vec![session_domain()],
        None,
        None,
    );
    let mut recorder = Recorder::new(&header, FlushPolicy::default()).unwrap();
    let mut run = Run::new(cfg).unwrap();
    let (sink, side) = capture_sink(SessionClock::start());
    let mut source = sink.declare(declaration()).unwrap();
    let mut intake = Intake::new(side);
    let (mut into_sim, mut input) = RingBuffer::new(1 << 14);
    let mut lookahead = None;
    let mut events = Vec::with_capacity(1 + (1 << 14));
    let mut message = FrameMessage::buffered();
    let mut group = Vec::new();
    let mut motion_at = 0;
    let mut motion_dir = 1;
    let mut moves = 0;
    let mut shots = 0;
    let mut hits = 0;
    let mut groups = 0;

    let mut drawless_frame = |i| {
        let now = Nanos(i * FRAME_NS);
        while motion_at <= now.0 {
            assert!(source.motion(Nanos(motion_at), None, motion_dir, 0, 0));
            motion_dir = -motion_dir;
            motion_at += 1_000_000_000 / hz;
            moves += 1;
        }
        if i > 0 && i % 220 == 0 {
            let [x, y, z] = run.sim.targets()[0].pos_m;
            let camera = run.sim.camera();
            let s = run.sim.config().sensitivity;
            let dx = ((x.atan2(-z) - camera.yaw_rad()) / (s.yaw_rad_per_unit * s.sens_x)).round();
            let dy = ((camera.pitch_rad() - y.atan2(x.hypot(z)))
                / (s.pitch_rad_per_unit * s.sens_y))
                .round();
            assert!(source.motion(now, None, dx as i32, dy as i32, 0));
            assert!(source.button(now, None, button::LEFT, button_state::DOWN));
            assert!(source.button(now, None, button::LEFT, 0));
        }

        assert!(intake.poll(now, &mut |record| {
            let event = event_for_source(&record, 0);
            recorder.push(record).unwrap();
            if let Some(event) = event {
                into_sim.push(event).unwrap();
            }
        }));
        take_input(&mut input, &mut lookahead, &mut events, now);
        let start = initial_controls(now);
        run.step(
            now,
            now,
            if i == 0 { &start } else { &[] },
            events.iter().copied(),
            &mut message,
        )
        .unwrap();
        for record in &message.records {
            if let SimRecord::Shot(shot) = record {
                shots += 1;
                hits += u64::from(shot.hit);
            }
        }
        message.timing = Some(FrameTiming {
            frame: run.next_frame - 1,
            t_submit_ns: now,
            t_present_ns: None,
            cpu_ns: 0,
            gpu_ns: None,
        });
        message.encode(&mut recorder).unwrap();
        if recorder.due(now) {
            recorder.cut_into(now, &mut group);
            assert!(!black_box(group.as_slice()).is_empty());
            recorder.written(recorder.bytes_written());
            groups += 1;
        }
    };

    for frame in 0..WARMUP {
        drawless_frame(frame);
    }
    let info = allocation_counter::measure(|| {
        for frame in WARMUP..WARMUP + FRAMES {
            drawless_frame(frame);
        }
    });

    assert_eq!(run.next_frame as i64, WARMUP + FRAMES);
    assert!(matches!(run.sim.trial_state(), TrialState::Running { .. }));
    println!(
        "N5 {hz} Hz, {concurrent} concurrent targets, {FRAMES} measured frames after {WARMUP} warm-up: {} allocations, {} bytes. Fixture encoded {moves} periodic motions, {hits}/{shots} hits and {groups} groups.",
        info.count_total, info.bytes_total
    );
    assert!(moves >= hz * 30 && shots >= 20 && hits >= 20 && groups >= 285);
    assert_eq!(
        info.count_total, 0,
        "{hz} Hz steady-state allocations: {info:?}"
    );
    assert_eq!(info.bytes_total, 0, "{hz} Hz steady-state requested bytes");
}
