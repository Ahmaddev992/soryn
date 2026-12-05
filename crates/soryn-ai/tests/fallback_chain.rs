//! Stage-5 D5.3 acceptance: the fallback chain survives killing the GPU
//! provider mid-session.
//!
//! Three layers, mirroring the house test structure:
//!
//! 1. **Deterministic, always-on** — scripted backends prove the chain's
//!    retry semantics, and the capability-level kill test runs
//!    `chat.respond` through `registry.invoke` on the default build (no
//!    GPU, no downloads, no chat feature needed).
//! 2. **Env-gated real-model leg** — with `SORYN_CHAT_MODEL_DIR` set
//!    (and the `chat` feature compiled), a real Candle model serves a
//!    generation, its provider is killed mid-session, and the forced-CPU
//!    leg serves the next turn. Real weights, real token loop, real
//!    fallback.
//!
//! Run the real-model leg:
//!
//!     SORYN_CHAT_MODEL_DIR=/path/to/qwen2-dir \
//!     cargo test -p soryn-ai --features chat --test fallback_chain -- --nocapture
//!
//! Every summary line carries the `STAGE5-MEASUREMENT` marker.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use soryn_ai::backend::{BackendInfo, BackendStatus, ChatBackend, ChatDelta, StopFlag};
use soryn_ai::{AiError, AiResult, FallbackChat, CHAT_CAPABILITY};
#[cfg(feature = "chat")]
use soryn_ai::{CandleChatBackend, CandleChatConfig, CHAT_MODEL_DIR_ENV};

/// A scripted backend: serves until its shared kill switch flips, then
/// fails with a runtime inference loss — the controllable GPU stand-in.
/// The switch is held by the test, so the kill happens on the *same*
/// chain instance, mid-session.
struct ScriptedBackend {
    name: &'static str,
    dead: Arc<AtomicBool>,
    calls: Mutex<usize>,
}

impl ScriptedBackend {
    fn killable(name: &'static str) -> (Self, Arc<AtomicBool>) {
        let dead = Arc::new(AtomicBool::new(false));
        (
            Self {
                name,
                dead: Arc::clone(&dead),
                calls: Mutex::new(0),
            },
            dead,
        )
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
        if self.dead.load(Ordering::SeqCst) {
            BackendStatus::Unavailable("killed mid-session".to_owned())
        } else {
            BackendStatus::Ready
        }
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
        if self.dead.load(Ordering::SeqCst) {
            // A warmed provider that now fails at runtime: an inference
            // loss, not a cold unavailability.
            return Err(AiError::Inference(format!(
                "{} provider died mid-session (call {call})",
                self.name
            )));
        }
        on_delta(ChatDelta {
            token: self.name.to_owned(),
        });
        Ok(self.name.to_owned())
    }
}

/// Wraps a real backend and forwards every call until the kill switch
/// flips — the harness's stand-in for a GPU driver reset around a real
/// model provider.
#[cfg(feature = "chat")]
struct KillSwitch<B> {
    inner: B,
    dead: Arc<AtomicBool>,
}

#[cfg(feature = "chat")]
impl<B: ChatBackend> ChatBackend for KillSwitch<B> {
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }
    fn status(&self) -> BackendStatus {
        if self.dead.load(Ordering::SeqCst) {
            BackendStatus::Unavailable("killed mid-session".to_owned())
        } else {
            self.inner.status()
        }
    }
    fn generate(
        &self,
        prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> AiResult<String> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(AiError::Inference(
                "CUDA context lost mid-generation (kill switch)".to_owned(),
            ));
        }
        self.inner.generate(prompt, stop, on_delta)
    }
}

fn no_deltas() -> impl FnMut(ChatDelta) {
    |_| {}
}

/// The chain-level kill test, deterministic: the warmed primary dies
/// mid-session on the same chain instance, the CPU leg answers the next
/// turn, and the status line reports the degraded truth.
#[test]
fn chain_survives_killing_the_gpu_provider_mid_session() {
    let (gpu, gpu_kill) = ScriptedBackend::killable("gpu");
    let (cpu, cpu_kill) = ScriptedBackend::killable("cpu");
    let chain = FallbackChat::new(vec![Box::new(gpu), Box::new(cpu)]);

    let first = chain
        .generate("turn one", &StopFlag::default(), &mut no_deltas())
        .expect("first turn");
    assert_eq!(first, "gpu");

    // Kill the GPU provider mid-session.
    gpu_kill.store(true, Ordering::SeqCst);

    let second = chain
        .generate("turn two", &StopFlag::default(), &mut no_deltas())
        .expect("chain survives the kill");
    assert_eq!(second, "cpu");
    // A healthy remaining leg keeps the chain Ready — the documented
    // rule is "Ready if any leg can serve".
    assert_eq!(chain.status(), BackendStatus::Ready);

    // Kill the CPU leg too: no leg can serve, but the session was
    // warmed — Degraded, not Unavailable, because generation worked
    // once and the losses are mid-session events.
    cpu_kill.store(true, Ordering::SeqCst);
    assert!(
        matches!(chain.status(), BackendStatus::Degraded(_)),
        "post-kill status must be Degraded, got {:?}",
        chain.status()
    );
    let err = chain
        .generate("turn three", &StopFlag::default(), &mut no_deltas())
        .expect_err("no leg can serve");
    assert!(matches!(err, AiError::BackendUnavailable(_)));
}

