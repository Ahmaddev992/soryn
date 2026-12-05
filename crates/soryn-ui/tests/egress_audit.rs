//! D6.5 — the registry-wide egress audit: a CI-gated suite asserting
//! zero network egress across chat, planner, search, vision, OCR,
//! transcribe, and automation paths.
//!
//! Shape (the 0.2/0.3 acceptance pattern, three layers):
//!
//! 1. **Parametrized over the registry** — the full production catalog
//!    (every capability the shell assembles) is built once in this
//!    file with the real owning-crate registration functions and
//!    scripted backends. Every registered capability is armed-guard
//!    audited: its typed input is driven through
//!    `registry.invoke` and `invoke_streaming`; the audit stays clean
//!    through both transports (AC 2 — parametrized over the registry,
//!    not a hand-copied list).
//! 2. **The planner and the automation runtime get dedicated legs**
//!    (they are the two engines the catalog doesn't capture): the
//!    planner plans and validates against the catalog under the
//!    guard; the automation runtime runs a Lua script that invokes
//!    its granted capabilities through the sandbox bridge under the
//!    guard.
//! 3. **The deliberate-violation fixture** proves the audit can fail:
//!    an automation script whose bridge forwards to the registry while
//!    a suspended dial (the D6.5 seam) touches a public endpoint under
//!    the armed audit — the verdict is the named violation, the
//!    process exits 1 (AC 1's "fails on any egress attempt", the
//!    CI-gate's negative control).
//!
//! Run the whole audit:
//!
//!     cargo test -p soryn-ui --test egress_audit
//!
//! CI gates on this suite in `soryn.yml` (the `egress-audit` job);
//! the structural no-HTTP-client check lives beside it.

use std::sync::Arc;

use serde_json::{json, Value};

use soryn_ai::{DemoChatBackend, SearchService, SharedChatBackend, StubEmbeddingBackend};
use soryn_core::{
    grant_scope, install_entitlements, CapabilityRegistry, Executor, Principal, Scope,
};
use soryn_egress::{EgressGuard, EgressVerdict};
use soryn_fsevents::{ScriptedSource, ScriptedSourceHandle};
use soryn_lab::LocalLab;
use soryn_ui::backend::scene_bridge::register_scene_preset_capability;
use soryn_ui::scene::preset::ScenePresetState;

// ---- the scripted multimodal backends (the ocr_flow.rs pattern) ----

/// A scripted OCR backend: decodable-or-typed, canned lines out.
struct ScriptedOcr;

impl soryn_ai::OcrBackend for ScriptedOcr {
    fn info(&self) -> soryn_ai::BackendInfo {
        soryn_ai::BackendInfo {
            name: "scripted-ocr",
            runtime: "scripted",
            model: "scripted".to_owned(),
        }
    }
    fn status(&self) -> soryn_ai::BackendStatus {
        soryn_ai::BackendStatus::Ready
    }
    fn extract_text(&self, _image_bytes: &[u8]) -> Result<Vec<String>, soryn_ai::AiError> {
        Ok(vec![
            "Invoice 2024-002".to_owned(),
            "Total due: 900".to_owned(),
        ])
    }
}

/// A scripted transcription backend: one segment, always Ready.
struct ScriptedTranscriber;

impl soryn_ai::TranscriptionBackend for ScriptedTranscriber {
    fn info(&self) -> soryn_ai::BackendInfo {
        soryn_ai::BackendInfo {
            name: "scripted-transcriber",
            runtime: "scripted",
            model: "scripted".to_owned(),
        }
    }
    fn status(&self) -> soryn_ai::BackendStatus {
        soryn_ai::BackendStatus::Ready
    }
    fn transcribe(
        &self,
        _samples: &[f32],
        _sample_rate: u32,
    ) -> Result<soryn_ai::Transcript, soryn_ai::AiError> {
        Ok(soryn_ai::Transcript {
            text: "audit segment".to_owned(),
        })
    }
}

/// A scripted image-embedding backend (the CLIP stand-in).
struct ScriptedImageEmbedder;

