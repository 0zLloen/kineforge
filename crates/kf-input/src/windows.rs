//! Windows Raw Input capture (ARCHITECTURE.md §3, STACK_DECISION.md §4): a
//! dedicated time-critical thread with a message-only window, drained with
//! `GetRawInputBuffer`. Decoding and labelling are in [`crate::rawinput_decode`].
//!
//! **Time.** Raw Input has no timestamps. `t_ns` is [`SessionClock::now`] read
//! once after each `GetRawInputBuffer` call that returned packets, and shared
//! by all of them. On Windows that is one `QueryPerformanceCounter`
//! (`std::time::Instant`), converted to ns with the fixed counter frequency by
//! std; the frequency is in the declaration, as it is the stamps' resolution.
//!
//! **Registration.** Windows keeps one mouse registration per process and the
//! last call wins: run one `RawInputCapture` at a time, and set winit's device
//! events to `Never` before starting it. `RIDEV_NOLEGACY` is never set (M7).
//! `RIDEV_DEVNOTIFY` is not either: its messages arrive in the raw input queue,
//! where a thread that only calls `GetRawInputBuffer` can never remove them and
//! would spin ("Using Raw Input", Microsoft Learn).
//!
//! ponytail: so removal is not noticed. A device's sources stay open until
//! `stop`; a replugged device gets new ones (a new `hDevice`). If Windows
//! reused a handle for another device within one session its packets would
//! join the old source: poll `GetRawInputDeviceList` when that matters.
//!
//! [`SessionClock::now`]: crate::SessionClock::now
#![allow(unsafe_code)]

use crate::caps::{Availability, Capture, CaptureError, CaptureInfo, StopHandle, processing};
use crate::rawinput_decode::{
    self as decode, BACKEND, CLASS_LOWER, CLASS_UPPER, DEVICE_LOWER, DEVICE_UPPER, Filters, Host,
    RawMouse,
};
use crate::sink::{CaptureSink, EndReason, SourceTx};
use kf_core::records::annotation_code;
use kf_core::{Annotation, InputLevel, Nanos, ReceiptMeaning, Units, ValueScale};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, HWND, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, RRF_RT_REG_MULTI_SZ, RegCloseKey, RegGetValueW,
    RegOpenKeyExW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetThreadPriority, INFINITE, SetEvent, SetThreadPriority,
    THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputBuffer, GetRawInputDeviceInfoW, MOUSE_MOVE_ABSOLUTE, RAWINPUTDEVICE, RAWINPUTHEADER,
    RAWMOUSE, RAWMOUSE_0_0, RIDEV_INPUTSINK, RIDEV_REMOVE, RIDI_DEVICENAME, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetSystemMetrics, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_RAWINPUT, RI_MOUSE_BUTTON_4_DOWN,
    RI_MOUSE_BUTTON_5_UP, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_DOWN, RIM_INPUTSINK, SM_REMOTESESSION, WM_INPUT,
};
use windows_sys::core::{PCWSTR, w};

// A 32-bit process gets 16-byte headers natively but 24-byte ones under WOW64
// (GetRawInputBuffer remarks); the decoder knows only the 64-bit layout.
#[cfg(not(target_pointer_width = "64"))]
compile_error!("kf-input reads Raw Input on 64-bit Windows only");

// The decoder's layouts and constants are windows-sys's.
const _: () = {
    assert!(size_of::<RAWINPUTHEADER>() == decode::HEADER_SIZE);
    assert!(offset_of!(RAWINPUTHEADER, dwSize) == 4);
    assert!(offset_of!(RAWINPUTHEADER, hDevice) == 8);
    assert!(offset_of!(RAWINPUTHEADER, wParam) == 16);
    assert!(size_of::<RAWMOUSE>() == decode::MOUSE_SIZE);
    assert!(offset_of!(RAWMOUSE, Anonymous) == 4);
    assert!(offset_of!(RAWMOUSE_0_0, usButtonFlags) == 0);
    assert!(offset_of!(RAWMOUSE, lLastX) == 12);
    assert!(offset_of!(RAWMOUSE, lLastY) == 16);
    assert!(offset_of!(RAWMOUSE, ulExtraInformation) == 20);
    assert!(decode::RIM_TYPEMOUSE == RIM_TYPEMOUSE);
    assert!(decode::RIM_INPUTSINK as u32 == RIM_INPUTSINK);
    assert!(decode::MOUSE_MOVE_ABSOLUTE == MOUSE_MOVE_ABSOLUTE);
    assert!(decode::BUTTONS[0].0 as u32 == RI_MOUSE_LEFT_BUTTON_DOWN);
    assert!(decode::BUTTONS[1].0 as u32 == RI_MOUSE_RIGHT_BUTTON_DOWN);
    assert!(decode::BUTTONS[2].0 as u32 == RI_MOUSE_MIDDLE_BUTTON_DOWN);
    assert!(decode::BUTTONS[3].0 as u32 == RI_MOUSE_BUTTON_4_DOWN);
    assert!(decode::BUTTONS[4].1 as u32 == RI_MOUSE_BUTTON_5_UP);
};

