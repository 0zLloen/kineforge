//! macOS HID capture (ARCHITECTURE.md §3, STACK_DECISION.md §4): the input
//! report callbacks of IOHID, level `device_report`. Decoding and labelling
//! are in [`crate::iohid_decode`].
//!
//! **This is the L1 path only.** Which path macOS uses by default is undecided
//! until measured on a Mac (EXPERIMENT_PLAN.md X-M1), so neither GCMouse nor
//! the unaccelerated CGEvent fields are read here, and no events are tapped.
//! This file has been type-checked for both Mac targets and never run.
//!
//! **Privacy.** Reading a mouse's reports needs Input Monitoring. It is only
//! checked (`IOHIDCheckAccess`): opening a device without it would make macOS
//! ask the user, so nothing is opened unless it is granted already. The
//! `IOHIDManager` only enumerates. It matches mice (usage page 1, usage 2) and
//! is itself never opened or scheduled, because that would also reach matching
//! devices that carry a keyboard; each device that passes
//! [`iohid_decode::select`] is opened alone, and never seized: the desktop
//! keeps its mouse.
//!
//! **Time.** `src_ts_ns` is the report's AbsoluteTime (`mach_absolute_time`
//! ticks, stamped by the kernel) converted with `mach_timebase_info`; it stands
//! still while the Mac sleeps. `t_ns` is read at the start of each callback.
//!
//! The mice present at start are captured, one source each; a mouse plugged in
//! later is not. Virtual HID devices are not told apart from real ones. Needs
//! macOS 10.15 (`IOHIDCheckAccess`).
#![allow(unsafe_code)]

use crate::caps::{Availability, Capture, CaptureError, CaptureInfo, StopHandle};
use crate::clock::{SessionClock, offset_sample};
use crate::hid::MouseReport;
use crate::iohid_decode::{self, BACKEND, Reports, Timebase};
use crate::sink::{CaptureSink, EndReason, SourceTx};
use kf_core::records::annotation_code;
use kf_core::{
    Annotation, ClockKind, ClockMeaning, ClockSync, InputLevel, Nanos, ReceiptMeaning, Units,
    ValueScale,
};
use kf_telemetry::json::ClockDomain;
use objc2_core_foundation::{
    CFArray, CFData, CFDictionary, CFIndex, CFNumber, CFRetained, CFRunLoop, CFRunLoopRunResult,
    CFString, CFType,
};
use objc2_io_kit::{
    IOHIDAccessType, IOHIDCheckAccess, IOHIDDevice, IOHIDManager, IOHIDReportType,
    IOHIDRequestType, IOReturn, kIOHIDDeviceUsageKey, kIOHIDDeviceUsagePageKey,
    kIOHIDDeviceUsagePairsKey, kIOHIDLocationIDKey, kIOHIDOptionsTypeNone,
    kIOHIDReportDescriptorKey, kIOReturnSuccess,
};
use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{NonNull, null};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

/// How long one run-loop pass may last, and so how long stopping may take.
const PASS_S: f64 = 0.1;

/// Longer than any report the descriptor parser accepts (16 383 bytes), so a
/// report is never cut to the buffer.
const REPORT_BUFFER: usize = 16384;

// libSystem, which std links already.
// SAFETY: the signatures of <mach/mach_time.h> and <sys/sysctl.h>.
// `mach_absolute_time` takes no pointer and cannot fail.
unsafe extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
    safe fn mach_absolute_time() -> u64;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_len: *mut usize,
        new: *const c_void,
        new_len: usize,
    ) -> c_int;
}

/// Captures every HID mouse that carries no keyboard.
#[derive(Clone, Copy, Debug, Default)]
pub struct IoHidCapture {
    /// The id the session header gave the `mach_absolute` domain listed by
    /// [`Capture::info`]. 0 is the session clock: good for probing only.
    pub clock_domain: u16,
}

impl Capture for IoHidCapture {
    fn info(&self) -> CaptureInfo {
        let timebase = timebase();
        CaptureInfo {
            backend: BACKEND,
            availability: availability(timebase),
            level: InputLevel::DeviceReport,
            units: Units::Counts,
            value_scale: ValueScale::X1,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            clock_domains: vec![ClockDomain {
                id: 0,
                kind: ClockKind::MachAbsolute,
                coi: None,
                meaning: ClockMeaning::KernelEvent,
                resolution_ns: timebase.resolution_ns(),
                // Unknown until sampled (`sync`).
                offset_to_session_ns: 0,
                offset_uncertainty_ns: crate::caps::OFFSET_UNKNOWN,
                drift_ppm: 0.0,
            }],
            processing: Vec::new(),
            note: Some(
                "global (no focus needed); devices that also carry a keyboard are never opened; \
                 virtual HID devices are not told apart; never run on a Mac yet; whether GCMouse \
                 or the unaccelerated CGEvent fields become the default macOS path is undecided \
                 until X-M1, and this backend uses neither"
                    .into(),
            ),
        }
    }

    fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
        let domain = self.clock_domain;
        if domain == 0 {
            return Err(CaptureError::Failed(format!(
                "{BACKEND}: no clock domain id was assigned"
            )));
        }
        // Anything but a granted access ends here: opening would prompt.
        let timebase = timebase();
        Result::from(availability(timebase))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("kf-iohid".into())
            .spawn({
                let stop = stop.clone();
                move || run(&stop, domain, timebase, &sink, &ready_tx)
            })
            .map_err(|e| CaptureError::Failed(format!("{BACKEND}: thread: {e}")))?;
        let handle = Handle {
            stop,
            thread: Some(thread),
        };
        // On failure the thread has returned: dropping the handle joins it.
        ready_rx.recv().unwrap_or_else(|_| {
            Err(CaptureError::Failed(format!(
                "{BACKEND}: the capture thread ended before it started capturing"
            )))
        })?;
        Ok(Box::new(handle))
    }
}

/// Dropping it stops the thread, so a handle that is lost does not leave one
/// reading the mouse.
struct Handle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StopHandle for Handle {
    fn stop(self: Box<Self>) {}
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            // A panic already reported itself through the sources' ends.
            let _ = t.join();
        }
    }
}

/// Checks; never asks the user (that would be `IOHIDRequestAccess`).
fn availability(timebase: Timebase) -> Availability {
    if timebase.numer == 0 || timebase.denom == 0 {
        return Availability::Unsupported {
            why: "mach_timebase_info failed".into(),
        };
    }
    if translated() {
        // A translated process is told that a tick is 1 ns, while the kernel
        // stamps reports in the CPU's real ticks.
        return Availability::Unsupported {
            why: "report times have an unknown unit under Rosetta: run the arm64 build".into(),
        };
    }
    // Unknown (never asked) and denied are the same here.
    if IOHIDCheckAccess(IOHIDRequestType::ListenEvent) == IOHIDAccessType::Granted {
        Availability::Available
    } else {
        Availability::NeedsPermission {
            what: "Input Monitoring".into(),
            how: "add the app that runs KineForge in System Settings > Privacy & Security > \
                  Input Monitoring, then restart it (KineForge never asks for it)"
                .into(),
        }
    }
}

/// Zeros (which [`availability`] refuses) if the call fails.
fn timebase() -> Timebase {
    let mut t = Timebase::default();
    // SAFETY: the call writes one `mach_timebase_info_data_t` (two u32, the
    // layout of `Timebase`) to a live local.
    unsafe { mach_timebase_info(&mut t) };
    t
}

/// Whether this is an Intel build running under Rosetta.
fn translated() -> bool {
    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY: the name is NUL-terminated, `len` is the size of `value`, both
    // are live locals, and nothing is set.
    let status = unsafe {
        sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            null(),
            0,
        )
    };
    // The name does not exist on Intel Macs.
    status == 0 && value == 1
}

fn sync(clock: &SessionClock, domain: u16, timebase: Timebase) -> ClockSync {
    let s = offset_sample(clock, 16, || {
        timebase.ns(mach_absolute_time()).unwrap_or_default()
    });
    ClockSync {
        t_ns: s.t_ns,
        domain,
        src_ts_ns: Nanos(s.domain_ns),
        uncertainty_ns: s.uncertainty_ns,
    }
}

