//! Structured lab errors. Every variant carries a stable [`LabError::kind`]
//! tag — house discipline: quota suspensions and denials are structured
//! errors, never panics, never string-only (spec ground rules).

use std::fmt::Display;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LabError {
    #[error("sidecar spawn failed ({command}): {message}")]
    Spawn { command: String, message: String },

    #[error("connect to {endpoint} failed: {message}")]
    Connect { endpoint: String, message: String },

    /// A health probe answered, but not with SERVING. Expected while a
    /// sidecar is still initializing; `wait_healthy` keeps polling.
    #[error("sidecar at {endpoint} reported health {status} (waiting for SERVING)")]
    NotServing { endpoint: String, status: String },

    /// The endpoint answered the health probe with `SERVICE_UNKNOWN` —
    /// it serves gRPC but not the configured contract. A configuration
    /// error, not a slow init: never retried.
    #[error("sidecar at {endpoint} does not serve the configured health contract")]
    ServiceUnknown { endpoint: String },

    /// The init budget expired without a SERVING health answer. The last
    /// probe error is preserved in `message`.
    #[error("sidecar at {endpoint} never reported SERVING (budget exhausted): {message}")]
    HealthTimeout { endpoint: String, message: String },

    #[error("lab rpc failed ({code}): {message}")]
    Rpc { code: String, message: String },

    #[error("sidecar exited unexpectedly: {message}")]
    ChildDied { message: String },

    #[error("timed out {phase}")]
    Timeout { phase: &'static str },

    #[error("sidecar host is shut down")]
    Shutdown,

    #[error("sidecar suspended: {message}")]
    Suspended { message: String },

    /// The configured lab backend cannot serve (no sidecar, bad endpoint,
    /// experimental backend not built) — the degraded-but-typed answer the
    /// capabilities return instead of a panic (degradation is the design).
    #[error("lab backend unavailable: {reason}")]
    Unavailable { reason: String },
}

impl LabError {
    /// The canonical gRPC status-code name for a tonic code. tonic 0.14's
    /// `Code` carries no `as_str_name`, so the wire names live here — the
    /// same strings the Julia spike server and the mock use for the
    /// typed-error probe.
    pub fn code_name(code: tonic::Code) -> &'static str {
        use tonic::Code::*;
        match code {
            Ok => "OK",
            Cancelled => "CANCELLED",
            Unknown => "UNKNOWN",
            InvalidArgument => "INVALID_ARGUMENT",
            DeadlineExceeded => "DEADLINE_EXCEEDED",
            NotFound => "NOT_FOUND",
            AlreadyExists => "ALREADY_EXISTS",
            PermissionDenied => "PERMISSION_DENIED",
            ResourceExhausted => "RESOURCE_EXHAUSTED",
            FailedPrecondition => "FAILED_PRECONDITION",
            Aborted => "ABORTED",
            OutOfRange => "OUT_OF_RANGE",
            Unimplemented => "UNIMPLEMENTED",
            Internal => "INTERNAL",
            Unavailable => "UNAVAILABLE",
            DataLoss => "DATA_LOSS",
            Unauthenticated => "UNAUTHENTICATED",
        }
    }

    /// Inverse of [`LabError::code_name`].
    pub fn code_from_name(name: &str) -> Option<tonic::Code> {
        use tonic::Code::*;
        Some(match name {
            "OK" => Ok,
            "CANCELLED" => Cancelled,
            "UNKNOWN" => Unknown,
            "INVALID_ARGUMENT" => InvalidArgument,
            "DEADLINE_EXCEEDED" => DeadlineExceeded,
            "NOT_FOUND" => NotFound,
            "ALREADY_EXISTS" => AlreadyExists,
            "PERMISSION_DENIED" => PermissionDenied,
            "RESOURCE_EXHAUSTED" => ResourceExhausted,
            "FAILED_PRECONDITION" => FailedPrecondition,
            "ABORTED" => Aborted,
            "OUT_OF_RANGE" => OutOfRange,
            "UNIMPLEMENTED" => Unimplemented,
            "INTERNAL" => Internal,
            "UNAVAILABLE" => Unavailable,
            "DATA_LOSS" => DataLoss,
            "UNAUTHENTICATED" => Unauthenticated,
            _ => return None,
        })
    }

    /// Stable error tag for host APIs and traces (house `kind()` pattern —
    /// mirrors `AutomationError::kind` and `StepOutcome::kind`).
    pub fn kind(&self) -> &'static str {
        match self {
            LabError::Spawn { .. } => "spawn",
            LabError::Connect { .. } => "connect",
            LabError::NotServing { .. } => "health",
            LabError::ServiceUnknown { .. } => "service_unknown",
            LabError::HealthTimeout { .. } => "health_timeout",
            LabError::Rpc { .. } => "rpc",
            LabError::ChildDied { .. } => "child_died",
            LabError::Timeout { .. } => "timeout",
            LabError::Shutdown => "shutdown",
            LabError::Suspended { .. } => "suspended",
            LabError::Unavailable { .. } => "unavailable",
        }
    }

    pub(crate) fn rpc(endpoint: impl Display, status: tonic::Status) -> Self {
        LabError::Rpc {
            code: LabError::code_name(status.code()).to_string(),
            message: status.message().to_string(),
        }
        .with_endpoint(endpoint)
    }

    pub(crate) fn connect(endpoint: impl Display, message: impl Display) -> Self {
        LabError::Connect {
            endpoint: endpoint.to_string(),
            message: message.to_string(),
        }
    }

    fn with_endpoint(self, endpoint: impl Display) -> Self {
        // Rpc errors gain the endpoint for diagnostics without changing the
        // variant shape callers match on.
        match self {
            LabError::Rpc { code, message } => LabError::Rpc {
                code,
                message: format!("{message} (endpoint {endpoint})"),
            },
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_a_distinct_kind() {
        let errors = vec![
            LabError::Spawn {
                command: "julia".into(),
                message: "not found".into(),
            },
            LabError::Connect {
                endpoint: "unix:/tmp/x".into(),
                message: "no such file".into(),
            },
            LabError::NotServing {
                endpoint: "unix:/tmp/x".into(),
                status: "NOT_SERVING".into(),
            },
            LabError::ServiceUnknown {
                endpoint: "unix:/tmp/x".into(),
            },
            LabError::HealthTimeout {
                endpoint: "unix:/tmp/x".into(),
                message: "connect failed".into(),
            },
            LabError::Rpc {
                code: "INVALID_ARGUMENT".into(),
                message: "bad payload".into(),
            },
            LabError::ChildDied {
                message: "exit 1".into(),
            },
            LabError::Timeout { phase: "drain" },
            LabError::Shutdown,
            LabError::Suspended {
                message: "restart failed".into(),
            },
        ];
        let kinds: Vec<_> = errors.iter().map(|e| e.kind()).collect();
        assert_eq!(
            kinds.len(),
            kinds.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }
}
