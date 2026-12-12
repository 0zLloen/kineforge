//! Linux hidraw backend for a dedicated USB ODD Feature interface. The
//! metadata and Feature report ioctls match the Linux hidraw UAPI.
#![allow(unsafe_code)]

use super::{DeviceIdentity, Error, FeatureTransport, REPORT_LEN, Session};
use kf_dirgain::hid::{FeaturePacket, feature_report_with_id};
use rustix::fs::{FileType, FlockOperation, Mode, OFlags, flock, fstat, lstat, major, minor, open};
use rustix::io::{Errno, Result as KernelResult};
use rustix::ioctl::{self, Getter, Ioctl, IoctlOutput, Opcode, Updater, opcode};
use std::{
    ffi::c_void,
    fs, io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

// The sole vendor Application collection and its one unnumbered 64-byte
// Feature report in the ODD specification §1. A combined keyboard, mouse,
// QMK raw-HID interface or differently scoped Feature report cannot match.
const ODD_DESCRIPTOR: &[u8] = &[
    0x06, 0xff, 0xff, 0x09, 0x00, 0xa1, 0x01, 0x09, 0x00, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95,
    0x40, 0xb1, 0x02, 0xc0,
];
const BUS_USB: u32 = 0x03;
const HID_MAX_DESCRIPTOR_SIZE: usize = 4096;

#[repr(C)]
struct ReportDescriptor {
    size: u32,
    value: [u8; HID_MAX_DESCRIPTOR_SIZE],
}

#[repr(C)]
struct RawInfo {
    bus: u32,
    vendor: i16,
    product: i16,
}

const DESCRIPTOR_SIZE: Opcode = opcode::read::<i32>(b'H', 0x01);
const DESCRIPTOR: Opcode = opcode::read::<ReportDescriptor>(b'H', 0x02);
const RAW_INFO: Opcode = opcode::read::<RawInfo>(b'H', 0x03);

/// Linux transport held by an identified [`Session`]. Its file descriptor
/// and raw Feature calls are private to the ODD module.
pub struct LinuxHidraw {
    fd: OwnedFd,
    vendor: u16,
    product: u16,
    name: String,
}

/// Opens and identifies one explicitly chosen `/dev/hidrawN` node. No input
/// stream is read. Requires the user's existing device permissions.
pub fn open_linux(device: &Path) -> Result<Session<LinuxHidraw>, Error> {
    if !explicit_endpoint(device) {
        return Err(Error::InvalidPath);
    }
    let expected = lstat(device).map_err(io::Error::from)?;
    if FileType::from_raw_mode(expected.st_mode) != FileType::CharacterDevice {
        return Err(Error::WrongInterface);
    }
    let sys = PathBuf::from("/sys/dev/char").join(format!(
        "{}:{}",
        major(expected.st_rdev),
        minor(expected.st_rdev)
    ));
    if !fs::read_link(sys.join("subsystem"))?.ends_with("hidraw")
        || !vendor_descriptor(&fs::read(sys.join("device/report_descriptor"))?)
    {
        return Err(Error::WrongInterface);
    }
    let flags =
        OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY;
    let fd = open(device, flags, Mode::empty()).map_err(io::Error::from)?;
    let opened = fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::CharacterDevice
        || opened.st_rdev != expected.st_rdev
        || opened.st_ino != expected.st_ino
        || opened.st_dev != expected.st_dev
    {
        return Err(Error::WrongInterface);
    }
    check_descriptor(&fd)?;
    // SAFETY: this is an already checked hidraw fd. HIDIOCGRAWINFO fills
    // exactly the repr(C) Linux struct and retains no pointer.
    let info = unsafe { ioctl::ioctl(&fd, Getter::<RAW_INFO, RawInfo>::new()) }
        .map_err(io::Error::from)?;
    if info.bus != BUS_USB {
        return Err(Error::WrongInterface);
    }
    let usb_name = usb_product(&sys, info.vendor as u16, info.product as u16)?;
    // Cooperating local clients share this advisory lock while a session
    // is open, including its identification and any write verification.
    flock(&fd, FlockOperation::NonBlockingLockExclusive).map_err(io::Error::from)?;
    Session::connect(LinuxHidraw {
        fd,
        vendor: info.vendor as u16,
        product: info.product as u16,
        name: usb_name,
    })
}

fn explicit_endpoint(path: &Path) -> bool {
    path.parent() == Some(Path::new("/dev"))
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("hidraw"))
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn vendor_descriptor(descriptor: &[u8]) -> bool {
    descriptor == ODD_DESCRIPTOR
}

fn usb_product(sys: &Path, vendor: u16, product: u16) -> Result<String, Error> {
    // usbhid's device is below its USB interface, which is below the USB
    // device. HIDIOCGRAWNAME concatenates manufacturer and product, so use
    // the actual USB product string to check the ODD marker.
    let hid = fs::canonicalize(sys.join("device"))?;
    let usb = hid
        .parent()
        .and_then(Path::parent)
        .ok_or(Error::WrongInterface)?;
    let id = |attribute| -> io::Result<Option<u16>> {
        Ok(u16::from_str_radix(fs::read_to_string(usb.join(attribute))?.trim(), 16).ok())
    };
    if id("idVendor")? != Some(vendor) || id("idProduct")? != Some(product) {
        return Err(Error::WrongInterface);
    }
    match fs::read_to_string(usb.join("product")) {
        Ok(name) => Ok(name),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}

fn check_descriptor(fd: &OwnedFd) -> Result<(), Error> {
    // SAFETY: HIDIOCGRDESCSIZE reports one i32 from this hidraw fd. The
    // getter supplies that buffer for the duration of the ioctl.
    let size = unsafe { ioctl::ioctl(fd, Getter::<DESCRIPTOR_SIZE, i32>::new()) }
        .map_err(io::Error::from)?;
    if size != ODD_DESCRIPTOR.len() as i32 {
        return Err(Error::WrongInterface);
    }
    let mut descriptor = ReportDescriptor {
        size: size as u32,
        value: [0; HID_MAX_DESCRIPTOR_SIZE],
    };
    // SAFETY: HIDIOCGRDESC reads the size and writes at most that many
    // descriptor bytes into the repr(C) structure. The bytes are initialized
    // and size is the small, checked ODD descriptor length.
    unsafe { ioctl::ioctl(fd, Updater::<DESCRIPTOR, _>::new(&mut descriptor)) }
        .map_err(io::Error::from)?;
    if !vendor_descriptor(&descriptor.value[..size as usize]) {
        return Err(Error::WrongInterface);
    }
    Ok(())
}

impl FeatureTransport for LinuxHidraw {
    fn identity(&self) -> DeviceIdentity<'_> {
        DeviceIdentity {
            vendor_id: self.vendor,
            product_id: self.product,
            product_name: &self.name,
        }
    }

    fn send(&mut self, packet: &FeaturePacket) -> io::Result<()> {
        let len = ByteRequest::SendFeature.call(&self.fd, &mut feature_report_with_id(packet))?;
        if len != REPORT_LEN {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short HID feature report write",
            ));
        }
        Ok(())
    }

    fn receive(&mut self, report: &mut [u8; REPORT_LEN]) -> io::Result<usize> {
        report.fill(0);
        ByteRequest::GetFeature.call(&self.fd, report)
    }
}