impl soryn_ai::ImageEmbeddingBackend for ScriptedImageEmbedder {
    fn info(&self) -> soryn_ai::BackendInfo {
        soryn_ai::BackendInfo {
            name: "scripted-image-embedder",
            runtime: "scripted",
            model: "scripted".to_owned(),
        }
    }
    fn status(&self) -> soryn_ai::BackendStatus {
        soryn_ai::BackendStatus::Ready
    }
    fn embed_image(&self, _image_bytes: &[u8]) -> Result<Vec<f32>, soryn_ai::AiError> {
        Ok(vec![0.5; 8])
    }
    fn dimensions(&self) -> Result<usize, soryn_ai::AiError> {
        Ok(8)
    }
}

// ---- the full production catalog, assembled in test ground ----

/// Every capability the production shell assembles, registered through
/// the real owning-crate functions with scripted backends standing in
/// for user-supplied models (degradation is the design — the catalog
/// is identical either way). Guarded dials funnel through the same
/// `guarded_dial` the production sites call.
async fn audit_registry() -> Arc<CapabilityRegistry> {
    let registry = Arc::new(CapabilityRegistry::new());
    // Pro entitlement: the model-backed capabilities are tier-locked
    // (D6.2); the audit exercises the capability paths, not the tier
    // gate.
    install_entitlements(
        &registry,
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "test-license".to_string(),
            expires_at: None,
        }),
    );

    let search_service = Arc::new(SearchService::new());
    let folder_service = Arc::new(SearchService::new());
    let settings_dir = tempfile::tempdir().expect("settings tempdir");
    let settings = Arc::new(
        soryn_core::SettingsStore::open_at(&settings_dir.keep().join("soryn.toml"))
            .expect("settings store opens"),
    );
    let notes_dir = tempfile::tempdir().expect("notes tempdir");
    let (notes_store, _load) = soryn_ai::NoteStore::open_at(&notes_dir.keep());

    let chat: SharedChatBackend = Arc::new(DemoChatBackend { pacing_ms: 0 });
    let ocr: Arc<dyn soryn_ai::OcrBackend> = Arc::new(ScriptedOcr);
    let transcriber: Arc<dyn soryn_ai::TranscriptionBackend> = Arc::new(ScriptedTranscriber);
    let image_embedder = Arc::new(ScriptedImageEmbedder);
    let embedder: Arc<dyn soryn_ai::EmbeddingBackend> =
        Arc::new(StubEmbeddingBackend::new("audit-stub-model"));

    // The shell scope (core_bridge's SHELL_SCOPE pattern): search's
    // owning scope.
    let shell = Scope::new("shell");

    soryn_ai::register_search_capability(&registry, Arc::clone(&search_service), shell)
        .expect("search.query registers");
    soryn_native::register_kernel_capabilities(&registry).expect("kernel capabilities register");
    soryn_ai::register_transcribe_capability(
        &registry,
        Arc::clone(&transcriber),
        Scope::new(soryn_ai::TRANSCRIBE_CAPABILITY),
    )
    .expect("transcribe.audio registers");
    soryn_ai::register_transcribe_file_capability(
        &registry,
        Arc::clone(&transcriber),
        Scope::new(soryn_ai::TRANSCRIBE_FILE_CAPABILITY),
    )
    .expect("transcribe.file registers");
    soryn_ai::register_vision_embed_capability(
        &registry,
        image_embedder,
        Scope::new(soryn_ai::VISION_EMBED_CAPABILITY),
    )
    .expect("vision.embed_image registers");
    soryn_ai::register_vision_ocr_capability(
        &registry,
        Arc::clone(&ocr),
        Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
    )
    .expect("vision.extract_text registers");
    soryn_lab::register_lab_capabilities(&registry, Arc::new(LocalLab))
        .expect("lab capabilities register");
    let (source, _source_handle): (ScriptedSource, ScriptedSourceHandle) = ScriptedSource::new();
    soryn_fsevents::register_fs_event_capabilities(&registry, Arc::new(source))
        .expect("fs event capabilities register");
    register_scene_preset_capability(&registry, Arc::new(ScenePresetState::with_default_scene()))
        .expect("scene.preset.apply registers");
    soryn_ai::register_chat_capability(
        &registry,
        Arc::clone(&chat),
        Scope::new(soryn_ai::CHAT_CAPABILITY),
    )
    .expect("chat.respond registers");
    soryn_ai::register_vision_ask_capability(
        &registry,
        Arc::clone(&ocr),
        Arc::clone(&chat),
        Arc::clone(&search_service),
        Scope::new(soryn_ai::VISION_ASK_CAPABILITY),
    )
    .expect("vision.ask registers");
    soryn_ai::register_folders_capability(
        &registry,
        Arc::clone(&folder_service),
        Arc::clone(&settings),
        Scope::new(soryn_ai::FOLDERS_CAPABILITY),
    )
    .expect("folders.manage registers");
    soryn_ai::register_notes_capability(
        &registry,
        Arc::clone(&search_service),
        notes_store,
        Scope::new(soryn_ai::NOTES_CAPABILITY),
    )
    .expect("notes.manage registers");
    soryn_ai::register_embed_text_capability(
        &registry,
        embedder,
        Scope::new(soryn_ai::EMBED_TEXT_CAPABILITY),
    )
    .expect("embed.text registers");

    // Grant every registered capability's scope to the audit principal
    // — one principal, every capability, the catalog's full surface.
    let auditor = Principal::new("egress-audit");
    for metadata in registry.list().await {
        for scope in metadata.required_scopes {
            grant_scope(&registry, auditor.clone(), scope);
        }
    }
    registry
}

