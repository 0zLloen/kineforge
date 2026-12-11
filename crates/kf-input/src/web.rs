//! Browser capture (WEB_PLATFORM_RESEARCH.md §2): the DOM side of
//! [`crate::web_decode`], which holds every decision. Main thread only; the
//! browser's own movement and lock result go through hand-written bindings,
//! because web-sys truncates `movementX` to i32 and drops the lock Promise.

use crate::caps::{CaptureError, CaptureInfo};
use crate::clock::{SessionClock, offset_sample};
use crate::sink::{CaptureSink, EndReason, SourceTx};
use crate::web_decode::*;
use js_sys::{Array, Object, Promise, Reflect};
use kf_core::input::button_state;
use kf_core::{Annotation, ClockSync, InputLevel, Nanos, SourceId};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{Document, Element, EventTarget, Window};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn js_performance_now() -> f64;

    type LockTarget;
    #[wasm_bindgen(method, catch, js_name = requestPointerLock)]
    fn request_pointer_lock(this: &LockTarget, options: &JsValue) -> Result<JsValue, JsValue>;

    type Thenable;
    #[wasm_bindgen(method, catch)]
    fn then(this: &Thenable, ok: &JsValue, err: &JsValue) -> Result<JsValue, JsValue>;

    /// A PointerEvent or MouseEvent; a missing number reads as NaN.
    type InputEv;
    #[wasm_bindgen(method, getter, js_name = movementX)]
    fn movement_x(this: &InputEv) -> f64;
    #[wasm_bindgen(method, getter, js_name = movementY)]
    fn movement_y(this: &InputEv) -> f64;
    #[wasm_bindgen(method, getter, js_name = timeStamp)]
    fn time_stamp(this: &InputEv) -> f64;
    #[wasm_bindgen(method, getter, js_name = isTrusted)]
    fn is_trusted(this: &InputEv) -> bool;
    #[wasm_bindgen(method, getter)]
    fn button(this: &InputEv) -> i32;
    #[wasm_bindgen(method, getter, js_name = pointerType)]
    fn pointer_type(this: &InputEv) -> JsValue;
    /// Missing in insecure contexts and older browsers: `catch`.
    #[wasm_bindgen(method, catch, js_name = getCoalescedEvents)]
    fn coalesced(this: &InputEv) -> Result<Array, JsValue>;
}

/// `performance.now()`: milliseconds on the page's monotonic clock.
pub fn performance_now() -> f64 {
    js_performance_now()
}

/// `performance.now()` in nanoseconds.
fn page_ns() -> i64 {
    stamp_ns(performance_now()).map_or(0, |n| n.0)
}

fn page() -> Result<(Window, Document), CaptureError> {
    let window = web_sys::window();
    let document = window.as_ref().and_then(Window::document);
    window
        .zip(document)
        .ok_or_else(|| CaptureError::Unsupported("not the main thread of a page".into()))
}

fn js_error(what: &str, e: &JsValue) -> CaptureError {
    CaptureError::Failed(format!("{what}: {}", js_error_name(e)))
}

fn js_error_name(e: &JsValue) -> String {
    let name = Reflect::get(e, &"name".into()).unwrap_or_default();
    error_name(name.as_string().as_deref())
}

/// Reads what the page says about itself, and measures its clock (a busy loop
/// of at most some tens of ms: call it once, before the session).
pub fn environment(clock: &SessionClock) -> Result<Environment, CaptureError> {
    let (window, _) = page()?;
    let nav = window.navigator();
    let (engine, os) = detect(
        &nav.user_agent().unwrap_or_default(),
        nav.max_touch_points(),
    );
    let offset = offset_sample(clock, 16, page_ns);
    Ok(Environment {
        engine,
        os,
        coi: Reflect::get(&window, &"crossOriginIsolated".into())
            .is_ok_and(|v| v.as_bool() == Some(true)),
        pointer_lock: Reflect::get(&window, &"Element".into())
            .and_then(|e| Reflect::get(&e, &"prototype".into()))
            .and_then(|p| Reflect::has(&p, &"requestPointerLock".into()))
            .unwrap_or(false),
        resolution_ns: clock_resolution_ns(performance_now),
        offset_ns: offset.offset_ns,
        offset_uncertainty_ns: offset.uncertainty_ns,
    })
}

