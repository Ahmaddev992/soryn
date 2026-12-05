//! Headless session runner: the full SORYN loop with no window.
//!
//! This is what the smoke-run exercises — backend bridge, view-models, and
//! the scene frame loop — under software rendering or with no GPU at all.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::backend::{
    core_bridge::{self, CoreBackend},
    ShellBackend,
};
use crate::scene::model::{AuroraScene, MotionPolicy};
use crate::scene::renderer::SceneLoop;
use crate::view::plan_strip::PlanStrip;
use futures::StreamExt;

/// Unique ring-name suffix per session in this process — mappings must
/// not collide across repeated headless runs.
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// What one headless session did; printed by the binary.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub catalog: Vec<String>,
    pub search_hits: usize,
    /// D5.2: chat is the real Candle backend. `true` when the model
    /// served a completion; without a configured model the capability
    /// degrades typed and the session records the degradation instead
    /// of aborting.
    pub chat_ok: bool,
    /// D4.1: the ask-about-image round trip. `None` when the
    /// capability answered; `Some(reason)` when it degraded typed —
    /// the scripted session configures no model, so the typed failure
    /// is the expected outcome and its absence is the bug.
    pub vision_failure: Option<String>,
    /// D4.3: the transcription round trip, same contract as the
    /// vision leg — a typed degradation (no model in the scripted
    /// environment) recorded, never a panic or a silent empty
    /// transcript.
    pub transcribe_failure: Option<String>,
    pub strip: PlanStrip,
    pub scene_frames: usize,
    pub scene_frames_rendered: bool,
    /// Stage-1 integration: the three native kernels, executed end to end
    /// through plan/execute across the C ABI — dot product consumed
    /// zero-copy from a shm ring (the D4-adopted transport), hash and
    /// token scan over inline bytes.
    pub kernel_dot: f64,
    pub kernel_hash: u64,
    pub kernel_tokens: usize,
    /// D1.2: the steps the final intent's preview showed before
    /// approval — the preview ran without executing anything.
    pub preview_steps: usize,
    /// D5.4: `true` when the scripted search left a persisted history
    /// entry (the settings store the assembly owns) — the persistence
    /// half of the analytics loop.
    pub history_recorded: bool,
    /// D5.4: the lab usage-timings leg over the persisted events.
    /// `Some(rows)` when the pipeline answered with per-kind rows (the
    /// count of rows, the `search.query` row included); `None` when it
    /// degraded typed — no sidecar configured is the scripted
    /// environment's expected state, recorded not aborted.
    pub lab_query_events: Option<usize>,
}

/// Drive one scripted session: catalog → search → chat → intent, with the
/// scene loop ticking alongside. Returns the summary or a typed failure.
pub async fn run_session(particles: usize, scene_frames: usize) -> Result<SessionSummary, String> {
    run_session_with_lab(
        particles,
        scene_frames,
        soryn_lab::lab_backend_from_env(),
        // The production path: the real config discovery — exe-adjacent
        // or `SORYN_CONFIG` — exactly as the shell boots with.
        Arc::new(
            soryn_core::SettingsStore::open().expect("soryn.toml [settings] section must parse"),
        ),
    )
    .await
}

