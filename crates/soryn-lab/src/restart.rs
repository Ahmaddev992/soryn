//! Parent-owned restart backoff (spec D1). Pure arithmetic — the schedule
//! is a function of the attempt number, so the fake-clock test asserts the
//! exact sequence without any timing.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RestartPolicy {
    /// Delay before the first restart attempt.
    pub initial: Duration,
    /// Growth factor per consecutive failed attempt.
    pub multiplier: f64,
    /// Ceiling — a persistently dead sidecar keeps being retried at `max`.
    pub max: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(100),
            multiplier: 2.0,
            max: Duration::from_secs(30),
        }
    }
}

impl RestartPolicy {
    /// Delay before restart attempt `attempt` (1-based). Pure.
    pub fn delay(&self, attempt: u32) -> Duration {
        let mut delay = self.initial;
        for _ in 1..attempt {
            delay = delay.mul_f64(self.multiplier).min(self.max);
        }
        delay.min(self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let policy = RestartPolicy {
            initial: Duration::from_millis(100),
            multiplier: 2.0,
            max: Duration::from_millis(500),
        };
        let expected: Vec<u64> = vec![100, 200, 400, 500, 500, 500];
        let delays: Vec<u64> = (1..=6)
            .map(|attempt| policy.delay(attempt).as_millis() as u64)
            .collect();
        assert_eq!(delays, expected);
    }

    #[test]
    fn attempt_is_one_based() {
        let policy = RestartPolicy::default();
        assert_eq!(policy.delay(1), policy.initial);
    }
}
