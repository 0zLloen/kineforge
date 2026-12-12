//! Offline conversion and comparison for existing Open Directional DPI v1
//! profiles. The JSON mapping follows ODD `spec/directional-dpi-v1.md` §8
//! and `tools/odd_profile.py` at `3ea27cf`.

use super::{Res, parse, usage};
use kf_dirgain::{
    DPI_MAX, DPI_MIN, MAX_WINDOW_COUNTS, PROFILE_LEN, PROFILE_MAGIC, PROFILE_VERSION, Profile,
    Q8_8_MAX, Q8_8_MIN, Q8_8_ONE, flags,
};
use kf_telemetry::recover::hex;
use serde_json::{Map, Value, json};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

const SCHEMA: &str = "open-directional-dpi-v1";
const MAX_JSON_BYTES: usize = 1024 * 1024;
const KEYS: [&str; 8] = [
    "E_0", "SE_45", "S_90", "SW_135", "W_180", "NW_225", "N_270", "NE_315",
];
const BOOLEAN_FLAGS: [(&str, u8); 5] = [
    ("enabled", flags::ENABLED),
    ("keepRemainderOnReverse", flags::KEEP_REMAINDER_ON_REVERSE),
    ("linearOctantRatio", flags::LINEAR_OCTANT_RATIO),
    ("resetRemainderOnReverse", flags::RESET_REMAINDER_ON_REVERSE),
    ("onlyAtBaseDpi", flags::ONLY_AT_BASE_DPI),
];

