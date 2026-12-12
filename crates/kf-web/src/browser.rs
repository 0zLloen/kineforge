use crate::{bundle, render::WebRenderer, session::Trial};
use kf_core::Nanos;
use kf_core::records::control_reason;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct WebTrial(Trial);

#[wasm_bindgen]
impl WebTrial {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Result<WebTrial, JsValue> {
        Trial::new().map(WebTrial).map_err(error)
    }

    pub fn pointer_practice() -> Result<WebTrial, JsValue> {
        Trial::pointer_practice().map(WebTrial).map_err(error)
    }

    pub fn for_scenario(id: &str, pointer: bool) -> Result<WebTrial, JsValue> {
        let scenario =
            kf_sim::Scenario::from_id(id).ok_or_else(|| error("unknown training scenario"))?;
        Trial::with_scenario(scenario, pointer)
            .map(WebTrial)
            .map_err(error)
    }

    pub fn preview(&mut self, renderer: &mut WebRenderer) -> Result<bool, JsValue> {
        renderer.draw(self.0.scene())
    }

    pub fn demo_frame(&mut self, elapsed_ms: f64) -> Result<String, JsValue> {
        self.0
            .demo_frame(nanos(elapsed_ms))
            .map(|frame| frame.to_string())
            .map_err(error)
    }

    pub fn open(
        &mut self,
        id: String,
        coi: bool,
        resolution_ns: i32,
        backend: &str,
        origin_ms: f64,
    ) -> Result<Vec<u8>, JsValue> {
        if !origin_ms.is_finite() || !(0.0..i64::MAX as f64 / 1e6).contains(&origin_ms) {
            return Err(error("invalid browser clock origin"));
        }
        self.0
            .open(id, coi, i64::from(resolution_ns), backend, nanos(origin_ms))
            .map_err(error)
    }

    pub fn frame(&mut self, renderer: &mut WebRenderer, elapsed_ms: f64) -> Result<bool, JsValue> {
        self.draw_frame(renderer, elapsed_ms, Trial::advance)
    }

    /// Simulates transient motion and left button events and renders the frame.
    /// Each triple contains relative x, relative y, and the kind (0 motion,
    /// 1 left button down, -1 left button up).
    pub fn pointer_frame(
        &mut self,
        renderer: &mut WebRenderer,
        elapsed_ms: f64,
        events: &[f64],
    ) -> Result<bool, JsValue> {
        self.draw_frame(renderer, elapsed_ms, |trial, now| {
            trial.advance_pointer(now, events)
        })
    }

    pub fn visibility(&mut self, elapsed_ms: f64, hidden: bool) -> Result<(), JsValue> {
        self.0.visibility(nanos(elapsed_ms), hidden).map_err(error)
    }

    pub fn end(&mut self, elapsed_ms: f64, context_lost: bool) -> Result<(), JsValue> {
        let reason = if context_lost {
            control_reason::CONTEXT_LOST
        } else {
            control_reason::USER
        };
        self.0.end(nanos(elapsed_ms), reason).map_err(error)
    }

    pub fn cut(&mut self, force: bool) -> Vec<u8> {
        self.0.cut(force)
    }

    pub fn written(&mut self, bytes: f64) {
        self.0.written(bytes as u64);
    }

    pub fn finish(
        &mut self,
        storage_error_bytes: Option<f64>,
        raf_hz: Option<f64>,
        context_lost: bool,
    ) -> Result<Vec<u8>, JsValue> {
        self.0
            .finish(
                storage_error_bytes.map(|bytes| bytes as u64),
                raf_hz,
                context_lost,
            )
            .map_err(error)
    }

    pub fn score(&self) -> String {
        self.0.score().to_string()
    }
}

impl WebTrial {
    fn draw_frame(
        &mut self,
        renderer: &mut WebRenderer,
        elapsed_ms: f64,
        advance: impl FnOnce(&mut Trial, Nanos) -> Result<(), String>,
    ) -> Result<bool, JsValue> {
        let perf = web_sys::window()
            .and_then(|window| window.performance())
            .ok_or_else(|| error("browser clock unavailable"))?;
        let start = perf.now();
        advance(&mut self.0, nanos(elapsed_ms)).map_err(error)?;
        let drawn = renderer.draw(self.0.scene());
        let submit = matches!(drawn, Ok(true)).then(|| nanos(elapsed_ms + perf.now() - start));
        self.0.store_frame(submit).map_err(error)?;
        drawn
    }
}

#[wasm_bindgen]
pub fn pack_session(raw: &[u8]) -> Result<Vec<u8>, JsValue> {
    if raw.len() as u64 > bundle::MAX_IMPORT_BYTES - (256 << 10) {
        return Err(error(
            "this session exceeds the 64 MiB browser archive limit",
        ));
    }
    bundle::pack(raw).map_err(error)
}

#[wasm_bindgen]
pub fn inspect_session(input: &[u8]) -> Result<String, JsValue> {
    bundle::inspect(input)
        .map(|report| report.to_string())
        .map_err(error)
}

#[wasm_bindgen]
pub fn travel_cm(degrees_per_count: f64, sensitivity: f64, cpi: f64) -> Result<f64, JsValue> {
    if [degrees_per_count, sensitivity, cpi]
        .iter()
        .any(|&v| !v.is_finite() || v <= 0.0)
    {
        return Err(error("enter positive values to calculate cm/360°"));
    }
    let cm = kf_core::sensitivity::cm_per_360(
        kf_core::Radians(degrees_per_count.to_radians()),
        sensitivity,
        cpi,
    );
    if !cm.is_finite() || cm <= 0.0 {
        return Err(error("the result is outside the supported range"));
    }
    Ok(cm)
}

fn nanos(ms: f64) -> Nanos {
    Nanos((ms.max(0.0) * 1_000_000.0).round() as i64)
}

fn error(message: impl AsRef<str>) -> JsValue {
    js_sys::Error::new(message.as_ref()).into()
}