/// The browser's capture paths.
pub fn capabilities(clock: &SessionClock) -> Result<Vec<CaptureInfo>, CaptureError> {
    let env = environment(clock)?;
    Ok([LockMode::Unadjusted, LockMode::Adjusted]
        .map(|m| env.capture_info(m))
        .into())
}

/// An event listener, removed on drop.
struct Listener {
    target: EventTarget,
    kind: &'static str,
    closure: Closure<dyn FnMut(JsValue)>,
}

impl Listener {
    fn new(
        target: &EventTarget,
        kind: &'static str,
        f: impl FnMut(JsValue) + 'static,
    ) -> Result<Listener, CaptureError> {
        let closure = Closure::new(f);
        let l = Listener {
            target: target.clone(),
            kind,
            closure,
        };
        l.target
            .add_event_listener_with_callback(kind, l.closure.as_ref().unchecked_ref())
            .map_err(|e| js_error(kind, &e))?;
        Ok(l)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self
            .target
            .remove_event_listener_with_callback(self.kind, self.closure.as_ref().unchecked_ref());
    }
}

fn raw_motion(ev: &InputEv) -> RawMotion {
    RawMotion {
        dx: ev.movement_x(),
        dy: ev.movement_y(),
        stamp_ms: ev.time_stamp(),
    }
}

/// The event and its coalesced list (into `list`, reused).
fn read_motion(ev: &InputEv, list: &mut Vec<RawMotion>) -> RawMotion {
    list.clear();
    if let Ok(a) = ev.coalesced() {
        list.extend(a.iter().map(|e| raw_motion(e.unchecked_ref())));
    }
    raw_motion(ev)
}

/// Watches, before a session and without recording anything, whether
/// `pointerrawupdate` delivers movement here (§2.8).
pub struct MotionProbe {
    supported: bool,
    moved: Rc<Cell<bool>>,
    _listener: Listener,
}

impl MotionProbe {
    pub fn start() -> Result<MotionProbe, CaptureError> {
        let (window, _) = page()?;
        let moved = Rc::new(Cell::new(false));
        let (seen, mut list) = (moved.clone(), Vec::new());
        Ok(MotionProbe {
            supported: Reflect::has(&window, &"onpointerrawupdate".into()).unwrap_or(false),
            moved,
            _listener: Listener::new(
                &window,
                MotionEvent::PointerRawUpdate.name(),
                move |e: JsValue| {
                    let ev: &InputEv = e.unchecked_ref();
                    let event = read_motion(ev, &mut list);
                    if motion_records(&event, &list, true).next().is_some() {
                        seen.set(true);
                    }
                },
            )?,
        })
    }

    /// The event type of the session to come.
    pub fn decide(self) -> MotionEvent {
        motion_event(self.supported, self.moved.get())
    }
}

/// Where the pointer lock stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockStatus {
    /// Not locked; the last attempt's `rejected:<name>`, if it failed.
    Unlocked { failed: Option<String> },
    /// Requested, not answered yet.
    Pending,
    /// Recording.
    Locked { source: SourceId, level: InputLevel },
}

struct Active {
    tx: SourceTx,
    level: InputLevel,
    device_pixel_ratio: f64,
}

struct Inner {
    window: Window,
    document: Document,
    element: Element,
    env: Environment,
    sink: CaptureSink,
    clock_domain: u16,
    motion_event: MotionEvent,
    /// The JS string "mouse", compared without copying.
    mouse: JsValue,
    list: Vec<RawMotion>,
    attempt: Option<Attempt>,
    /// Tells a stale Promise from the current attempt's.
    attempt_id: u32,
    /// Result of the unadjusted attempt that failed since the last lock.
    unadjusted: Option<String>,
    failed: Option<String>,
    source: Option<Active>,
}

