//! Optional native stimulus for an external photodiode. The optical rig
//! timestamps the emitted input and light edge on its own clock.

use kf_sim::SimRecord;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const HOLD_MS: u64 = 100;
const SHADER: &str = r#"
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) brightness: f32,
};

@vertex
fn patch_vertex(@builtin(vertex_index) vertex: u32) -> Vertex {
    let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return Vertex(vec4f(positions[vertex % 3u], 0.0, 1.0), f32(vertex / 3u));
}

@fragment
fn patch_fragment(vertex: Vertex) -> @location(0) vec4f {
    return vec4f(vec3f(vertex.brightness), 1.0);
}
"#;

#[derive(Default)]
struct Pulse {
    queued: bool,
    bright_at: Option<Instant>,
}

impl Pulse {
    fn observe(&mut self, records: &[SimRecord]) {
        if self.bright_at.is_none() && records.iter().any(|r| matches!(r, SimRecord::Shot(_))) {
            self.queued = true;
        }
    }

    fn draw(&mut self, now: Instant) -> bool {
        if let Some(started) = self.bright_at {
            if now.duration_since(started) >= Duration::from_millis(HOLD_MS) {
                self.bright_at = None;
            }
        } else if std::mem::take(&mut self.queued) {
            self.bright_at = Some(now);
        }
        self.bright_at.is_some()
    }
}

/// A margin and square relative to the smaller surface dimension. The
/// return value is `[left, top, width, height]` in physical surface pixels.
fn rect_px([width, height]: [u32; 2]) -> [u32; 4] {
    let short_side = width.min(height);
    debug_assert!(short_side > 0);
    let side = (short_side / 5).max(1);
    let margin = short_side / 20;
    [width - margin - side, height - margin - side, side, side]
}

pub(crate) struct OpticalPatch {
    pulse: Pulse,
    pipeline: wgpu::RenderPipeline,
}

impl OpticalPatch {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("optical latency patch"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("optical latency patch"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("patch_vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: kf_render::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("patch_fragment"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self {
            pulse: Pulse::default(),
            pipeline,
        }
    }

    pub(crate) fn observe(&mut self, records: &[SimRecord]) {
        self.pulse.observe(records);
    }

    pub(crate) fn reset(&mut self) {
        self.pulse = Pulse::default();
    }

    pub(crate) fn draw(&mut self, pass: &mut wgpu::RenderPass<'_>, size: [u32; 2], now: Instant) {
        let [left, top, width, height] = rect_px(size);
        pass.set_viewport(0.0, 0.0, size[0] as f32, size[1] as f32, 0.0, 1.0);
        pass.set_scissor_rect(left, top, width, height);
        pass.set_pipeline(&self.pipeline);
        let first = if self.pulse.draw(now) { 3 } else { 0 };
        pass.draw(first..first + 3, 0..1);
    }

    pub(crate) fn metadata(&self, size: [u32; 2]) -> Value {
        json!({
            "version": 1,
            "rect_px": rect_px(size),
            "trigger": "simulation_accepted_left_press",
            "host_white_hold_ms": HOLD_MS,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kf_core::{Nanos, SimShot};

    const SHOT: SimRecord = SimRecord::Shot(SimShot {
        tick: 4,
        t_ns: Nanos(4),
        target: None,
        seq: 2,
        hit: false,
        ang_err_rad: 0.0,
        d_yaw_rad: 0.0,
        d_pitch_rad: 0.0,
    });

    #[test]
    fn accepted_shot_pulses_on_first_draw_and_requires_a_dark_frame_between_pulses() {
        let now = Instant::now();
        let mut pulse = Pulse::default();
        pulse.observe(&[]);
        assert!(!pulse.draw(now));
        pulse.observe(&[SHOT]);
        let first_draw = now + Duration::from_millis(233);
        assert!(pulse.draw(first_draw));
        assert!(pulse.draw(first_draw + Duration::from_millis(HOLD_MS - 1)));
        pulse.observe(&[SHOT]);
        let drop = first_draw + Duration::from_millis(HOLD_MS);
        assert!(!pulse.draw(drop));
        assert!(!pulse.draw(drop + Duration::from_millis(1)));
        pulse.observe(&[SHOT]);
        assert!(pulse.draw(drop + Duration::from_millis(2)));
    }

    #[test]
    fn rectangle_is_in_the_same_surface_corner_on_resize() {
        assert_eq!(rect_px([1600, 900]), [1375, 675, 180, 180]);
        assert_eq!(rect_px([900, 1600]), [675, 1375, 180, 180]);
        assert_eq!(rect_px([1, 1]), [0, 0, 1, 1]);
    }

    #[test]
    fn patch_shader_parses_and_validates_without_opening_a_device() {
        let module = wgpu::naga::front::wgsl::parse_str(SHADER).unwrap();
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }
}
