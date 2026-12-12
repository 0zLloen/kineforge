//! HID protocol v1 host framing and device Feature-report handler (`.c:666-827`,
//! `spec/hid-protocol-v1.md`). Packet: `'D','P', version, status, seq, 0xDF,
//! opcode, slot, payload[54], CRC-16 LE over bytes 0..62`.

use crate::{
    BOOTLOADER_MAGIC_ARG, DEFAULT_WINDOW_COUNTS, DPI_MAX, Engine, HID_NAMESPACE, HID_PACKET_LEN,
    MAX_WINDOW_COUNTS, PROFILE_LEN, PROFILE_VERSION, Profile, Q8_8_MAX, Q8_8_MIN, cmd, crc16_ccitt,
    flags, read_u16_le, read_u32_le, status, write_u16_le, write_u32_le,
};

const PAYLOAD_START: usize = 8;
const CRC_START: usize = HID_PACKET_LEN - 2;
pub const FEATURE_PAYLOAD_LEN: usize = CRC_START - PAYLOAD_START;
pub const QMK_FRAME_LEN: usize = 32;
const QMK_DATA_LEN: usize = QMK_FRAME_LEN - 2;
const QMK_CHUNKS: usize = HID_PACKET_LEN.div_ceil(QMK_DATA_LEN);
const QMK_READ: u8 = 0x80;

pub type FeaturePacket = [u8; HID_PACKET_LEN];
pub type QmkFrame = [u8; QMK_FRAME_LEN];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeatureError {
    ReservedSequence,
    PayloadTooLong,
    ReportLength,
    Framing,
    Version,
    RequestEcho,
    Crc,
    UnknownStatus(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeatureResponse<'a> {
    pub status: u8,
    pub payload: &'a [u8; FEATURE_PAYLOAD_LEN],
}

/// Builds the canonical 64-byte request body with zero padding and CRC.
/// Host sequence numbers start at 5 as specified for Glorious devices.
pub fn encode_feature_request(
    sequence: u8,
    opcode: u8,
    slot: u8,
    payload: &[u8],
) -> Result<FeaturePacket, FeatureError> {
    if sequence < 5 {
        return Err(FeatureError::ReservedSequence);
    }
    if payload.len() > FEATURE_PAYLOAD_LEN {
        return Err(FeatureError::PayloadTooLong);
    }
    let mut packet = [0; HID_PACKET_LEN];
    packet[..PAYLOAD_START].copy_from_slice(&[
        b'D',
        b'P',
        PROFILE_VERSION,
        0,
        sequence,
        HID_NAMESPACE,
        opcode,
        slot,
    ]);
    packet[PAYLOAD_START..PAYLOAD_START + payload.len()].copy_from_slice(payload);
    sign_packet(&mut packet);
    Ok(packet)
}

/// Prepends unnumbered Report ID 0 for native HID Feature-report APIs.
pub fn feature_report_with_id(packet: &FeaturePacket) -> [u8; HID_PACKET_LEN + 1] {
    let mut report = [0; HID_PACKET_LEN + 1];
    report[1..].copy_from_slice(packet);
    report
}

/// Verifies an unnumbered Feature response, with or without Report ID 0.
/// The request echo rejects stale reports still queued from an earlier command.
pub fn decode_feature_response<'a>(
    request: &FeaturePacket,
    response: &'a [u8],
) -> Result<FeatureResponse<'a>, FeatureError> {
    let body = match response {
        [0, body @ ..] if body.len() == HID_PACKET_LEN => body,
        body => body,
    };
    let packet: &FeaturePacket = body.try_into().map_err(|_| FeatureError::ReportLength)?;
    if !has_framing(packet) {
        return Err(FeatureError::Framing);
    }
    if packet[2] != PROFILE_VERSION {
        return Err(FeatureError::Version);
    }
    if [packet[4], packet[6], packet[7]] != [request[4], request[6], request[7]] {
        return Err(FeatureError::RequestEcho);
    }
    if !valid_crc(packet) {
        return Err(FeatureError::Crc);
    }
    let status = packet[3];
    if !matches!(
        status,
        status::OK | status::ERR_CRC_OR_FMT | status::ERR_UNSUPPORTED | status::ERR_RANGE
    ) {
        return Err(FeatureError::UnknownStatus(status));
    }
    Ok(FeatureResponse {
        status,
        payload: packet[PAYLOAD_START..]
            .first_chunk()
            .expect("fixed packet layout"),
    })
}

fn has_framing(packet: &FeaturePacket) -> bool {
    packet[..2] == *b"DP" && packet[5] == HID_NAMESPACE
}

fn valid_crc(packet: &FeaturePacket) -> bool {
    crc16_ccitt(&packet[..CRC_START]) == read_u16_le(packet, CRC_START)
}

