//! wgpu scene renderer: an independent device, its own pipelines, and its
//! own frame loop — the shell never touches GPU types from this module.
//!
//! Stage 0 renders offscreen (the scene layer's compositing surface into
//! the iced window is the next integration step). When no GPU adapter is
//! available — headless CI, driver-less VMs — `SceneRenderer::try_new`
//! yields `None` and the shell runs sceneless: graceful degradation, not
//! a crash.
//!
//! Stage 4 (D4.1): the renderer is stateless about presets. Every look
//! value (materials, camera, compositing) arrives inside
//! [`AuroraParams::style`] and uploads as uniforms per frame; the
//! WGSL module itself is fixed. [`SceneLoop::shared`] lets a preset
//! capability and the frame loop hold the same scene.

use std::sync::{Arc, Mutex};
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

/// 64-byte style uniform block — the preset-addressable look, in the same
/// order as the WGSL `StyleUniforms` (four vec4s).
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct StyleUniforms {
    gradient_start: [f32; 4],
    gradient_end: [f32; 4],
    particle: [f32; 4], // rgb + alpha
    camera: [f32; 4],   // x = zoom, y = drift amplitude
}

const PHASE_UNIFORM_SIZE: usize = std::mem::size_of::<PhaseUniforms>();
const STYLE_UNIFORM_SIZE: usize = std::mem::size_of::<StyleUniforms>();

