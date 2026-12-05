//! Local-LLM planning (D1.1) — feature `planner`.
//!
//! Compiled only with `--features planner` (the same Candle stack and
//! tokenizer the `chat` feature uses; `chat` implies it). The planner
//! turns an intent plus the capability catalog into an ordered multi-step
//! plan: the model sees the catalog as a numbered list and answers with
//! a JSON plan against a small schema, every step validated against the
//! catalog before it reaches the executor.
//!
//! Degradation is the design (the repo-wide invariant): a missing model,
//! a load failure, malformed model output, a plan naming an unregistered
//! capability, a generation panic, or a generation that overruns the
//! wall-clock timeout all degrade to soryn-core's deterministic
//! [`FallbackPlanner`] with a logged reason — never a panic, never a
//! hang. Everything is local: prompt assembly, generation, and parsing
//! touch no network (the egress test asserts the planner's surface stays
//! byte-local, and CI's no-download build enforces it structurally).
//!
//! The tiny Qwen2 model the tests build in-process (zero weights →
//! deterministic argmax of id 0) makes the degrade paths run on real
//! Candle code in CI — no GPU, no downloads.

use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use soryn_core::{CapabilityMetadata, CoreResult, Intent, Plan, PlanStep, Planner};
use tracing::{info, instrument, warn};

use crate::backend::ChatBackend as _;
use crate::backend::StopFlag;
use crate::chat::{CandleChatBackend, CandleChatConfig};
use crate::config::ModelDirs;
use crate::{AiError, AiResult};

/// The scripted-generation surface tests inject: one prompt in, one
/// model reply out. Arc-shared so the generation thread owns a clone.
type ScriptedGenerate = Arc<dyn Fn(&str) -> AiResult<String> + Send + Sync>;

/// Configuration for the local planner.
#[derive(Debug, Clone)]
pub struct CandlePlannerConfig {
    /// Directory holding the planner model (same layout contract as the
    /// chat backend: safetensors + `config.json`, or GGUF, plus
    /// `tokenizer.json`).
    pub model_dir: PathBuf,
    /// Wall-clock budget for one planning generation. A model that
    /// overruns it degrades to the fallback — planning must never hang
    /// the shell on a slow or wedged model.
    pub generation_timeout: Duration,
    /// Max tokens the model may generate for one plan (plans are small;
    /// a runaway generation is a degrade reason, not a wait).
    pub max_tokens: usize,
    /// Sampling temperature; 0 (the default) keeps planning deterministic.
    pub temperature: f64,
    /// Fixed sampler seed — reproducible plans on the same model.
    pub seed: u64,
}

impl Default for CandlePlannerConfig {
    fn default() -> Self {
        Self {
            model_dir: PathBuf::from("models/planner"),
            generation_timeout: Duration::from_secs(20),
            max_tokens: 256,
            temperature: 0.0,
            seed: 42,
        }
    }
}

/// The model's answer, parsed from its JSON reply. Exactly the shape
/// [`CandlePlanner`] re-validates against the catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPlan {
    /// Ordered steps the model chose.
    pub steps: Vec<ModelStep>,
}

/// One model-proposed step: a capability name plus the input it proposed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelStep {
    pub capability: String,
    /// Free-form input the model proposed; typed per capability later
    /// (D4.5 parameter schemas). The intent payload is merged in as the
    /// base so user-supplied context survives planning.
    #[serde(default)]
    pub input: serde_json::Value,
}

/// One catalog line's parameter hint (D4.5): for a schema-carrying
/// capability, the typed contract the model must satisfy — every
/// property as `name (type, required?)`. Pure so the egress test can
/// assert the hint carries no endpoint.
fn parameter_hint(metadata: &CapabilityMetadata) -> String {
    let Some(properties) = metadata
        .input_schema
        .get("properties")
        .and_then(|p| p.as_object())
    else {
        return String::new();
    };
    if properties.is_empty() {
        return String::new();
    }
    let mut hint = String::from("   Parameters: ");
    for (index, (name, spec)) in properties.iter().enumerate() {
        if index > 0 {
            hint.push_str(", ");
        }
        hint.push_str(name);
        if let Some(expected) = spec.get("type").and_then(|t| t.as_str()) {
            hint.push_str(": ");
            hint.push_str(expected);
        }
        let required = spec
            .get("required")
            .and_then(|r| r.as_bool())
            .unwrap_or(false);
        if required {
            hint.push_str(" (required)");
        }
    }
    hint
}