fn sign_packet(packet: &mut FeaturePacket) {
    let crc = crc16_ccitt(&packet[..CRC_START]);
    write_u16_le(packet, CRC_START, crc);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QmkFrameError {
    ReportLength,
    UnrelatedReport,
    UnsupportedInterface,
    WriteEcho,
    Padding,
}

/// Frames an ODD request for QMK raw HID (§6.2). Send in order and wait for
/// each write's echo before sending the next frame.
pub fn qmk_write_frames(packet: &FeaturePacket) -> [QmkFrame; QMK_CHUNKS] {
    core::array::from_fn(|chunk| {
        let start = chunk * QMK_DATA_LEN;
        qmk_frame(
            chunk as u8,
            &packet[start..(start + QMK_DATA_LEN).min(HID_PACKET_LEN)],
        )
    })
}

/// Requests the three chunks of the most recent response, also in lock step.
pub fn qmk_read_requests() -> [QmkFrame; QMK_CHUNKS] {
    core::array::from_fn(|chunk| qmk_frame(QMK_READ | chunk as u8, &[]))
}

/// Prepends unnumbered Report ID 0 for a native HID Output report.
pub fn qmk_output_report_with_id(frame: &QmkFrame) -> [u8; QMK_FRAME_LEN + 1] {
    let mut report = [0; QMK_FRAME_LEN + 1];
    report[1..].copy_from_slice(frame);
    report
}

/// QMK acknowledges a request chunk by echoing that whole frame.
pub fn verify_qmk_write_reply(sent: &QmkFrame, reply: &[u8]) -> Result<(), QmkFrameError> {
    let reply = qmk_reply(sent[1], reply)?;
    if sent[1] as usize >= QMK_CHUNKS || sent != reply {
        return Err(QmkFrameError::WriteEcho);
    }
    Ok(())
}

/// Collects read chunks 0x80 through 0x82. Check the returned body against
/// the original request with [`decode_feature_response`].
pub fn reassemble_qmk_response(
    replies: [&[u8]; QMK_CHUNKS],
) -> Result<FeaturePacket, QmkFrameError> {
    let mut packet = [0; HID_PACKET_LEN];
    for (chunk, reply) in replies.into_iter().enumerate() {
        let reply = qmk_reply(QMK_READ | chunk as u8, reply)?;
        let start = chunk * QMK_DATA_LEN;
        let end = (start + QMK_DATA_LEN).min(HID_PACKET_LEN);
        let len = end - start;
        if reply[2 + len..].iter().any(|&byte| byte != 0) {
            return Err(QmkFrameError::Padding);
        }
        packet[start..end].copy_from_slice(&reply[2..2 + len]);
    }
    Ok(packet)
}

fn qmk_frame(chunk: u8, data: &[u8]) -> QmkFrame {
    let mut frame = [0; QMK_FRAME_LEN];
    frame[..2].copy_from_slice(&[HID_NAMESPACE, chunk]);
    frame[2..2 + data.len()].copy_from_slice(data);
    frame
}

fn qmk_reply(chunk: u8, report: &[u8]) -> Result<&QmkFrame, QmkFrameError> {
    let frame: &QmkFrame = report.try_into().map_err(|_| QmkFrameError::ReportLength)?;
    if frame[1] != chunk {
        return Err(QmkFrameError::UnrelatedReport);
    }
    match frame[0] {
        HID_NAMESPACE => Ok(frame),
        0xFF => Err(QmkFrameError::UnsupportedInterface),
        _ => Err(QmkFrameError::UnrelatedReport),
    }
}

impl Engine {
    /// Handles one 64-byte request and fills `resp`. Returns false (and leaves
    /// `resp` untouched) unless the packet carries the `'D','P'` / 0xDF
    /// framing. Pass `None` for a callback the device cannot do; that command
    /// then answers [`status::ERR_UNSUPPORTED`]. SIMULATE_DELTA runs on this
    /// live engine and mutates its state, like the C.
    /// Mirrors `ddpi_hid_handle_feature_report` (`.c:666-827`).
    pub fn handle_feature_report(
        &mut self,
        req: &[u8; HID_PACKET_LEN],
        resp: &mut [u8; HID_PACKET_LEN],
        on_save_flash: Option<&mut dyn FnMut(&Profile) -> bool>,
        on_enter_bootloader: Option<&mut dyn FnMut()>,
    ) -> bool {
        if !has_framing(req) {
            return false;
        }

        *resp = [0; HID_PACKET_LEN];
        resp[0] = 0x44; // 'D'
        resp[1] = 0x50; // 'P'
        resp[2] = PROFILE_VERSION;
        resp[4] = req[4]; // sequence number
        resp[5] = HID_NAMESPACE;
        resp[6] = req[6]; // opcode
        resp[7] = req[7]; // slot

        if req[2] != PROFILE_VERSION || !valid_crc(req) {
            resp[3] = status::ERR_CRC_OR_FMT;
        } else {
            resp[3] = self.run_command(req, resp, on_save_flash, on_enter_bootloader);
        }

        sign_packet(resp);
        true
    }

    /// The opcode switch of `.c:701-822`: writes the payload (bytes 8..)
    /// and returns the status byte.
    fn run_command(
        &mut self,
        req: &[u8; HID_PACKET_LEN],
        resp: &mut [u8; HID_PACKET_LEN],
        on_save_flash: Option<&mut dyn FnMut(&Profile) -> bool>,
        on_enter_bootloader: Option<&mut dyn FnMut()>,
    ) -> u8 {
        let payload = &mut resp[8..];
        let mut result = status::OK;

        match req[6] {
            cmd::GET_CAPABILITIES => {
                payload[..4].copy_from_slice(b"DP01");
                payload[4] = PROFILE_VERSION;
                payload[5] = 1; // max_slots: one profile, the slot byte is ignored
                payload[6] = 0; // active_slot
                // Only what this engine/adapter can do; the hardware bits 0
                // (wired_1000hz) and 2 (paw3370_sensor) are unknown here.
                let mut caps = 0x10 | 0x20; // travel_window, linear_2x2
                if on_save_flash.is_some() {
                    caps |= 0x02; // nvs_storage
                }
                if on_enter_bootloader.is_some() {
                    caps |= 0x08; // bootloader_reentry
                }
                if self.sensor_dpi != 0 {
                    caps |= 0x40; // sensor DPI known: ONLY_AT_BASE_DPI works
                }
                if self.clock_known != 0 {
                    caps |= 0x80; // clock_ms valid
                }
                payload[7] = caps;
                write_u16_le(payload, 8, 50); // literal 50 in the C (== DPI_MIN)
                write_u16_le(payload, 10, DPI_MAX);
                write_u16_le(payload, 12, Q8_8_MIN);
                write_u16_le(payload, 14, Q8_8_MAX);
                payload[16] = DEFAULT_WINDOW_COUNTS;
                payload[17] = MAX_WINDOW_COUNTS;
                write_u16_le(payload, 18, self.sensor_dpi);
                write_u32_le(payload, 20, self.clock_ms);
            }

            cmd::GET_PROFILE => {
                payload[..PROFILE_LEN].copy_from_slice(&self.profile.serialize());
            }

            cmd::SET_PROFILE => match req[8..].first_chunk().and_then(Profile::deserialize) {
                Some(incoming) => {
                    self.set_profile(&incoming);
                    payload[..PROFILE_LEN].copy_from_slice(&self.profile.serialize());
                }
                None => result = status::ERR_CRC_OR_FMT,
            },

            cmd::SAVE_FLASH => {
                match on_save_flash {
                    None => result = status::ERR_UNSUPPORTED,
                    Some(save) => {
                        if !save(&self.profile) {
                            result = status::ERR_CRC_OR_FMT;
                        }
                    }
                }
                payload[..PROFILE_LEN].copy_from_slice(&self.profile.serialize());
            }

            cmd::RESET_DEFAULTS => {
                // Keep the device's base CPI, the reported sensor DPI and the
                // clock; only the curve returns to neutral.
                *self = Engine {
                    sensor_dpi: self.sensor_dpi,
                    clock_known: self.clock_known,
                    clock_ms: self.clock_ms,
                    ..Engine::new(self.profile.base_dpi)
                };
                payload[..PROFILE_LEN].copy_from_slice(&self.profile.serialize());
            }

            cmd::SET_ENABLED => {
                match req[8] {
                    // Calibration bypass: stays enabled, temporarily 1.00x.
                    2 => {
                        self.profile.flags |= flags::BYPASS_FOR_CALIBRATION;
                        self.reset_remainders();
                    }
                    0 => {
                        self.profile.flags &= !(flags::ENABLED | flags::BYPASS_FOR_CALIBRATION);
                        self.reset_remainders();
                    }
                    _ => {
                        self.profile.flags |= flags::ENABLED;
                        self.profile.flags &= !flags::BYPASS_FOR_CALIBRATION;
                    }
                }
                self.profile.sanitize_and_sign();
                payload[0] = self.profile.flags;
            }

            cmd::SIMULATE_DELTA => {
                let in_dx = read_u16_le(req, 8) as i16;
                let in_dy = read_u16_le(req, 10) as i16;
                let (out_dx, out_dy) = self.process_delta(in_dx, in_dy);
                write_u16_le(payload, 0, out_dx as u16);
                write_u16_le(payload, 2, out_dy as u16);
                write_u32_le(payload, 4, self.rem_x_q16_16 as u32);
                write_u32_le(payload, 8, self.rem_y_q16_16 as u32);
                payload[12] = self.last_octant;
                write_u32_le(payload, 13, self.last_scale_q16_16);
            }

            cmd::ENTER_BOOTLOADER => {
                if read_u32_le(req, 8) != BOOTLOADER_MAGIC_ARG {
                    result = status::ERR_RANGE;
                } else if let Some(enter) = on_enter_bootloader {
                    enter();
                } else {
                    result = status::ERR_UNSUPPORTED;
                }
            }

            _ => result = status::ERR_UNSUPPORTED,
        }

        result
    }
}
