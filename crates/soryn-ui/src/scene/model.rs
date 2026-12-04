//! Pure scene model: what the aurora field looks like at time `t`.
//!
//! All animation derives from a single monotonic clock — elapsed seconds
//! in, scene parameters out. No wall-clock reads, no frame counts, no
//! GPU types: the renderer consumes the parameters, and `prefers-reduced-
//! motion` collapses the whole field to a static gradient.

use super::preset::ScenePreset;

// Stage 5: the look struct and particle capacity live in the shared
// `soryn-scene-preset` leaf crate (one loader, one validation); they are
// re-exported here so the renderer's `super::model::` paths and the
// scene module's public surface stay unchanged.
pub use soryn_scene_preset::{SceneStyle, PARTICLE_CAPACITY};

/// The scene a fresh assembly starts with: stage-0's deterministic seed and
/// full animation — the honest baseline `scene.preset.apply` starts from.
pub const DEFAULT_PARTICLE_COUNT: usize = 256;
pub const DEFAULT_SEED: u64 = 42;

/// Motion policy, driven by the OS reduced-motion preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionPolicy {
    /// Full animation.
    Animated,
    /// Static gradient, frozen particles. No feature is motion-gated:
    /// the shell stays fully usable.
    Reduced,
}

/// One particle's simulation state in normalized scene space `[-1, 1]²`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Particle {
    pub position: [f32; 2],
    pub velocity: [f32; 2],
}

/// Deterministic LCG; the scene must look identical across runs at the
/// same seed and time — no OS entropy in the visual layer.
fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state
}

fn unit_random(state: &mut u64) -> f32 {
    // Top 24 bits → [0, 1).
    (lcg_next(state) >> 40) as f32 / (1 << 24) as f32
}

/// The animated aurora field: drifting particles over a slow hue phase.
#[derive(Debug, Clone)]
pub struct AuroraScene {
    particles: Vec<Particle>,
    motion: MotionPolicy,
    elapsed: f64,
    style: SceneStyle,
    seed: u64,
}

/// Initialize the particle field with the deterministic LCG (no OS entropy).
fn init_particles(particle_count: usize, seed: u64) -> Vec<Particle> {
    let mut rng = seed;
    (0..particle_count)
        .map(|_| Particle {
            position: [
                unit_random(&mut rng) * 2.0 - 1.0,
                unit_random(&mut rng) * 2.0 - 1.0,
            ],
            velocity: [
                unit_random(&mut rng) * 0.2 - 0.1,
                unit_random(&mut rng) * 0.2 - 0.1,
            ],
        })
        .collect()
}

impl AuroraScene {
    pub fn new(particle_count: usize, seed: u64, motion: MotionPolicy) -> Self {
        Self {
            particles: init_particles(particle_count, seed),
            motion,
            elapsed: 0.0,
            style: SceneStyle::default(),
            seed,
        }
    }

    /// The assembly default: stage-0's scene — what `scene.preset.apply`
    /// starts from before any preset lands.
    pub fn default_scene() -> Self {
        Self::new(DEFAULT_PARTICLE_COUNT, DEFAULT_SEED, MotionPolicy::Animated)
    }

    pub fn motion(&self) -> MotionPolicy {
        self.motion
    }

    /// Stage 8 (D8.1): the shell mirrors the user's theme choice onto
    /// the scene's motion policy (the `reduced-motion` theme sets
    /// [`MotionPolicy::Reduced`]; any other theme restores
    /// [`MotionPolicy::Animated`]). The OS preference is the ultimate
    /// owner of the field — the shell sets it from the user's explicit
    /// choice, and the freeze itself stays enforced in
    /// [`AuroraScene::advance`], structural and below every preset.
    pub fn set_motion(&mut self, motion: MotionPolicy) {
        self.motion = motion;
    }

    pub fn elapsed(&self) -> f64 {
        self.elapsed
    }

    pub fn particle_count(&self) -> usize {
        self.particles.len()
    }

