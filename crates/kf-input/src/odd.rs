//! Explicit, synchronous Open Directional DPI v1 configuration. A session
//! identifies the device before sending any ODD command and exposes only
//! capability reads, profile reads and verified volatile profile updates.

use kf_dirgain::hid::{
    FEATURE_PAYLOAD_LEN, FeatureError, FeaturePacket, decode_feature_response,
    encode_feature_request,
};
use kf_dirgain::{HID_PACKET_LEN, PROFILE_VERSION, Profile, cmd, flags, status};
use std::{
    fmt, io, thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LinuxHidraw, open_linux};

const REPORT_LEN: usize = HID_PACKET_LEN + 1;
const POLL_DELAY: Duration = Duration::from_millis(16);
const ANSWER_DEADLINE: Duration = Duration::from_secs(2);
const GLORIOUS_VID: u16 = 0x258a;
const GLORIOUS_WIRED_PID: u16 = 0x2018;
const GLORIOUS_RECEIVER_PID: u16 = 0x2031;
const PRODUCT_MARKER: &str = "[OpenDDPIv1]";
const GLORIOUS_VERSION_QUERY: u8 = 0x81;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceIdentity<'a> {
    pub vendor_id: u16,
    pub product_id: u16,
    pub product_name: &'a str,
}

