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
}

/// Drive one scripted session: catalog → search → chat → intent, with the
/// scene loop ticking alongside. Returns the summary or a typed failure.
pub async fn run_session(particles: usize, scene_frames: usize) -> Result<SessionSummary, String> {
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
    // assembly's settings store is the instance folders.manage (D2.3) is
    // registered against; the backend shares it via with_settings.
    let assembly = core_bridge::assemble_shell(
        search_service,
        Arc::new(
            soryn_core::SettingsStore::open().expect("soryn.toml [settings] section must parse"),
        ),
        AuroraScene::new(particles, 42, MotionPolicy::Animated),
    );
    let registry = Arc::clone(&assembly.registry);
    let mut backend = CoreBackend::with_settings(
        Arc::clone(&registry),
        Arc::clone(&assembly.planner),
        soryn_core::Principal::new("soryn.shell"),
        Arc::clone(&assembly.settings),
    );
    backend.with_scene_state(Arc::clone(&assembly.scene));
    backend.grant_shell_scope();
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

    let scene_frames_rendered = scene_handle
        .await
        .map_err(|error| format!("scene loop panicked: {error}"))?
        .map_err(|error| format!("scene loop failed: {error}"))?;

    Ok(SessionSummary {
        catalog,
        search_hits: search.hits.len(),
        chat_ok,
        strip,
        scene_frames,
        scene_frames_rendered,
        kernel_dot: kernel_dot["dot"].as_f64().unwrap_or(f64::NAN),
        kernel_hash: kernel_hash["hash"].as_u64().unwrap_or(u64::MAX),
        kernel_tokens: kernel_tokens["count"].as_u64().unwrap_or(0) as usize,
        preview_steps,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn headless_session_completes_end_to_end() {
        let summary = run_session(16, 3).await.unwrap();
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
        // settings surface's folder-scope capability. Stage-2 (D2.4):
        // index.health and index.reindex join it too — the index's own
        // maintenance surface.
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
                crate::backend::scene_bridge::SCENE_PRESET_APPLY_CAPABILITY,
                "search.query",
                soryn_ai::TRANSCRIBE_CAPABILITY,
                soryn_ai::VISION_EMBED_CAPABILITY,
                soryn_ai::VISION_OCR_CAPABILITY,
            ]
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
    }
}