#[derive(Clone, Copy)]
enum ByteRequest {
    SendFeature,
    GetFeature,
}

impl ByteRequest {
    fn call(self, fd: &OwnedFd, bytes: &mut [u8; REPORT_LEN]) -> io::Result<usize> {
        let number = match self {
            Self::SendFeature => 0x06,
            Self::GetFeature => 0x07,
        };
        let opcode = opcode::read_write::<[u8; REPORT_LEN]>(b'H', number);
        // SAFETY: the Feature report operations use the ioctl
        // length as their buffer bound. The fd and matching collection were
        // checked when opening it. We lend the initialized buffer exclusively
        // for the call and accept only a result length within that buffer.
        let written =
            unsafe { ioctl::ioctl(fd, BytesIoctl { opcode, bytes }) }.map_err(io::Error::from)?;
        usize::try_from(written)
            .ok()
            .filter(|&count| count <= REPORT_LEN)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid HID ioctl result length",
                )
            })
    }
}

struct BytesIoctl<'a> {
    opcode: Opcode,
    bytes: &'a mut [u8; REPORT_LEN],
}

// SAFETY: ByteRequest is the only constructor and generates an ioctl opcode
// for the exact buffer length. The buffer remains valid for the call. Only
// the integer return count is interpreted here, never a kernel pointer.
unsafe impl Ioctl for BytesIoctl<'_> {
    type Output = IoctlOutput;
    const IS_MUTATING: bool = true;

    fn opcode(&self) -> Opcode {
        self.opcode
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.bytes.as_mut_ptr().cast()
    }

    unsafe fn output_from_ptr(out: IoctlOutput, _: *mut c_void) -> KernelResult<Self::Output> {
        if out < 0 { Err(Errno::IO) } else { Ok(out) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_paths_and_vendor_only_descriptor() {
        assert!(explicit_endpoint(Path::new("/dev/hidraw7")));
        for path in [
            "/dev/input/event0",
            "/dev/hidraw",
            "hidraw0",
            "/dev/by-id/hidraw0",
            "/dev/hidraw2/extra",
        ] {
            assert!(!explicit_endpoint(Path::new(path)), "{path}");
        }
        assert!(vendor_descriptor(ODD_DESCRIPTOR));
        let mut combined = ODD_DESCRIPTOR.to_vec();
        combined.extend_from_slice(&[0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x81, 0x02, 0xc0]);
        assert!(!vendor_descriptor(&combined));
        let mut input = ODD_DESCRIPTOR.to_vec();
        *input.iter_mut().find(|byte| **byte == 0xb1).unwrap() = 0x81;
        assert!(!vendor_descriptor(&input));
        for n in 0..ODD_DESCRIPTOR.len() {
            assert!(!vendor_descriptor(&ODD_DESCRIPTOR[..n]));
        }
    }
}
