//! AI-layer error type. Every failure carries a message the shell can
//! show; nothing is swallowed silently.

/// Errors the AI subsystem reports — typed so callers can degrade
/// (unavailable backend) or fail loudly (invalid input) on purpose.
/// `Clone` so scripted/test backends can retry the same typed failure.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum AiError {
    #[error("backend `{0}` is not available on this machine")]
    BackendUnavailable(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("operation not supported by this build: {0}")]
    NotImplemented(String),

    #[error("scorer `{0}` is already registered in this hybrid search")]
    DuplicateScorer(String),

    #[error("hybrid search needs at least one scorer; none configured")]
    NoScorers,

    /// Inference-time failure from a real backend (ORT, Candle, tokenizer).
    #[error("inference failed: {0}")]
    Inference(String),

    /// Background embedding work was paused by the D2.5 budget scheduler
    /// (foreground load active, or the hourly CPU budget spent). A
    /// deferral is a pause, not a failure: nothing was lost, the caller
    /// retries when the reason clears.
    #[error("embedding deferred: {0}")]
    EmbeddingDeferred(String),

    /// A downloaded model file's SHA-256 did not match the manifest. The
    /// install is refused — a corrupted model never presents as installed.
    #[error("checksum mismatch for {name}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        name: String,
        expected: String,
        actual: String,
    },

    /// Filesystem failure during model acquisition or verification.
    #[error("io error: {0}")]
    Io(String),

    /// A structured query string failed to parse (D5.1). Typed — the
    /// shell shows the reason and the character position, never a
    /// silent "no results" for a malformed query.
    #[error("query syntax error at position {position}: {message}")]
    QuerySyntax { message: String, position: usize },
}

/// Result alias used throughout the AI crate.
pub type AiResult<T> = Result<T, AiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_display_with_context() {
        let err = AiError::BackendUnavailable("cuda".to_owned());
        assert_eq!(
            err.to_string(),
            "backend `cuda` is not available on this machine"
        );
        assert!(AiError::NoScorers
            .to_string()
            .contains("at least one scorer"));
    }
}