impl Inner {
    fn annotate(&self, t: Nanos, event: PageEvent, text: String) {
        let s = self.source.as_ref();
        self.sink.annotate(Annotation {
            t_ns: t,
            code: event.code(),
            source: s.map(|s| s.tx.source()),
            first_seq: s.map_or(0, |s| s.tx.next_seq()),
            lost: None,
            text,
        });
    }

    fn sync_clock(&self) {
        let s = offset_sample(self.sink.clock(), 16, page_ns);
        self.sink.clock_sync(ClockSync {
            t_ns: s.t_ns,
            domain: self.clock_domain,
            src_ts_ns: Nanos(s.domain_ns),
            uncertainty_ns: s.uncertainty_ns,
        });
    }

    fn holds_lock(&self) -> bool {
        self.document.pointer_lock_element().as_ref() == Some(&self.element)
    }

    /// Acts on the attempt once it is answered; `true` = release the lock
    /// (after the borrow: exiting may dispatch events).
    fn settle(&mut self, t: Nanos) -> bool {
        let Some(a) = &self.attempt else { return false };
        let mode = a.mode;
        match a.verdict() {
            Verdict::Pending => false,
            Verdict::Failed(result) => {
                self.fail(t, mode, result);
                // Held by an older request: a lock without a label.
                self.holds_lock()
            }
            Verdict::Locked { level, result } => {
                let ratio = self.window.device_pixel_ratio();
                let earlier = self.unadjusted.as_deref();
                let decl = self.env.declaration(
                    level,
                    &unadjusted_movement(mode, &result, earlier),
                    self.motion_event,
                    ratio,
                    self.clock_domain,
                );
                // Locked, but nothing that can be labelled or delivered.
                let tx = match decl.map(|d| self.sink.declare(d)) {
                    None => Err("rejected:UnknownUnits"),
                    Some(Err(_)) => Err("rejected:NoConsumer"),
                    Some(Ok(tx)) => Ok(tx),
                };
                match tx {
                    Err(why) => {
                        self.fail(t, mode, why.into());
                        true
                    }
                    Ok(tx) => {
                        let text = attempts_text(mode, &result, earlier);
                        self.source = Some(Active {
                            tx,
                            level,
                            device_pixel_ratio: ratio,
                        });
                        self.attempt = None;
                        self.unadjusted = None;
                        self.annotate(t, PageEvent::LockAcquired, text);
                        false
                    }
                }
            }
        }
    }

    fn fail(&mut self, t: Nanos, mode: LockMode, result: String) {
        let text = attempts_text(mode, &result, self.unadjusted.as_deref());
        self.attempt = None;
        self.annotate(t, PageEvent::LockError, text);
        if mode == LockMode::Unadjusted {
            self.unadjusted = Some(result.clone());
        }
        self.failed = Some(result);
    }

    fn lock_changed(&mut self, t: Nanos) -> bool {
        let locked = self.holds_lock();
        if let Some(a) = &mut self.attempt {
            a.locked = locked;
        }
        if locked {
            return self.settle(t);
        }
        self.annotate(t, PageEvent::LockLost, String::new());
        if let Some(s) = self.source.take() {
            s.tx.end(EndReason::Stopped);
        }
        false
    }

    /// `true` = release the lock: the device pixel ratio (monitor or zoom)
    /// changed, and with it what the movement values mean. Checked per event,
    /// so no event after the change is recorded under the old ratio.
    fn motion(&mut self, t: Nanos, ev: &InputEv) -> bool {
        let Some(s) = &mut self.source else {
            return false;
        };
        let ratio = self.window.device_pixel_ratio();
        if ratio != s.device_pixel_ratio {
            let old = s.device_pixel_ratio;
            if let Some(s) = self.source.take() {
                s.tx.end(EndReason::Error(format!(
                    "devicePixelRatio changed from {old} to {ratio}"
                )));
            }
            return true;
        }
        if ev.pointer_type() != self.mouse {
            return false;
        }
        let event = read_motion(ev, &mut self.list);
        for m in motion_records(&event, &self.list, ev.is_trusted()) {
            s.tx.motion(t, m.src_ts_ns, m.dx, m.dy, m.flags);
        }
        false
    }