    pub fn style(&self) -> SceneStyle {
        self.style
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Swap the preset-addressable look (materials, camera, compositing).
    /// Validation is the loader's job; this setter is the trusted path.
    pub fn set_style(&mut self, style: SceneStyle) {
        self.style = style;
    }

    /// Re-initialize the particle field deterministically — the same LCG
    /// path as [`AuroraScene::new`], so a preset that sets count/seed
    /// yields the identical field a fresh scene with those arguments
    /// would have.
    pub fn reseed(&mut self, particle_count: usize, seed: u64) {
        self.particles = init_particles(particle_count, seed);
        self.seed = seed;
    }

    /// Apply a **validated** preset: look fields become the style; an
    /// explicit particle count or seed reseeds the field deterministically.
    /// Motion is deliberately untouched — [`MotionPolicy::Reduced`] is
    /// enforced in [`AuroraScene::advance`], below the preset layer, so no
    /// preset can re-enable animation.
    pub fn apply_preset(&mut self, preset: &ScenePreset) {
        let mut style = self.style;
        style.gradient_start = preset.materials.gradient_start;
        style.gradient_end = preset.materials.gradient_end;
        style.particle_color = preset.materials.particle.color;
        style.particle_alpha = preset.materials.particle.alpha;
        style.clear_color = preset.compositing.clear_color;
        style.zoom = preset.camera.zoom;
        style.drift_amplitude = preset.compositing.drift_amplitude;
        style.drift_speed = preset.compositing.drift_speed;
        self.set_style(style);

        let count = preset
            .compositing
            .particle_count
            .unwrap_or(self.particles.len());
        let seed = preset.compositing.seed.unwrap_or(self.seed);
        if count != self.particles.len() || seed != self.seed {
            self.reseed(count, seed);
        }
    }

    /// Advance the field. `delta_seconds` comes from the frame loop's
    /// monotonic `Instant` deltas, clamped so a stall never teleports
    /// particles. Reduced motion freezes the field entirely — including
    /// any motion a preset asked for.
    pub fn advance(&mut self, delta_seconds: f64) {
        let delta = if self.motion == MotionPolicy::Reduced {
            0.0
        } else {
            delta_seconds.clamp(0.0, 0.1)
        };
        self.elapsed += delta;

        for particle in &mut self.particles {
            for axis in 0..2 {
                particle.position[axis] += particle.velocity[axis] * delta as f32;
                // Wrap around the edges to keep the field dense forever.
                if particle.position[axis] > 1.0 {
                    particle.position[axis] = -1.0;
                } else if particle.position[axis] < -1.0 {
                    particle.position[axis] = 1.0;
                }
            }
        }
    }

    /// The uniforms the renderer uploads for this instant.
    pub fn params(&self) -> AuroraParams {
        AuroraParams {
            phase: (self.elapsed as f32) * self.style.drift_speed,
            particle_positions: self.particles.iter().map(|p| p.position).collect(),
            style: self.style,
        }
    }

    /// Deterministic full-state snapshot — the state-dump contract. Two
    /// scenes equal here advance and render identically; preset tests
    /// compare this instead of pixels (pixel-exact golden images are
    /// adapter-dependent in CI).
    pub fn state_dump(&self) -> SceneStateDump {
        SceneStateDump {
            style: self.style,
            particle_count: self.particles.len(),
            seed: self.seed,
            motion: self.motion,
            elapsed: self.elapsed,
            phase: self.params().phase,
            particle_positions: self.particles.iter().map(|p| p.position).collect(),
        }
    }
}

/// Scene uniforms for one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct AuroraParams {
    /// Slow drift for the gradient; reduced motion keeps this fixed.
    pub phase: f32,
    pub particle_positions: Vec<[f32; 2]>,
    /// The preset-addressable look, uploaded as style uniforms — the
    /// renderer is stateless about presets and renders only from params.
    pub style: SceneStyle,
}

