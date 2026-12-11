mod live;
mod session;
mod synthetic;
mod timing;
mod window;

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
    const USAGE: &str = "kf-trainer [--x11-device ID] | --synthetic DIR | --preview-frames N | --benchmark SECONDS DIR [--foreground] [--realtime-render]";
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => window::run(Launch::Preview)?,
        [flag] if flag == "--help" || flag == "-h" => println!("{USAGE}"),
        [flag, path] if flag == "--synthetic" => {
            println!("{}", synthetic::record(Path::new(path))?.display())
        }
        [flag, value] if flag == "--x11-device" => {
            let id = value
                .to_str()
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|&v| v > 1)
                .ok_or_else(|| {
                    io::Error::other("Expected a numeric X11 device ID greater than 1.")
                })?;
            window::run(Launch::X11(id))?;
        }
        [flag, value] if flag == "--preview-frames" => {
            let frames = value
                .to_str()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| io::Error::other("Expected a positive frame count."))?;
            window::run(Launch::PreviewTiming(frames))?;
        }
        [flag, seconds, root, options @ ..] if flag == "--benchmark" => {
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
            window::run(Launch::Benchmark(Benchmark {
                duration: Duration::from_secs(seconds),
                root: PathBuf::from(root),
                foreground,
                realtime_render,
            }))?;
        }
        _ => return Err(io::Error::other(USAGE).into()),
    }
    Ok(())
}
