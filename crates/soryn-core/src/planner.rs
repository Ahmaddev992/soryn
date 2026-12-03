//! Planning: the LLM-agnostic planner contract and the deterministic
//! fallback that ships in stage 0 until the local chat model takes over.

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

/// The planning contract. Implementations: the deterministic fallback now,
/// the local LLM planner once stage 0's model choice is measured.
pub trait Planner: Send + Sync {
    /// Turn an intent plus the capability catalog into an executable plan.
    fn plan(&self, intent: &Intent, catalog: &[CapabilityMetadata]) -> CoreResult<Plan>;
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
}
