//! E10 corpus for all training families, including witnessed target paths
//! and official score inputs. CI exercises these native and under WASI.

use kf_core::input::{button, button_state};
use kf_core::records::{control_action, target_event};
use kf_core::units::RAD_PER_DEG;
use kf_core::{Button, InputEvent, LinearSensitivity, Motion, Nanos, ValueScale};
use kf_sim::hash::Fnv;
use kf_sim::replay::{Item, Replay};
use kf_sim::training::Family;
use kf_sim::{Control, FlickConfig, FrameIn, Outcome, Scenario, Sim, SimConfig, SimRecord};

const MS: i64 = 1_000_000;
const FRAME_NS: i64 = 10 * MS;
const LAST_FRAME: u64 = 110;
const RAD_PER_COUNT: f64 = 0.0005;

fn scenarios() -> impl Iterator<Item = Scenario> {
    let static_flick = Scenario::StaticFlick(FlickConfig {
        targets: 4,
        directions: 4,
        ..FlickConfig::default()
    });
    std::iter::once(static_flick).chain(Family::ALL.into_iter().map(|family| {
        let Scenario::Training(_, mut config) = family.preset() else {
            unreachable!("every training preset has a family");
        };
        if family.tracks() {
            config.targets.time_limit_ms = 1_000;
            // Within the target radius in both axes while aiming at home.
            config.motion_rad = 0.005;
        } else {
            config.targets.targets = 4;
            config.targets.directions = 4;
            config.spacing_ms = 20;
        }
        if family == Family::Reflex {
            config.targets.lifetime_ms = 100;
        }
        if family == Family::Precision {
            config.score_scale = 200;
            config.weight_accuracy = false;
        }
        Scenario::Training(family, config)
    }))
}

fn aim_at(sim: &Sim, yaw: f64, pitch: f64, time: Nanos, seq: u32) -> InputEvent {
    let current = sim.camera();
    InputEvent::Motion(Motion {
        t_ns: time,
        src_ts_ns: None,
        dx: (yaw / RAD_PER_COUNT - current.yaw_units() as f64).round() as i32,
        dy: (-pitch / RAD_PER_COUNT - current.pitch_units() as f64).round() as i32,
        seq,
        source: 0,
        flags: 0,
    })
}

fn click(time: Nanos, seq: u32, state: u8) -> InputEvent {
    InputEvent::Button(Button {
        t_ns: time,
        src_ts_ns: None,
        seq,
        source: 0,
        button: button::LEFT,
        state,
    })
}

fn sim_config(scenario: Scenario) -> SimConfig {
    let mut config = SimConfig::new(
        LinearSensitivity {
            yaw_rad_per_unit: RAD_PER_COUNT,
            pitch_rad_per_unit: RAD_PER_COUNT,
            sens_x: 1.0,
            sens_y: 1.0,
            invert_y: false,
        },
        ValueScale::X1,
        0x6b66_7a78,
    );
    config.scenario = scenario;
    config
}