/// Feature reports from a dedicated ODD vendor interface. The transport must
/// validate the collection before returning it to the caller. Report bodies
/// sent here exclude Report ID 0. Received reports may include that prefix.
pub trait FeatureTransport {
    fn identity(&self) -> DeviceIdentity<'_>;
    fn send(&mut self, packet: &FeaturePacket) -> io::Result<()>;
    fn receive(&mut self, report: &mut [u8; REPORT_LEN]) -> io::Result<usize>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Capabilities {
    pub engine_version: u8,
    pub max_slots: u8,
    pub active_slot: u8,
    pub flags: u8,
    pub min_cpi: u16,
    pub max_cpi: u16,
    pub min_multiplier_q8_8: u16,
    pub max_multiplier_q8_8: u16,
    pub window_default_counts: u8,
    pub window_max_counts: u8,
    pub sensor_cpi: Option<u16>,
    pub clock_ms: Option<u32>,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    InvalidPath,
    WrongInterface,
    UnsupportedReceiver,
    UnidentifiedDevice,
    InvalidCapabilities,
    InvalidProfile,
    ProfileOutsideCapabilities,
    Timeout { opcode: u8 },
    Framing(FeatureError),
    CommandRejected { opcode: u8, status: u8 },
    ProfileMismatch,
    WriteUnverified(Box<Error>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "HID feature report I/O failed: {error}"),
            Self::InvalidPath => f.write_str("specify an explicit /dev/hidrawN device node"),
            Self::WrongInterface => {
                f.write_str("the node is not a dedicated USB ODD vendor Feature interface")
            }
            Self::UnsupportedReceiver => f.write_str(
                "this transport requires a direct USB connection for the Glorious Series One Pro",
            ),
            Self::UnidentifiedDevice => {
                f.write_str("the device did not identify itself as Open Directional DPI v1")
            }
            Self::InvalidCapabilities => {
                f.write_str("the device returned invalid ODD v1 capabilities")
            }
            Self::InvalidProfile => f.write_str("the device returned an invalid ODD v1 profile"),
            Self::ProfileOutsideCapabilities => {
                f.write_str("the profile exceeds the device's ODD capabilities")
            }
            Self::Timeout { opcode } => {
                write!(f, "no matching response for ODD command {opcode:#04x}")
            }
            Self::Framing(error) => write!(f, "invalid ODD Feature response: {error:?}"),
            Self::CommandRejected { opcode, status } => {
                write!(f, "ODD command {opcode:#04x} returned status {status:#04x}")
            }
            Self::ProfileMismatch => {
                f.write_str("the echoed profile or readback differs from the requested bytes")
            }
            Self::WriteUnverified(error) => write!(
                f,
                "the volatile profile may have changed without verified readback: {error}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::WriteUnverified(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A confirmed, single-profile ODD session. All transactions take `&mut self`
/// so requests and their echoed replies are processed in sequence.
pub struct Session<T> {
    transport: T,
    next_seq: u8,
    capabilities: Capabilities,
}

impl<T: FeatureTransport> Session<T> {
    pub fn connect(mut transport: T) -> Result<Self, Error> {
        identify(&mut transport)?;
        let mut next_seq = 5;
        let capabilities = parse_capabilities(&command(
            &mut transport,
            &mut next_seq,
            cmd::GET_CAPABILITIES,
            &[],
        )?)?;
        Ok(Self {
            transport,
            next_seq,
            capabilities,
        })
    }

    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    pub fn read_profile(&mut self) -> Result<Profile, Error> {
        Profile::deserialize(&self.read_profile_bytes()?).ok_or(Error::InvalidProfile)
    }

    /// Applies a RAM-only profile and compares the SET echo and a following
    /// GET against the exact wire bytes. Preserves live enable/bypass flags.
    /// If SET may have succeeded but verification fails, reports that state
    /// and never sends another write.
    pub fn set_profile_volatile(&mut self, profile: &Profile) -> Result<Profile, Error> {
        check_profile(profile, self.capabilities)?;
        let current = self.read_profile()?;
        let runtime = flags::ENABLED | flags::BYPASS_FOR_CALIBRATION;
        let mut profile = *profile;
        profile.flags = (profile.flags & !runtime) | (current.flags & runtime);
        profile.sanitize_and_sign();
        let expected = profile.serialize();
        let uploaded = command(
            &mut self.transport,
            &mut self.next_seq,
            cmd::SET_PROFILE,
            &expected,
        );
        let verification = match uploaded {
            Err(error @ Error::CommandRejected { .. }) => return Err(error),
            Err(error) => Err(error),
            Ok(echo) if echo[..expected.len()] != expected => Err(Error::ProfileMismatch),
            Ok(_) => self.read_profile_bytes().and_then(|bytes| {
                if bytes == expected {
                    Ok(profile)
                } else {
                    Err(Error::ProfileMismatch)
                }
            }),
        };
        verification.map_err(|error| Error::WriteUnverified(Box::new(error)))
    }

    fn read_profile_bytes(&mut self) -> Result<[u8; kf_dirgain::PROFILE_LEN], Error> {
        let payload = command(
            &mut self.transport,
            &mut self.next_seq,
            cmd::GET_PROFILE,
            &[],
        )?;
        Ok(*payload
            .first_chunk()
            .expect("profile lies inside ODD payload"))
    }
}

fn identify(transport: &mut impl FeatureTransport) -> Result<(), Error> {
    let id = transport.identity();
    match (id.vendor_id, id.product_id) {
        (GLORIOUS_VID, GLORIOUS_RECEIVER_PID) => Err(Error::UnsupportedReceiver),
        (GLORIOUS_VID, GLORIOUS_WIRED_PID) => {
            // Stock-compatible, read-only version query (upstream spec §2.2).
            // The patched firmware echoes the query and stamps DP01 at 16..20.
            let mut query = [0; HID_PACKET_LEN];
            query[3] = 0x06;
            query[5] = GLORIOUS_VERSION_QUERY;
            transport.send(&query)?;
            if wait_for_response(transport, GLORIOUS_VERSION_QUERY, |body| {
                Ok((body.len() >= 20
                    && body[0] == status::OK
                    && body[4] == 0
                    && body[5] == GLORIOUS_VERSION_QUERY)
                    .then(|| &body[16..20] == b"DP01"))
            })? {
                Ok(())
            } else {
                Err(Error::UnidentifiedDevice)
            }
        }
        _ if id.product_name.contains(PRODUCT_MARKER) => Ok(()),
        _ => Err(Error::UnidentifiedDevice),
    }
}

fn command(
    transport: &mut impl FeatureTransport,
    next_seq: &mut u8,
    opcode: u8,
    payload: &[u8],
) -> Result<[u8; FEATURE_PAYLOAD_LEN], Error> {
    let request = encode_feature_request(*next_seq, opcode, 0, payload).map_err(Error::Framing)?;
    *next_seq = if *next_seq == u8::MAX {
        5
    } else {
        *next_seq + 1
    };
    transport.send(&request)?;
    wait_for_response(transport, opcode, |body| {
        match decode_feature_response(&request, body) {
            Ok(response) if response.status == status::OK => Ok(Some(*response.payload)),
            Ok(response) => Err(Error::CommandRejected {
                opcode,
                status: response.status,
            }),
            Err(FeatureError::Framing | FeatureError::RequestEcho | FeatureError::ReportLength) => {
                Ok(None)
            }
            Err(error) => Err(Error::Framing(error)),
        }
    })
}

fn wait_for_response<R>(
    transport: &mut impl FeatureTransport,
    opcode: u8,
    mut inspect: impl FnMut(&[u8]) -> Result<Option<R>, Error>,
) -> Result<R, Error> {
    let start = Instant::now();
    loop {
        let mut frame = [0; REPORT_LEN];
        let len = match transport.receive(&mut frame) {
            Ok(len) if len <= REPORT_LEN => len,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "feature report length exceeds its buffer",
                )
                .into());
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                0
            }
            Err(error) => return Err(error.into()),
        };
        let body = if len == REPORT_LEN && frame[0] == 0 {
            &frame[1..len]
        } else {
            &frame[..len]
        };
        if let Some(result) = inspect(body)? {
            return Ok(result);
        }
        let remaining = ANSWER_DEADLINE.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(Error::Timeout { opcode });
        }
        thread::sleep(POLL_DELAY.min(remaining));
    }
}