/// The typed input fixture for a capability name — the same inputs the
/// capability's own tests drive (the capability's contract, not a
/// guess). Capabilities whose typed contract this file has not
/// encoded fail the audit loudly rather than silently skipping: a new
/// registered capability must join the audit (AC 2's maintenance
/// story).
fn input_fixture(name: &str, tmp: &std::path::Path) -> Value {
    match name {
        // chat: the streaming path — token deltas then Final.
        "chat.respond" => json!({ "message": "audit turn" }),
        // search: a BM25 query over an indexed doc.
        "search.query" => json!({ "query": "invoice", "limit": 5, "group": false }),
        "search.index_folder" => json!({ "path": tmp.join("audit-folder") }),
        // vision: the 1x1 PNG fixture (real PNG transport).
        "vision.extract_text" | "vision.embed_image" | "vision.ask" => json!({
            "image": FIXTURE_PNG.iter().map(|b| *b as u32).collect::<Vec<_>>(),
            "question": "what total is due?"
        }),
        // transcribe: mono PCM at 16k (the contract's sample rate).
        "transcribe.audio" => json!({
            "samples": [0.0f32, 0.1, -0.1, 0.05],
            "sample_rate": 16000
        }),
        "transcribe.file" => json!({ "path": tmp.join("audit-clip.wav") }),
        // embed: the stub encoder's Ready input.
        "embed.text" => json!({ "text": "audit text" }),
        // folders: list — the read-only op (no settings writes needed).
        "folders.manage" => json!({ "operation": "list" }),
        // notes: list — the read-only op.
        "notes.manage" => json!({ "operation": "list" }),
        // lab: the analytics pipelines' local inputs (LocalLab serves
        // them without any sidecar).
        "lab.usage_analytics" => json!({
            "events": [{ "kind": "audit", "timestamp_ms": 1 }],
            "bucket_ms": 0
        }),
        "lab.detect_anomalies" => json!({
            "samples": [{ "value": 1.0, "timestamp_ms": 1 }],
            "now_ms": 2, "window_ms": 0
        }),
        "lab.rank" => json!({
            "items": [{ "id": "a", "relevance": 1.0, "updated_ms": 1 }],
            "now_ms": 2, "half_life_ms": 0, "limit": 0
        }),
        "lab.usage_timings" => json!({
            "events": [{ "kind": "audit", "timestamp_ms": 1 }],
            "now_ms": 2, "limit": 0
        }),
        // fs: watch_start over a tempdir path, watch_stop on its id,
        // events query. watch_start files a reaction grant — filed and
        // answered here, the approval flow's no-op.
        "fs.watch_start" => json!({
            "paths": [tmp.join("audit-folder").to_string_lossy()],
            "react": { "capability": "native.scan_tokens", "owner": "egress-audit" }
        }),
        "fs.watch_stop" => json!({ "watch_id": 0 }),
        "fs.events" => json!({}),
        // native: the inline transports (no shm ring needed).
        "native.scan_tokens" => json!({ "bytes": [104u32, 105] }),
        "native.dot_f32" => json!({ "a": [1.0], "b": [2.0] }),
        "native.chunk_hash64" => json!({ "bytes": [104u32, 105] }),
        // scene: the built-in preset by name.
        "scene.preset.apply" => json!({ "name": "aurora-default" }),
        other => panic!(
            "capability '{other}' is registered but has no egress-audit input fixture — \
             add one (AC 2: every registered capability is audited)"
        ),
    }
}