/// The capture thread.
fn run(
    stop: &AtomicBool,
    domain: u16,
    timebase: Timebase,
    sink: &CaptureSink,
    ready: &Sender<Result<(), CaptureError>>,
) {
    // A mode of our own: nothing else this thread's run loop might hold runs.
    let mode = CFString::from_static_str("KineForgeIoHid");
    let devices = match open_mice(domain, timebase, sink, &mode) {
        Ok(d) => d,
        Err(e) => {
            let _ = ready.send(Err(CaptureError::Failed(format!("{BACKEND}: {e}"))));
            return;
        }
    };
    sink.clock_sync(sync(sink.clock(), domain, timebase));
    let _ = ready.send(Ok(()));
    while !stop.load(Relaxed) && devices.iter().any(|d| d.context.borrow().tx.is_some()) {
        // The callbacks run inside this call, on this thread.
        let result = CFRunLoop::run_in_mode(Some(&mode), PASS_S, false);
        if result == CFRunLoopRunResult::Finished {
            // Nothing is scheduled any more: it returns at once, forever.
            for d in &devices {
                let reason = EndReason::Error("the run loop has no sources left".into());
                d.context.borrow_mut().end(reason);
            }
        }
    }
    // What is still open ends as stopped.
    for d in &devices {
        d.context.borrow_mut().end(EndReason::Stopped);
    }
    drop(devices);
    sink.clock_sync(sync(sink.clock(), domain, timebase));
}

/// Opens every mouse that may be opened; the others are annotated.
fn open_mice(
    domain: u16,
    timebase: Timebase,
    sink: &CaptureSink,
    mode: &CFRetained<CFString>,
) -> Result<Vec<Device>, String> {
    let run_loop = CFRunLoop::current().ok_or("no run loop")?;
    let mut found = enumerate();
    // A set has no order; source ids should not depend on chance.
    found.sort_by_key(|d| number(d.property(&key(kIOHIDLocationIDKey))));
    let mut devices = Vec::new();
    let mut skipped = Vec::new();
    for hid in found {
        match open(&hid) {
            Ok(reports) => {
                let tx = sink.declare(iohid_decode::declaration(domain));
                let tx = tx.map_err(|e| {
                    let _ = hid.close(kIOHIDOptionsTypeNone);
                    format!("declaring a source: {e:?}")
                })?;
                let context = Context {
                    sink: sink.clone(),
                    timebase,
                    reports: Reports::new(reports),
                    tx: Some(tx),
                };
                devices.push(Device::new(hid, &run_loop, mode, context));
            }
            Err(why) => {
                sink.annotate(Annotation {
                    t_ns: sink.clock().now(),
                    code: annotation_code::DEVICE_SKIPPED,
                    source: None,
                    first_seq: 0,
                    lost: None,
                    text: format!("HID mouse not captured: {why}"),
                });
                skipped.push(why);
            }
        }
    }
    if devices.is_empty() {
        let why = if skipped.is_empty() {
            "none is connected".into()
        } else {
            format!("skipped: {}", skipped.join("; "))
        };
        return Err(format!("no HID mouse to capture ({why})"));
    }
    Ok(devices)
}

/// Opens a device that may be opened, without seizing it; its mouse reports.
fn open(hid: &IOHIDDevice) -> Result<Vec<MouseReport>, String> {
    let reports = iohid_decode::select(usage_pairs(hid).as_deref(), &descriptor(hid))?;
    let status = hid.open(kIOHIDOptionsTypeNone);
    if status != kIOReturnSuccess {
        return Err(format!("it cannot be opened (IOReturn {status:#010x})"));
    }
    Ok(reports)
}

/// The HID devices with a mouse among their usages. Nothing is opened; the
/// devices outlive the manager.
fn enumerate() -> Vec<CFRetained<IOHIDDevice>> {
    let manager = IOHIDManager::new(None, 0);
    let page = key(kIOHIDDeviceUsagePageKey);
    let usage = key(kIOHIDDeviceUsageKey);
    // Generic Desktop / Mouse.
    let matching = CFDictionary::<CFString, CFNumber>::from_slices(
        &[&*page, &*usage],
        &[&*CFNumber::new_i32(1), &*CFNumber::new_i32(2)],
    );
    // SAFETY: a dictionary of CFString to CFNumber, as the matching keys need.
    unsafe { manager.set_device_matching(Some(matching.as_opaque())) };
    let Some(set) = manager.devices() else {
        return Vec::new(); // none
    };
    let mut pointers = vec![null(); usize::try_from(set.count()).unwrap_or(0)];
    // SAFETY: the buffer has room for the `count` pointers it is filled with;
    // the set is a private copy that nobody changes.
    unsafe { set.values(pointers.as_mut_ptr()) };
    pointers
        .into_iter()
        .filter_map(|p| NonNull::new(p.cast_mut().cast::<IOHIDDevice>()))
        // SAFETY: the set holds IOHIDDevices (IOHIDManagerCopyDevices) and
        // keeps them alive until after this retain.
        .map(|p| unsafe { CFRetained::retain(p) })
        .collect()
}