/// The drain buffer: 64 KiB, i.e. 1365 mouse packets per call, u64 for the
/// 8-byte alignment `RAWINPUT` needs. Allocated once.
const BUFFER_WORDS: usize = 8192;

const MOUSE_CLASS_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4d36e96f-e325-11ce-bfc1-08002be10318}";

/// Mouse capture through Raw Input, one relative source per device and one
/// absolute source per device that sends positions.
pub struct RawInputCapture;

impl Capture for RawInputCapture {
    fn info(&self) -> CaptureInfo {
        CaptureInfo {
            backend: BACKEND,
            availability: Availability::Available,
            level: InputLevel::OsRawCounts,
            units: Units::Counts,
            value_scale: ValueScale::X1,
            receipt_meaning: ReceiptMeaning::AppDequeue,
            // Packets have no stamp of their own: only domain 0, the session's.
            clock_domains: vec![],
            processing: vec![
                processing::BACKGROUND_THROTTLED,
                processing::FILTER_DRIVER_SUSPECTED,
            ],
            note: Some(
                "a device whose filter drivers cannot be read or include anything beyond \
                 mouclass, packets of no device and remote sessions declare os_unaccelerated; \
                 absolute packets declare os_absolute_pointer; Windows 11 coalesces background \
                 delivery"
                    .into(),
            ),
        }
    }

    fn start(self: Box<Self>, sink: CaptureSink) -> Result<Box<dyn StopHandle>, CaptureError> {
        // Auto-reset, unsignalled, unnamed.
        // SAFETY: null attributes and name are allowed.
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        if event.is_null() {
            return Err(CaptureError::Failed(last_error("CreateEventW")));
        }
        // SAFETY: a valid handle that nothing else owns or closes.
        let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(event) });
        let (ready_tx, ready_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("kf-rawinput".into())
            .spawn({
                let event = event.clone();
                move || run(&event, sink, ready_tx)
            })
            .map_err(|e| CaptureError::Failed(format!("capture thread: {e}")))?;
        let handle = Handle {
            event,
            thread: Some(thread),
        };
        // On failure the thread has returned: dropping the handle joins it.
        ready_rx.recv().unwrap_or_else(|_| {
            Err(CaptureError::Failed(
                "capture thread ended before it started capturing".into(),
            ))
        })?;
        Ok(Box::new(handle))
    }
}

/// Dropping it stops the thread too, so the registration cannot outlive it.
struct Handle {
    event: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl StopHandle for Handle {
    fn stop(self: Box<Self>) {}
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the event is open as long as `self.event`. It stays signalled
        // until the thread's next wait, so a stop before that wait is kept.
        unsafe { SetEvent(self.event.as_raw_handle()) };
        if let Some(t) = self.thread.take() {
            // A panic already reported itself through the sources' ends.
            let _ = t.join();
        }
    }
}

fn last_error(call: &str) -> String {
    format!("{call}: {}", std::io::Error::last_os_error())
}