/// Full deterministic scene state, for state-dump tests and status lines.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneStateDump {
    pub style: SceneStyle,
    pub particle_count: usize,
    pub seed: u64,
    pub motion: MotionPolicy,
    pub elapsed: f64,
    pub phase: f32,
    pub particle_positions: Vec<[f32; 2]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn particles_advance_deterministically() {
        let mut a = AuroraScene::new(8, 42, MotionPolicy::Animated);
        let mut b = AuroraScene::new(8, 42, MotionPolicy::Animated);
        a.advance(1.0 / 60.0);
        b.advance(1.0 / 60.0);
        assert_eq!(a.params(), b.params(), "same seed and dt must agree");

        let before = a.params().particle_positions[0];
        a.advance(1.0 / 60.0);
        let after = a.params().particle_positions[0];
        assert_ne!(before, after, "animated particles must move");
    }

    #[test]
    fn reduced_motion_freezes_the_field() {
        let mut scene = AuroraScene::new(8, 7, MotionPolicy::Reduced);
        let before = scene.params();
        scene.advance(1.0);
        assert_eq!(scene.params(), before, "reduced motion must be static");
        assert_eq!(scene.elapsed(), 0.0);
    }

    #[test]
    fn reduced_motion_survives_a_preset_application() {
        // The stage-8 pairing path: the shell applies the reduced-motion
        // preset and flips the policy. The freeze is structural — no
        // preset, theme switch, or policy flip can re-enable motion here.
        let preset = crate::scene::preset::ScenePreset::from_value(
            &serde_json::json!({ "schema_version": 1, "name": "reduced-motion" }),
        )
        .expect("builtin must validate");
        let mut scene = AuroraScene::new(8, 7, MotionPolicy::Animated);
        scene.apply_preset(&preset);
        scene.set_motion(MotionPolicy::Reduced);
        let before = scene.state_dump();
        scene.advance(60.0);
        let after = scene.state_dump();
        assert_eq!(after.motion, MotionPolicy::Reduced);
        assert_eq!(after, before, "no preset may re-enable animation");
    }

    #[test]
    fn large_delta_is_clamped() {
        let mut scene = AuroraScene::new(1, 7, MotionPolicy::Animated);
        scene.advance(60.0); // a stall: one clamped step, not a teleport
        assert!((scene.elapsed() - 0.1).abs() < 1e-9);
    }

    #[test]
    fn reseed_matches_a_fresh_scene() {
        // The preset path reseeds through `reseed`; it must be
        // indistinguishable from constructing the scene directly.
        let mut reseeded = AuroraScene::new(8, 42, MotionPolicy::Animated);
        reseeded.reseed(32, 7);
        let fresh = AuroraScene::new(32, 7, MotionPolicy::Animated);
        assert_eq!(reseeded.state_dump(), fresh.state_dump());
    }

    #[test]
    fn default_style_matches_the_stage0_shader_literals() {
        let style = SceneStyle::default();
        assert_eq!(style.gradient_start, [0.043, 0.055, 0.11]);
        assert_eq!(style.gradient_end, [0.10, 0.07, 0.18]);
        assert_eq!(style.particle_color, [0.20, 0.28, 0.38]);
        assert_eq!(style.particle_alpha, 0.35);
        assert_eq!(style.clear_color, [0.02, 0.03, 0.07]);
        assert_eq!(style.zoom, 1.0);
        assert_eq!(style.drift_amplitude, 0.10);
        assert_eq!(style.drift_speed, 0.05);
    }

    #[test]
    fn particles_wrap_around_edges() {
        let mut scene = AuroraScene::new(64, 1, MotionPolicy::Animated);
        for _ in 0..2000 {
            scene.advance(0.1);
            for position in scene.params().particle_positions {
                assert!(position[0] >= -1.0 && position[0] <= 1.0);
                assert!(position[1] >= -1.0 && position[1] <= 1.0);
            }
        }
    }
}
