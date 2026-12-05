//! Planning: the LLM-agnostic planner contract, catalog validation, and
//! the deterministic fallback that the local-LLM planner (soryn-ai, D1.1)
//! degrades to on model failure.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::instrument;

use crate::capability::CapabilityMetadata;
use crate::{CoreError, CoreResult};

/// What the user (or an automation) asked for, in plain language.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    pub text: String,
    /// Structured context accompanying the intent (paths, options, …).
    #[serde(default)]
    pub payload: Value,
}

impl Intent {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            payload: Value::Null,
        }
    }

    pub fn with_payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }
}

/// One planned capability call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    /// Registry name of the capability this step invokes.
    pub capability: String,
    /// Input handed to the capability.
    pub input: Value,
}

/// An ordered sequence of capability calls over the registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub steps: Vec<PlanStep>,
}

/// The planning contract. Implementations: the deterministic fallback
/// and the local-LLM planner (soryn-ai, `chat` feature), which composes
/// multi-step plans and degrades to the fallback on model failure.
pub trait Planner: Send + Sync {
    /// Turn an intent plus the capability catalog into an executable plan.
    fn plan(&self, intent: &Intent, catalog: &[CapabilityMetadata]) -> CoreResult<Plan>;
}

/// Validate a plan against the capability catalog: every step must name
/// a registered capability. D1.1's contract — the executor would fail
/// the run at invoke time otherwise; validation surfaces the same truth
/// before any capability runs, with a typed error naming the step.
///
/// Pure, shared by the fallback and the LLM planner: neither may emit a
/// plan the catalog cannot resolve.
pub fn validate_plan(plan: &Plan, catalog: &[CapabilityMetadata]) -> CoreResult<()> {
    for (index, step) in plan.steps.iter().enumerate() {
        let capability = catalog
            .iter()
            .find(|c| c.name == step.capability)
            .ok_or_else(|| {
                CoreError::InvalidPlan(format!(
                    "plan step {index} names unregistered capability `{}`",
                    step.capability
                ))
            })?;
        validate_step_input(
            index,
            &step.capability,
            &step.input,
            &capability.input_schema,
        )?;
    }
    Ok(())
}

