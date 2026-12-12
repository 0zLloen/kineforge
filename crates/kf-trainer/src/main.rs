mod latency_patch;
mod live;
mod practice;
mod results;
mod results_ui;
mod session;
mod synthetic;
mod timing;
mod ui;
mod window;

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use window::{Benchmark, Launch};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kf-trainer: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "kf-trainer [--x11-device ID] [--latency-patch] | --synthetic DIR | --preview-frames N | --benchmark SECONDS DIR [--foreground] [--realtime-render]\n  Add --scenario ID_OR_JSON [--seed INTEGER] to select a versioned scenario.\n  Use --show-settings [--sensitivity FACTOR] [--vertical-fov DEGREES] for a condition fingerprint.\n  Add --experiment PLAN_JSON --block INDEX to record one scheduled block.";
    let (mut args, settings, fixed_scenario, experiment) =
        launch_settings(std::env::args_os().skip(1))?;
    let latency_patch = take_latency_patch(&mut args)?;
    if latency_patch && settings.scenario.tracks() {
        return Err("The optical patch needs a click-based scenario.".into());
    }
    let fixed_scenario = fixed_scenario || latency_patch;
    match args.as_slice() {
        [] if latency_patch && experiment.is_none() => {
            window::run(Launch::OpticalPatch(None), settings, fixed_scenario, None)?;
        }
        [] if experiment.is_none() => window::run(Launch::Preview, settings, fixed_scenario, None)?,
        [flag] if flag == "--help" || flag == "-h" => println!("{USAGE}"),
        [flag] if flag == "--show-settings" => {
            let configuration = configuration(settings);
            let fingerprint =
                kf_telemetry::manifest::sha256_hex(serde_json::to_vec(&configuration)?.as_slice())?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"configuration": configuration, "configuration_sha256": fingerprint})
                )?
            );
        }
        [flag, path] if flag == "--synthetic" => {
            println!(
                "{}",
                synthetic::record(Path::new(path), settings, experiment)?.display()
            )
        }
        [flag, value] if flag == "--x11-device" => {
            let id = value
                .to_str()
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|&v| v > 1)
                .ok_or_else(|| {
                    io::Error::other("Expected a numeric X11 device ID greater than 1.")
                })?;
            let launch = if latency_patch {
                Launch::OpticalPatch(Some(id))
            } else {
                Launch::X11(id)
            };
            window::run(launch, settings, fixed_scenario, experiment)?;
        }
        [flag, value] if flag == "--preview-frames" && experiment.is_none() => {
            let frames = value
                .to_str()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| io::Error::other("Expected a positive frame count."))?;
            window::run(
                Launch::PreviewTiming(frames),
                settings,
                fixed_scenario,
                None,
            )?;
        }
        [flag, seconds, root, options @ ..] if flag == "--benchmark" && experiment.is_none() => {
            let foreground = options.iter().any(|option| option == "--foreground");
            let realtime_render = options.iter().any(|option| option == "--realtime-render");
            if options.len() != usize::from(foreground) + usize::from(realtime_render) {
                return Err(USAGE.into());
            }
            let seconds = seconds
                .to_str()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| {
                    io::Error::other("Expected a positive benchmark duration in seconds.")
                })?;
            window::run(
                Launch::Benchmark(Benchmark {
                    duration: Duration::from_secs(seconds),
                    root: PathBuf::from(root),
                    foreground,
                    realtime_render,
                }),
                settings,
                fixed_scenario,
                None,
            )?;
        }
        _ => return Err(io::Error::other(USAGE).into()),
    }
    Ok(())
}

fn take_latency_patch(args: &mut Vec<OsString>) -> io::Result<bool> {
    let before = args.len();
    args.retain(|arg| arg != "--latency-patch");
    match (before - args.len(), args.as_slice()) {
        (0, _) => Ok(false),
        (1, []) => Ok(true),
        (1, [flag, _]) if flag == "--x11-device" => Ok(true),
        _ => Err(io::Error::other(
            "Use --latency-patch once with preview/practice or --x11-device ID.",
        )),
    }
}

type LaunchSettings = (
    Vec<OsString>,
    session::Settings,
    bool,
    Option<kf_sim::experiment::ExperimentLink>,
);