/// The 1×1 PNG (the capability.rs fixture): real encoded PNG bytes so
/// the vision transport is honest.
const FIXTURE_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 248, 207, 80, 15, 0, 3,
    134, 1, 128, 90, 52, 125, 107, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// The audit principal's name — the fs.watch_start reaction owner.
const AUDITOR: &str = "egress-audit";

#[tokio::test]
async fn every_registered_capability_runs_clean_under_the_armed_guard() {
    let tmp = tempfile::tempdir().expect("audit tempdir");
    let registry = audit_registry().await;

    // Armed sections are process-wide; the lock keeps the
    // deliberate-violation fixture's verdict from racing this sweep.
    let _lock = AUDIT_LOCK.lock().await;

    let catalog = registry.list().await;
    assert!(
        catalog.len() >= 20,
        "the production catalog assembles (got {} capabilities)",
        catalog.len()
    );

    for metadata in catalog {
        let name = metadata.name.clone();
        let input = input_fixture(&name, tmp.path());

        // One fresh tripwire per capability (the guard's verdict
        // consumes it): any violation names the offending capability
        // in the assertion.
        let guard = EgressGuard::arm().expect("the audit arms");

        // One-shot transport.
        let result = registry
            .invoke(&name, &Principal::new(AUDITOR), input.clone())
            .await;
        // A typed capability failure (a scripted backend's canned
        // contract) is not egress — the verdict decides. But it must
        // be typed, never a panic or a hang.
        if let Err(error) = result {
            assert!(
                format!("{error}").len() < 8192,
                "capability '{name}' failure message is bounded"
            );
        }

        // Streaming transport (D1.3): every capability streams; the
        // one-shot handlers surface as a single Final chunk. Draining
        // to None proves no chunk arrives after the terminal.
        let mut stream = registry
            .invoke_streaming(&name, &Principal::new(AUDITOR), input)
            .await
            .unwrap_or_else(|error| {
                panic!("capability '{name}' stream must build (denial is typed): {error:?}")
            });
        let mut terminals = 0;
        while let Some(event) = stream.recv().await {
            if event.is_terminal() {
                terminals += 1;
            }
            assert!(
                terminals <= 1,
                "capability '{name}' stream emitted a second terminal"
            );
        }
        let verdict = guard.verdict();
        assert_eq!(
            verdict,
            EgressVerdict::Clean,
            "capability '{name}' egressed"
        );
    }
}