fn corpus_run(scenario: Scenario) -> String {
    let config = sim_config(scenario);
    let mut sim = Sim::new(config.clone()).unwrap();
    let mut replay = Replay::new(config).unwrap();
    let mut records_hash = Fnv::new();
    let mut scene_hash = Fnv::new();
    let mut seq = 0;
    let mut spawn_centers = Vec::new();
    let mut peak_targets = 0;
    for frame in 0..=LAST_FRAME {
        let now = Nanos(frame as i64 * FRAME_NS);
        let ctl = |action| Control {
            t_ns: now,
            action,
            reason: 0,
            new_source: None,
        };
        let start = [ctl(control_action::START_TRIAL)];
        let end = [ctl(control_action::END)];
        let mut events = Vec::new();
        if frame == 0 {
            // Click before any target spawns. It costs accuracy in flick.
            events.extend([click(now, seq, button_state::DOWN), click(now, seq + 1, 0)]);
        } else if scenario.tracks() {
            if frame == 50 {
                // The first half stays in the target, then the second half
                // stays at an aim angle well outside its entire motion range.
                events.push(aim_at(&sim, 40.0 * RAD_PER_DEG, 0.0, now, seq));
                events.extend([
                    click(now, seq + 1, button_state::DOWN),
                    click(now, seq + 2, 0),
                ]);
            }
        } else if let Some(target) = sim.targets().first()
            && !(scenario.id() == Family::Reflex.id() && target.id == 0)
        {
            let center = sim.target_position_after(target, Nanos(FRAME_NS));
            let (yaw, pitch) = kf_sim::geom::relative_angles(center, 0.0, 0.0);
            events.push(aim_at(&sim, yaw, pitch, now, seq));
            events.extend([
                click(now, seq + 1, button_state::DOWN),
                click(now, seq + 2, 0),
            ]);
        }
        seq += events.len() as u32;
        let mut records = Vec::new();
        sim.run_frame(
            FrameIn {
                frame,
                t_start_ns: Nanos((now.0 - FRAME_NS).max(0)),
                t_input_cutoff_ns: now,
                ticks: None,
            },
            if frame == 0 { &start } else { &[] },
            events.iter().copied(),
            if frame == LAST_FRAME { &end } else { &[] },
            &mut records,
        )
        .unwrap();
        peak_targets = peak_targets.max(sim.targets().len());
        for target in sim.targets() {
            scene_hash.u32(target.id);
            for coord in sim.target_position(target) {
                scene_hash.f64(coord);
            }
        }
        for event in events {
            replay.push(Item::Event(event));
        }
        for rec in records {
            records_hash.bytes(format!("{rec:?}").as_bytes());
            if let SimRecord::Target(target) = &rec
                && target.event == target_event::SPAWN
            {
                spawn_centers.push(target.pos_m);
            }
            replay.push(match rec {
                SimRecord::Frame(f) => Item::Frame(f),
                SimRecord::Drain(d) => Item::Drain(d),
                SimRecord::Control(c) => Item::Control(c),
                rec => Item::Logged(rec),
            });
        }
        replay.end_group();
    }
    let report = replay.finish();
    assert!(report.identical(), "{}: {report:?}", scenario.id());
    assert_eq!(report.frames, LAST_FRAME + 1);
    assert_eq!(report.state_hash, sim.state_hash(), "{}", scenario.id());
    assert_eq!(report.attempts, sim.attempts(), "{}", scenario.id());
    let [attempt] = &report.attempts[..] else {
        panic!("one completed attempt: {report:?}");
    };
    assert_eq!(
        attempt.outcome,
        Some(Outcome::Complete),
        "{}",
        scenario.id()
    );
    if scenario.tracks() {
        assert_eq!(attempt.duration_ns, 1_000 * MS);
        assert_eq!(
            (attempt.tracking_ticks, attempt.tracking_on_target_ticks),
            (1_000, 500)
        );
        assert_eq!(attempt.score(), Some(500));
        assert_eq!(attempt.shots, 0);
    } else {
        let reflex = scenario.id() == Family::Reflex.id();
        let kills = if reflex { 3 } else { 4 };
        assert_eq!(attempt.shots, kills + 1, "{}", scenario.id());
        assert_eq!(attempt.hits, kills, "{}", scenario.id());
        assert_eq!(attempt.kills, kills, "{}", scenario.id());
        assert_eq!(attempt.timeouts, u64::from(reflex));
        assert_eq!(attempt.shots_without_target, 1);
        assert_eq!(attempt.tracking_ticks, 0);
        // The script aims on the frame after a target becomes visible.
        // With the fixed 10 ms frame boundaries this gives exact durations
        // and integer scores, including the deliberately unweighted preset.
        let (duration_ms, score) = match scenario.id() {
            "flick.static" => (79, 4050),
            "flick.dynamic" | "flick.centre_out" => (139, 2302),
            "flick.switching" => (49, 6530),
            "flick.reflex" => (219, 1027),
            "flick.precision" => (139, 5755),
            id => panic!("missing score fixture for {id}"),
        };
        assert_eq!(attempt.duration_ns, duration_ms * MS, "{}", scenario.id());
        assert_eq!(attempt.score(), Some(score), "{}", scenario.id());
    }
    if scenario.id() == Family::CentreOut.id() {
        for (i, center) in spawn_centers.into_iter().enumerate() {
            assert_eq!(center == [0.0, 0.0, -10.0], i % 2 == 0);
        }
    }
    if scenario.id() == Family::Switching.id() {
        assert_eq!(peak_targets, 4);
    }
    format!(
        "{} {:#018x} {:#018x} {:#018x}",
        scenario.id(),
        sim.state_hash(),
        records_hash.0,
        scene_hash.0,
    )
}

#[test]
fn training_records_paths_and_scores_are_pinned() {
    let runs: Vec<_> = scenarios().map(corpus_run).collect();
    assert_eq!(
        runs,
        PINNED,
        "training corpus changed:\n{}",
        runs.join("\n")
    );
}

// State hash, record digest, and scene path digest for each family.
const PINNED: [&str; 8] = [
    "flick.static 0xf184c90a6c56b216 0x8501db2c5e56ceb5 0xaf6eca8a1470dc13",
    "flick.dynamic 0x782fd04f49df2c97 0xe9596e97f93b51d8 0x4ab3ca058473e13f",
    "flick.centre_out 0x073ce796f5b5a0b5 0x3f8552337978bcae 0xa507b7554e004451",
    "flick.switching 0xe67a3479a26a30ed 0x6bff567d6ddc6f6c 0x908f4e1ac4d7572e",
    "flick.reflex 0x63dfb5c423b3665f 0xaba8f40b2e0022ad 0x838236e703867dd8",
    "flick.precision 0x72fe311ada6e16cb 0xbe6706727150dc30 0xaf6eca8a1470dc13",
    "tracking.smooth 0x20a80aa8ae04de67 0x737e7dd89fdd9f7a 0xd10ac766e909076a",
    "tracking.reactive 0xa1cb4a244236dd0a 0x1dad80cbe5f16220 0x5db9dbc7b221368f",
];

#[test]
fn moving_families_require_supported_geometry_and_timing() {
    let Scenario::Training(dynamic, mut config) = Family::DynamicFlick.preset() else {
        unreachable!("dynamic flick preset");
    };
    config.motion_rad = 0.0;
    assert!(matches!(
        Sim::new(sim_config(Scenario::Training(dynamic, config))),
        Err(kf_sim::ConfigError::Scenario(_))
    ));

    let Scenario::Training(tracking, mut config) = Family::SmoothTracking.preset() else {
        unreachable!("tracking preset");
    };
    config.targets.targets = 2;
    config.targets.concurrent = 2;
    assert!(matches!(
        Sim::new(sim_config(Scenario::Training(tracking, config))),
        Err(kf_sim::ConfigError::Scenario(_))
    ));
}