fn parse_capabilities(data: &[u8; FEATURE_PAYLOAD_LEN]) -> Result<Capabilities, Error> {
    if &data[..4] != b"DP01" || data[4] != PROFILE_VERSION || data[5] != 1 || data[6] != 0 {
        return Err(Error::InvalidCapabilities);
    }
    let at = |i| u16::from_le_bytes([data[i], data[i + 1]]);
    let caps = Capabilities {
        engine_version: data[4],
        max_slots: data[5],
        active_slot: data[6],
        flags: data[7],
        min_cpi: at(8),
        max_cpi: at(10),
        min_multiplier_q8_8: at(12),
        max_multiplier_q8_8: at(14),
        window_default_counts: data[16],
        window_max_counts: data[17],
        sensor_cpi: (data[7] & 0x40 != 0 && at(18) != 0).then(|| at(18)),
        clock_ms: (data[7] & 0x80 != 0)
            .then(|| u32::from_le_bytes([data[20], data[21], data[22], data[23]])),
    };
    if caps.min_cpi > caps.max_cpi
        || caps.min_multiplier_q8_8 > caps.max_multiplier_q8_8
        || caps.window_default_counts > caps.window_max_counts
    {
        return Err(Error::InvalidCapabilities);
    }
    Ok(caps)
}