/// The capture thread.
fn run(stop: &OwnedHandle, sink: CaptureSink, ready: Sender<Result<(), CaptureError>>) {
    let host = host();
    let registration = match Registration::new() {
        Ok(r) => r,
        Err(e) => {
            let _ = ready.send(Err(CaptureError::Failed(e)));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut sources = Sources {
        sink,
        host,
        open: BTreeMap::new(),
    };
    let result = capture(stop, &mut sources);
    drop(registration);
    if let Err(text) = result {
        if sources.open.is_empty() {
            // No source to end with the error.
            sources.sink.annotate(Annotation {
                t_ns: sources.sink.clock().now(),
                code: annotation_code::CAPTURE_ERROR,
                source: None,
                first_seq: 0,
                lost: None,
                text: text.clone(),
            });
        }
        for tx in sources.open.into_values() {
            tx.end(EndReason::Error(text.clone()));
        }
    }
}

/// Raises the thread's priority; what was granted is read back.
fn host() -> Host {
    let mut qpc_frequency_hz = 0;
    // SAFETY: GetCurrentThread is a pseudo-handle valid in this thread, the
    // out-pointer is to a live local, and the rest takes no pointers.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        // Never fails on XP or later.
        QueryPerformanceFrequency(&mut qpc_frequency_hz);
        Host {
            thread_priority: GetThreadPriority(GetCurrentThread()),
            remote_session: GetSystemMetrics(SM_REMOTESESSION) != 0,
            qpc_frequency_hz,
        }
    }
}

/// The message-only window that receives raw input, registered for mice.
struct Registration(HWND);

impl Registration {
    fn new() -> Result<Registration, String> {
        // SAFETY: the class name is a static string ("Message" is the system's
        // class for message-only windows); every other pointer may be null.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                w!("Message"),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(last_error("CreateWindowExW"));
        }
        if let Err(e) = register(RIDEV_INPUTSINK, hwnd) {
            // Not through Drop: RIDEV_REMOVE would remove a registration that
            // another part of the process may hold.
            // SAFETY: this thread's own window.
            unsafe { DestroyWindow(hwnd) };
            return Err(e);
        }
        Ok(Registration(hwnd))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = register(RIDEV_REMOVE, null_mut());
        // SAFETY: created by this thread (a Registration never leaves it) and
        // destroyed only here.
        unsafe { DestroyWindow(self.0) };
    }
}

fn register(flags: u32, hwnd: HWND) -> Result<(), String> {
    // Generic Desktop / Mouse.
    let mouse = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: flags,
        hwndTarget: hwnd,
    };
    // SAFETY: one RAWINPUTDEVICE, with its size, that outlives the call.
    let ok = unsafe { RegisterRawInputDevices(&mouse, 1, size_of::<RAWINPUTDEVICE>() as u32) } != 0;
    ok.then_some(())
        .ok_or_else(|| last_error("RegisterRawInputDevices"))
}

/// Waits and drains until asked to stop; what is queued by then is kept.
fn capture(stop: &OwnedHandle, sources: &mut Sources) -> Result<(), String> {
    let mut buf = vec![0u64; BUFFER_WORDS];
    let stop = stop.as_raw_handle();
    loop {
        // Messages are never retrieved here, so WM_INPUT stays queued for
        // GetRawInputBuffer. MWMO_INPUTAVAILABLE: packets that were queued
        // before the wait wake it too. The stop event is checked first.
        // SAFETY: one event handle, open for the whole call.
        let woke = unsafe {
            MsgWaitForMultipleObjectsEx(1, &stop, INFINITE, QS_RAWINPUT, MWMO_INPUTAVAILABLE)
        };
        if woke != WAIT_OBJECT_0 && woke != WAIT_OBJECT_0 + 1 {
            return Err(last_error("MsgWaitForMultipleObjectsEx"));
        }
        let any = drain(&mut buf, sources)?;
        if woke == WAIT_OBJECT_0 {
            return Ok(());
        }
        if !any {
            pump();
        }
    }
}

/// Reads everything queued; returns whether there was anything.
fn drain(buf: &mut [u64], sources: &mut Sources) -> Result<bool, String> {
    let mut any = false;
    loop {
        let mut bytes = size_of_val(buf) as u32;
        // SAFETY: the buffer is 8-aligned, writable and `bytes` long.
        let count = unsafe {
            GetRawInputBuffer(
                buf.as_mut_ptr().cast(),
                &mut bytes,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        match count {
            0 => return Ok(any),
            // Includes ERROR_INSUFFICIENT_BUFFER, which a 48-byte mouse packet
            // cannot cause.
            u32::MAX => return Err(last_error("GetRawInputBuffer")),
            _ => {}
        }
        let t_ns = sources.sink.clock().now();
        any = true;
        // SAFETY: the same initialised memory, viewed as bytes; no other
        // reference to it is used while this one lives.
        let view =
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size_of_val(buf)) };
        decode::walk(view, count, |m| sources.push(t_ns, &m))?;
    }
}

/// The wait can return without input after a system event (foreground change),
/// until PeekMessage has processed it; without this the thread would spin at
/// time-critical priority. The ranges skip WM_INPUT, which PeekMessage would
/// take out of GetRawInputBuffer's reach. Nothing is dispatched: the window
/// has no behaviour of its own.
fn pump() {
    let mut msg = MSG::default();
    for (first, last) in [(0, WM_INPUT - 1), (WM_INPUT + 1, 0xFFFF)] {
        // SAFETY: `msg` is a live local; a null window means this thread's queue.
        while unsafe { PeekMessageW(&mut msg, null_mut(), first, last, PM_REMOVE) } != 0 {}
    }
}

