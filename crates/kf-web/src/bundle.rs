use kf_telemetry::{kfz, manifest::Manifest, recover, replay, validate};
use serde_json::{Value, json};
use std::io::{Cursor, Read};

// Limits the transient copies needed by the browser's in-memory ZIP bridge.
pub(crate) const MAX_IMPORT_BYTES: u64 = 64 << 20;

// Keep chart and table data bounded for large imports. The summary and the
// underlying recording still describe the entire session.
const MAX_RESULT_SHOTS: usize = 1_024;

pub(crate) fn pack(raw: &[u8]) -> Result<Vec<u8>, String> {
    let recovered;
    let raw = match recover::recover(raw) {
        recover::Outcome::Complete { .. } => raw,
        recover::Outcome::Recovered(sidecar) => {
            let mut stream =
                recover::recovered_stream(raw, &sidecar).ok_or("invalid recovery sidecar")?;
            let mut bytes = Vec::new();
            stream
                .read_to_end(&mut bytes)
                .map_err(|err| err.to_string())?;
            recovered = bytes;
            &recovered
        }
        recover::Outcome::Unrecoverable(err) => return Err(err),
    };
    validate_complete(raw)?;
    let mut manifest = Manifest::from_log(raw).map_err(|err| err.to_string())?;
    manifest
        .files
        .insert(kfz::RAW.into(), manifest.session_identity_sha256.clone());
    let json = serde_json::to_vec(&manifest).map_err(|err| err.to_string())?;
    let mut writer = kfz::KfzWriter::new(Cursor::new(Vec::new()));
    writer
        .add(kfz::RAW, &mut &*raw)
        .map_err(|err| err.to_string())?;
    writer
        .add("manifest.json", &mut json.as_slice())
        .map_err(|err| err.to_string())?;
    writer.add_format_md().map_err(|err| err.to_string())?;
    writer
        .finish()
        .map(|cursor| cursor.into_inner())
        .map_err(|err| err.to_string())
}

pub(crate) fn inspect(input: &[u8]) -> Result<Value, String> {
    if input.len() as u64 > MAX_IMPORT_BYTES {
        return Err("session files over 64 MiB are not supported in this browser build".into());
    }
    let mut unpacked = Vec::new();
    let raw = if input.starts_with(b"PK") {
        kfz::unpack(
            Cursor::new(input),
            kfz::Limits {
                total: MAX_IMPORT_BYTES,
                member: MAX_IMPORT_BYTES,
            },
            |name, data| {
                if name == kfz::RAW {
                    data.read_to_end(&mut unpacked)?;
                }
                Ok(())
            },
        )
        .map_err(|err| err.to_string())?;
        &unpacked[..]
    } else {
        input
    };
    let valid = validate_complete(raw)?;
    let header = valid.header.ok_or("missing session header")?;
    let source = header
        .simulation
        .as_ref()
        .and_then(|sim| valid.sources.get(&sim.input_source))
        .map(|source| {
            json!({
                "input_level": source.input_level,
                "evidence_class": source.evidence_class,
            })
        });
    let report = header.simulation.as_ref().map(|_| replay::replay(raw));
    let replay = match report {
        Some(Ok(ref replayed)) => replay::report_json(replayed, "kf-web"),
        Some(Err(message)) => json!({"error": message, "identical": false}),
        None => Value::Null,
    };
    let id = header.rest.get("scenario").and_then(|v| v["id"].as_str());
    let static_flick = if id == Some(kf_sim::flick::SCENARIO_ID) {
        match kf_analytics::analyze_static_flick(raw) {
            Ok(report) => json!({
                "summary": report.summary,
                "shots": &report.shots[..report.shots.len().min(MAX_RESULT_SHOTS)],
                "session_identity_sha256": report.session_identity_sha256,
                "trajectory_status": report.trajectory_status,
            }),
            Err(error) => json!({"error": error.to_string()}),
        }
    } else {
        Value::Null
    };
    let tracking = if matches!(id, Some("tracking.smooth" | "tracking.reactive")) {
        match kf_analytics::analyze_tracking(raw) {
            Ok(report) => json!(report),
            Err(error) => json!({"error": error.to_string()}),
        }
    } else {
        Value::Null
    };
    Ok(json!({
        "id": header.session_id,
        "scenario": id,
        "source": source,
        "counts": valid.counts,
        "end": valid.session_end,
        "replay": replay,
        "static_flick": static_flick,
        "tracking": tracking,
    }))
}

fn validate_complete(raw: &[u8]) -> Result<validate::Report, String> {
    let report = validate::validate(raw);
    if let Some(first) = report.errors().next() {
        return Err(first.to_string());
    }
    if !report.is_valid() || !report.complete {
        return Err("session has no valid terminal record".into());
    }
    Ok(report)
}
