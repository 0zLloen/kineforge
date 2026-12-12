//! Host-side fixtures from the software-only QMK test adapter in Open
//! Directional DPI (`3ea27cf`, `adapters/qmk/tests/test_qmk_raw_hid.c`).
//! The capture harness used the reference `make_packet` and `frame` helpers
//! with its stand-in QMK device, at 800 CPI and clock zero.

use kf_dirgain::hid::{
    FeatureError, FeaturePacket, QmkFrame, QmkFrameError, decode_feature_response,
    encode_feature_request, feature_report_with_id, qmk_output_report_with_id, qmk_read_requests,
    qmk_write_frames, reassemble_qmk_response, verify_qmk_write_reply,
};
use kf_dirgain::{Engine, Profile, cmd, crc16_ccitt, dir, flags, status};

const PROBE_WRITE: [&str; 3] = [
    "df004450010005df010000000000000000000000000000000000000000000000",
    "df01000000000000000000000000000000000000000000000000000000000000",
    "df020000802e0000000000000000000000000000000000000000000000000000",
];
const PROBE_READ: [&str; 3] = [
    "df80445001a105df010044503031010100f23200ffff10000004108020030000",
    "df81000000000000000000000000000000000000000000000000000000000000",
    "df82000012a50000000000000000000000000000000000000000000000000000",
];
const SET_PROFILE_WRITE: [&str; 3] = [
    "df004450010006df0300504401012003000100010001c0000001000100010001",
    "df0100011000fbec000000000000000000000000000000000000000000000000",
    "df0200000fd80000000000000000000000000000000000000000000000000000",
];
const SET_PROFILE_READ: [&str; 3] = [
    "df80445001a106df0300504401012003000100010001c0000001000100010001",
    "df8100011000fbec000000000000000000000000000000000000000000000000",
    "df82000093510000000000000000000000000000000000000000000000000000",
];

fn fixture_frame(hex: &str) -> QmkFrame {
    assert_eq!(hex.len(), 64);
    core::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
}

fn exchange(
    engine: &mut Engine,
    req: &FeaturePacket,
    write: [&str; 3],
    read: [&str; 3],
) -> FeaturePacket {
    let writes = write.map(fixture_frame);
    assert_eq!(qmk_write_frames(req), writes);
    for frame in &writes {
        let output = qmk_output_report_with_id(frame);
        assert_eq!(output[0], 0);
        assert_eq!(output[1..], *frame);
        assert_eq!(verify_qmk_write_reply(frame, frame), Ok(()));
    }
    let frames = read.map(fixture_frame);
    let got = reassemble_qmk_response(frames.each_ref().map(|frame| frame.as_slice())).unwrap();
    let mut device_packet = [0; 64];
    let mut save = |_: &Profile| true;
    assert!(engine.handle_feature_report(req, &mut device_packet, Some(&mut save), None));
    assert_eq!(got, device_packet);
    let with_id = feature_report_with_id(&got);
    assert_eq!(with_id[0], 0);
    assert_eq!(with_id[1..], got);
    assert_eq!(
        decode_feature_response(req, &with_id),
        decode_feature_response(req, &got)
    );
    got
}

#[test]
fn qmk_probe_and_profile_upload_match_the_reference_c_frames() {
    let mut engine = Engine::new(800);
    engine.set_sensor_dpi(800);
    engine.set_clock_ms(0);
    engine.profile.set_window_counts(16);
    engine.profile.sanitize_and_sign();

    let probe = encode_feature_request(5, cmd::GET_CAPABILITIES, 0, &[]).unwrap();
    let got = exchange(&mut engine, &probe, PROBE_WRITE, PROBE_READ);
    let response = decode_feature_response(&probe, &got).unwrap();
    assert_eq!(response.status, status::OK);
    assert_eq!(&response.payload[..4], b"DP01");
    assert_eq!(response.payload[7], 0xf2);
    let requests = qmk_read_requests();
    for (i, request) in requests.iter().enumerate() {
        assert_eq!(&request[..2], &[0xdf, 0x80 | i as u8]);
        assert!(request[2..].iter().all(|&b| b == 0));
    }

    let mut profile = engine.profile;
    profile.flags |= flags::ENABLED;
    profile.multipliers_q8_8[usize::from(dir::S)] = 0x00c0;
    profile.sanitize_and_sign();
    let bytes = profile.serialize();
    let request = encode_feature_request(6, cmd::SET_PROFILE, 0, &bytes).unwrap();
    let got = exchange(&mut engine, &request, SET_PROFILE_WRITE, SET_PROFILE_READ);
    let response = decode_feature_response(&request, &got).unwrap();
    assert_eq!(response.status, status::OK);
    assert_eq!(&response.payload[..bytes.len()], bytes.as_slice());
    assert_eq!(engine.profile, profile);
}