/// The open sources, by device and whether they carry absolute packets.
struct Sources {
    sink: CaptureSink,
    host: Host,
    open: BTreeMap<(u64, bool), SourceTx>,
}

impl Sources {
    /// A device's first packet declares its source, which reads the registry
    /// once (the packet is already stamped; later ones wait in the queue).
    fn push(&mut self, t_ns: Nanos, m: &RawMouse) -> Result<(), String> {
        let tx = match self.open.entry((m.device, m.absolute())) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let filters = filters(m.device);
                let decl = decode::declaration(m.device, m.absolute(), &filters, &self.host);
                let tx = self.sink.declare(decl);
                e.insert(tx.map_err(|e| format!("source declaration: {e:?}"))?)
            }
        };
        m.emit(t_ns, tx);
        Ok(())
    }
}

/// Read-only probe of the filter drivers in a mouse's stack.
///
/// ponytail: registry values only. Filters that an INF adds declaratively
/// (`AddFilter`, Windows 10 1903+) and filters of parent devices are not
/// there; `DEVPKEY_Device_CompoundUpperFilters`/`LowerFilters` or
/// `DEVPKEY_Device_Stack` (cfgmgr32) would show them.
fn filters(device: u64) -> Filters {
    let [class_upper, class_lower] = filter_values(MOUSE_CLASS_KEY);
    let mut f = Filters::from([(CLASS_UPPER, class_upper), (CLASS_LOWER, class_lower)]);
    if device != 0 {
        let key = device_name(device).and_then(|n| decode::device_key(&n));
        let [upper, lower] = key.map_or([None, None], |k| filter_values(&k));
        f.insert(DEVICE_UPPER, upper);
        f.insert(DEVICE_LOWER, lower);
    }
    f
}

/// `UpperFilters` and `LowerFilters` of a key: empty when the key exists but
/// the value does not, `None` when anything failed.
fn filter_values(path: &str) -> [Option<Vec<String>>; 2] {
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let mut key: HKEY = null_mut();
    // SAFETY: `path` is NUL-terminated and `key` a live local.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if opened != ERROR_SUCCESS {
        return [None, None];
    }
    let values = [w!("UpperFilters"), w!("LowerFilters")].map(|name| value(key, name));
    // SAFETY: opened above and not used afterwards.
    unsafe { RegCloseKey(key) };
    values
}

/// `key` is open and `name` a static string.
fn value(key: HKEY, name: PCWSTR) -> Option<Vec<String>> {
    let mut buf = [0u16; 2048];
    let mut bytes = size_of_val(&buf) as u32;
    // SAFETY: `buf` is writable and `bytes` long; the subkey and type may be
    // null.
    let status = unsafe {
        RegGetValueW(
            key,
            null(),
            name,
            RRF_RT_REG_MULTI_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    match status {
        ERROR_SUCCESS => Some(decode::multi_sz(buf.get(..bytes as usize / 2)?)),
        ERROR_FILE_NOT_FOUND => Some(vec![]),
        _ => None,
    }
}

fn device_name(device: u64) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut chars = buf.len() as u32;
    // SAFETY: `buf` is writable and `chars` UTF-16 units long; a stale handle
    // only makes the call fail.
    let n = unsafe {
        GetRawInputDeviceInfoW(
            device as usize as HANDLE,
            RIDI_DEVICENAME,
            buf.as_mut_ptr().cast(),
            &mut chars,
        )
    };
    // The length includes the terminating NUL; u32::MAX is an error.
    let name = buf.get(..n as usize)?.split(|&c| c == 0).next()?;
    String::from_utf16(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intake, SessionClock, capture_sink};

    /// Registers, wakes, unregisters and joins, twice.
    #[test]
    #[ignore = "registers the process for the user's mouse input; run with --ignored on Windows"]
    fn starts_and_stops() {
        for _ in 0..2 {
            let (sink, rx) = capture_sink(SessionClock::start());
            let handle = Box::new(RawInputCapture).start(sink).unwrap();
            handle.stop();
            let mut intake = Intake::new(rx);
            assert!(
                !intake.poll(Nanos(0), &mut |_| {}),
                "every producer is gone"
            );
        }
    }
}