/// The GPU-side scene: device, two pipelines (gradient, particles), and an
/// offscreen target. All wgpu objects stay behind this struct.
pub struct SceneRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    gradient_pipeline: wgpu::RenderPipeline,
    particle_pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    phase_buffer: wgpu::Buffer,
    style_buffer: wgpu::Buffer,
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

        let style_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("soryn-scene-style"),
            size: STYLE_UNIFORM_SIZE as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("soryn-scene-bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PHASE_UNIFORM_SIZE as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(STYLE_UNIFORM_SIZE as u64),
                    },
                    count: None,
                },
            ],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("soryn-scene-bind-group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: phase_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: style_buffer.as_entire_binding(),
                },
            ],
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
            contents: &vec![0u8; super::model::PARTICLE_CAPACITY * 2 * std::mem::size_of::<f32>()],
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        });

        Self {
            device,
            queue,
            gradient_pipeline,
            particle_pipeline,
            bind_group,
            phase_buffer,
            style_buffer,
            particle_buffer,
            target_size: (width, height),
        }
    }

    fn style_uniforms(style: &super::model::SceneStyle) -> StyleUniforms {
        StyleUniforms {
            gradient_start: [
                style.gradient_start[0],
                style.gradient_start[1],
                style.gradient_start[2],
                0.0,
            ],
            gradient_end: [
                style.gradient_end[0],
                style.gradient_end[1],
                style.gradient_end[2],
                0.0,
            ],
            particle: [
                style.particle_color[0],
                style.particle_color[1],
                style.particle_color[2],
                style.particle_alpha,
            ],
            camera: [style.zoom, style.drift_amplitude, 0.0, 0.0],
        }
    }

    fn encode_frame(
        &self,
        params: &AuroraParams,
        target: &wgpu::TextureView,
    ) -> wgpu::CommandBuffer {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("soryn-scene-encoder"),
            });
        self.encode_frame_on(&mut encoder, params, target);
        encoder.finish()
    }

    /// Record one frame of `params` into `target` on the caller's encoder —
    /// the shared recording core so readback can append its copy to the
    /// same submission.
    fn encode_frame_on(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        params: &AuroraParams,
        target: &wgpu::TextureView,
    ) {
        let phase = PhaseUniforms {
            phase: params.phase,
            _padding: [0.0; 3],
        };
        self.queue
            .write_buffer(&self.phase_buffer, 0, bytemuck::bytes_of(&phase));
        self.queue.write_buffer(
            &self.style_buffer,
            0,
            bytemuck::bytes_of(&Self::style_uniforms(&params.style)),
        );

        let positions: Vec<f32> = params
            .particle_positions
            .iter()
            .take(super::model::PARTICLE_CAPACITY)
            .flat_map(|p| p.iter().copied())
            .collect();
        self.queue
            .write_buffer(&self.particle_buffer, 0, bytemuck::cast_slice(&positions));

        let particle_count = positions.len() / 2;
        {
            let [r, g, b] = params.style.clear_color;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("soryn-scene-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: r as f64,
                            g: g as f64,
                            b: b as f64,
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
    }

    /// Render one frame of `params` into the offscreen target.
    pub fn render(&self, params: &AuroraParams) -> Result<(), SceneError> {
        let (width, height) = self.target_size;
        if width == 0 || height == 0 {
            return Err(SceneError::NoTarget);
        }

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

        let encoder = self.encode_frame(params, &view);
        self.queue.submit(Some(encoder));
        Ok(())
    }

    /// Render one frame and read the pixels back — the golden-render path
    /// for preset evidence. Returns tightly packed RGBA rows. Costs a
    /// mapped copy per call: a test/evidence tool, not a frame-loop path.
    pub fn read_frame_rgba(&self, params: &AuroraParams) -> Result<Vec<u8>, SceneError> {
        let (width, height) = self.target_size;
        if width == 0 || height == 0 {
            return Err(SceneError::NoTarget);
        }

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("soryn-scene-readback-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let bytes_per_row = (width * 4).next_multiple_of(256);
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("soryn-scene-readback"),
            size: (bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("soryn-scene-readback-encoder"),
            });
        self.encode_frame_on(&mut encoder, params, &view);
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |result| {
            result.expect("readback map must succeed");
        });
        self.device.poll(wgpu::Maintain::Wait);
        let mapped = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height {
            let start = (row * bytes_per_row) as usize;
            for chunk in mapped[start..start + (width * 4) as usize].chunks_exact(4) {
                // BGRA → RGBA.
                rgba.push(chunk[2]);
                rgba.push(chunk[1]);
                rgba.push(chunk[0]);
                rgba.push(chunk[3]);
            }
        }
        drop(mapped);
        readback.unmap();
        Ok(rgba)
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
    scene: Arc<Mutex<AuroraScene>>,
    renderer: Option<SceneRenderer>,
    last_tick: Instant,
    frame_budget: Duration,
}

impl SceneLoop {
    /// `renderer: None` is the supported headless configuration: the model
    /// still advances, the frame loop still runs.
    pub fn new(scene: AuroraScene, renderer: Option<SceneRenderer>) -> Self {
        Self::shared(Arc::new(Mutex::new(scene)), renderer)
    }

    /// A loop sharing the scene with `scene.preset.apply` (D4.2): the
    /// capability applies a preset on one thread, the next tick renders it.
    pub fn shared(scene: Arc<Mutex<AuroraScene>>, renderer: Option<SceneRenderer>) -> Self {
        Self {
            scene,
            renderer,
            last_tick: Instant::now(),
            frame_budget: Duration::from_millis(1000 / 60),
        }
    }

    /// A locked view of the shared scene.
    pub fn scene(&self) -> std::sync::MutexGuard<'_, AuroraScene> {
        self.scene.lock().expect("scene mutex must not be poisoned")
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

        let params = {
            let mut scene = self.scene.lock().expect("scene mutex must not be poisoned");
            scene.advance(delta);
            scene.params()
        };
        if let Some(renderer) = &self.renderer {
            renderer.render(&params)?;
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
    use crate::scene::model::MotionPolicy;

    #[test]
    fn loop_advances_scene_without_renderer() {
        // Headless configuration: no adapter anywhere, the loop still runs.
        let mut rendered_attempts = 0;
        let scene = AuroraScene::new(4, 9, MotionPolicy::Animated);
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
    fn shared_scene_is_the_capability_state() {
        // D4.2 wiring: the loop advances the same model the preset state
        // hands out — a preset applied between ticks shows in the loop.
        let state = crate::scene::preset::ScenePresetState::with_default_scene();
        let mut scene_loop = SceneLoop::shared(state.scene_handle(), None);
        scene_loop.tick().unwrap();
        let preset = crate::scene::preset::ScenePreset::from_value(&serde_json::json!({
            "schema_version": 1,
            "name": "warm",
            "compositing": { "particle_count": 32, "seed": 9 }
        }))
        .unwrap();
        state.apply(&preset);
        let scene = scene_loop.scene();
        assert_eq!(scene.particle_count(), 32);
        assert_eq!(scene.style().zoom, 1.0);
    }

    #[test]
    fn zero_sized_target_is_rejected() {
        // Without an adapter this is a no-op; the size check is the
        // contract under test.
        if let Some(renderer) = SceneRenderer::try_new(0, 0) {
            let params = AuroraParams {
                phase: 0.0,
                particle_positions: vec![[0.0, 0.0]],
                style: crate::scene::model::SceneStyle::default(),
            };
            assert!(renderer.render(&params).is_err());
        }
    }

    /// The golden-render path — adapter-gated, so it runs where a GPU
    /// (or software rasterizer) exists and skips on bare CI. Proves a
    /// preset changes the rendered pixels deterministically.
    #[test]
    fn preset_changes_rendered_pixels_deterministically() {
        let Some(renderer) = SceneRenderer::try_new(160, 90) else {
            eprintln!("no wgpu adapter — golden render test skipped (state-dump tests cover the contract)");
            return;
        };

        let mut scene = AuroraScene::new(64, 42, MotionPolicy::Animated);
        let before = renderer.read_frame_rgba(&scene.params()).unwrap();

        let preset = crate::scene::preset::ScenePreset::from_value(&serde_json::json!({
            "schema_version": 1,
            "materials": {
                "gradient_start": [0.30, 0.05, 0.05],
                "gradient_end": [0.50, 0.10, 0.10]
            }
        }))
        .unwrap();
        scene.apply_preset(&preset);
        let after = renderer.read_frame_rgba(&scene.params()).unwrap();

        assert_eq!(before.len(), after.len());
        assert_ne!(before, after, "a preset must change the rendered frame");

        // Determinism: the same scene state renders identically twice.
        let again = renderer.read_frame_rgba(&scene.params()).unwrap();
        assert_eq!(after, again, "same params must render identically");

        // And the untouched default look is stable across two fresh
        // renders of the same params (phase unchanged between reads).
        let default_scene = AuroraScene::new(64, 42, MotionPolicy::Animated);
        let first = renderer.read_frame_rgba(&default_scene.params()).unwrap();
        let second = renderer.read_frame_rgba(&default_scene.params()).unwrap();
        assert_eq!(first, second);
    }

    /// Golden-render QA evidence (D4.1): with SORYN_QA_EVIDENCE_DIR set,
    /// renders the default look and a preset-styled scene at one viewport
    /// and writes before/after PNGs. Adapter-gated like the pixel test.
    #[test]
    fn qa_evidence_writes_before_and_after_renders() {
        let Some(dir) = std::env::var_os("SORYN_QA_EVIDENCE_DIR") else {
            return; // evidence capture is opt-in; CI runs without it
        };
        let Some(renderer) = SceneRenderer::try_new(1280, 720) else {
            eprintln!("no wgpu adapter — QA evidence capture skipped");
            return;
        };

        let write_png = |path: &std::path::Path, rgba: &[u8]| {
            let file = std::fs::File::create(path).expect("create evidence png");
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), 1280, 720);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(rgba).expect("png data");
        };

        let mut scene = AuroraScene::new(256, 42, MotionPolicy::Animated);
        let before = renderer.read_frame_rgba(&scene.params()).unwrap();
        let preset = crate::scene::preset::ScenePreset::from_value(&serde_json::json!({
            "schema_version": 1,
            "name": "warm-ember",
            "camera": { "zoom": 1.2 },
            "materials": {
                "gradient_start": [0.30, 0.05, 0.05],
                "gradient_end": [0.50, 0.10, 0.10],
                "particle": { "color": [0.60, 0.35, 0.20], "alpha": 0.5 }
            },
            "compositing": { "particle_count": 256, "seed": 42, "drift_amplitude": 0.2 }
        }))
        .expect("evidence preset must validate");
        scene.apply_preset(&preset);
        let after = renderer.read_frame_rgba(&scene.params()).unwrap();

        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("create evidence dir");
        write_png(&dir.join("tc-1-before.png"), &before);
        write_png(&dir.join("tc-1-after.png"), &after);
        assert_ne!(before, after, "the preset must change the rendered frame");
    }

    /// Stage-8 QA evidence (D8.1): with `SORYN_QA_EVIDENCE_DIR` set,
    /// renders before/after pairs for each shipped theme — before is
    /// the default look, after is the built-in preset applied through
    /// the same host-side motion pairing the shell uses — at one
    /// viewport (1280×720). Adapter-gated like the pixel test.
    #[test]
    fn qa_evidence_theme_pairs_per_preset() {
        let Some(dir) = std::env::var_os("SORYN_QA_EVIDENCE_DIR") else {
            return; // evidence capture is opt-in; CI runs without it
        };
        let Some(renderer) = SceneRenderer::try_new(1280, 720) else {
            eprintln!("no wgpu adapter — theme QA evidence capture skipped");
            return;
        };

        let write_png = |path: &std::path::Path, rgba: &[u8]| {
            let file = std::fs::File::create(path).expect("create evidence png");
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), 1280, 720);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(rgba).expect("png data");
        };

        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("create evidence dir");

        for (case, name) in [
            ("tc-2", "calm"),
            ("tc-3", "high-contrast"),
            ("tc-4", "reduced-motion"),
        ] {
            let preset = crate::scene::preset::builtin_presets()
                .into_iter()
                .find(|preset| preset.name == name)
                .unwrap_or_else(|| panic!("{name} must be a shipped builtin"));

            // Before: the default look, freshly seeded — the same scene
            // state a user starts from.
            let mut scene = AuroraScene::new(256, 42, MotionPolicy::Animated);
            let before = renderer.read_frame_rgba(&scene.params()).unwrap();

            // After: the runtime path — preset applied, then the
            // host-side motion pairing (reduced-motion freezes the
            // model; the others stay animated).
            scene.apply_preset(&preset);
            scene.set_motion(crate::view::theme::motion_for_theme(name));
            let after = renderer.read_frame_rgba(&scene.params()).unwrap();

            write_png(dir.join(format!("{case}-before.png")).as_path(), &before);
            write_png(dir.join(format!("{case}-after.png")).as_path(), &after);
            assert_ne!(
                before, after,
                "{name} must change the rendered frame at equal viewport"
            );
        }
    }
}