/// Check one planned step's input against its capability's declared
/// input schema (D4.5). Pure, and deliberately shallow: the check walks
/// the schema's `properties` — every listed key with a truthy "required"
/// marker must be present and type-compatible in the step input, and a
/// string parameter carrying an `enum` list (D1.5) must hold a listed
/// member. Unknown properties pass (handlers own their full validation,
/// per capability); a schemaless card (no properties) never constrains
/// its input — validation is permissive about inputs it has no contract
/// for. Any violation is a typed `InvalidPlan` naming the step and the
/// parameter.
fn validate_step_input(
    index: usize,
    capability: &str,
    input: &Value,
    schema: &Value,
) -> CoreResult<()> {
    let Some(properties) = schema.get("properties").and_then(|p| p.as_object()) else {
        return Ok(()); // No declared contract — nothing to enforce.
    };
    let input = input.as_object();
    for (name, spec) in properties {
        let required = spec
            .get("required")
            .and_then(|r| r.as_bool())
            .unwrap_or(false);
        let Some(value) = input.as_ref().and_then(|map| map.get(name)) else {
            if required {
                return Err(CoreError::InvalidPlan(format!(
                    "plan step {index} ({capability}) is missing required parameter `{name}`"
                )));
            }
            continue; // Optional parameter, absent: fine.
        };
        // A present value must at least be type-compatible (a JSON string
        // for a "string" parameter, …) when the schema names a type.
        if let Some(expected) = spec.get("type").and_then(|t| t.as_str()) {
            let compatible = match expected {
                "string" => value.is_string(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "array" => value.is_array(),
                "object" => value.is_object(),
                "null" => value.is_null(),
                _ => true, // Unknown type marker: not ours to enforce.
            };
            if !compatible {
                return Err(CoreError::InvalidPlan(format!(
                    "plan step {index} ({capability}) passes parameter `{name}` as {} where the schema requires {expected}",
                    json_type_name(value)
                )));
            }
        }
        // A string parameter may pin its members with an `enum` list
        // (D1.5): a value outside the list is rejected at plan time —
        // the same shallow depth as the type check, but for switches.
        if value.is_string() {
            if let Some(members) = spec.get("enum").and_then(|e| e.as_array()) {
                let allowed = members
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|member| member == value.as_str().unwrap_or_default());
                if !allowed {
                    return Err(CoreError::InvalidPlan(format!(
                        "plan step {index} ({capability}) passes parameter `{name}` the value {} where the schema allows {}",
                        value.as_str().unwrap_or_default(),
                        members
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The JSON type name of a value, for typed plan-validation messages.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Stage-0 planner: deterministic keyword match. An intent that names a
/// registered capability produces one step per mention, in catalog order,
/// carrying the intent's payload as the step input. Anything else is
/// `UnknownIntent` — never a guessed plan.
pub struct FallbackPlanner;

impl Planner for FallbackPlanner {
    #[instrument(name = "planner.fallback", skip_all, fields(steps = 0))]
    fn plan(&self, intent: &Intent, catalog: &[CapabilityMetadata]) -> CoreResult<Plan> {
        let mut steps = Vec::new();
        for capability in catalog {
            // Token-boundary match so "scan" does not hit "rescan".
            if intent
                .text
                .split(|c: char| !c.is_alphanumeric() && c != '.' && c != '_')
                .any(|token| token == capability.name)
            {
                steps.push(PlanStep {
                    capability: capability.name.clone(),
                    input: intent.payload.clone(),
                });
            }
        }

        if steps.is_empty() {
            return Err(CoreError::UnknownIntent);
        }
        Ok(Plan { steps })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::Scope;
    use serde_json::json;

    fn card(name: &str) -> CapabilityMetadata {
        CapabilityMetadata::new(name, "0.1.0", "test card").requiring(Scope::new("test"))
    }

    #[test]
    fn intent_matching_a_capability_plans_one_step() {
        let intent =
            Intent::new("please run search.index_folder").with_payload(json!({"path": "~/scans"}));
        let plan = FallbackPlanner
            .plan(&intent, &[card("search.index_folder")])
            .unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "search.index_folder");
        assert_eq!(plan.steps[0].input, json!({"path": "~/scans"}));
    }

    #[test]
    fn plan_orders_steps_by_catalog_not_text() {
        let intent = Intent::new("run a.index then b.summarize");
        let plan = FallbackPlanner
            .plan(&intent, &[card("a.index"), card("b.summarize")])
            .unwrap();
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.clone()).collect();
        assert_eq!(names, vec!["a.index", "b.summarize"]);
    }

    #[test]
    fn substring_mentions_do_not_match() {
        let intent = Intent::new("rescan the folder please");
        assert!(FallbackPlanner.plan(&intent, &[card("scan")]).is_err());
    }

    #[test]
    fn unmatched_intent_is_unknown() {
        let intent = Intent::new("do the thing");
        assert_eq!(
            FallbackPlanner.plan(&intent, &[card("scan")]).unwrap_err(),
            CoreError::UnknownIntent
        );
    }

    #[test]
    fn validation_accepts_a_registered_plan() {
        let plan = FallbackPlanner
            .plan(&Intent::new("run scan"), &[card("scan")])
            .unwrap();
        assert!(validate_plan(&plan, &[card("scan")]).is_ok());
    }

    #[test]
    fn validation_rejects_an_unregistered_capability_by_step_index() {
        let plan = Plan {
            steps: vec![
                PlanStep {
                    capability: "scan".to_owned(),
                    input: Value::Null,
                },
                PlanStep {
                    capability: "ghost.capability".to_owned(),
                    input: Value::Null,
                },
            ],
        };
        let err = validate_plan(&plan, &[card("scan")]).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("step 1"), "{message}");
                assert!(message.contains("ghost.capability"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    // ---- D4.5: schema-aware step validation ----

    /// A card with a typed parameter contract: image bytes as a number
    /// array (required), question as a string (optional) — the `vision.ask`
    /// shape.
    fn schema_card(name: &str) -> CapabilityMetadata {
        CapabilityMetadata::new(name, "0.1.0", "schema-carrying test card")
            .requiring(Scope::new("test"))
            .with_input_schema(serde_json::json!({
                "properties": {
                    "image": {"type": "array", "required": true},
                    "question": {"type": "string", "required": false}
                }
            }))
    }

    #[test]
    fn schema_validation_accepts_a_step_meeting_the_contract() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "vision.ask".to_owned(),
                input: serde_json::json!({"image": [137, 80], "question": "what is the total?"}),
            }],
        };
        assert!(validate_plan(&plan, &[schema_card("vision.ask")]).is_ok());
    }

    #[test]
    fn schema_validation_rejects_a_missing_required_parameter() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "vision.ask".to_owned(),
                input: serde_json::json!({"question": "what is the total?"}),
            }],
        };
        let err = validate_plan(&plan, &[schema_card("vision.ask")]).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("step 0"), "{message}");
                assert!(message.contains("vision.ask"), "{message}");
                assert!(message.contains("image"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn schema_validation_rejects_a_type_mismatched_parameter() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "vision.ask".to_owned(),
                input: serde_json::json!({"image": "not-an-array", "question": "what?"}),
            }],
        };
        let err = validate_plan(&plan, &[schema_card("vision.ask")]).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("image"), "{message}");
                assert!(message.contains("array"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    // ---- D1.5: enum membership for switch parameters ----

    /// A card with an enum-pinned string parameter — the `notes.manage`
    /// operation switch shape.
    fn enum_card(name: &str) -> CapabilityMetadata {
        CapabilityMetadata::new(name, "0.1.0", "enum-carrying test card")
            .requiring(Scope::new("test"))
            .with_input_schema(serde_json::json!({
                "properties": {
                    "operation": {
                        "type": "string",
                        "required": true,
                        "enum": ["create", "get", "update", "delete", "list", "move"]
                    }
                }
            }))
    }

    #[test]
    fn enum_validation_accepts_a_listed_member() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "notes.manage".to_owned(),
                input: serde_json::json!({"operation": "create"}),
            }],
        };
        assert!(validate_plan(&plan, &[enum_card("notes.manage")]).is_ok());
    }

    #[test]
    fn enum_validation_rejects_an_unlisted_member() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "notes.manage".to_owned(),
                input: serde_json::json!({"operation": "purge"}),
            }],
        };
        let err = validate_plan(&plan, &[enum_card("notes.manage")]).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("step 0"), "{message}");
                assert!(message.contains("notes.manage"), "{message}");
                assert!(message.contains("operation"), "{message}");
                assert!(message.contains("purge"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn enum_validation_ignores_non_string_values() {
        // The enum rule is a string-membership rule; a non-string value
        // is the type check's failure (or the handler's), not ours.
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "notes.manage".to_owned(),
                input: serde_json::json!({"operation": 7}),
            }],
        };
        let err = validate_plan(&plan, &[enum_card("notes.manage")]).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("string"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn schema_validation_is_permissive_without_a_schema() {
        // A schemaless card (input_schema left Null) never constrains
        // its input — the pre-D4.5 behavior is preserved.
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "scan".to_owned(),
                input: serde_json::json!({"anything": [1, 2, 3]}),
            }],
        };
        assert!(validate_plan(&plan, &[card("scan")]).is_ok());
    }

    #[test]
    fn schema_validation_allows_absent_optional_parameters() {
        // `question` omitted: optional in the fixture schema, so the
        // required `image` alone passes.
        let plan = Plan {
            steps: vec![PlanStep {
                capability: "vision.ask".to_owned(),
                input: serde_json::json!({"image": [137, 80]}),
            }],
        };
        assert!(validate_plan(&plan, &[schema_card("vision.ask")]).is_ok());
    }

    #[test]
    fn schema_validation_covers_multi_step_plans_per_step() {
        // Step 0 passes; step 1 (the schema-carrying one) is the step
        // named in the error — per-step checking, not plan-level.
        let plan = Plan {
            steps: vec![
                PlanStep {
                    capability: "scan".to_owned(),
                    input: Value::Null,
                },
                PlanStep {
                    capability: "vision.ask".to_owned(),
                    input: serde_json::json!({"question": "missing the image"}),
                },
            ],
        };
        let catalog = &[card("scan"), schema_card("vision.ask")];
        let err = validate_plan(&plan, catalog).unwrap_err();
        match err {
            CoreError::InvalidPlan(message) => assert!(message.contains("step 1"), "{message}"),
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn fallback_plan_for_a_schema_capability_is_validated_against_the_schema() {
        // The fallback passes the intent payload through as the step
        // input: schema-aware validation sees exactly what execution
        // would see, so a payload missing a required parameter is a
        // typed error at plan time.
        let intent = Intent::new("ask vision.ask about it").with_payload(serde_json::json!({
            "question": "what is the total?"
        }));
        let plan = FallbackPlanner
            .plan(&intent, &[schema_card("vision.ask")])
            .unwrap();
        let err = validate_plan(&plan, &[schema_card("vision.ask")]).unwrap_err();
        assert!(
            matches!(err, CoreError::InvalidPlan(ref m) if m.contains("image")),
            "{err:?}"
        );
    }
}
