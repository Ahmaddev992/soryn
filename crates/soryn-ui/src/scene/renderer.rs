//! wgpu scene renderer: an independent device, its own pipelines, and its
//! own frame loop — the shell never touches GPU types from this module.
//!
//! Stage 0 renders offscreen (the scene layer's compositing surface into
//! the iced window is the next integration step). When no GPU adapter is
//! available — headless CI, driver-less VMs — `SceneRenderer::try_new`
//! yields `None` and the shell runs sceneless: graceful degradation, not
//! a crash.

use std::time::{Duration, Instant};

use wgpu::util::DeviceExt;

use super::model::{AuroraParams, AuroraScene};
use super::shaders;

/// A renderer that cannot produce a frame is a bug, not a silent blank.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SceneError {
    #[error("scene target is not renderable")]
    NoTarget,
}

/// 16-byte uniform block for the gradient phase (wgpu uniform alignment).
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PhaseUniforms {
    phase: f32,
    _padding: [f32; 3],
}

const PHASE_UNIFORM_SIZE: usize = std::mem::size_of::<PhaseUniforms>();
const PARTICLE_CAPACITY: usize = 4096;

/// The GPU-side scene: device, two pipelines (gradient, particles), and an
/// offscreen target. All wgpu objects stay behind this struct.
pub struct SceneRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    gradient_pipeline: wgpu::RenderPipeline,
    particle_pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    phase_buffer: wgpu::Buffer,
    particle_buffer: wgpu::Buffer,
    target_size: (u32, u32),
}

impl SceneRenderer {
    /// Create a renderer against whatever adapter the platform offers
    /// (software rasterizers included). `None` when none exists.
    pub fn try_new(width: u32, height: u32) -> Option<Self> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        // enumerate_adapters (not request_adapter) keeps adapter absence
        // a plain empty list rather than an error to special-case.
        let adapter = instance
            .enumerate_adapters(wgpu::Backends::all())
            .into_iter()
            .next()?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("soryn-scene"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::default(),
            },
            None,
        ))
        .ok()?;

        Some(Self::build(device, queue, width, height))
    }

    fn build(device: wgpu::Device, queue: wgpu::Queue, width: u32, height: u32) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("soryn-scene-shaders"),
            source: wgpu::ShaderSource::Wgsl(shaders::SCENE_WGSL.into()),
        });

        let phase_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("soryn-scene-phase"),
            size: PHASE_UNIFORM_SIZE as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("soryn-scene-bindings"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(PHASE_UNIFORM_SIZE as u64),
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("soryn-scene-bind-group"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: phase_buffer.as_entire_binding(),
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("soryn-scene-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let target_format = wgpu::TextureFormat::Bgra8UnormSrgb;

        let gradient_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("soryn-scene-gradient"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_gradient"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_gradient"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    // Opaque background: no blending on the gradient.
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Particles: point rasterization with premultiplied-alpha blending
        // over the gradient (the spec's alpha discipline).
        let particle_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("soryn-scene-particles"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_particle"),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: 2 * std::mem::size_of::<f32>() as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[wgpu::VertexAttribute {
                        shader_location: 0,
                        format: wgpu::VertexFormat::Float32x2,
                        offset: 0,
                    }],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_particle"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::PointList,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let particle_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("soryn-scene-particles"),
            // Full capacity up front; frames overwrite, never reallocate.
            contents: &vec![0u8; PARTICLE_CAPACITY * 2 * std::mem::size_of::<f32>()],
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        });

        Self {
            device,
            queue,
            gradient_pipeline,
            particle_pipeline,
            bind_group,
            phase_buffer,
            particle_buffer,
            target_size: (width, height),
        }
    }

    /// Render one frame of `params` into the offscreen target.
    pub fn render(&self, params: &AuroraParams) -> Result<(), SceneError> {
        let (width, height) = self.target_size;
        if width == 0 || height == 0 {
            return Err(SceneError::NoTarget);
        }

        let phase = PhaseUniforms {
            phase: params.phase,
            _padding: [0.0; 3],
        };
        self.queue
            .write_buffer(&self.phase_buffer, 0, bytemuck::bytes_of(&phase));

        let positions: Vec<f32> = params
            .particle_positions
            .iter()
            .take(PARTICLE_CAPACITY)
            .flat_map(|p| p.iter().copied())
            .collect();
        self.queue
            .write_buffer(&self.particle_buffer, 0, bytemuck::cast_slice(&positions));

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("soryn-scene-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("soryn-scene-encoder"),
            });

        let particle_count = positions.len() / 2;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("soryn-scene-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.02,
                            g: 0.03,
                            b: 0.07,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            // Compositing order: gradient beneath, particles above.
            pass.set_pipeline(&self.gradient_pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);

            pass.set_pipeline(&self.particle_pipeline);
            if particle_count > 0 {
                pass.set_vertex_buffer(0, self.particle_buffer.slice(..));
                pass.draw(0..particle_count as u32, 0..1);
            }
        }

        self.queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Target size, for status lines and tests.
    pub fn target_size(&self) -> (u32, u32) {
        self.target_size
    }
}