    fn button(&mut self, t: Nanos, ev: &InputEv, down: bool) {
        let Some(s) = &mut self.source else { return };
        let Some(code) = dom_button(ev.button()) else {
            return;
        };
        let mut state = if down { button_state::DOWN } else { 0 };
        if !ev.is_trusted() {
            state |= button_state::SUSPECT_INJECTED;
        }
        s.tx.button(t, stamp_ns(ev.time_stamp()), code, state);
    }
}

/// Runs `f` with the state and releases the lock if it says so.
fn with(inner: &RefCell<Inner>, f: impl FnOnce(&mut Inner, Nanos) -> bool) {
    // First, so that every event of a handler is stamped at its entry.
    let t = inner.borrow().sink.clock().now();
    let exit = f(&mut inner.borrow_mut(), t);
    if exit {
        exit_lock(inner);
    }
}

fn exit_lock(inner: &RefCell<Inner>) {
    let document = {
        let i = inner.borrow();
        i.holds_lock().then(|| i.document.clone())
    };
    if let Some(d) = document {
        d.exit_pointer_lock();
    }
}

/// Capture on one element: listens from creation to drop, records while the
/// element holds a lock that [`request`](Self::request) acquired, and opens a
/// new source per acquisition.
pub struct WebCapture {
    inner: Rc<RefCell<Inner>>,
    _listeners: Vec<Listener>,
}

impl WebCapture {
    /// `clock_domain` is the id the session header gave the domain of
    /// `env.capture_info`; `motion_event` comes from [`MotionProbe`].
    pub fn new(
        element: Element,
        env: Environment,
        sink: CaptureSink,
        clock_domain: u16,
        motion_event: MotionEvent,
    ) -> Result<WebCapture, CaptureError> {
        if !env.pointer_lock {
            return Err(CaptureError::Unsupported(
                "this browser has no Pointer Lock".into(),
            ));
        }
        let (window, document) = page()?;
        let inner = Rc::new(RefCell::new(Inner {
            window: window.clone(),
            document: document.clone(),
            element: element.clone(),
            env,
            sink,
            clock_domain,
            motion_event,
            mouse: "mouse".into(),
            list: Vec::with_capacity(64),
            attempt: None,
            attempt_id: 0,
            unadjusted: None,
            failed: None,
            source: None,
        }));
        let on = |target: &EventTarget,
                  kind,
                  f: fn(&mut Inner, Nanos, &InputEv) -> bool|
         -> Result<Listener, CaptureError> {
            let inner = inner.clone();
            Listener::new(target, kind, move |e: JsValue| {
                with(&inner, |i, t| f(i, t, e.unchecked_ref()));
            })
        };
        let listeners = vec![
            on(&element, motion_event.name(), |i, t, e| i.motion(t, e))?,
            on(&element, "mousedown", |i, t, e| {
                i.button(t, e, true);
                false
            })?,
            on(&element, "mouseup", |i, t, e| {
                i.button(t, e, false);
                false
            })?,
            on(&document, "pointerlockchange", |i, t, _| i.lock_changed(t))?,
            // The Promise, where there is one, names the error.
            on(&document, "pointerlockerror", |i, t, _| {
                if let Some(a) = &mut i.attempt {
                    a.error_event = true;
                }
                i.settle(t)
            })?,
            on(&document, "visibilitychange", |i, t, _| {
                let hidden = i.document.hidden();
                let e = if hidden {
                    PageEvent::Hidden
                } else {
                    PageEvent::Visible
                };
                i.annotate(t, e, String::new());
                false
            })?,
            on(&window, "blur", |i, t, _| {
                i.annotate(t, PageEvent::Blur, String::new());
                false
            })?,
            on(&window, "focus", |i, t, _| {
                i.annotate(t, PageEvent::Focus, String::new());
                false
            })?,
        ];
        inner.borrow().sync_clock();
        Ok(WebCapture {
            inner,
            _listeners: listeners,
        })
    }