fn launch_settings(
    args: impl Iterator<Item = OsString>,
) -> Result<LaunchSettings, Box<dyn std::error::Error>> {
    let mut args = args;
    let mut remaining = Vec::new();
    let mut settings = session::Settings::default();
    let mut scenario = None;
    let mut seed = None;
    let mut plan = None;
    let mut block = None;
    let mut sensitivity = None;
    let mut vertical_fov = None;
    while let Some(argument) = args.next() {
        let destination = match argument.to_str() {
            Some("--scenario") => &mut scenario,
            Some("--seed") => &mut seed,
            Some("--experiment") => &mut plan,
            Some("--block") => &mut block,
            Some("--sensitivity") => &mut sensitivity,
            Some("--vertical-fov") => &mut vertical_fov,
            _ => {
                remaining.push(argument);
                continue;
            }
        };
        if destination.is_some() {
            return Err(format!("Duplicate option {}", argument.to_string_lossy()).into());
        }
        *destination = Some(
            args.next()
                .ok_or_else(|| format!("{} needs a value", argument.to_string_lossy()))?,
        );
    }
    if let Some(value) = &scenario {
        settings.scenario = if let Some(preset) = value.to_str().and_then(kf_sim::Scenario::from_id)
        {
            preset
        } else {
            let value = serde_json::from_reader(std::fs::File::open(Path::new(value))?)?;
            kf_telemetry::replay::scenario_from_metadata(&value)?
        };
    }
    if let Some(value) = &seed {
        let text = value.to_str().ok_or("Seed must be an unsigned integer")?;
        settings.seed = match text.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16)?,
            None => text.parse()?,
        };
    }
    if let Some(value) = sensitivity {
        settings.sensitivity = value
            .to_str()
            .and_then(|v| v.parse().ok())
            .filter(|v| (0.1..=5.0).contains(v))
            .ok_or("Sensitivity must be a factor between 0.1 and 5")?;
    }
    if let Some(value) = vertical_fov {
        settings.vertical_fov_deg = value
            .to_str()
            .and_then(|v| v.parse().ok())
            .filter(|v| (25.0..=115.0).contains(v))
            .ok_or("Vertical FOV must be between 25 and 115 degrees")?;
    }
    let experiment =
        match (plan, block) {
            (None, None) => None,
            (Some(path), Some(index)) if seed.is_none() && scenario.is_some() => {
                let plan: kf_sim::experiment::ExperimentPlan =
                    serde_json::from_reader(std::fs::File::open(path)?)?;
                let index: usize = index
                    .to_str()
                    .ok_or("Block index must be an unsigned integer")?
                    .parse()?;
                let schedule = plan.schedule()?;
                let block = schedule
                    .get(index)
                    .ok_or("Block index is outside the experiment schedule")?;
                settings.seed = block.simulation_seed;
                let mut link = plan.block_link(block);
                let actual = kf_telemetry::manifest::sha256_hex(
                    serde_json::to_vec(&configuration(settings))?.as_slice(),
                )?;
                if let Some(expected) = &link.configuration_sha256 {
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(format!(
                            "Settings do not match condition {:?} in block {index}",
                            link.condition_id
                        )
                        .into());
                    }
                } else {
                    link.deviations
                        .push("condition_configuration_unpinned".into());
                }
                link.configuration_sha256 = Some(actual);
                Some(link)
            }
            _ => return Err(
                "Use --experiment and --block together with --scenario. The plan selects the seed."
                    .into(),
            ),
        };
    kf_sim::Sim::new(settings.sim_config(kf_core::ValueScale::X1))
        .map_err(|error| format!("Invalid scenario: {error:?}"))?;
    Ok((remaining, settings, scenario.is_some(), experiment))
}

fn configuration(settings: session::Settings) -> serde_json::Value {
    let (scenario, scoring) = kf_telemetry::replay::scenario_metadata(&settings.scenario);
    serde_json::json!({
        "scenario": scenario,
        "scoring": scoring,
        "sensitivity": settings.sensitivity,
        "vertical_fov_deg": settings.vertical_fov_deg,
    })
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    fn optical_patch_is_opt_in_for_interactive_launches_only() {
        let mut args = vec!["--latency-patch".into(), "--x11-device".into(), "9".into()];
        assert!(take_latency_patch(&mut args).unwrap());
        assert_eq!(args, ["--x11-device", "9"]);
        assert!(!take_latency_patch(&mut args).unwrap());
        for mut args in [
            vec!["--latency-patch".into(), "--latency-patch".into()],
            vec![
                "--latency-patch".into(),
                "--preview-frames".into(),
                "10".into(),
            ],
        ] {
            assert!(take_latency_patch(&mut args).is_err());
        }
    }
}