fn key(name: &'static CStr) -> CFRetained<CFString> {
    CFString::from_str(name.to_str().expect("IOKit's keys are ASCII"))
}

fn number(property: Option<CFRetained<CFType>>) -> Option<i64> {
    property?.downcast_ref::<CFNumber>()?.as_i64()
}

/// The (usage page, usage) of every top-level collection.
fn usage_pairs(hid: &IOHIDDevice) -> Option<Vec<(i64, i64)>> {
    let pairs = hid.property(&key(kIOHIDDeviceUsagePairsKey))?;
    // SAFETY: registry properties are property lists, so an array in one holds
    // CF objects only. Their types are checked below.
    let pairs: &CFArray<CFType> = unsafe { pairs.downcast_ref::<CFArray>()?.cast_unchecked() };
    pairs
        .iter()
        .map(|pair| {
            // SAFETY: a property list's dictionary has CFString keys and CF
            // objects as values, whose types `number` checks.
            let pair: &CFDictionary<CFString, CFType> =
                unsafe { pair.downcast_ref::<CFDictionary>()?.cast_unchecked() };
            let page = number(pair.get(&key(kIOHIDDeviceUsagePageKey)))?;
            let usage = number(pair.get(&key(kIOHIDDeviceUsageKey)))?;
            Some((page, usage))
        })
        .collect()
}

/// Empty if there is none, which [`iohid_decode::select`] refuses.
fn descriptor(hid: &IOHIDDevice) -> Vec<u8> {
    hid.property(&key(kIOHIDReportDescriptorKey))
        .and_then(|p| Some(p.downcast_ref::<CFData>()?.to_vec()))
        .unwrap_or_default()
}

/// One open device, its source and its callbacks.
struct Device {
    hid: CFRetained<IOHIDDevice>,
    run_loop: CFRetained<CFRunLoop>,
    mode: CFRetained<CFString>,
    /// Lent to IOHID, which copies every report into it. After `hid`, so that
    /// it is freed after the device is released; so is `context`.
    buffer: Vec<u8>,
    /// Lent to the callbacks.
    context: Rc<RefCell<Context>>,
}

impl Device {
    /// Takes over a device that is open; `run_loop` is this thread's.
    fn new(
        hid: CFRetained<IOHIDDevice>,
        run_loop: &CFRetained<CFRunLoop>,
        mode: &CFRetained<CFString>,
        context: Context,
    ) -> Device {
        let mut device = Device {
            hid,
            run_loop: run_loop.clone(),
            mode: mode.clone(),
            buffer: vec![0; REPORT_BUFFER],
            context: Rc::new(RefCell::new(context)),
        };
        let (buffer, len, context) = device.lent();
        // SAFETY: `buffer` is `len` writable bytes. It and the context are
        // heap allocations (moving `device` does not move them) that outlive
        // every use: IOHID fills the buffer and calls back only from this
        // thread's run loop, `drop` takes the device off it first, and `hid`,
        // declared before both, is released before they are freed. The
        // callbacks have the signatures IOHID declares, and `context` is the
        // pointer they expect.
        unsafe {
            let hid = &device.hid;
            hid.register_removal_callback(Some(on_removal), context);
            hid.register_input_report_with_time_stamp_callback(
                buffer,
                len,
                Some(on_report),
                context,
            );
            hid.schedule_with_run_loop(run_loop, mode);
        }
        device
    }

    /// What IOHID is given: the report buffer, its length and the context.
    fn lent(&mut self) -> (NonNull<u8>, CFIndex, *mut c_void) {
        let buffer = NonNull::from(&mut self.buffer[..]).cast();
        let context = Rc::as_ptr(&self.context).cast_mut().cast();
        (buffer, REPORT_BUFFER as CFIndex, context)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let (buffer, len, context) = self.lent();
        // SAFETY: the run loop and mode it was scheduled with, and the same
        // pointers as in `new`, still valid. The callbacks run only inside this
        // thread's `run_in_mode`, so none is running, and once the device is
        // off the run loop none can run again. That, and `hid` being released
        // before the buffer and the context, is what makes freeing them sound:
        // taking the registrations back is not (IOKit's published source looks
        // a callback up by a hash that includes the callback pointer, so
        // registering NULL may remove nothing, and it keeps the buffer).
        unsafe {
            let hid = &self.hid;
            hid.unschedule_from_run_loop(&self.run_loop, &self.mode);
            hid.register_input_report_with_time_stamp_callback(buffer, len, None, context);
            hid.register_removal_callback(None, context);
        }
        // Fails for a device that is gone, which changes nothing.
        let _ = self.hid.close(kIOHIDOptionsTypeNone);
    }
}

