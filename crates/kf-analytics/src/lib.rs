//! Derived, portable analysis of KineForge sessions. Reads a supplied KFLOG
//! stream and leaves its records untouched.

mod directional_bias;
mod fitts;
mod static_flick;
mod tracking;
mod trajectory;
mod trajectory_report;

pub use directional_bias::DirectionalBias;
pub use fitts::FittsThroughput;
pub use static_flick::{
    AnalysisError, InputProvenance, StaticFlickReport, StaticFlickShot, StaticFlickSummary,
    TrajectoryStatus, analyze_static_flick,
};
pub use tracking::{TrackingReport, TrackingSummary, analyze_tracking};
pub use trajectory::TrajectoryMetrics;

/// Reads the committed session header for callers that dispatch by scenario.
pub fn recorded_scenario(log: impl std::io::Read) -> Result<Option<String>, AnalysisError> {
    let groups = kf_telemetry::GroupReader::new(log).map_err(AnalysisError::Read)?;
    for group in groups {
        for record in group.records() {
            if let kf_telemetry::Record::Json {
                kind: kf_telemetry::Kind::SessionHeader,
                value,
            } = record
            {
                return Ok(value["scenario"]["id"].as_str().map(str::to_owned));
            }
        }
    }
    Err(AnalysisError::Invalid("missing session header"))
}