    /// Asks for the lock; call it from a user gesture and read the answer from
    /// [`status`](Self::status). There is no fallback: after a rejected
    /// unadjusted request the app decides whether to ask for an adjusted lock.
    pub fn request(&self, mode: LockMode) -> Result<(), CaptureError> {
        let (id, element) = {
            let mut i = self.inner.borrow_mut();
            if i.holds_lock() {
                return Err(CaptureError::Failed("the pointer is already locked".into()));
            }
            i.attempt_id = i.attempt_id.wrapping_add(1);
            i.attempt = Some(Attempt::new(mode));
            i.failed = None;
            (i.attempt_id, i.element.clone())
        };
        let read = Rc::new(Cell::new(false));
        let (options, _getter) = match mode {
            LockMode::Adjusted => (JsValue::UNDEFINED, None),
            LockMode::Unadjusted => {
                let (o, g) = watched_options(read.clone());
                (o, Some(g))
            }
        };
        // Not borrowed: the call runs the getter and may dispatch events.
        let target: &LockTarget = element.unchecked_ref();
        let returned = target.request_pointer_lock(&options);
        let promise = match &returned {
            Ok(v) => v.dyn_ref::<Promise>(),
            Err(_) => None,
        };
        with(&self.inner, |i, t| {
            if let Some(a) = &mut i.attempt {
                a.option_read = read.get();
                a.promise = Some(promise.is_some());
                if let Err(e) = &returned {
                    a.settled = Some(Err(js_error_name(e)));
                }
            }
            i.settle(t)
        });
        if let Some(p) = promise {
            let p: &Thenable = p.unchecked_ref();
            p.then(&self.on_settled(id, true), &self.on_settled(id, false))
                .map_err(|e| js_error("then", &e))?;
        }
        Ok(())
    }

    /// A one-shot Promise callback that does nothing after the capture is
    /// gone. The one of the two that is never called stays allocated: some
    /// bytes per lock request.
    fn on_settled(&self, id: u32, ok: bool) -> JsValue {
        let inner = Rc::downgrade(&self.inner);
        Closure::once_into_js(move |v: JsValue| {
            let Some(inner) = inner.upgrade() else { return };
            with(&inner, |i, t| {
                if i.attempt_id != id {
                    return false;
                }
                if let Some(a) = &mut i.attempt {
                    a.settled = Some(if ok { Ok(()) } else { Err(js_error_name(&v)) });
                }
                i.settle(t)
            });
        })
    }

    pub fn status(&self) -> LockStatus {
        let i = self.inner.borrow();
        match (&i.source, &i.attempt) {
            (Some(s), _) => LockStatus::Locked {
                source: s.tx.source(),
                level: s.level,
            },
            (None, Some(_)) => LockStatus::Pending,
            (None, None) => LockStatus::Unlocked {
                failed: i.failed.clone(),
            },
        }
    }
}

/// Stops capturing: ends the source and releases the lock.
impl Drop for WebCapture {
    fn drop(&mut self) {
        {
            let mut i = self.inner.borrow_mut();
            if let Some(s) = i.source.take() {
                s.tx.end(EndReason::Stopped);
            }
            i.sync_clock();
        }
        exit_lock(&self.inner);
    }
}

/// `{get unadjustedMovement() { … return true; }}`, which records being read:
/// a browser that does not know the option never reads it.
fn watched_options(read: Rc<Cell<bool>>) -> (JsValue, Closure<dyn FnMut() -> bool>) {
    let getter = Closure::<dyn FnMut() -> bool>::new(move || {
        read.set(true);
        true
    });
    let descriptor = Object::new();
    // Fresh extensible objects: these cannot fail.
    let _ = Reflect::set(&descriptor, &"get".into(), getter.as_ref());
    let _ = Reflect::set(&descriptor, &"enumerable".into(), &JsValue::TRUE);
    let options = Object::new();
    let _ = Reflect::define_property(&options, &"unadjustedMovement".into(), &descriptor);
    (options.into(), getter)
}