/// The scene's frame loop: owns the model and the renderer, derives every
/// delta from a monotonic `Instant`, and renders at a fixed cadence.
/// This is the loop a compositing host (the shell, later) pumps.
pub struct SceneLoop {
    scene: AuroraScene,
    renderer: Option<SceneRenderer>,
    last_tick: Instant,
    frame_budget: Duration,
}

impl SceneLoop {
    /// `renderer: None` is the supported headless configuration: the model
    /// still advances, the frame loop still runs.
    pub fn new(scene: AuroraScene, renderer: Option<SceneRenderer>) -> Self {
        Self {
            scene,
            renderer,
            last_tick: Instant::now(),
            frame_budget: Duration::from_millis(1000 / 60),
        }
    }

    pub fn scene(&self) -> &AuroraScene {
        &self.scene
    }

    pub fn renderer(&self) -> Option<&SceneRenderer> {
        self.renderer.as_ref()
    }

    /// One frame: advance the model by the measured monotonic delta,
    /// render it.
    pub fn tick(&mut self) -> Result<(), SceneError> {
        let now = Instant::now();
        let delta = now.duration_since(self.last_tick).as_secs_f64();
        self.last_tick = now;

        self.scene.advance(delta);
        if let Some(renderer) = &self.renderer {
            renderer.render(&self.scene.params())?;
        }
        Ok(())
    }

    /// Run `frames` frames honoring the frame budget between ticks.
    pub fn run(&mut self, frames: usize) -> Result<(), SceneError> {
        for _ in 0..frames {
            self.tick()?;
            let elapsed = self.last_tick.elapsed();
            if elapsed < self.frame_budget {
                std::thread::sleep(self.frame_budget - elapsed);
            }
            self.last_tick = Instant::now();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_advances_scene_without_renderer() {
        // Headless configuration: no adapter anywhere, the loop still runs.
        let mut rendered_attempts = 0;
        let scene = AuroraScene::new(4, 9, super::super::model::MotionPolicy::Animated);
        let mut scene_loop = SceneLoop::new(scene, None);
        for _ in 0..3 {
            scene_loop.tick().unwrap();
            rendered_attempts += 1;
        }
        assert_eq!(rendered_attempts, 3);
        assert!(scene_loop.scene().elapsed() > 0.0);
        assert!(scene_loop.renderer().is_none());
    }

    #[test]
    fn zero_sized_target_is_rejected() {
        // Without an adapter this is a no-op; the size check is the
        // contract under test.
        if let Some(renderer) = SceneRenderer::try_new(0, 0) {
            let params = AuroraParams {
                phase: 0.0,
                particle_positions: vec![[0.0, 0.0]],
            };
            assert!(renderer.render(&params).is_err());
        }
    }
}
