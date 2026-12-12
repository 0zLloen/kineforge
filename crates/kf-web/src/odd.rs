//! Pure ODD Feature-report validation and framing for the direct WebHID transport.

use kf_dirgain::{
    PROFILE_LEN, Profile, cmd,
    hid::{FeaturePacket, decode_feature_response, encode_feature_request},
    status,
};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn odd_validate_profile(bytes: &[u8]) -> Result<(), JsError> {
    let raw: &[u8; PROFILE_LEN] = bytes
        .try_into()
        .map_err(|_| JsError::new("An ODD v1 binary profile must contain 28 bytes."))?;
    let profile = Profile::deserialize(raw)
        .ok_or_else(|| JsError::new("Invalid ODD v1 profile header, gain range, or CRC."))?;
    if profile.serialize() != *raw {
        return Err(JsError::new(
            "The profile requires normalization before an exact upload.",
        ));
    }
    Ok(())
}

#[wasm_bindgen]
pub fn odd_encode_request(sequence: u8, opcode: u8, payload: &[u8]) -> Result<Vec<u8>, JsError> {
    match opcode {
        cmd::GET_CAPABILITIES | cmd::GET_PROFILE if payload.is_empty() => {}
        cmd::SET_PROFILE => odd_validate_profile(payload)?,
        _ => return Err(JsError::new("Unsupported ODD WebHID command or payload.")),
    }
    encode_feature_request(sequence, opcode, 0, payload)
        .map(|report| report.to_vec())
        .map_err(|error| JsError::new(&format!("Could not encode ODD request ({error:?}).")))
}

#[wasm_bindgen]
pub fn odd_decode_response(request: &[u8], response: &[u8]) -> Result<Vec<u8>, JsError> {
    let request: &FeaturePacket = request
        .try_into()
        .map_err(|_| JsError::new("Invalid ODD request length."))?;
    let report = decode_feature_response(request, response)
        .map_err(|error| JsError::new(&format!("Invalid ODD response ({error:?}).")))?;
    if report.status != status::OK {
        return Err(JsError::new(&format!(
            "The device rejected the ODD command (status {:#04x}).",
            report.status
        )));
    }
    Ok(report.payload.to_vec())
}
