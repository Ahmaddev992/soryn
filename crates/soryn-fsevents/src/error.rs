//! Structured file-event errors. Every variant carries a stable
//! [`FsError::kind`] tag — house discipline: degradation and unknown-rule
//! outcomes are structured errors, never panics, never string-only.

/// Errors the fs-event capabilities answer with when the backend or a
/// watch lookup fails. Input-shape problems stay plain handler strings
/// (the soryn-lab convention); only backend/lifecycle failures are typed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    /// The configured source cannot serve (no broker/driver, backend not
    /// wired yet, bad endpoint) — the degraded-but-typed answer the
    /// capabilities return instead of a panic (degradation is the design).
    #[error("fs backend unavailable: {reason}")]
    Unavailable { reason: String },

    /// An event or a stop arrived for a watch id this process never
    /// registered (or already stopped).
    #[error("no watch registered with id {watch_id}")]
    NoWatch { watch_id: u64 },

    /// `take_event_stream` was called twice: the live event stream is
    /// handed to exactly one pump.
    #[error("event stream already taken by the pump")]
    StreamTaken,
}

impl FsError {
    /// Stable error tag for host APIs and traces (house `kind()` pattern —
    /// mirrors `LabError::kind` and `StepOutcome::kind`).
    pub fn kind(&self) -> &'static str {
        match self {
            FsError::Unavailable { .. } => "unavailable",
            FsError::NoWatch { .. } => "no_watch",
            FsError::StreamTaken => "stream_taken",
        }
    }
}

/// Render a [`FsError`] as the handler's error string. The stable `kind()`
/// tag leads, so the executor trace and the shell see a structured tag,
/// not a bare message (house error discipline).
pub(crate) fn fs_error_string(error: &FsError) -> String {
    format!("fs.{}: {error}", error.kind())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_a_distinct_kind() {
        let errors = [
            FsError::Unavailable {
                reason: "no broker/driver configured".into(),
            },
            FsError::NoWatch { watch_id: 7 },
            FsError::StreamTaken,
        ];
        let kinds: Vec<_> = errors.iter().map(|e| e.kind()).collect();
        assert_eq!(
            kinds.len(),
            kinds.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }

    #[test]
    fn unavailable_renders_with_the_kind_tag() {
        let error = FsError::Unavailable {
            reason: "no broker/driver configured".into(),
        };
        assert_eq!(
            fs_error_string(&error),
            "fs.unavailable: fs backend unavailable: no broker/driver configured"
        );
    }
}