/// What the callbacks of one device work on.
struct Context {
    sink: CaptureSink,
    timebase: Timebase,
    reports: Reports,
    /// `None` once the source ended.
    tx: Option<SourceTx>,
}

impl Context {
    fn end(&mut self, reason: EndReason) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        if self.reports.malformed > 0 {
            self.sink.annotate(Annotation {
                t_ns: self.sink.clock().now(),
                code: annotation_code::CAPTURE_ERROR,
                source: Some(tx.source()),
                first_seq: tx.next_seq(),
                lost: None,
                text: format!(
                    "{} input reports that failed or do not fit the descriptor skipped",
                    self.reports.malformed
                ),
            });
        }
        tx.end(reason);
    }
}

/// Runs a callback body: a panic must not unwind into the run loop, so it ends
/// the source here.
fn guarded(context: &RefCell<Context>, body: impl FnOnce(&mut Context)) {
    let body = AssertUnwindSafe(|| body(&mut context.borrow_mut()));
    if catch_unwind(body).is_err() {
        context.borrow_mut().end(EndReason::Panicked);
    }
}

/// # Safety
/// `context` is the pointer `Device::new` registered, and `report` points at
/// `len` readable bytes (the registered buffer).
unsafe extern "C-unwind" fn on_report(
    context: *mut c_void,
    result: IOReturn,
    _sender: *mut c_void,
    kind: IOHIDReportType,
    report_id: u32,
    report: NonNull<u8>,
    len: CFIndex,
    ticks: u64,
) {
    // SAFETY: the `RefCell` is alive while the device is on the run loop (see
    // `Device::new`), and only this thread uses it.
    let context = unsafe { &*context.cast::<RefCell<Context>>() };
    guarded(context, |c| {
        let t_ns = c.sink.clock().now();
        let Some(tx) = &mut c.tx else {
            return;
        };
        let len = usize::try_from(len).ok().filter(|&n| n <= REPORT_BUFFER);
        let usable = result == kIOReturnSuccess && kind == IOHIDReportType::Input;
        let Some(len) = len.filter(|_| usable) else {
            c.reports.malformed += 1;
            return;
        };
        // SAFETY: IOHID filled that many bytes of the registered buffer, which
        // is at least this long and changes only between callbacks.
        let bytes = unsafe { std::slice::from_raw_parts(report.as_ptr(), len) };
        let src_ts_ns = c.timebase.ns(ticks).map(Nanos);
        c.reports.emit(t_ns, src_ts_ns, report_id, bytes, tx);
    });
}

/// # Safety
/// `context` is the pointer `Device::new` registered.
unsafe extern "C-unwind" fn on_removal(
    context: *mut c_void,
    _result: IOReturn,
    _sender: *mut c_void,
) {
    // SAFETY: as in `on_report`.
    let context = unsafe { &*context.cast::<RefCell<Context>>() };
    guarded(context, |c| c.end(EndReason::DeviceRemoved));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intake, capture_sink};

    /// Checks the access (which never prompts) and opens nothing.
    #[test]
    fn probing_lists_the_clock_and_a_start_without_a_domain_is_refused() {
        let backend = IoHidCapture::default();
        let info = backend.info();
        assert_eq!(info.clock_domains.len(), 1);
        assert!((1..1000).contains(&info.clock_domains[0].resolution_ns));
        let (sink, _side) = capture_sink(SessionClock::start());
        assert!(matches!(
            Box::new(backend).start(sink),
            Err(CaptureError::Failed(_))
        ));
    }

    /// Opens, closes and joins, twice.
    #[test]
    #[ignore = "opens the user's mice (Input Monitoring must be granted); run with --ignored on a Mac"]
    fn starts_and_stops() {
        for _ in 0..2 {
            let (sink, side) = capture_sink(SessionClock::start());
            let backend = IoHidCapture { clock_domain: 1 };
            Box::new(backend).start(sink).unwrap().stop();
            let mut intake = Intake::new(side);
            assert!(
                !intake.poll(Nanos(0), &mut |_| {}),
                "every producer is gone"
            );
        }
    }
}
