//! Renderer for the static flick scene. Target fragments use the same
//! ray–sphere intersection as the simulation, in camera coordinates and f32.

use bytemuck::{Pod, Zeroable};
use glam::Vec3;
use kf_core::SceneView;
use wgpu::util::DeviceExt;

/// Depth format of the scene pass, including any overlay drawn into it.
pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ViewUniform {
    right: [f32; 4],
    up: [f32; 4],
    forward: [f32; 4],
    // Width, height, tan(hFOV/2), tan(vFOV/2).
    projection: [f32; 4],
}

/// The physical-pixel offset from the geometric center. On an even axis,
/// choose the pixel just to the right of, or below, the geometric center.
pub fn crosshair_offset_px(size: [u32; 2]) -> [f32; 2] {
    size.map(|n| if n.is_multiple_of(2) { 0.5 } else { 0.0 })
}

pub struct Renderer {
    size: [u32; 2],
    accent_crosshair: bool,
    depth: wgpu::TextureView,
    view: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    instances: wgpu::Buffer,
    targets: Vec<[f32; 4]>,
    arena: wgpu::RenderPipeline,
    spheres: wgpu::RenderPipeline,
    crosshair: wgpu::RenderPipeline,
}

impl Renderer {
    /// `size` must be nonzero. `max_targets` is the maximum scene concurrency.
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        size: [u32; 2],
        max_targets: usize,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("arena.wgsl"));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("arena view"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("arena pipelines"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let view = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("arena view"),
            contents: bytemuck::bytes_of(&ViewUniform::zeroed()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("arena view"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: view.as_entire_binding(),
            }],
        });
        let instances = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sphere instances"),
            size: (max_targets.max(1) * size_of::<[f32; 4]>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let pipeline = |vertex, fragment, buffers: &[_], depth_write| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(fragment),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some(vertex),
                    compilation_options: Default::default(),
                    buffers,
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(depth_write),
                    depth_compare: Some(if depth_write {
                        wgpu::CompareFunction::Less
                    } else {
                        wgpu::CompareFunction::Always
                    }),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(fragment),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            size,
            accent_crosshair: false,
            depth: depth_view(device, size),
            view,
            bindings,
            instances,
            targets: Vec::with_capacity(max_targets),
            arena: pipeline("fullscreen", "arena", &[], false),
            spheres: pipeline(
                "sphere_quad",
                "sphere",
                &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<[f32; 4]>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x4],
                })],
                true,
            ),
            crosshair: pipeline("fullscreen", "crosshair", &[], false),
        }
    }

    /// Changes the crosshair's foreground color while preserving its pixel coverage.
    pub fn set_accent_crosshair(&mut self, accent: bool) {
        self.accent_crosshair = accent;
    }

    /// Resizes the depth buffer to match the render target. Size must be nonzero.
    pub fn resize(&mut self, device: &wgpu::Device, size: [u32; 2]) {
        if self.size != size {
            self.size = size;
            self.depth = depth_view(device, size);
        }
    }

    /// Encodes the scene and crosshair. The caller can draw its overlay into
    /// the returned pass before dropping it to finish the encoder.
    pub fn draw<'encoder>(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &'encoder mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        scene: SceneView<'_>,
    ) -> wgpu::RenderPass<'encoder> {
        assert!(scene.targets.len() <= self.targets.capacity());
        let [width, height] = self.size.map(|n| n as f32);
        let (sy, cy) = scene.yaw.0.sin_cos();
        let (sp, cp) = scene.pitch.0.sin_cos();
        let right = Vec3::new(cy as f32, 0.0, sy as f32);
        let forward = Vec3::new((sy * cp) as f32, sp as f32, (-cy * cp) as f32);
        let up = right.cross(forward);
        let tan_y = (scene.vertical_fov.0 * 0.5).tan() as f32;
        let view = ViewUniform {
            right: right
                .extend(f32::from(u8::from(self.accent_crosshair)))
                .to_array(),
            up: up.extend(0.0).to_array(),
            forward: forward.extend(0.0).to_array(),
            projection: [width, height, tan_y * width / height, tan_y],
        };
        queue.write_buffer(&self.view, 0, bytemuck::bytes_of(&view));
        self.targets.clear();
        self.targets.extend(scene.targets.iter().map(|target| {
            let [x, y, z] = target.center_m.map(|n| n as f32);
            [x, y, z, target.radius_m as f32]
        }));
        if !self.targets.is_empty() {
            queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(&self.targets));
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("arena and crosshair"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        pass.set_bind_group(0, &self.bindings, &[]);
        pass.set_pipeline(&self.arena);
        pass.draw(0..3, 0..1);
        if !self.targets.is_empty() {
            pass.set_pipeline(&self.spheres);
            pass.set_vertex_buffer(0, self.instances.slice(..));
            pass.draw(0..6, 0..self.targets.len() as u32);
        }
        pass.set_pipeline(&self.crosshair);
        pass.draw(0..3, 0..1);
        pass
    }
}

fn depth_view(device: &wgpu::Device, [width, height]: [u32; 2]) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("arena depth"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default())
}
