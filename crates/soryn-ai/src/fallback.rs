//! The chat device-fallback chain as product code, not just a load policy.
//!
//! `CandleChatBackend::load` already walks GPU → CPU when a model fails
//! to load. The remaining gap is *runtime* failure: an accelerator that
//! dies mid-session (driver reset, GPU removed, CUDA context loss). The
//! stage-5 acceptance restates the stage-0 rule at real-model scale —
//! kill the serving provider mid-session and the chain survives. That
//! behavior belongs behind the same `ChatBackend` trait everything else
//! speaks, so callers (the shell, the measurement harness) cannot tell
//! a fallback composite from a plain backend.
//!
//! Failure semantics, typed and explicit:
//!
//! - a backend that reports `Unavailable` *before* the first successful
//!   generation is skipped without being counted as a session failure;
//! - once a backend has served one generation it is "warmed" — a later
//!   failure from it is a real mid-session loss, and the composite
//!   retries the remaining chain;
//! - exhausting the chain fails typed with every backend's reason.

use std::sync::Mutex;

use crate::backend::{BackendStatus, ChatBackend, ChatDelta, StopFlag};
use crate::{AiError, AiResult};

/// One chain entry: the backend plus whether it has ever served.
struct ChainEntry {
    backend: Box<dyn ChatBackend>,
    warmed: bool,
}

/// Chat generation over an ordered fallback chain (GPU first, CPU last
/// in the configured deployment). `Send + Sync` like any backend.
pub struct FallbackChat {
    entries: Mutex<Vec<ChainEntry>>,
}

impl FallbackChat {
    /// Build a chain; order is the caller's policy (primary first).
    pub fn new(backends: Vec<Box<dyn ChatBackend>>) -> Self {
        Self {
            entries: Mutex::new(
                backends
                    .into_iter()
                    .map(|backend| ChainEntry {
                        backend,
                        warmed: false,
                    })
                    .collect(),
            ),
        }
    }