#[test]
fn feature_validation_rejects_bad_framing_echo_and_crc() {
    assert_eq!(
        encode_feature_request(4, cmd::GET_PROFILE, 0, &[]),
        Err(FeatureError::ReservedSequence)
    );
    assert_eq!(
        encode_feature_request(5, cmd::SET_PROFILE, 0, &[0; 55]),
        Err(FeatureError::PayloadTooLong)
    );
    let req = encode_feature_request(255, cmd::GET_PROFILE, 0, &[]).unwrap();
    let old = encode_feature_request(254, cmd::GET_PROFILE, 0, &[]).unwrap();
    let mut response = [0; 64];
    let mut engine = Engine::new(800);
    assert!(engine.handle_feature_report(&old, &mut response, None, None));
    assert_eq!(
        decode_feature_response(&req, &response),
        Err(FeatureError::RequestEcho)
    );
    assert!(engine.handle_feature_report(&req, &mut response, None, None));
    assert_eq!(
        decode_feature_response(&req, &response[..63]),
        Err(FeatureError::ReportLength)
    );
    let mut wrong_id = feature_report_with_id(&response);
    wrong_id[0] = 1;
    assert_eq!(
        decode_feature_response(&req, &wrong_id),
        Err(FeatureError::ReportLength)
    );
    response[0] ^= 1;
    assert_eq!(
        decode_feature_response(&req, &response),
        Err(FeatureError::Framing)
    );
    response[0] ^= 1;
    response[2] ^= 1;
    assert_eq!(
        decode_feature_response(&req, &response),
        Err(FeatureError::Version)
    );
    response[2] ^= 1;
    response[61] ^= 1;
    assert_eq!(
        decode_feature_response(&req, &response),
        Err(FeatureError::Crc)
    );
    response[61] ^= 1;
    response[3] = 0;
    let crc = crc16_ccitt(&response[..62]);
    response[62..].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(
        decode_feature_response(&req, &response),
        Err(FeatureError::UnknownStatus(0))
    );

    let unsupported = encode_feature_request(5, 0x7f, 0, &[]).unwrap();
    assert!(engine.handle_feature_report(&unsupported, &mut response, None, None));
    assert_eq!(
        decode_feature_response(&unsupported, &response)
            .unwrap()
            .status,
        status::ERR_UNSUPPORTED
    );
}

#[test]
fn qmk_reassembly_rejects_wrong_chunk_namespace_and_padding() {
    let [first, second, third] = PROBE_READ.map(fixture_frame);
    assert_eq!(
        reassemble_qmk_response([&second, &first, &third]),
        Err(QmkFrameError::UnrelatedReport)
    );
    assert_eq!(
        reassemble_qmk_response([&first[..31], &second, &third]),
        Err(QmkFrameError::ReportLength)
    );
    let mut other = first;
    other[0] = 0xff;
    assert_eq!(
        reassemble_qmk_response([&other, &second, &third]),
        Err(QmkFrameError::UnsupportedInterface)
    );
    other[0] = 0x01;
    assert_eq!(
        reassemble_qmk_response([&other, &second, &third]),
        Err(QmkFrameError::UnrelatedReport)
    );
    let mut dirty = third;
    dirty[6] = 1;
    assert_eq!(
        reassemble_qmk_response([&first, &second, &dirty]),
        Err(QmkFrameError::Padding)
    );

    let sent = fixture_frame(PROBE_WRITE[0]);
    let mut reply = sent;
    reply[18] ^= 1;
    assert_eq!(
        verify_qmk_write_reply(&sent, &reply),
        Err(QmkFrameError::WriteEcho)
    );
    reply[0] = 0xff;
    assert_eq!(
        verify_qmk_write_reply(&sent, &reply),
        Err(QmkFrameError::UnsupportedInterface)
    );
}