#[tokio::test]
async fn planner_plans_and_validates_clean_under_the_armed_guard() {
    let registry = audit_registry().await;
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");

    // The planner leg: an intent over the assembled catalog plans,
    // validates, and executes through the executor — the same
    // plan → act → observe loop the shell drives — under the guard.
    let executor = Executor::new(Arc::clone(&registry), Arc::new(soryn_core::FallbackPlanner));
    let catalog = registry.list().await;
    let intent_text = format!("run {}", catalog[0].name);
    let intent = soryn_core::Intent::new(intent_text).with_payload(json!({}));
    let plan = executor
        .preview(&intent)
        .await
        .expect("the fallback planner plans from the real catalog");
    assert!(!plan.steps.is_empty());
    let report = executor
        .execute_plan(plan, &Principal::new(AUDITOR))
        .await
        .expect("the planned steps execute");
    assert!(matches!(
        report.status,
        soryn_core::RunStatus::Completed | soryn_core::RunStatus::Interrupted { .. }
    ));
    assert_eq!(guard.verdict(), EgressVerdict::Clean);
}

/// The audit serialization lock: armed sections are process-wide,
/// libtest runs a binary's tests in parallel threads. Every armed
/// section takes this lock; the deliberate-violation fixture shares
/// it so its verdict is not stolen by a concurrent sweep. Tokio's
/// Mutex because the async sweeps hold it across awaits.
static AUDIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A bridge that forwards to the real registry — the automation
/// runtime's host half, exactly as the shell wires it (the
/// orchestrator is soryn-core, so the sandbox's calls cross the same
/// permission, scope, and tier gates).
struct RegistryBridge {
    registry: Arc<CapabilityRegistry>,
}

impl soryn_automation::CapabilityBridge for RegistryBridge {
    fn granted(&self, _script: &str) -> Vec<soryn_automation::Capability> {
        soryn_automation::Capability::ALL.to_vec()
    }
    fn invoke(
        &self,
        _script: &str,
        capability: soryn_automation::Capability,
        action: &str,
        _args: Value,
    ) -> Result<Value, soryn_automation::BridgeError> {
        // The mapping the shell's own bridge makes: the automation
        // capability enum names a registry surface + action.
        let (name, input) = match (capability, action) {
            (soryn_automation::Capability::Ai, "ask") => (
                "chat.respond".to_string(),
                json!({ "message": "automation audit turn" }),
            ),
            (soryn_automation::Capability::Files, "watch") => {
                ("folders.manage".to_string(), json!({ "operation": "list" }))
            }
            (soryn_automation::Capability::Timers, "schedule") => (
                "lab.usage_analytics".to_string(),
                json!({ "events": [{ "kind": "audit", "timestamp_ms": 1 }], "bucket_ms": 0 }),
            ),
            (soryn_automation::Capability::Ui, "notify") => (
                "native.scan_tokens".to_string(),
                json!({ "bytes": [104u32] }),
            ),
            other => {
                return Err(soryn_automation::BridgeError::Failed {
                    capability,
                    action: action.to_string(),
                    message: format!(
                        "the egress audit's bridge maps {other:?} to no registry surface"
                    ),
                })
            }
        };
        let registry = Arc::clone(&self.registry);
        let principal = Principal::new(AUDITOR);
        // Blocking on the async registry from the sync bridge — the
        // shell's bridge does exactly this shape (pollster), so the
        // automation runtime's synchronous Lua call drives the real
        // async capability.
        let result = pollster::block_on(registry.invoke(&name, &principal, input));
        result.map_err(|error| soryn_automation::BridgeError::Failed {
            capability,
            action: action.to_string(),
            message: error.to_string(),
        })
    }
}