pub(super) fn run(args: &[String]) -> Res {
    let (pos, opts) = parse(args, &["-o"])?;
    match (pos.as_slice(), opts.get("-o")) {
        (["encode", input], output) => {
            let raw = load_json(Path::new(input))?.serialize();
            if let Some(output) = output {
                write_binary(output, &raw)?;
            } else {
                writeln!(io::stdout().lock(), "{}", hex(&raw))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        (["decode", input], None) => {
            let path = Path::new(input);
            let raw = read_file(path, PROFILE_LEN)?;
            let (_, profile) = parse_binary(&raw).map_err(|error| format!("{input}: {error}"))?;
            print_json(&to_json(&profile))?;
            Ok(ExitCode::SUCCESS)
        }
        (["compare", left, right], None) => {
            let (left_bytes, left) = load_existing(Path::new(left))?;
            let (right_bytes, right) = load_existing(Path::new(right))?;
            let equal = left_bytes == right_bytes;
            print_json(&json!({"bytes_equal": equal, "differences": differences(&left, &right)}))?;
            Ok(if equal {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        #[cfg(all(feature = "odd-hid", target_os = "linux"))]
        (["device-read", device], output) => {
            let mut session = kf_input::odd::open_linux(Path::new(device))?;
            let profile = session.read_profile()?;
            if let Some(output) = output {
                write_binary(output, &profile.serialize())?;
            } else {
                let caps = session.capabilities();
                print_json(
                    &json!({"profile": to_json(&profile), "sensor_cpi": caps.sensor_cpi, "active_slot": caps.active_slot}),
                )?;
            }
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(all(feature = "odd-hid", target_os = "linux"))]
        (["upload-volatile", device, path], None) => {
            let bytes = read_file(Path::new(path), PROFILE_LEN)?;
            let (raw, profile) = parse_binary(&bytes)?;
            if profile.serialize() != raw {
                return Err("The profile requires normalization before an exact upload.".into());
            }
            let mut session = kf_input::odd::open_linux(Path::new(device))?;
            let readback = session.set_profile_volatile(&profile)?;
            print_json(
                &json!({"verified": true, "storage": "volatile", "profile": to_json(&readback)}),
            )?;
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(not(all(feature = "odd-hid", target_os = "linux")))]
        (["device-read" | "upload-volatile", ..], _) => {
            Err("Direct device access requires a Linux build with the odd-hid feature.".into())
        }
        _ => usage("use profile encode, decode, compare, device-read, or upload-volatile".into()),
    }
}

fn write_binary(output: &str, bytes: &[u8]) -> Res<()> {
    let mut file = File::create_new(output).map_err(|error| format!("{output}: {error}"))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(output);
        return Err(error.into());
    }
    Ok(())
}

fn print_json(value: &Value) -> Res<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

fn read_file(path: &Path, max: usize) -> Res<Vec<u8>> {
    let read = || -> io::Result<Vec<u8>> {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::other("expected a regular profile file"));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(io::Error::other(format!(
                "profile file exceeds {max} bytes"
            )));
        }
        Ok(bytes)
    };
    read().map_err(|error| format!("{}: {error}", path.display()).into())
}

fn load_json(path: &Path) -> Res<Profile> {
    let bytes = read_file(path, MAX_JSON_BYTES)?;
    parse_json(&bytes).map_err(|error| format!("{}: {error}", path.display()).into())
}

fn load_existing(path: &Path) -> Res<([u8; PROFILE_LEN], Profile)> {
    let bytes = read_file(path, MAX_JSON_BYTES)?;
    let binary = bytes.len() == PROFILE_LEN || bytes.starts_with(&PROFILE_MAGIC.to_le_bytes());
    let result = if binary {
        parse_binary(&bytes)
    } else {
        parse_json(&bytes).map(|p| (p.serialize(), p))
    };
    result.map_err(|error| format!("{}: {error}", path.display()).into())
}

fn parse_binary(bytes: &[u8]) -> Result<([u8; PROFILE_LEN], Profile), String> {
    let raw = <[u8; PROFILE_LEN]>::try_from(bytes)
        .map_err(|_| format!("expected a {PROFILE_LEN}-byte ODD profile"))?;
    let parsed = Profile::deserialize(&raw)
        .ok_or_else(|| "invalid ODD v1 profile header, CRC, or value range".to_owned())?;
    Ok((raw, parsed))
}

fn parse_json(bytes: &[u8]) -> Result<Profile, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let data = value.as_object().ok_or("profile JSON must be an object")?;
    if value["schema"].as_str() != Some(SCHEMA)
        || value["version"].as_f64() != Some(f64::from(PROFILE_VERSION))
    {
        return Err("expected schema open-directional-dpi-v1 and version 1".into());
    }
    let integer = |key, min, max, fallback| {
        let number = match data.get(key) {
            Some(field) => field.as_f64(),
            None => fallback,
        };
        number
            .filter(|v| v.fract() == 0.0 && (f64::from(min)..=f64::from(max)).contains(v))
            .map(|v| v as u16)
            .ok_or_else(|| format!("{key} must be an integer in {min}..={max}"))
    };
    let choice = |key, default, alternative| match data.get(key) {
        None => Ok(false),
        Some(field) if field.as_str() == Some(default) => Ok(false),
        Some(field) if field.as_str() == Some(alternative) => Ok(true),
        Some(_) => Err(format!("{key} must be {default} or {alternative}")),
    };
    let mut profile = Profile::new_default(integer("baseDpi", DPI_MIN, DPI_MAX, None)?);
    for (key, flag) in BOOLEAN_FLAGS {
        if let Some(field) = data.get(key)
            && field
                .as_bool()
                .ok_or_else(|| format!("{key} must be a boolean"))?
        {
            profile.flags |= flag;
        }
    }
    if choice("frame", "hid-cw", "odd-sensor-ccw")? {
        profile.flags |= flags::FRAME_SENSOR_CCW;
    }
    if choice("model", "angular-gain", "linear-2x2")? {
        profile.flags |= flags::MODEL_LINEAR_2X2;
    }
    let window = integer("windowCounts", 0, u16::from(MAX_WINDOW_COUNTS), Some(0.0))?;
    let idle = integer("idleResetMs", 0, 1275, Some(0.0))?;
    if !idle.is_multiple_of(5) {
        return Err("idleResetMs must be a multiple of 5".into());
    }
    profile.reserved = ((idle / 5) << 8) | window;
    profile.global_gain_q8_8 = to_q8_8(&value["globalGain"], "globalGain")?;
    let multipliers = value["directionalMultipliers"]
        .as_object()
        .ok_or("directionalMultipliers must be an object")?;
    for (direction, key) in KEYS.iter().enumerate() {
        let field = multipliers.get(*key).unwrap_or(&Value::Null);
        profile.multipliers_q8_8[direction] =
            to_q8_8(field, &format!("directionalMultipliers.{key}"))?;
    }
    if profile.flags & flags::FRAME_SENSOR_CCW != 0 {
        // JSON keys are physical HID directions in either coordinate frame.
        profile.multipliers_q8_8[1..].reverse();
    }
    profile.sanitize_and_sign();
    Ok(profile)
}

fn to_q8_8(value: &Value, name: &str) -> Result<u16, String> {
    value
        .as_f64()
        .map(|v| (v * f64::from(Q8_8_ONE)).round())
        .filter(|q| (f64::from(Q8_8_MIN)..=f64::from(Q8_8_MAX)).contains(q))
        .map(|q| q as u16)
        .ok_or_else(|| format!("{name} must round to a gain in 0.0625..=4"))
}

fn from_q8_8(q: u16) -> f64 {
    let scale = u32::from(Q8_8_ONE);
    let decimal = (u32::from(q) * 10_000 + scale / 2) / scale;
    f64::from(decimal) / 10_000.0
}

fn to_json(profile: &Profile) -> Value {
    let ccw = profile.flags & flags::FRAME_SENSOR_CCW != 0;
    let mut physical_order = profile.multipliers_q8_8;
    if ccw {
        physical_order[1..].reverse();
    }
    let directions: Map<_, _> = KEYS
        .iter()
        .zip(physical_order)
        .map(|(key, gain)| (key.to_string(), json!(from_q8_8(gain))))
        .collect();
    let model = if profile.flags & flags::MODEL_LINEAR_2X2 == 0 {
        "angular-gain"
    } else {
        "linear-2x2"
    };
    let mut value = json!({
        "schema": SCHEMA,
        "version": PROFILE_VERSION,
        "frame": if ccw { "odd-sensor-ccw" } else { "hid-cw" },
        "model": model,
        "windowCounts": profile.window_counts(),
        "idleResetMs": (profile.reserved >> 8) * 5,
        "baseDpi": profile.base_dpi,
        "globalGain": from_q8_8(profile.global_gain_q8_8),
        "directionalMultipliers": directions,
    });
    for (key, flag) in BOOLEAN_FLAGS {
        value[key] = json!(profile.flags & flag != 0);
    }
    value
}

fn differences(left: &Profile, right: &Profile) -> Map<String, Value> {
    let left_fields = to_json(left);
    let right_fields = to_json(right);
    let mut changes = Map::new();
    for (key, a) in left_fields.as_object().unwrap() {
        let b = &right_fields[key];
        if a != b {
            changes.insert(key.clone(), json!({"left": a, "right": b}));
        }
    }
    // JSON leaves out the transient bypass and clamps an oversized window.
    let bypass = |profile: &Profile| profile.flags & flags::BYPASS_FOR_CALIBRATION != 0;
    if bypass(left) != bypass(right) {
        changes.insert(
            "calibrationBypass".into(),
            json!({"left": bypass(left), "right": bypass(right)}),
        );
    }
    let window_byte = |profile: &Profile| profile.reserved as u8;
    if left.window_counts() == right.window_counts() && window_byte(left) != window_byte(right) {
        changes.insert(
            "storedWindowByte".into(),
            json!({"left": window_byte(left), "right": window_byte(right)}),
        );
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        json!({"schema": SCHEMA, "version": 1, "baseDpi": 800, "globalGain": 1,
                "directionalMultipliers": {"E_0": 1, "SE_45": 1, "S_90": 1, "SW_135": 1,
                                            "W_180": 1, "NW_225": 1, "N_270": 1, "NE_315": 1}})
    }

    fn parse(value: &Value) -> Result<Profile, String> {
        parse_json(&serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn matches_openmouse_test_19_and_python_odd_profile() {
        let default = fixture();
        let ccw = json!({
            "schema": SCHEMA, "version": 1, "enabled": true, "frame": "odd-sensor-ccw",
            "model": "angular-gain", "windowCounts": 31, "idleResetMs": 50, "onlyAtBaseDpi": true,
            "baseDpi": 1600, "globalGain": 1.03125,
            "directionalMultipliers": {"E_0": 1, "SE_45": 0.9, "S_90": 0.8125, "SW_135": 0.95,
                                       "W_180": 1.25, "NW_225": 0.0625, "N_270": 4, "NE_315": 0.33333},
        });
        let matrix = json!({
            "schema": SCHEMA, "version": 1, "enabled": true, "model": "linear-2x2",
            "resetRemainderOnReverse": true, "linearOctantRatio": true, "keepRemainderOnReverse": true,
            "baseDpi": 26000, "globalGain": 0.75,
            "directionalMultipliers": {"E_0": 1.1, "SE_45": 1.2, "S_90": 1.3, "SW_135": 1.4,
                                       "W_180": 1.5, "NW_225": 1.6, "N_270": 1.7, "NE_315": 1.8},
        });
        for (doc, expected) in [
            (
                default,
                "504401002003000100010001000100010001000100010001000021b3",
            ),
            (
                ccw,
                "504401894006080100015500000410004001f300d000e6001f0a5e0c",
            ),
            (
                matrix,
                "504401379065c0001a0133014d01660180019a01b301cd010000baec",
            ),
        ] {
            let profile = parse(&doc).unwrap();
            assert_eq!(hex(&profile.serialize()), expected);
            assert_eq!(parse(&to_json(&profile)).unwrap(), profile);
        }
    }

    #[test]
    fn profile_fields_validate_and_gain_quantizes_at_half_steps() {
        let mut json = fixture();
        json["ignored"] = json!(true);
        json["globalGain"] = json!(256.5 / 256.0);
        assert_eq!(parse(&json).unwrap().global_gain_q8_8, 257);
        for (field, invalid) in [
            ("enabled", json!(1)),
            ("frame", json!("up")),
            ("baseDpi", json!(49)),
            ("globalGain", json!(5)),
            ("windowCounts", json!(129)),
            ("idleResetMs", json!(4)),
        ] {
            let mut input = json.clone();
            input[field] = invalid;
            assert!(parse(&input).unwrap_err().contains(field));
        }
        json["directionalMultipliers"]
            .as_object_mut()
            .unwrap()
            .remove("W_180");
        assert!(
            parse(&json)
                .unwrap_err()
                .contains("directionalMultipliers.W_180")
        );
        let mut wire = Profile::new_default(800).serialize();
        wire[7] ^= 1;
        assert!(parse_binary(&wire).is_err());
        assert!(parse_binary(&wire[..27]).is_err());
    }

    #[test]
    fn all_flag_combinations_preserve_wire_bytes_except_transient_bypass() {
        // OpenMouse test 11, also including the keep-at-base-DPI flag.
        for flags in 0..=u8::MAX {
            for window in [0, 1, 16, 128] {
                for idle in [0, 1, 10, 255] {
                    let mut original = Profile::new_default(1600);
                    original.flags = flags;
                    original.global_gain_q8_8 = 300;
                    original.multipliers_q8_8 = [16, 200, 256, 300, 384, 512, 1000, 1024];
                    original.reserved = (idle << 8) | window;
                    let reencoded = parse(&to_json(&original)).unwrap();
                    original.flags &= !flags::BYPASS_FOR_CALIBRATION;
                    assert_eq!(reencoded.serialize(), original.serialize());
                }
            }
        }
    }

    #[test]
    fn compare_shows_changes_outside_canonical_json() {
        let mut left = Profile::new_default(800);
        left.set_window_counts(MAX_WINDOW_COUNTS);
        let mut raw = left.serialize();
        raw[3] |= flags::BYPASS_FOR_CALIBRATION;
        raw[24] += 1;
        let crc = kf_dirgain::crc16_ccitt(&raw[..26]);
        raw[26..].copy_from_slice(&crc.to_le_bytes());
        let (_, right) = parse_binary(&raw).unwrap();
        assert_eq!(to_json(&left), to_json(&right));
        let changes = differences(&left, &right);
        assert_eq!(changes.len(), 2);
        assert_eq!(
            changes["calibrationBypass"],
            json!({"left": false, "right": true})
        );
        assert_eq!(
            changes["storedWindowByte"],
            json!({"left": MAX_WINDOW_COUNTS, "right": MAX_WINDOW_COUNTS + 1})
        );
    }
}