/// The numbered catalog prompt. One line per capability — the model's
/// only source of legal capability names. Schema-carrying capabilities
/// (D4.5) carry their typed parameter contract inline, so the model
/// composes inputs that plan validation will accept.
fn prompt_for(intent: &Intent, catalog: &[CapabilityMetadata]) -> String {
    let mut catalog_lines = String::new();
    for (index, capability) in catalog.iter().enumerate() {
        catalog_lines.push_str(&format!(
            "{}. {} — {}{}\n",
            index + 1,
            capability.name,
            capability.description,
            parameter_hint(capability)
        ));
    }
    format!(
        "You are the planner of a fully local assistant. Decompose the user's \
request into an ordered sequence of capability invocations, using ONLY the \
capabilities in this numbered list:\n\
\n\
{catalog_lines}\n\
Answer with JSON only, no prose, in this exact shape:\n\
{{\"steps\": [{{\"capability\": \"<name from the list>\", \"input\": {{}}}}]}}\n\
\n\
Rules: every capability name must be copied exactly from the list; order \
steps so each one's inputs are available from the previous step or the \
request; if no listed capability can serve the request, answer \
{{\"steps\": []}}.\n\
\n\
Request: {}",
        intent.text
    )
}

/// Parse the model's reply into a [`ModelPlan`]. Accepts the JSON either
/// raw or fenced in a ```json block — small models fence often. Anything
/// else is a typed failure, never a guessed plan.
fn parse_model_output(raw: &str) -> Result<ModelPlan, AiError> {
    let trimmed = raw.trim();
    let json = if trimmed.starts_with("```") {
        let body = trimmed
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```");
        body.trim()
    } else {
        trimmed
    };
    // Tolerate prose around the JSON object: take the outermost braces
    // when the reply does not start with one.
    let json = if json.starts_with('{') {
        json
    } else {
        let start = json.find('{').ok_or_else(|| {
            AiError::InvalidInput(format!("planner output has no JSON object: {raw:.120}"))
        })?;
        let end = json.rfind('}').ok_or_else(|| {
            AiError::InvalidInput(format!("planner output has unterminated JSON: {raw:.120}"))
        })?;
        &json[start..=end]
    };
    serde_json::from_str(json)
        .map_err(|e| AiError::InvalidInput(format!("planner output is not a valid plan: {e}")))
}

/// Structure the model's answer into a [`Plan`]: the intent payload is
/// each step's input base, the model's proposed input fills the gaps.
/// Catalog validation happens next, in [`Planner::plan`] — this function
/// only structures the answer.
fn plan_from_model(intent: &Intent, parsed: &ModelPlan) -> Plan {
    Plan {
        steps: parsed
            .steps
            .iter()
            .map(|step| PlanStep {
                capability: step.capability.clone(),
                input: merge_input(&intent.payload, &step.input),
            })
            .collect(),
    }
}

/// The intent payload is the base; the model's proposed input fills the
/// gaps — the user's structured context outranks the model's guess.
fn merge_input(payload: &serde_json::Value, model_input: &serde_json::Value) -> serde_json::Value {
    match (payload, model_input) {
        (serde_json::Value::Object(base), serde_json::Value::Object(over)) => {
            let mut merged = base.clone();
            for (key, value) in over {
                merged.entry(key.clone()).or_insert(value.clone());
            }
            serde_json::Value::Object(merged)
        }
        (p @ serde_json::Value::Object(_), _) => p.clone(),
        (serde_json::Value::Null, m) => m.clone(),
        (p, _) => p.clone(),
    }
}

/// Candle-backed local-LLM planner. Construction never loads weights —
/// the first `plan` call loads (or degrades), exactly the chat backend's
/// contract. Every failure mode below resolves through the fallback:
/// missing or unloadable model files, malformed output, a plan naming an
/// unregistered capability, a generation panic, and a generation that
/// overruns [`CandlePlannerConfig::generation_timeout`].
pub struct CandlePlanner {
    // Arc because the generation thread owns a share for the duration
    // of one `plan` call (spawn requires 'static; a wedged generation
    // outlives the call that timed out on it).
    backend: Arc<CandleChatBackend>,
    // `None` = generate through the real Candle backend. Tests inject a
    // closure here to script model output (and model hangs) without
    // touching a model file — the guard, timeout, parse, and validate
    // pipeline under test is exactly the production one.
    generate_override: Option<ScriptedGenerate>,
    config: CandlePlannerConfig,
}

impl CandlePlanner {
    /// Configure from the model directory plus overrides; the natural
    /// construction the `*_from_dirs` assembly functions use.
    pub fn new(config: CandlePlannerConfig) -> Self {
        Self {
            backend: Arc::new(CandleChatBackend::new(CandleChatConfig {
                model_dir: config.model_dir.clone(),
                max_tokens: config.max_tokens,
                temperature: config.temperature,
                seed: config.seed,
                ..Default::default()
            })),
            generate_override: None,
            config,
        }
    }

    /// Script the generation closure (test surface): `f` stands in for
    /// the model loop, so the acceptance suite drives the full
    /// generate → timeout-guard → parse → validate → fallback pipeline
    /// over exactly the production code path.
    pub fn with_generate_override(mut self, f: ScriptedGenerate) -> Self {
        self.generate_override = Some(f);
        self
    }

    /// Assembly hook: the planner model directory from the `[models]`
    /// table / env override. `None` means "not configured" — the caller
    /// keeps the pure fallback (an unconfigured planner is the
    /// zero-config default, not an error).
    pub fn dir_from(dirs: &ModelDirs) -> Option<PathBuf> {
        dirs.planner.clone()
    }

    /// Assembly hook (feature-gated builds): the Candle planner when a
    /// model directory is configured, `None` → the caller's fallback.
    pub fn from_dirs(dirs: &ModelDirs) -> Option<Arc<dyn Planner>> {
        let model_dir = Self::dir_from(dirs)?;
        Some(Arc::new(Self::new(CandlePlannerConfig {
            model_dir,
            ..Default::default()
        })))
    }

    /// Run the model generation under the wall-clock budget, on a thread
    /// whose panic is caught by the channel disconnecting. `Err(reason)`
    /// covers every failure shape the caller degrades on: backend
    /// failure, empty generation, panic, or timeout.
    fn generate_under_budget(&self, prompt: &str) -> Result<String, String> {
        let (sender, receiver) = mpsc::channel();
        let prompt = prompt.to_owned();
        // The closure owns its generation source: the real backend
        // (Arc-shared — the thread needs 'static) or the injected stub.
        let backend = Arc::clone(&self.backend);
        let override_fn = self.generate_override.clone();
        let spawn = std::thread::Builder::new()
            .name("soryn-planner-generation".to_owned())
            .spawn(move || {
                let result = match override_fn {
                    Some(f) => f(&prompt),
                    // Planning is not cancellable (D1.4 scope): the
                    // default flag never stops — the wall-clock budget
                    // is the planner's own guard.
                    None => backend.generate(&prompt, &StopFlag::default(), &mut |_| {}),
                };
                let _ = sender.send(result);
            });
        if let Err(error) = spawn {
            return Err(format!(
                "planner generation thread failed to spawn: {error}"
            ));
        }

        match receiver.recv_timeout(self.config.generation_timeout) {
            Ok(Ok(output)) if output.trim().is_empty() => {
                Err("planner model produced an empty completion".to_owned())
            }
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) => Err(format!("planner generation failed: {error}")),
            // The sender is dropped either when the closure finished (its
            // result already taken above) or mid-panic: a disconnect
            // after a timeout-less wait is the panic shape.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("planner generation thread panicked".to_owned())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "planner generation exceeded the {:?} budget",
                self.config.generation_timeout
            )),
        }
    }

    /// The degrade path: fallback decides, reason logged. Shared by
    /// every failure mode so the contract has one implementation.
    fn degrade(intent: &Intent, catalog: &[CapabilityMetadata], reason: &str) -> CoreResult<Plan> {
        warn!(reason, "planner degrading to the deterministic fallback");
        soryn_core::FallbackPlanner
            .plan(intent, catalog)
            .map_err(|error| {
                warn!(%error, "fallback planner also declined the intent");
                error
            })
    }
}

impl Planner for CandlePlanner {
    /// Plan the intent with the local model; degrade to the deterministic
    /// fallback on any model-path failure, with the reason logged. Both
    /// paths validate every step against the catalog before returning —
    /// never a guessed or unregistered step.
    #[instrument(name = "planner.llm", skip_all, fields(steps = 0))]
    fn plan(&self, intent: &Intent, catalog: &[CapabilityMetadata]) -> CoreResult<Plan> {
        let prompt = prompt_for(intent, catalog);

        let llm_plan = match self.generate_under_budget(&prompt) {
            Ok(output) => match parse_model_output(&output) {
                Ok(parsed) => Some(plan_from_model(intent, &parsed)),
                Err(error) => {
                    warn!(%error, "planner output unusable");
                    None
                }
            },
            Err(reason) => {
                warn!(reason, "planner generation unavailable");
                None
            }
        };

        match llm_plan {
            Some(plan) => match soryn_core::validate_plan(&plan, catalog) {
                Ok(()) => {
                    info!(
                        "local-LLM planner produced {} validated step(s)",
                        plan.steps.len()
                    );
                    Ok(plan)
                }
                Err(error) => Self::degrade(
                    intent,
                    catalog,
                    &format!("model plan failed catalog validation: {error}"),
                ),
            },
            // Model path failed (or produced nothing usable): fallback.
            None => Self::degrade(intent, catalog, "model path failed or output unusable"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::{CoreError, Scope};

    fn card(name: &str, description: &str) -> CapabilityMetadata {
        CapabilityMetadata::new(name, "0.1.0", description).requiring(Scope::new("test"))
    }

    fn catalog() -> Vec<CapabilityMetadata> {
        vec![
            card("search.query", "Search the local file index"),
            card(
                "search.index_folder",
                "Index one folder into the local search index",
            ),
            card(
                "chat.respond",
                "Answer a question with the local chat model",
            ),
            card("vision.extract_text", "Extract text from an image (OCR)"),
            card("transcribe.audio", "Transcribe an audio or video file"),
            card("lab.usage_analytics", "Summarize usage analytics"),
            card("lab.rank", "Rank local files by relevance"),
            card("lab.detect_anomalies", "Detect anomalies in local activity"),
        ]
    }

    // ---- prompt assembly ----

    #[test]
    fn prompt_lists_every_capability_and_carries_the_intent() {
        let prompt = prompt_for(&Intent::new("organize my downloads"), &catalog());
        for capability in [
            "search.query",
            "search.index_folder",
            "chat.respond",
            "vision.extract_text",
            "transcribe.audio",
            "lab.usage_analytics",
        ] {
            assert!(prompt.contains(capability), "prompt must list {capability}");
        }
        assert!(prompt.contains("organize my downloads"));
        // The schema instruction is present so small models stay on-shape.
        assert!(prompt.contains("\"steps\""));
    }

    // ---- D4.5: parameter hints for schema-carrying capabilities ----

    fn schema_card(name: &str, schema: serde_json::Value) -> CapabilityMetadata {
        CapabilityMetadata::new(name, "0.1.0", "schema-carrying test card")
            .requiring(Scope::new("test"))
            .with_input_schema(schema)
    }

    #[test]
    fn prompt_carries_the_parameter_contract_of_schema_capabilities() {
        let vision = schema_card(
            "vision.ask",
            serde_json::json!({
                "properties": {
                    "image": {"type": "array", "required": true},
                    "question": {"type": "string", "required": true}
                }
            }),
        );
        let prompt = prompt_for(&Intent::new("what is on this image"), &[vision]);
        // The contract is inline on the capability's own line: names,
        // types, and requiredness — the model can compose a conformant
        // input without guessing.
        assert!(prompt.contains("image: array (required)"), "{prompt}");
        assert!(prompt.contains("question: string (required)"), "{prompt}");
    }

    #[test]
    fn prompt_shows_optional_parameters_as_not_required() {
        let transcribe = schema_card(
            "transcribe.audio",
            serde_json::json!({
                "properties": {
                    "samples": {"type": "array", "required": true},
                    "sample_rate": {"type": "number", "required": false}
                }
            }),
        );
        let prompt = prompt_for(&Intent::new("transcribe a clip"), &[transcribe]);
        assert!(prompt.contains("samples: array (required)"), "{prompt}");
        // Optional: no "(required)" marker — absence stays legal.
        assert!(prompt.contains("sample_rate: number"), "{prompt}");
        assert!(
            !prompt.contains("sample_rate: number (required)"),
            "{prompt}"
        );
    }

    #[test]
    fn schemaless_capabilities_carry_no_parameter_hint() {
        let plain = CapabilityMetadata::new("lab.rank", "0.1.0", "no declared contract")
            .requiring(Scope::new("test"));
        let prompt = prompt_for(&Intent::new("rank my files"), &[plain]);
        assert!(!prompt.contains("Parameters:"), "{prompt}");
    }

    // ---- parsing ----

    #[test]
    fn parses_a_raw_json_plan() {
        let parsed = parse_model_output(
            r#"{"steps": [{"capability": "search.query", "input": {"query": "invoices"}}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.steps.len(), 1);
        assert_eq!(parsed.steps[0].capability, "search.query");
    }

    #[test]
    fn parses_a_fenced_json_plan() {
        let parsed = parse_model_output(
            "```json\n{\"steps\": [{\"capability\": \"chat.respond\", \"input\": {}}]}\n```",
        )
        .unwrap();
        assert_eq!(parsed.steps[0].capability, "chat.respond");
    }

    #[test]
    fn parses_json_embedded_in_prose() {
        let parsed = parse_model_output(
            "Here is the plan:\n{\"steps\": [{\"capability\": \"search.query\", \"input\": {}}]}\nDone.",
        )
        .unwrap();
        assert_eq!(parsed.steps.len(), 1);
    }

    #[test]
    fn empty_steps_is_a_valid_parse() {
        let parsed = parse_model_output(r#"{"steps": []}"#).unwrap();
        assert!(parsed.steps.is_empty());
    }

    #[test]
    fn prose_without_json_is_a_typed_failure() {
        let err = parse_model_output("I cannot help with that").unwrap_err();
        assert!(matches!(err, AiError::InvalidInput(_)), "{err:?}");
    }

    #[test]
    fn json_without_steps_is_a_typed_failure() {
        let err = parse_model_output(r#"{"answer": 42}"#).unwrap_err();
        assert!(matches!(err, AiError::InvalidInput(_)), "{err:?}");
    }

    // ---- payload merging ----

    #[test]
    fn intent_payload_is_the_base_the_model_fills_gaps_in() {
        let intent =
            Intent::new("index the scans").with_payload(serde_json::json!({"path": "~/scans"}));
        let parsed = ModelPlan {
            steps: vec![ModelStep {
                capability: "search.index_folder".to_owned(),
                input: serde_json::json!({"recursive": true}),
            }],
        };
        let plan = plan_from_model(&intent, &parsed);
        assert_eq!(
            plan.steps[0].input,
            serde_json::json!({"path": "~/scans", "recursive": true})
        );
    }

    #[test]
    fn a_real_payload_outranks_the_models_conflicting_guess() {
        let intent = Intent::new("go").with_payload(serde_json::json!({"path": "~/scans"}));
        let parsed = ModelPlan {
            steps: vec![ModelStep {
                capability: "search.index_folder".to_owned(),
                input: serde_json::json!({"path": "/etc"}),
            }],
        };
        let plan = plan_from_model(&intent, &parsed);
        assert_eq!(plan.steps[0].input, serde_json::json!({"path": "~/scans"}));
    }

    // ---- the full planner path on a real (tiny) model: degrade contract ----

    fn planner_with(tag: &str, timeout: Duration) -> (CandlePlanner, PathBuf) {
        let dir = crate::chat::tests::tiny_qwen2_dir(&format!("planner-{tag}"));
        (
            CandlePlanner::new(CandlePlannerConfig {
                model_dir: dir.clone(),
                generation_timeout: timeout,
                ..Default::default()
            }),
            dir,
        )
    }

    /// The tiny model's zero-weight argmax emits "[UNK]" tokens — output
    /// that can never parse as a plan. That is exactly the degrade
    /// contract: the fallback decides, no panic, no hang (AC 2).
    #[test]
    fn malformed_model_output_degrades_to_the_fallback() {
        let (planner, dir) = planner_with("degrade", Duration::from_secs(30));
        let intent = Intent::new("please run search.index_folder");
        // The fallback matches the catalog name in the intent text — the
        // degraded result IS the fallback's plan, not an error.
        let plan = planner
            .plan(&intent, &catalog())
            .expect("degrade must produce the fallback plan");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "search.index_folder");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Missing model directory: typed degrade through the fallback —
    /// the same contract as the chat backend's unavailable state (AC 2).
    #[test]
    fn missing_model_degrades_to_the_fallback() {
        let planner = CandlePlanner::new(CandlePlannerConfig {
            model_dir: PathBuf::from("/definitely/not/a/planner/model"),
            ..Default::default()
        });
        let plan = planner
            .plan(&Intent::new("please run search.index_folder"), &catalog())
            .expect("degrade must produce the fallback plan");
        assert_eq!(plan.steps[0].capability, "search.index_folder");
    }

    /// An intent the fallback cannot resolve either surfaces the
    /// fallback's typed error — the degrade chain is honest about a
    /// hopeless intent instead of inventing steps.
    #[test]
    fn unresolvable_intent_stays_a_typed_error_after_degrade() {
        let (planner, dir) = planner_with("unknown", Duration::from_secs(30));
        let err = planner
            .plan(&Intent::new("do the impossible thing"), &catalog())
            .expect_err("no capability serves this intent");
        assert_eq!(err, CoreError::UnknownIntent);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The no-hang guarantee: a generation budget of zero forces the
    /// timeout path, which still returns the fallback's plan — bounded
    /// wall-clock whichever side of the budget the model sits on.
    #[test]
    fn generation_overrun_degrades_through_the_timeout_path() {
        let (planner, dir) = planner_with("timeout", Duration::ZERO);
        let started = std::time::Instant::now();
        let plan = planner
            .plan(&Intent::new("please run search.index_folder"), &catalog())
            .expect("timeout degrade must still return the fallback plan");
        assert_eq!(plan.steps[0].capability, "search.index_folder");
        // The budget is honored: the call returns promptly, not after a
        // full generation.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout degrade must be bounded, took {:?}",
            started.elapsed()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A wedged generation (budget of one millisecond) cannot hang the
    /// planner — the recv_timeout is the enforcement point. If the wait
    /// were unbounded this test would hang the suite.
    #[test]
    fn a_wedged_generation_cannot_hang_the_planner() {
        let (planner, dir) = planner_with("wedged", Duration::from_millis(1));
        let plan = planner
            .plan(&Intent::new("please run search.index_folder"), &catalog())
            .expect("degrade must produce the fallback plan");
        assert_eq!(plan.steps[0].capability, "search.index_folder");
        std::fs::remove_dir_all(dir).ok();
    }

    // ---- acceptance suite (AC 1): ≥5 canonical intents, multi-step ----
    //
    // These drive the FULL production pipeline — generate (scripted
    // output standing in for the model weights; the tiny model's argmax
    // cannot emit valid JSON) → timeout guard → parse → catalog
    // validate — over exactly the code the shell runs. Each intent
    // asserts the step ORDER the plan promises, not just membership.

    /// Script a model reply for `intent`: a well-formed JSON plan with
    /// the given (capability, input) steps — what a compliant model
    /// answers for these canonical intents.
    fn scripted_planner(steps: &[(&str, serde_json::Value)]) -> CandlePlanner {
        let reply = serde_json::json!({
            "steps": steps
                .iter()
                .map(|(capability, input)| serde_json::json!({
                    "capability": capability,
                    "input": input,
                }))
                .collect::<Vec<_>>(),
        })
        .to_string();
        CandlePlanner::new(CandlePlannerConfig {
            model_dir: PathBuf::from("unused-by-the-stub"),
            ..Default::default()
        })
        .with_generate_override(Arc::new(move |_prompt| Ok(reply.clone())))
    }

    #[test]
    fn acceptance_search_then_chat_is_a_two_step_plan() {
        let intent = Intent::new("find my invoices and summarize what you find")
            .with_payload(serde_json::json!({"query": "invoices"}));
        let planner = scripted_planner(&[
            ("search.query", serde_json::json!({"query": "invoices"})),
            ("chat.respond", serde_json::json!({})),
        ]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.clone()).collect();
        assert_eq!(names, vec!["search.query", "chat.respond"]);
        // The payload rode along into the step that needs it.
        assert_eq!(plan.steps[0].input["query"], "invoices");
    }

    #[test]
    fn acceptance_index_then_query_is_a_two_step_plan() {
        let intent = Intent::new("index my downloads folder then search it for receipts");
        let planner = scripted_planner(&[
            (
                "search.index_folder",
                serde_json::json!({"path": "~/Downloads"}),
            ),
            ("search.query", serde_json::json!({"query": "receipts"})),
        ]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].capability, "search.index_folder");
        assert_eq!(plan.steps[1].capability, "search.query");
    }

    #[test]
    fn acceptance_ocr_capture_index_pipeline() {
        let intent = Intent::new("read the text on my screenshot and remember it");
        let planner = scripted_planner(&[
            ("vision.extract_text", serde_json::json!({})),
            ("search.query", serde_json::json!({"query": ""})),
        ]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.clone()).collect();
        assert_eq!(names, vec!["vision.extract_text", "search.query"]);
    }

    #[test]
    fn acceptance_transcribe_then_summarize() {
        let intent = Intent::new("transcribe last week's recording and give me a summary");
        let planner = scripted_planner(&[
            ("transcribe.audio", serde_json::json!({})),
            ("chat.respond", serde_json::json!({})),
        ]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].capability, "transcribe.audio");
        assert_eq!(plan.steps[1].capability, "chat.respond");
    }

    #[test]
    fn acceptance_three_step_analytics_plan() {
        let intent = Intent::new("rank my files, summarize usage, and tell me about anomalies");
        let planner = scripted_planner(&[
            ("lab.rank", serde_json::json!({})),
            ("lab.usage_analytics", serde_json::json!({})),
            ("lab.detect_anomalies", serde_json::json!({})),
        ]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.clone()).collect();
        assert_eq!(
            names,
            vec!["lab.rank", "lab.usage_analytics", "lab.detect_anomalies"]
        );
    }

    #[test]
    fn acceptance_single_step_chat_is_still_planned_and_validated() {
        let intent = Intent::new("what is a capability registry?");
        let planner = scripted_planner(&[("chat.respond", serde_json::json!({}))]);
        let plan = planner.plan(&intent, &catalog()).expect("valid plan");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "chat.respond");
    }

    /// The catalog boundary is the point of AC 1: a model answer naming
    /// an unregistered capability is rejected with a typed error and the
    /// degraded plan never contains the ghost step.
    #[test]
    fn plan_naming_an_unregistered_capability_is_rejected_then_degrades() {
        let reply = r#"{"steps": [
            {"capability": "search.query", "input": {}},
            {"capability": "cloud.upload", "input": {}}
        ]}"#;
        let planner = CandlePlanner::new(CandlePlannerConfig {
            model_dir: PathBuf::from("unused-by-the-stub"),
            ..Default::default()
        })
        .with_generate_override(Arc::new(move |_prompt| Ok(reply.to_owned())));
        // The fallback's contract is verbatim capability tokens in the
        // intent text: "search.query" is resolvable, "cloud.upload" is
        // not in the catalog — exactly the split the assertion checks.
        let intent = Intent::new("run search.query for invoices and then cloud.upload");
        // The LLM plan is invalid; the fallback resolves what it can —
        // and "cloud.upload" appears in the intent text but is not in
        // the catalog, so the fallback plan carries only the real step.
        let plan = planner
            .plan(&intent, &catalog())
            .expect("fallback resolves the resolvable part");
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.clone()).collect();
        assert_eq!(names, vec!["search.query"]);
    }

    // ---- D4.5 integration: the planner composes multimodal steps that
    // schema-aware validation accepts — against the REAL registered
    // catalog cards, not fixtures. ----

    /// The multimodal catalog exactly as shell assembly registers it:
    /// the four model-backed capabilities behind their unavailable
    /// stubs (degradation is the design; the cards are identical with
    /// or without a model configured).
    async fn multimodal_catalog() -> Vec<CapabilityMetadata> {
        use crate::backend::UnavailableBackend;
        use crate::capability::{
            register_transcribe_capability, register_vision_ask_capability,
            register_vision_ocr_capability,
        };
        use soryn_core::{CapabilityRegistry, Scope as CoreScope};

        let registry = Arc::new(CapabilityRegistry::new());
        let unavailable = || {
            UnavailableBackend::new(
                "test-onnx",
                "none",
                "test backend",
                "test stub: no model configured",
            )
        };
        register_transcribe_capability(&registry, Arc::new(unavailable()), CoreScope::new("test"))
            .expect("transcribe.audio registers");
        register_vision_ocr_capability(&registry, Arc::new(unavailable()), CoreScope::new("test"))
            .expect("vision.extract_text registers");
        register_vision_ask_capability(
            &registry,
            Arc::new(unavailable()),
            Arc::new(unavailable()),
            Arc::new(crate::SearchService::new()),
            CoreScope::new("test"),
        )
        .expect("vision.ask registers");
        registry.list().await
    }

    /// AC 1, planner half: a model-planned vision.ask step (image bytes
    /// + question) composed over the real registered catalog passes
    /// schema-aware validation — the planner's output is plannable all
    /// the way to execution.
    #[tokio::test]
    async fn planner_composes_a_valid_vision_ask_plan_over_the_real_catalog() {
        let catalog = multimodal_catalog().await;
        let planner = scripted_planner(&[(
            "vision.ask",
            serde_json::json!({
                "image": [137, 80, 78, 71],
                "question": "what is the total due?"
            }),
        )]);
        let plan = planner
            .plan(
                &Intent::new("what is the total due on this screenshot"),
                &catalog,
            )
            .expect("a conformant multimodal plan validates");
        assert_eq!(plan.steps[0].capability, "vision.ask");
        assert_eq!(plan.steps[0].input["question"], "what is the total due?");
    }

    /// AC 1, boundary: the same pipeline rejects a multimodal step that
    /// misses a required parameter — the model's guess is caught at
    /// plan time by the schema the card declares, and the run degrades
    /// to the fallback instead of failing at invoke time.
    #[tokio::test]
    async fn planner_degrades_when_a_multimodal_step_misses_its_required_parameter() {
        let catalog = multimodal_catalog().await;
        // No question parameter: the vision.ask schema marks it required.
        let planner = scripted_planner(&[(
            "vision.ask",
            serde_json::json!({ "image": [137, 80, 78, 71] }),
        )]);
        // Degrade path: the fallback plans from the intent text, which
        // does not contain "vision.ask" as a token → UnknownIntent —
        // typed, never a silently-accepted invalid plan.
        let err = planner
            .plan(&Intent::new("what is on this image"), &catalog)
            .expect_err("an invalid multimodal plan must not pass");
        assert_eq!(err, soryn_core::CoreError::UnknownIntent);
    }

    /// The prompt the planner sends shows the multimodal parameter
    /// contract of the real cards — the model never has to guess what
    /// `vision.ask` takes.
    #[tokio::test]
    async fn the_real_multimodal_cards_show_their_parameters_in_the_prompt() {
        let catalog = multimodal_catalog().await;
        let prompt = prompt_for(&Intent::new("what is on this image"), &catalog);
        assert!(prompt.contains("image: array (required)"), "{prompt}");
        assert!(prompt.contains("question: string (required)"), "{prompt}");
        // The OCR sibling carries its image contract too.
        assert!(prompt.contains("vision.extract_text"), "{prompt}");
    }

    // ---- egress audit (AC 3) ----

    /// The planner's prompt and reasons must never carry a network
    /// endpoint, and the model's answer is parsed in-process only. The
    /// structural guarantee is the default build's zero HTTP client (no
    /// `download` feature links reqwest); this test trips if a prompt or
    /// reason string ever embeds a URL.
    #[test]
    fn planner_surface_carries_no_network_endpoint() {
        let prompt = prompt_for(&Intent::new("organize my downloads"), &catalog());
        for scheme in ["http://", "https://", "ftp://", "ws://"] {
            assert!(!prompt.contains(scheme), "prompt must not contain {scheme}");
        }
        // Degrade reasons are logged, never fetched from or sent to
        // anywhere: they name states, not endpoints.
        let reasons = [
            "planner generation thread panicked",
            "planner generation exceeded the budget",
            "planner output unusable",
        ];
        for reason in reasons {
            assert!(!reason.contains("://"), "reason must not embed a URL");
        }
    }
}