    /// Every entry's status, for the shell status line and tests.
    pub fn statuses(&self) -> Vec<BackendStatus> {
        self.lock()
            .iter()
            .map(|entry| entry.backend.status())
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ChainEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl ChatBackend for FallbackChat {
    fn info(&self) -> crate::backend::BackendInfo {
        crate::backend::BackendInfo {
            name: "fallback-chat",
            runtime: "composite",
            model: "ordered fallback chain".to_owned(),
        }
    }

    fn status(&self) -> BackendStatus {
        // Ready if any leg can serve; Degraded when only warmed legs
        // remain (a mid-session loss already happened); Unavailable
        // when nothing ever served.
        let statuses = self.statuses();
        if statuses.iter().any(|s| s.is_ready()) {
            return BackendStatus::Ready;
        }
        let reasons: Vec<String> = statuses
            .iter()
            .map(|s| match s {
                BackendStatus::Ready => unreachable!("checked above"),
                BackendStatus::Degraded(reason) | BackendStatus::Unavailable(reason) => {
                    reason.clone()
                }
            })
            .collect();
        if self.lock().iter().any(|entry| entry.warmed) {
            BackendStatus::Degraded(reasons.join("; "))
        } else {
            BackendStatus::Unavailable(reasons.join("; "))
        }
    }

    fn generate(
        &self,
        prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> AiResult<String> {
        let mut guard = self.lock();
        let mut failures: Vec<String> = Vec::new();
        for index in 0..guard.len() {
            let was_warmed = guard[index].warmed;
            let outcome = guard[index].backend.generate(prompt, stop, on_delta);
            match outcome {
                Ok(text) => {
                    guard[index].warmed = true;
                    return Ok(text);
                }
                Err(AiError::BackendUnavailable(reason)) if !was_warmed => {
                    // Never served: a cold leg is skipped, not a loss.
                    failures.push(format!("cold leg: {reason}"));
                }
                Err(err) => {
                    // Mid-session loss on a warmed leg — record it, mark
                    // the leg cold again, and let the chain retry.
                    guard[index].warmed = false;
                    failures.push(err.to_string());
                }
            }
        }
        Err(AiError::BackendUnavailable(format!(
            "every chat backend in the fallback chain failed — {}",
            failures.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendInfo;
    use crate::backend::StopFlag;

    /// A scripted backend: serves `succeed_after` generations, then
    /// fails with `failure` (BackendUnavailable vs Inference).
    struct ScriptedBackend {
        name: &'static str,
        status: BackendStatus,
        succeed_after: usize,
        failure: AiError,
        calls: Mutex<usize>,
    }

    impl ScriptedBackend {
        fn ready(name: &'static str) -> Self {
            Self {
                name,
                status: BackendStatus::Ready,
                succeed_after: 0,
                failure: AiError::BackendUnavailable("scripted".to_owned()),
                calls: Mutex::new(0),
            }
        }
        fn failing(name: &'static str, failure: AiError) -> Self {
            Self {
                name,
                status: BackendStatus::Unavailable("scripted unavailable".to_owned()),
                succeed_after: usize::MAX,
                failure,
                calls: Mutex::new(0),
            }
        }
    }

    impl ChatBackend for ScriptedBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: self.name,
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            self.status.clone()
        }
        fn generate(
            &self,
            _prompt: &str,
            _stop: &StopFlag,
            on_delta: &mut dyn FnMut(ChatDelta),
        ) -> AiResult<String> {
            let mut calls = self.calls.lock().expect("calls mutex");
            let call = *calls;
            *calls += 1;
            if call >= self.succeed_after {
                on_delta(ChatDelta {
                    token: self.name.to_owned(),
                });
                Ok(self.name.to_owned())
            } else {
                Err(self.failure.clone())
            }
        }
    }

    fn no_deltas() -> impl FnMut(ChatDelta) {
        |_| {}
    }

    #[test]
    fn cold_unavailable_legs_are_skipped() {
        let chain = FallbackChat::new(vec![
            Box::new(ScriptedBackend::failing(
                "gpu",
                AiError::BackendUnavailable("no CUDA device".to_owned()),
            )),
            Box::new(ScriptedBackend::ready("cpu")),
        ]);
        assert_eq!(chain.status(), BackendStatus::Ready);
        let text = chain
            .generate("hi", &StopFlag::default(), &mut no_deltas())
            .expect("serves");
        assert_eq!(text, "cpu");
        assert_eq!(chain.status(), BackendStatus::Ready);
    }

    /// The stage-5 acceptance, at unit scale: the primary serves one
    /// generation (warmed), then dies mid-session — the chain retries
    /// the next leg and the session survives.
    #[test]
    fn killing_the_primary_mid_session_falls_back() {
        let primary = ScriptedBackend::ready("gpu");
        let chain = FallbackChat::new(vec![
            Box::new(primary),
            Box::new(ScriptedBackend::ready("cpu")),
        ]);

        let first = chain
            .generate("hi", &StopFlag::default(), &mut no_deltas())
            .expect("first turn");
        assert_eq!(first, "gpu");

        // "Kill" the GPU provider: it now fails every call.
        {
            let mut guard = chain.lock();
            guard[0].backend = Box::new(ScriptedBackend::failing(
                "gpu-dead",
                AiError::Inference("CUDA context lost mid-generation".to_owned()),
            ));
        }

        let second = chain
            .generate("hi again", &StopFlag::default(), &mut no_deltas())
            .expect("chain survives the kill");
        assert_eq!(second, "cpu");
        // A healthy remaining leg keeps the chain Ready — the documented
        // rule is "Ready if any leg can serve".
        assert_eq!(chain.status(), BackendStatus::Ready);

        // Kill the CPU leg too: no leg can serve, but the session was
        // warmed — Degraded, not Unavailable, because generation worked
        // once and the loss is a mid-session event.
        {
            let mut guard = chain.lock();
            guard[1].backend = Box::new(ScriptedBackend::failing(
                "cpu-dead",
                AiError::Inference("CPU inference panicked".to_owned()),
            ));
        }
        assert!(matches!(chain.status(), BackendStatus::Degraded(_)));
        let err = chain
            .generate("hi again", &StopFlag::default(), &mut no_deltas())
            .expect_err("no leg can serve");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
    }

    #[test]
    fn exhausted_chain_fails_typed_with_every_reason() {
        let chain = FallbackChat::new(vec![
            Box::new(ScriptedBackend::failing(
                "gpu",
                AiError::BackendUnavailable("no CUDA device".to_owned()),
            )),
            Box::new(ScriptedBackend::failing(
                "cpu",
                AiError::Inference("weights unreadable".to_owned()),
            )),
        ]);
        let err = chain
            .generate("hi", &StopFlag::default(), &mut no_deltas())
            .expect_err("nothing can serve");
        match err {
            AiError::BackendUnavailable(reason) => {
                assert!(reason.contains("no CUDA device"), "{reason}");
                assert!(reason.contains("weights unreadable"), "{reason}");
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        assert!(chain.status().is_unavailable());
    }

    #[test]
    fn empty_chain_is_typed_unavailable() {
        let chain = FallbackChat::new(vec![]);
        assert!(chain.status().is_unavailable());
        assert!(chain
            .generate("hi", &StopFlag::default(), &mut no_deltas())
            .is_err());
    }
}