/// D5.4: [`run_session`] with the lab backend pinned by the caller. The
/// headless smoke test passes a real sidecar backend over an in-process
/// mock server, so the analytics loop's lab leg crosses the actual gRPC
/// sidecar contract (`soryn.lab.v1`) — not a shortcut around it. The
/// production `run_session` keeps env-based selection (the unavailable
/// stub without `SORYN_LAB_ENDPOINT`; degradation is the design).
/// The settings store is explicit for the same hermeticity: the test
/// points it at a private temp file rather than the `SORYN_CONFIG`
/// the env-guard tests race on (the env is process-global).
pub async fn run_session_with_lab(
    particles: usize,
    scene_frames: usize,
    lab_backend: Arc<dyn soryn_lab::LabBackend>,
    settings: Arc<soryn_core::SettingsStore>,
) -> Result<SessionSummary, String> {
    // A small seeded corpus, so the scripted loop exercises the real
    // soryn-ai search rather than an empty index.
    let search_service = Arc::new(soryn_ai::SearchService::new());
    search_service.add_document(
        "~/scans/invoice-0012.pdf",
        "Invoice 0012 from Acme Corp, total due 1500, due March 3",
    );
    search_service.add_document(
        "~/scans/invoice-0013.pdf",
        "Invoice 0013 from Globex, total due 900, due April 11",
    );
    // One assembly: the registry (with scene.preset.apply registered) and
    // the live scene state — the scripted loop below pumps the SAME scene
    // the capability would apply presets to (the D4.2 wiring). The
    // caller-supplied settings store is the instance folders.manage (D2.3)
    // is registered against; the backend shares it via with_settings.
    let assembly = core_bridge::assemble_shell_with_lab(
        search_service,
        settings,
        AuroraScene::new(particles, 42, MotionPolicy::Animated),
        lab_backend,
    );
    let registry = Arc::clone(&assembly.registry);
    let mut backend = CoreBackend::with_settings(
        Arc::clone(&registry),
        Arc::clone(&assembly.planner),
        soryn_core::Principal::new("soryn.shell"),
        Arc::clone(&assembly.settings),
    );
    backend.with_scene_state(Arc::clone(&assembly.scene));
    // D4.1: the backend owns the SAME search instance the assembly
    // registered `vision.ask` against — the save-exchange path needs it.
    backend.with_search(Arc::clone(&assembly.search));
    // D5.3: the notes store rides the same assembly — the scripted
    // session below drives notes through the registry capability.
    backend.with_notes(Arc::clone(&assembly.notes));
    backend.grant_shell_scope();
    // D4.1: the vision round trip below exercises the capability's own
    // typed degradation (no model configured in the scripted session),
    // not the tier gate — a test Pro entitlement is installed the same
    // way the backend tests install theirs. Chat still degrades typed
    // (no model), so the other summary assertions are unaffected.
    soryn_core::install_entitlements(
        &registry,
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "headless-session".to_string(),
            expires_at: None,
        }),
    );
    // The kernel capabilities each require their own `native.<kernel>`
    // scope; the scripted session models the user approving the shell's
    // kernel intents up front (the interactive flow asks per intent).
    for scope in [
        soryn_native::SCAN_TOKENS_CAPABILITY,
        soryn_native::DOT_F32_CAPABILITY,
        soryn_native::CHUNK_HASH_CAPABILITY,
    ] {
        soryn_core::grant_scope(
            &registry,
            backend.principal().clone(),
            soryn_core::Scope::new(scope),
        );
    }

    // The scene loop blocks on `Instant` pacing — keep it off the async
    // runtime's threads. It advances the assembly's shared scene, so a
    // preset applied through the registry mid-session would show in these
    // frames without any extra wiring.
    let scene_state = Arc::clone(&assembly.scene);
    let scene_handle = tokio::task::spawn_blocking(move || {
        let renderer = crate::scene::SceneRenderer::try_new(320, 180);
        let mut scene_loop = SceneLoop::shared(scene_state.scene_handle(), renderer);
        let rendered = scene_loop.renderer().is_some();
        scene_loop
            .run(scene_frames)
            .map_err(|error| error.to_string())?;
        Ok::<bool, String>(rendered)
    });

    let catalog = backend
        .catalog()
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .map(|card| card.name.clone())
        .collect();

    let search = backend
        .search(crate::backend::SearchRequest {
            query: "invoice".to_string(),
            ..Default::default()
        })
        .await
        .map_err(|error| error.to_string())?;

    // D5.2: chat is the real Candle backend now. Without a configured
    // model (the scripted session sets none) it degrades typed — the
    // session records the failure instead of aborting, matching the
    // degradation-is-the-design contract of every other model-backed
    // capability.
    let chat_ok = backend.chat("summarize my scans".to_string()).await.is_ok();

    // D4.1: the ask-about-image round trip, through the same
    // registry-driven path the UI surface uses. The scripted session
    // configures no model, so the answer is a typed failure — the
    // session records it (question → typed answer OR typed failure
    // is the acceptance contract; the stub-chat answer path is
    // covered by the capability's own fixture tests in soryn-ai).
    // The fixture is a real 1×1 PNG, decodable, one byte per JSON
    // entry — the same transport shape the capability's tests use.
    let vision_failure = backend
        .vision_ask(
            Arc::new(FIXTURE_PNG.to_vec()),
            "what is the total due?".to_string(),
        )
        .await
        .err()
        .map(|error| error.to_string());

    // D4.3: the transcription round trip over the SAME
    // registry-driven streaming path the UI surface uses — the file
    // fixture is a real WAV on disk (decodable head of the pipeline;
    // the scripted environment configures no model, so the run
    // degrades typed after the typed gates pass). Draining to the
    // end is the acceptance leg: every event is an Ok typed event or
    // the run's typed failure — denial surfaces before any chunk.
    let fixture_clip = write_fixture_clip().map_err(|error| format!("fixture clip: {error}"))?;
    let transcribe_failure = {
        let mut failure = None;
        let mut stream = backend
            .transcribe_file_streaming(fixture_clip.display().to_string())
            .await
            .map_err(|error| error.to_string())?;
        while let Some(event) = stream.next().await {
            match event {
                Ok(soryn_core::streaming::StreamEvent::Chunk { .. }) => {}
                Ok(soryn_core::streaming::StreamEvent::Failed { message }) => {
                    failure = Some(message);
                    break;
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
                Ok(soryn_core::streaming::StreamEvent::Final { .. }) => {}
            }
        }
        failure
    };

    // Stage-1 integration: a kernel payload produced into a real shm ring,
    // then executed through plan/execute — the plan step carries the
    // mapping name and the kernel consumes the frame in place behind the
    // C ABI (the D4-adopted transport). The other two kernels ride the
    // same execute path over inline bytes.
    let dot_ring = format!(
        "soryn::headless::dot:{}:{}",
        std::process::id(),
        SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let n = 512usize;
    let dot_a: Vec<f32> = (0..n).map(|i| i as f32 * 0.5).collect();
    let dot_b: Vec<f32> = (0..n).map(|i| 2.0 - i as f32 * 0.25).collect();
    let scan_text = b"headless kernels ride the plan and execute path";
    // Hold the ring open for the session: a graceful drop tears the
    // mapping down, so it must outlive the kernel intents that read it.
    let _ring = soryn_native::create_dot_payload_ring(&dot_ring, &dot_a, &dot_b)
        .map_err(|error| format!("kernel ring setup failed: {error}"))?;

    let kernel_dot = kernel_output(
        &backend,
        "run native.dot_f32",
        serde_json::json!({ "ring": dot_ring }),
    )
    .await?;
    let kernel_hash = kernel_output(
        &backend,
        "run native.chunk_hash64",
        serde_json::json!({ "bytes": scan_text.to_vec() }),
    )
    .await?;
    let kernel_tokens = kernel_output(
        &backend,
        "run native.scan_tokens",
        serde_json::json!({ "bytes": scan_text.to_vec() }),
    )
    .await?;

    // D1.2: the interactive path — plan, preview, then run the approved
    // steps through the executor. The preview renders before anything
    // executes; approval is what runs the registry gate per step.
    let preview = backend
        .preview_intent(
            "run search.query on the scans folder".to_string(),
            serde_json::Value::Null,
            backend.principal().clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let preview_steps = preview.steps.len();
    let approved: Vec<soryn_core::PlanStep> = preview
        .steps
        .into_iter()
        .map(|step| soryn_core::PlanStep {
            capability: step.capability,
            input: step.input,
        })
        .collect();
    let report = backend
        .execute_plan(approved, backend.principal().clone())
        .await
        .map_err(|error| error.to_string())?;
    let strip = PlanStrip::from_report(&report);

    // D5.4: the search leg above persisted its query (recording on by
    // default). Read the store-backed history back, seed the in-memory
    // log the way the shell's boot does, and feed the lab
    // usage-timings pipeline through the registry — the loop's lab
    // leg in the same session. A missing lab sidecar degrades typed
    // (recorded as None in the summary, not a session failure): the
    // scripted environment configures no sidecar, the same
    // degradation-is-the-design contract every other optional
    // backend follows here.
    let history = backend
        .search_history()
        .await
        .map_err(|error| error.to_string())?;
    let history_recorded = history.iter().any(|entry| entry.query == "invoice");
    let mut usage = crate::view::usage::UsageLog::new();
    for entry in &history {
        usage.record("search.query", entry.timestamp_ms);
    }
    soryn_core::grant_scope(
        &registry,
        backend.principal().clone(),
        soryn_core::Scope::new(soryn_lab::USAGE_TIMINGS_CAPABILITY),
    );
    let lab_now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let lab_query_events = match backend
        .invoke_capability(
            soryn_lab::USAGE_TIMINGS_CAPABILITY.to_string(),
            usage.request_input(lab_now_ms, 0),
        )
        .await
    {
        Ok(output) => {
            let rows = output["kinds"].as_array().cloned().unwrap_or_default();
            let query_rows = rows
                .iter()
                .filter(|row| row["kind"] == "search.query")
                .count();
            Some(query_rows)
        }
        Err(_) => None,
    };

    let scene_frames_rendered = scene_handle
        .await
        .map_err(|error| format!("scene loop panicked: {error}"))?
        .map_err(|error| format!("scene loop failed: {error}"))?;

    Ok(SessionSummary {
        catalog,
        search_hits: search.hits.len(),
        chat_ok,
        vision_failure,
        transcribe_failure,
        strip,
        scene_frames,
        scene_frames_rendered,
        kernel_dot: kernel_dot["dot"].as_f64().unwrap_or(f64::NAN),
        kernel_hash: kernel_hash["hash"].as_u64().unwrap_or(u64::MAX),
        kernel_tokens: kernel_tokens["count"].as_u64().unwrap_or(0) as usize,
        preview_steps,
        history_recorded,
        lab_query_events,
    })
}

/// Run one kernel intent through plan/execute and return the capability's
/// output. The planner turns the text into a step for the kernel's
/// registry name; the executor's permission check runs first, and the
/// capability call crosses the C ABI. Any interruption is a typed
/// session failure.
async fn kernel_output(
    backend: &CoreBackend,
    text: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let report = backend
        .submit_intent_with_payload(text.to_string(), payload, backend.principal().clone())
        .await
        .map_err(|error| error.to_string())?;
    match report.status {
        soryn_core::RunStatus::Completed => report
            .last_output()
            .cloned()
            .ok_or_else(|| format!("intent '{text}' completed without output")),
        soryn_core::RunStatus::Interrupted { error } => {
            // The status carries the outcome kind; the trace carries the
            // failed step's own message — surface both.
            let detail = report
                .trace
                .iter()
                .rev()
                .find_map(|record| match &record.outcome {
                    soryn_core::StepOutcome::Failed { message } => {
                        Some(format!("failed: {message}"))
                    }
                    soryn_core::StepOutcome::PermissionDenied { missing_scope, .. } => Some(
                        format!("permission denied: missing scope '{missing_scope}'"),
                    ),
                    soryn_core::StepOutcome::TierDenied { required_tier, .. } => Some(format!(
                        "tier denied: this capability requires the {required_tier} tier"
                    )),
                    _ => None,
                })
                .unwrap_or_else(|| "no detail recorded".to_string());
            Err(format!("intent '{text}' interrupted: {error} — {detail}"))
        }
    }
}

/// Fixture image: a real 1×1 PNG (decodable), the same fixture the
/// vision.ask capability tests use — honest about the transport
/// (encoded PNG bytes, one byte per JSON entry).
const FIXTURE_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 248, 207, 80, 15, 0, 3,
    134, 1, 128, 90, 52, 125, 107, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// D4.3 fixture clip: a real 8 kHz mono PCM WAV (the same builder the
/// capability tests use) written under the process's temp dir — a
/// decodable input for the transcription leg's typed gates.
fn write_fixture_clip() -> std::io::Result<std::path::PathBuf> {
    let dir = std::env::temp_dir().join(format!("soryn-d43-headless-{}", std::process::id()));
    let sample_rate = 8_000u32;
    let count = 2 * sample_rate as usize; // 2 s — one chunk
    let samples: Vec<f32> = (0..count)
        .map(|n| std::f32::consts::TAU * 440.0 * n as f32 / sample_rate as f32)
        .collect();
    let mut bytes = Vec::new();
    let data_len = (samples.len() * 2) as u32;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for s in &samples {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("fixture.wav");
    std::fs::write(&path, bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn headless_session_completes_end_to_end() {
        // D5.4: the lab leg runs against a real in-process mock sidecar
        // over the `soryn.lab.v1` gRPC contract (the same double the lab
        // contract tests use) — the session's usage-timings call crosses
        // the actual wire, not a Rust-side shortcut. The settings store
        // points at a private temp file: `SORYN_CONFIG` is process-global
        // and the env-guard tests in the backend suite repoint it while
        // this suite runs in parallel — a shared file there is a lost
        // history record. The mock serves on a UDS, cleaned below.
        let config_dir = tempfile::tempdir().expect("config tempdir");
        let store = Arc::new(
            soryn_core::SettingsStore::open_at(&config_dir.path().join("soryn.toml"))
                .expect("settings store opens at the temp config"),
        );
        let endpoint = soryn_lab::mock::serve_mock(std::time::Duration::from_millis(0)).await;
        let host = soryn_lab::SidecarHost::new(soryn_lab::SidecarConfig::new(endpoint.clone()));
        let summary = run_session_with_lab(
            16,
            3,
            Arc::new(soryn_lab::SidecarLab::new(Arc::new(host))),
            store,
        )
        .await
        .unwrap();
        // Stage-1 registry plus stage-2 (D5/D6): search from soryn-ai,
        // kernels from soryn-native, the model-backed transcribe/vision
        // capabilities behind their unavailable stubs (no model directory
        // configured in the test environment), and the lab analytics
        // pipelines behind their unavailable stub (no lab sidecar
        // configured — same catalog either way). Stage-3 (D1): the fs
        // event capabilities behind their unavailable stub (no fs source
        // configured — same catalog either way).
        // Since D5.2 chat is the real Candle capability (degraded typed
        // here — no model). Stage-4 (D4.2): scene.preset.apply joins
        // the same catalog. D2.3: folders.manage joins it too — the
        // settings surface's folder-scope capability. D5.3:
        // notes.manage joins it as well — the knowledge-notes
        // capability. Stage-2 (D2.4): index.health and
        // index.reindex join it too — the index's own maintenance
        // surface.
        assert_eq!(
            summary.catalog,
            vec![
                "chat.respond",
                soryn_ai::FOLDERS_CAPABILITY,
                soryn_fsevents::EVENTS_CAPABILITY,
                soryn_fsevents::WATCH_START_CAPABILITY,
                soryn_fsevents::WATCH_STOP_CAPABILITY,
                soryn_ai::INDEX_HEALTH_CAPABILITY,
                soryn_ai::INDEX_REINDEX_CAPABILITY,
                soryn_lab::DETECT_ANOMALIES_CAPABILITY,
                soryn_lab::RANK_CAPABILITY,
                soryn_lab::USAGE_ANALYTICS_CAPABILITY,
                soryn_lab::USAGE_TIMINGS_CAPABILITY,
                soryn_native::CHUNK_HASH_CAPABILITY,
                soryn_native::DOT_F32_CAPABILITY,
                soryn_native::SCAN_TOKENS_CAPABILITY,
                soryn_ai::NOTES_CAPABILITY,
                crate::backend::scene_bridge::SCENE_PRESET_APPLY_CAPABILITY,
                "search.query",
                soryn_ai::TRANSCRIBE_CAPABILITY,
                soryn_ai::TRANSCRIBE_FILE_CAPABILITY,
                soryn_ai::VISION_ASK_CAPABILITY,
                soryn_ai::VISION_EMBED_CAPABILITY,
                soryn_ai::VISION_OCR_CAPABILITY,
            ]
        );
        // D4.1: the ask-about-image round trip degraded typed — no
        // model is configured in the scripted environment, and the
        // capability's contract says a typed failure, never a panic
        // or a canned answer.
        let vision_failure = summary
            .vision_failure
            .as_ref()
            .expect("typed failure recorded");
        assert!(
            vision_failure.contains("vision.ask"),
            "the failure names the capability: {vision_failure}"
        );
        // D4.3: the transcription round trip degraded typed — the
        // fixture clip is real and decodable, the typed gates (scope,
        // tier, path) pass in this session, so the failure is the
        // model-load step, named by the capability: the same
        // question → typed answer OR typed failure contract.
        let transcribe_failure = summary
            .transcribe_failure
            .as_ref()
            .expect("typed transcription failure recorded");
        assert!(
            transcribe_failure.contains("transcribe"),
            "the failure names the capability: {transcribe_failure}"
        );
        // Both seeded invoices contain "invoice"; BM25 is lexical —
        // no stemming — so the query uses the singular form.
        assert_eq!(summary.search_hits, 2);
        // D5.2: no chat model is configured in the test environment, so
        // the real capability degrades typed and the session reports the
        // degradation — never a canned reply.
        assert!(!summary.chat_ok);
        assert_eq!(summary.strip.steps.len(), 1);
        assert_eq!(
            summary.strip.status,
            crate::view::plan_strip::StripStatus::Completed
        );
        // Frames always ticked; rendering depends on adapter availability.
        assert_eq!(summary.scene_frames, 3);

        // D1.2: the final intent went through preview → approve — the
        // preview showed exactly the plan's one step, then the approved
        // run produced the same completed strip.
        assert_eq!(summary.preview_steps, 1);

        // Stage-1 integration: the kernel results from the session match
        // the direct kernel calls on the same inputs — the full path
        // (plan → execute → registry → C ABI → kernel, ring for dot_f32)
        // is bitwise-faithful to calling the kernel directly.
        let n = 512usize;
        let dot_a: Vec<f32> = (0..n).map(|i| i as f32 * 0.5).collect();
        let dot_b: Vec<f32> = (0..n).map(|i| 2.0 - i as f32 * 0.25).collect();
        let scan_text = b"headless kernels ride the plan and execute path";
        assert_eq!(
            summary.kernel_dot,
            soryn_native::dot_f32(&dot_a, &dot_b) as f64
        );
        assert_eq!(summary.kernel_hash, soryn_native::chunk_hash64(scan_text));
        assert_eq!(summary.kernel_tokens, 8);

        // D5.4: the search leg's query persisted to the settings store
        // and the lab usage-timings leg received it over the gRPC
        // sidecar contract — the analytics loop's headless record.
        // `Some(1)`: one `search.query` row for the one recorded query,
        // served by the in-process mock sidecar over the real wire.
        assert!(summary.history_recorded, "the search query persisted");
        assert_eq!(
            summary.lab_query_events,
            Some(1),
            "the lab pipeline received the query event"
        );

        // The mock serves on a UDS — clean it up like the lab contract
        // tests do (a leaked socket path is a next-run hazard).
        if let soryn_lab::SidecarEndpoint::UnixSocket(path) = endpoint {
            let _ = std::fs::remove_file(path);
        }
    }
}