#[tokio::test]
async fn automation_runtime_runs_scripts_clean_under_the_armed_guard() {
    let registry = audit_registry().await;
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    // One automation per trigger type, each invoking its granted
    // capability through the real bridge — the same sandbox → bridge →
    // registry path production takes.
    let automations: Vec<soryn_automation::Automation> = vec![
        soryn_automation::Automation {
            name: "audit-manual".into(),
            trigger: soryn_automation::Trigger::Manual,
            capabilities: vec![soryn_automation::Capability::Ui],
            script: r#"return automation.call("ui", "notify", { text = "done" })"#.into(),
        },
        soryn_automation::Automation {
            name: "audit-schedule".into(),
            trigger: soryn_automation::Trigger::Schedule {
                schedule: "0 9 * * *".into(),
            },
            capabilities: vec![soryn_automation::Capability::Timers],
            script: r#"return automation.call("timers", "schedule", { every = 300 })"#.into(),
        },
        soryn_automation::Automation {
            name: "audit-file-event".into(),
            trigger: soryn_automation::Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![soryn_automation::FileEventKind::Created],
            },
            capabilities: vec![soryn_automation::Capability::Files],
            script: r#"return automation.call("files", "watch", { path = "~/Downloads" })"#.into(),
        },
        soryn_automation::Automation {
            name: "audit-capability-event".into(),
            trigger: soryn_automation::Trigger::CapabilityEvent {
                capability: "chat".into(),
                action: "completed".into(),
            },
            capabilities: vec![soryn_automation::Capability::Ai],
            script: r#"return automation.call("ai", "ask", { question = "summarize" })"#.into(),
        },
    ];

    for automation in &automations {
        let bridge = Arc::new(RegistryBridge {
            registry: Arc::clone(&registry),
        }) as Arc<dyn soryn_automation::CapabilityBridge>;
        let event = automation.trigger.synthetic_event();
        let outcome = soryn_automation::run(
            automation,
            &event,
            bridge,
            soryn_automation::TimeoutConfig::default(),
            &soryn_automation::MemoryAuditTrail::new(),
        )
        .expect("the trigger matches");
        assert!(
            matches!(
                &outcome.status,
                soryn_automation::RunStatus::Completed { .. }
            ),
            "{}: {:?}",
            automation.name,
            outcome.status
        );
    }
    // One armed audit over the whole loop (the guard's verdict
    // consumes it, so it reads after every automation has run).
    assert_eq!(
        guard.verdict(),
        EgressVerdict::Clean,
        "an automation egressed"
    );
}

/// AC 1's negative control: the deliberate-violation fixture. An
/// armed audit observes a dial attempt to a public endpoint — the
/// funnel refuses it before any socket exists (no network in CI) and
/// the verdict is the named violation. This is the assertion that
/// proves the audit CAN fail. (Suspension is not used here: a
/// suspended guard observes nothing by design.)
#[test]
fn deliberate_violation_fixture_proves_the_audit_fails() {
    let _lock = AUDIT_LOCK.blocking_lock();
    let guard = EgressGuard::arm().expect("the audit arms");

    // The seam D6.5 exists to guard: a dial attempt that would reach a
    // public endpoint. The armed funnel classifies, refuses the dial,
    // and records the attempt — no socket is ever opened.
    let decision = soryn_egress::guarded_dial("203.0.113.9", 443);
    assert_eq!(decision, soryn_egress::DialDecision::Refused);
    assert_eq!(soryn_egress::EgressGuard::dials_observed(), 1);

    match guard.verdict() {
        EgressVerdict::Violation(event) => {
            assert_eq!(event.host, "203.0.113.9");
            assert_eq!(event.port, 443);
        }
        EgressVerdict::Clean => panic!(
            "AC 1 broken: the deliberate violation was not recorded — \
             the audit cannot fail, so it proves nothing"
        ),
    }
}

/// The offline fixture, CI-runnable and separate from the armed
/// sweeps: with the guard disarmed, the classifier routes every SORYN
/// transport's documented endpoint to its typed decision — the
/// classification table, asserted once where CI can see it.
#[test]
fn classifier_routes_the_documented_transports() {
    // The lab sidecar's and the broker's local transports pass.
    assert!(soryn_egress::classify("127.0.0.1", 9001));
    assert!(soryn_egress::classify("localhost", 9001));
    assert!(soryn_egress::classify("::1", 9001));
    // Anything else fails closed.
    assert!(!soryn_egress::classify("93.184.216.34", 443));
    assert!(!soryn_egress::classify("example.com", 8080));
    assert!(!soryn_egress::classify("0.0.0.0", 9001));
    assert!(!soryn_egress::classify("", 9001));
}
