//! The browser trainer shares its simulation, renderer and log format with native KineForge.

#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(any(test, target_arch = "wasm32"))]
mod bundle;
#[cfg(target_arch = "wasm32")]
mod odd;
#[cfg(target_arch = "wasm32")]
mod render;
#[cfg(any(test, target_arch = "wasm32"))]
mod session;

#[cfg(test)]
mod tests {
    use crate::{bundle, session::Trial};
    use kf_core::Nanos;
    use kf_core::records::control_reason;
    use kf_sim::flick::DEFAULT_RAD_PER_COUNT;
    use kf_telemetry::{replay, validate};

    const ID: &str = "00000000-0000-4000-8000-000000000008";

    #[test]
    fn live_demos_advance_without_recording() {
        for id in [
            "flick.static",
            "flick.dynamic",
            "flick.centre_out",
            "flick.switching",
            "flick.reflex",
            "flick.precision",
            "tracking.smooth",
            "tracking.reactive",
        ] {
            let scenario = kf_sim::Scenario::from_id(id).unwrap();
            let mut demo = Trial::with_scenario(scenario, false).unwrap();
            let mut moved = false;
            let mut max_targets = 0;
            for step in 0..=360 {
                let interval = if scenario.tracks() {
                    1_000_000_000 / 30
                } else {
                    20_000_000
                };
                let frame = demo.demo_frame(Nanos(step * interval)).unwrap();
                moved |= frame["aim"] != serde_json::json!([0.0, 0.0]);
                let targets = frame["targets"].as_array().unwrap();
                max_targets = max_targets.max(targets.len());
                for target in targets {
                    assert!(target[2].as_f64().unwrap() > 0.0);
                }
            }
            assert!(moved, "{id}");
            assert_eq!(max_targets, if id == "flick.switching" { 4 } else { 1 });
            if !scenario.tracks() {
                assert!(demo.score()["hits"].as_u64().unwrap() > 0, "{id}");
            }
            assert!(demo.cut(true).is_empty());
        }
    }

    #[test]
    fn pointer_practice_applies_ordered_input_without_recording() {
        let mut trial = Trial::pointer_practice().unwrap();
        let [x, y, z] = trial.scene().targets[0].center_m;
        let dx = libm::atan2(x, -z) / DEFAULT_RAD_PER_COUNT;
        let dy = -libm::atan2(y, libm::hypot(x, z)) / DEFAULT_RAD_PER_COUNT;

        assert!(
            trial
                .open(ID.into(), true, 5000, "webgpu", Nanos(0))
                .is_err()
        );
        assert!(trial.advance(Nanos(0)).is_err());
        assert!(trial.advance_pointer(Nanos(0), &[0.0]).is_err());
        assert!(
            trial
                .advance_pointer(Nanos(0), &[f64::NAN, 1.0, 0.0])
                .is_err()
        );
        assert!(trial.advance_pointer(Nanos(0), &[0.0, 0.0, 2.0]).is_err());
        assert!(trial.advance_pointer(Nanos(0), &[0.0; 4097 * 3]).is_err());

        // First click misses, motion aims at the target, second click hits.
        let input = [
            0.0, 0.0, 1.0, 0.0, 0.0, -1.0, dx, dy, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, -1.0,
        ];
        trial.advance_pointer(Nanos(0), &[]).unwrap();
        trial.store_frame(None).unwrap();
        trial.advance_pointer(Nanos(16_000_000), &input).unwrap();
        trial.store_frame(Some(Nanos(16_000_500))).unwrap();
        assert_eq!(trial.score()["shots"], 2);
        assert_eq!(trial.score()["hits"], 1);
        assert!(trial.cut(true).is_empty());
        assert!(trial.finish(None, Some(60.0), false).unwrap().is_empty());

        let mut scripted = Trial::new().unwrap();
        assert!(scripted.advance_pointer(Nanos(0), &input).is_err());
        assert!(
            !scripted
                .open(ID.into(), true, 5000, "webgpu", Nanos(0))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn scripted_bundle_replays_across_visibility_change() {
        let mut trial = Trial::new().unwrap();
        assert_eq!(trial.scene().targets.len(), 1);
        let origin = Nanos(1_234_500_000);
        let mut log = trial.open(ID.into(), true, 5000, "webgpu", origin).unwrap();
        let mut max_group = log.len();
        trial.written(log.len() as u64);
        for frame in 0..110 {
            let now = Nanos(frame * 16_666_667);
            match frame {
                40 => trial.visibility(now, true).unwrap(),
                41..69 => continue,
                69 => trial.visibility(now, false).unwrap(),
                _ => {
                    trial.advance(now).unwrap();
                    trial.store_frame(Some(Nanos(now.0 + 500))).unwrap();
                }
            }
            let group = trial.cut(false);
            max_group = max_group.max(group.len());
            log.extend(group);
            trial.written(log.len() as u64);
        }
        assert!(trial.score()["hits"].as_u64().unwrap() >= 3);
        trial
            .end(Nanos(1_850_000_000), control_reason::USER)
            .unwrap();
        let group = trial.cut(true);
        max_group = max_group.max(group.len());
        log.extend(group);
        trial.written(log.len() as u64);
        log.extend(trial.finish(None, Some(60.0), false).unwrap());
        let report = validate::validate(log.as_slice());
        let header = report.header.unwrap();
        assert_eq!(header.clock_domains[0].offset_to_session_ns, 0);
        assert_eq!(header.clock_domains[1].offset_to_session_ns, -origin.0);
        assert_eq!(
            report.session_end.unwrap().max_writer_backlog_bytes,
            max_group as u64
        );
        let archive = bundle::pack(&log).unwrap();
        let read = bundle::inspect(&archive).unwrap();
        assert_eq!(read["id"], ID);
        assert_eq!(read["scenario"], kf_sim::flick::SCENARIO_ID);
        assert_eq!(read["source"]["input_level"], "synthetic");
        let expected = kf_analytics::analyze_static_flick(log.as_slice()).unwrap();
        assert_eq!(
            read["static_flick"]["shots"],
            serde_json::to_value(expected.shots).unwrap()
        );
        assert_eq!(read["end"]["interruptions"], 1);
        assert_eq!(read["replay"]["identical"], true);
    }

    #[test]
    fn rejected_group_finishes_from_last_durable_boundary() {
        let mut trial = Trial::new().unwrap();
        let mut log = trial
            .open(ID.into(), false, 1_000_000, "webgl2", Nanos(0))
            .unwrap();
        for frame in 0..60 {
            trial.advance(Nanos(frame * 16_666_667)).unwrap();
            trial.store_frame(None).unwrap();
            if frame < 20 {
                log.extend(trial.cut(false));
                trial.written(log.len() as u64);
            }
        }
        assert!(!trial.cut(true).is_empty());
        let saved = log.len() as u64;
        log.extend(trial.finish(Some(saved), Some(60.0), false).unwrap());
        let report = validate::validate(log.as_slice());
        assert!(report.is_valid() && report.complete, "{:?}", report.issues);
        let end = report.session_end.unwrap();
        assert_eq!(end.end_reason, "storage_error");
        assert!(end.dropped_chunks > 0);
        assert!(replay::replay(log.as_slice()).unwrap().report.identical());
    }
}