/// The capability-level kill test on the default build: `chat.respond`
/// registered over a fallback chain; the primary serves turn one, is
/// killed mid-session, and turn two still answers — through
/// `registry.invoke`, the same path the shell drives. No chat feature
/// needed: the capability takes any `ChatBackend`.
#[tokio::test]
async fn chat_capability_survives_the_kill_through_the_registry() {
    use soryn_ai::{register_chat_capability, SharedChatBackend};
    use soryn_core::grant_scope;
    use soryn_core::{CapabilityRegistry, Principal, Scope};

    let (gpu, gpu_kill) = ScriptedBackend::killable("gpu");
    let (cpu, _cpu_kill) = ScriptedBackend::killable("cpu");

    let registry = Arc::new(CapabilityRegistry::new());
    // D6.2: chat is Pro-locked; this test exercises the fallback chain,
    // not the tier gate (soryn-core's registry suite owns that boundary).
    soryn_core::install_entitlements(
        &registry,
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "test-license".to_string(),
            expires_at: None,
        }),
    );
    let chain: SharedChatBackend = Arc::new(FallbackChat::new(vec![Box::new(gpu), Box::new(cpu)]));
    register_chat_capability(&registry, Arc::clone(&chain), Scope::new(CHAT_CAPABILITY))
        .expect("registers");
    let user = Principal::new("test.shell");
    grant_scope(&registry, user.clone(), Scope::new(CHAT_CAPABILITY));

    let out = registry
        .invoke(
            CHAT_CAPABILITY,
            &user,
            serde_json::json!({ "message": "hello" }),
        )
        .await
        .unwrap_or_else(|err| panic!("turn one must answer: {err:?}"));
    assert_eq!(out["reply"], serde_json::json!("gpu"));
    assert!(out["deltas"].as_u64().expect("deltas") >= 1);

    // Kill the GPU provider mid-session; the SAME capability, chain,
    // and principal serve the next turn from the CPU leg.
    gpu_kill.store(true, Ordering::SeqCst);

    let out = registry
        .invoke(
            CHAT_CAPABILITY,
            &user,
            serde_json::json!({ "message": "hello again" }),
        )
        .await
        .unwrap_or_else(|err| panic!("turn two must survive the kill: {err:?}"));
    assert_eq!(out["reply"], serde_json::json!("cpu"));
}

/// Env-gated real-model leg: a real Candle model serves turn one on the
/// chain's preferred device; its provider is then killed mid-session
/// and the forced-CPU leg — the same real model on the CPU device —
/// serves turn two. Real weights, real token loop, real fallback.
#[cfg(feature = "chat")]
#[test]
fn real_model_chain_survives_the_kill_when_opted_in() {
    let Some(dir) = std::env::var_os(CHAT_MODEL_DIR_ENV) else {
        eprintln!(
            "skipped: set {CHAT_MODEL_DIR_ENV} to a Qwen2/Llama-class model directory \
             (with the `chat` feature compiled) to run the real-model kill test"
        );
        return;
    };

    let kill = Arc::new(AtomicBool::new(false));
    let primary = KillSwitch {
        inner: CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone().into(),
            max_tokens: 16,
            temperature: 0.0,
            ..Default::default()
        }),
        dead: Arc::clone(&kill),
    };
    let cpu_secondary = CandleChatBackend::new(CandleChatConfig {
        model_dir: dir.into(),
        max_tokens: 16,
        temperature: 0.0,
        force_cpu: true,
        ..Default::default()
    });

    let chain = FallbackChat::new(vec![Box::new(primary), Box::new(cpu_secondary)]);

    let prompt = "Say hello in five words.";
    let started = std::time::Instant::now();
    let mut deltas = 0usize;
    let text = chain
        .generate(prompt, &StopFlag::default(), &mut |_| {
            deltas += 1;
        })
        .expect("real model serves turn one");
    println!(
        "STAGE5-MEASUREMENT {{\"metric\":\"fallback_kill_test\",\"stage\":\"turn1\",\"reply_chars\":{},\"deltas\":{},\"elapsed_ms\":{:.1}}}",
        text.len(),
        deltas,
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert!(!text.is_empty(), "turn one must produce text");

    // Kill the GPU provider mid-session; the same chain instance must
    // serve the next turn from the CPU leg.
    kill.store(true, Ordering::SeqCst);

    let started = std::time::Instant::now();
    let text2 = chain
        .generate(prompt, &StopFlag::default(), &mut |_| {})
        .expect("chain survives the kill with real models loaded");
    println!(
        "STAGE5-MEASUREMENT {{\"metric\":\"fallback_kill_test\",\"stage\":\"turn2-after-kill\",\"reply_chars\":{},\"elapsed_ms\":{:.1}}}",
        text2.len(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert!(!text2.is_empty(), "turn two must produce text");
}