fn check_profile(profile: &Profile, caps: Capabilities) -> Result<(), Error> {
    let gain = caps.min_multiplier_q8_8.max(kf_dirgain::Q8_8_MIN)
        ..=caps.max_multiplier_q8_8.min(kf_dirgain::Q8_8_MAX);
    if profile.magic != kf_dirgain::PROFILE_MAGIC
        || profile.version != PROFILE_VERSION
        || !(caps.min_cpi.max(kf_dirgain::DPI_MIN)..=caps.max_cpi).contains(&profile.base_dpi)
        || !gain.contains(&profile.global_gain_q8_8)
        || profile.multipliers_q8_8.iter().any(|m| !gain.contains(m))
        || profile.reserved as u8 > caps.window_max_counts.min(kf_dirgain::MAX_WINDOW_COUNTS)
    {
        return Err(Error::ProfileOutsideCapabilities);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kf_dirgain::{Engine, hid::feature_report_with_id};
    use std::collections::VecDeque;

    struct Fake {
        id: DeviceIdentity<'static>,
        engine: Engine,
        reports: VecDeque<FeaturePacket>,
        last: Option<FeaturePacket>,
        requests: Vec<FeaturePacket>,
        patched: bool,
        prefixed: bool,
        stale: bool,
        change_readback: bool,
    }

    impl Fake {
        fn new() -> Self {
            let mut engine = Engine::new(800);
            engine.set_sensor_dpi(800);
            engine.set_clock_ms(123);
            Self {
                id: DeviceIdentity {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                    product_name: "Fixture [OpenDDPIv1]",
                },
                engine,
                reports: VecDeque::new(),
                last: None,
                requests: Vec::new(),
                patched: false,
                prefixed: false,
                stale: false,
                change_readback: false,
            }
        }

        fn opcodes(&self) -> Vec<u8> {
            self.requests.iter().map(|packet| packet[6]).collect()
        }
    }

    impl FeatureTransport for &mut Fake {
        fn identity(&self) -> DeviceIdentity<'_> {
            self.id
        }

        fn send(&mut self, packet: &FeaturePacket) -> io::Result<()> {
            self.requests.push(*packet);
            let mut report = [0; HID_PACKET_LEN];
            if packet == &glorious_query() {
                report[0] = status::OK;
                report[5] = GLORIOUS_VERSION_QUERY;
                if self.patched {
                    report[16..20].copy_from_slice(b"DP01");
                }
            } else {
                assert!(matches!(
                    packet[6],
                    cmd::GET_CAPABILITIES | cmd::GET_PROFILE | cmd::SET_PROFILE
                ));
                let original = self.engine.profile;
                let change = self.change_readback
                    && packet[6] == cmd::GET_PROFILE
                    && self.requests.iter().any(|r| r[6] == cmd::SET_PROFILE);
                if change {
                    let mut different = original;
                    different.base_dpi += 1;
                    different.sanitize_and_sign();
                    self.engine.set_profile(&different);
                }
                assert!(
                    self.engine
                        .handle_feature_report(packet, &mut report, None, None)
                );
                if change {
                    self.engine.set_profile(&original);
                }
            }
            if self.stale
                && let Some(previous) = self.last
            {
                self.reports.push_back(previous);
            }
            self.last = Some(report);
            self.reports.push_back(report);
            Ok(())
        }

        fn receive(&mut self, report: &mut [u8; REPORT_LEN]) -> io::Result<usize> {
            let value = self.reports.pop_front().ok_or(io::ErrorKind::WouldBlock)?;
            if self.prefixed {
                *report = feature_report_with_id(&value);
                Ok(REPORT_LEN)
            } else {
                report[..HID_PACKET_LEN].copy_from_slice(&value);
                Ok(HID_PACKET_LEN)
            }
        }
    }

    fn glorious_query() -> FeaturePacket {
        let mut query = [0; HID_PACKET_LEN];
        query[3] = 0x06;
        query[5] = GLORIOUS_VERSION_QUERY;
        query
    }

    #[test]
    fn identity_gates_all_odd_commands() {
        let mut unknown = Fake::new();
        unknown.id.product_name = "Unmarked device";
        assert!(matches!(
            Session::connect(&mut unknown),
            Err(Error::UnidentifiedDevice)
        ));
        assert!(unknown.requests.is_empty());

        let mut receiver = Fake::new();
        receiver.id.vendor_id = GLORIOUS_VID;
        receiver.id.product_id = GLORIOUS_RECEIVER_PID;
        assert!(matches!(
            Session::connect(&mut receiver),
            Err(Error::UnsupportedReceiver)
        ));
        assert!(receiver.requests.is_empty());

        let mut glorious = Fake::new();
        glorious.id = DeviceIdentity {
            vendor_id: GLORIOUS_VID,
            product_id: GLORIOUS_WIRED_PID,
            product_name: "Glorious",
        };
        assert!(matches!(
            Session::connect(&mut glorious),
            Err(Error::UnidentifiedDevice)
        ));
        assert_eq!(glorious.requests, [glorious_query()]);
        glorious.patched = true;
        glorious.requests.clear();
        let session = Session::connect(&mut glorious).unwrap();
        assert_eq!(session.capabilities().engine_version, 1);
        assert_eq!(glorious.requests.len(), 2);
        assert_eq!(glorious.requests[0], glorious_query());
        assert_eq!(glorious.requests[1][6], cmd::GET_CAPABILITIES);
    }

    #[test]
    fn volatile_write_preserves_runtime_flags_and_checks_the_readback() {
        let mut fake = Fake::new();
        fake.prefixed = true;
        fake.stale = true;
        fake.engine.profile.flags = flags::ENABLED | flags::BYPASS_FOR_CALIBRATION;
        fake.engine.profile.sanitize_and_sign();
        let mut candidate = Profile::new_default(1200);
        candidate.multipliers_q8_8[0] = 384;
        let mut session = Session::connect(&mut fake).unwrap();
        assert_eq!(session.capabilities().sensor_cpi, Some(800));
        assert_eq!(session.capabilities().clock_ms, Some(123));
        let profile = session.set_profile_volatile(&candidate).unwrap();
        assert_eq!(
            profile.flags,
            flags::ENABLED | flags::BYPASS_FOR_CALIBRATION
        );
        assert_eq!(profile.base_dpi, 1200);
        assert_eq!(profile.multipliers_q8_8[0], 384);
        assert_eq!(fake.engine.profile, profile);
        assert_eq!(
            fake.opcodes(),
            [
                cmd::GET_CAPABILITIES,
                cmd::GET_PROFILE,
                cmd::SET_PROFILE,
                cmd::GET_PROFILE
            ]
        );
        assert_eq!(
            fake.requests.iter().map(|r| r[4]).collect::<Vec<_>>(),
            [5, 6, 7, 8]
        );
    }

    #[test]
    fn invalid_profile_sends_no_write_and_readback_mismatch_is_not_retried() {
        let mut fake = Fake::new();
        fake.change_readback = true;
        let mut session = Session::connect(&mut fake).unwrap();
        let mut candidate = Profile::new_default(1200);
        candidate.global_gain_q8_8 = 0;
        assert!(matches!(
            session.set_profile_volatile(&candidate),
            Err(Error::ProfileOutsideCapabilities)
        ));
        candidate.global_gain_q8_8 = 256;
        assert!(matches!(
            session.set_profile_volatile(&candidate),
            Err(Error::WriteUnverified(reason)) if matches!(*reason, Error::ProfileMismatch)
        ));
        assert_eq!(fake.engine.profile.base_dpi, 1200);
        assert_eq!(
            fake.opcodes(),
            [
                cmd::GET_CAPABILITIES,
                cmd::GET_PROFILE,
                cmd::SET_PROFILE,
                cmd::GET_PROFILE
            ]
        );
    }
}
