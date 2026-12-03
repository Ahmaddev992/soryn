//! Pure scene model: what the aurora field looks like at time `t`.
//!
//! All animation derives from a single monotonic clock — elapsed seconds
//! in, scene parameters out. No wall-clock reads, no frame counts, no
//! GPU types: the renderer consumes the parameters, and `prefers-reduced-
//! motion` collapses the whole field to a static gradient.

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
}

impl AuroraScene {
    pub fn new(particle_count: usize, seed: u64, motion: MotionPolicy) -> Self {
        let mut rng = seed;
        let particles = (0..particle_count)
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
            .collect();

        Self {
            particles,
            motion,
            elapsed: 0.0,
        }
    }

    pub fn motion(&self) -> MotionPolicy {
        self.motion
    }

    pub fn elapsed(&self) -> f64 {
        self.elapsed
    }

    pub fn particle_count(&self) -> usize {
        self.particles.len()
    }

    /// Advance the field. `delta_seconds` comes from the frame loop's
    /// monotonic `Instant` deltas, clamped so a stall never teleports
    /// particles. Reduced motion freezes the field entirely.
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
            phase: (self.elapsed as f32) * 0.05,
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
    fn large_delta_is_clamped() {
        let mut scene = AuroraScene::new(1, 7, MotionPolicy::Animated);
        scene.advance(60.0); // a stall: one clamped step, not a teleport
        assert!((scene.elapsed() - 0.1).abs() < 1e-9);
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
