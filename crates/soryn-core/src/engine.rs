//! The execute loop: plans run through the registry's permission gate,
//! every step's outcome lands in a trace the shell can show.

use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use tracing::instrument;

use crate::permission::Principal;
use crate::planner::validate_plan;
use crate::planner::{Intent, Plan, Planner};
use crate::registry::CapabilityRegistry;
use crate::{CoreError, CoreResult};

/// How one plan step ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StepOutcome {
    /// The capability ran and produced output.
    Executed { output: Value },
    /// The permission gate refused; the capability did not run.
    PermissionDenied { missing_scope: String },
    /// The tier gate refused (D6.2): the capability is Pro-locked and
    /// the install's entitlement is free. The capability did not run.
    TierDenied { required_tier: String },
    /// The capability ran and failed.
    Failed { message: String },
}

impl StepOutcome {
    /// Stable kind tag for status lines and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Executed { .. } => "executed",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::TierDenied { .. } => "tier_denied",
            Self::Failed { .. } => "failed",
        }
    }
}

/// One recorded step in the execution trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExecutionRecord {
    pub step: usize,
    pub capability: String,
    pub outcome: StepOutcome,
    pub duration_ms: u64,
}

/// Where the run stopped.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Every step executed.
    Completed,
    /// Stopped early on a denial or failure; earlier steps still ran.
    Interrupted { error: String },
}

/// The plan/execute/result result: the trace plus where the run ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExecutionReport {
    pub plan: Plan,
    pub status: RunStatus,
    pub trace: Vec<ExecutionRecord>,
}

impl ExecutionReport {
    /// Output of the final executed step, for chaining into chat answers.
    pub fn last_output(&self) -> Option<&Value> {
        self.trace
            .iter()
            .rev()
            .find_map(|record| match &record.outcome {
                StepOutcome::Executed { output } => Some(output),
                _ => None,
            })
    }
}

/// The orchestrator's four-beat loop, intents and plans in, traces out.
/// The planner is swappable (LLM-agnostic); the registry enforces
/// permissions on every step — a plan never bypasses the gate.
pub struct Executor {
    registry: Arc<CapabilityRegistry>,
    planner: Arc<dyn Planner>,
}

impl Executor {
    pub fn new(registry: Arc<CapabilityRegistry>, planner: Arc<dyn Planner>) -> Self {
        Self { registry, planner }
    }

    /// Plan the intent and validate it against the catalog WITHOUT
    /// executing anything (D1.2): the shell previews this plan — steps,
    /// capabilities, permission requirements — before any capability
    /// runs. The planner's output is validated here so an unregistered
    /// capability is a typed error at preview time, not an invoke-time
    /// surprise.
    #[instrument(name = "executor.preview", skip(self, intent))]
    pub async fn preview(&self, intent: &Intent) -> CoreResult<Plan> {
        let catalog = self.registry.list().await;
        let plan = self.planner.plan(intent, &catalog)?;
        validate_plan(&plan, &catalog)?;
        Ok(plan)
    }

    /// Execute an explicit plan — the approved (possibly reordered) plan
    /// from the preview — recording the trace. The plan is validated
    /// against the catalog first: a reordered or edited plan that names
    /// an unregistered capability is rejected typed and nothing runs.
    /// Validation is permissive about ORDER — the user's reordering is
    /// honored exactly — and strict about membership.
    #[instrument(name = "executor.execute_plan", skip(self, plan))]
    pub async fn execute_plan(
        &self,
        plan: Plan,
        principal: &Principal,
    ) -> CoreResult<ExecutionReport> {
        let catalog = self.registry.list().await;
        validate_plan(&plan, &catalog)?;

        let mut trace = Vec::with_capacity(plan.steps.len());
        for (step_index, step) in plan.steps.iter().enumerate() {
            let started = Instant::now();
            let result = self
                .registry
                .invoke(&step.capability, principal, step.input.clone())
                .await;

            let outcome = match result {
                Ok(output) => StepOutcome::Executed { output },
                Err(CoreError::PermissionDenied { scope, .. }) => StepOutcome::PermissionDenied {
                    missing_scope: scope.to_string(),
                },
                Err(CoreError::TierDenied { required, .. }) => StepOutcome::TierDenied {
                    required_tier: required.to_string(),
                },
                Err(CoreError::CapabilityFailed { message, .. }) => StepOutcome::Failed { message },
                Err(error) => return Err(error),
            };

            trace.push(ExecutionRecord {
                step: step_index,
                capability: step.capability.clone(),
                duration_ms: started.elapsed().as_millis() as u64,
                outcome,
            });

            // Fail closed: the first non-executed step ends the run.
            if !matches!(
                trace.last().map(|r| &r.outcome),
                Some(StepOutcome::Executed { .. })
            ) {
                let record = trace.last().expect("just pushed");
                return Ok(ExecutionReport {
                    plan,
                    status: RunStatus::Interrupted {
                        error: record.outcome.kind().to_string(),
                    },
                    trace,
                });
            }
        }

        Ok(ExecutionReport {
            plan,
            status: RunStatus::Completed,
            trace,
        })
    }

    /// Plan the intent, execute the plan, record the trace. The
    /// plan-without-preview path: [`Executor::preview`] plus
    /// [`Executor::execute_plan`] back to back.
    #[instrument(name = "executor.execute", skip(self, intent))]
    pub async fn execute(
        &self,
        intent: &Intent,
        principal: &Principal,
    ) -> CoreResult<ExecutionReport> {
        let plan = self.preview(intent).await?;
        self.execute_plan(plan, principal).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityMetadata;
    use crate::capability::RegisteredCapability;
    use crate::permission::Scope;
    use crate::planner::FallbackPlanner;
    use crate::planner::PlanStep;
    use crate::registry::grant_scope;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stub capability counting the invoices it is handed — the
    /// end-to-end stand-in for a real stage-0 native kernel.
    fn invoice_counter() -> RegisteredCapability {
        let metadata = CapabilityMetadata::new(
            "invoices.count",
            "0.1.0",
            "Counts invoices in the payload folder listing",
        )
        .requiring(Scope::new("fs.read"));
        RegisteredCapability::new(metadata, |input: Value| async move {
            let listing = input
                .get("files")
                .and_then(|files| files.as_array())
                .ok_or("missing 'files' array")?;
            Ok(json!({ "invoices": listing.len() }))
        })
    }

    fn echo() -> RegisteredCapability {
        let metadata = CapabilityMetadata::new("test.echo", "0.1.0", "Returns its input unchanged");
        RegisteredCapability::new(metadata, |input: Value| async move {
            Ok(json!({ "echoed": input }))
        })
    }

    fn exec(registry: Arc<CapabilityRegistry>) -> Executor {
        Executor::new(registry, Arc::new(FallbackPlanner))
    }

    async fn test_registry() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        registry.register(invoice_counter()).await.unwrap();
        registry.register(echo()).await.unwrap();
        registry
    }

    #[tokio::test]
    async fn end_to_end_stub_capability() {
        let registry = test_registry().await;
        grant_scope(&registry, Principal::new("user"), Scope::new("fs.read"));
        let executor = exec(Arc::clone(&registry));

        let report = executor
            .execute(
                &Intent::new("run invoices.count on my scans").with_payload(json!({
                    "files": ["inv-001.pdf", "inv-002.pdf", "inv-003.pdf"]
                })),
                &Principal::new("user"),
            )
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        assert_eq!(report.trace.len(), 1);
        assert_eq!(report.last_output().unwrap(), &json!({ "invoices": 3 }));
    }

    #[tokio::test]
    async fn multi_step_plan_executes_in_order() {
        let registry = test_registry().await;
        let user = Principal::new("user");
        grant_scope(&registry, user.clone(), Scope::new("fs.read"));
        let executor = exec(Arc::clone(&registry));

        let report = executor
            .execute(
                &Intent::new("test.echo then invoices.count")
                    .with_payload(json!({"files": ["inv-001.pdf"]})),
                &user,
            )
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        let capabilities: Vec<_> = report.trace.iter().map(|r| r.capability.as_str()).collect();
        assert_eq!(capabilities, vec!["invoices.count", "test.echo"]);
    }

    #[tokio::test]
    async fn denial_interrupts_and_records_the_trace() {
        let registry = test_registry().await;
        // No fs.read grant: the gate must stop the plan.
        let executor = exec(Arc::clone(&registry));

        let report = executor
            .execute(
                &Intent::new("run invoices.count on my scans").with_payload(json!({"files": []})),
                &Principal::new("user"),
            )
            .await
            .unwrap();

        assert_eq!(
            report.status,
            RunStatus::Interrupted {
                error: "permission_denied".to_string(),
            }
        );
        assert_eq!(report.trace.len(), 1);
        assert_eq!(
            report.trace[0].outcome,
            StepOutcome::PermissionDenied {
                missing_scope: "fs.read".to_string(),
            }
        );
        assert_eq!(report.last_output(), None);
    }

    #[tokio::test]
    async fn capability_failure_interrupts_after_earlier_steps_ran() {
        let registry = Arc::new(CapabilityRegistry::new());
        // Catalog order is sorted, so the passing capability sorts first.
        registry.register(echo()).await.unwrap();
        let metadata = CapabilityMetadata::new("zz.boom", "0.1.0", "Always fails");
        registry
            .register(RegisteredCapability::new(metadata, |_input: Value| async {
                Err("disk on fire".to_string())
            }))
            .await
            .unwrap();
        let executor = exec(Arc::clone(&registry));

        let report = executor
            .execute(&Intent::new("test.echo zz.boom"), &Principal::new("user"))
            .await
            .unwrap();

        assert_eq!(report.trace.len(), 2);
        assert!(matches!(
            report.trace[0].outcome,
            StepOutcome::Executed { .. }
        ));
        assert_eq!(
            report.trace[1].outcome,
            StepOutcome::Failed {
                message: "disk on fire".to_string(),
            }
        );
        assert!(matches!(report.status, RunStatus::Interrupted { .. }));
    }

    #[tokio::test]
    async fn unplanable_intent_surfaces_unknown_intent() {
        let registry = test_registry().await;
        let executor = exec(Arc::clone(&registry));
        let err = executor
            .execute(
                &Intent::new("gibberish with no capability name"),
                &Principal::new("user"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, CoreError::UnknownIntent);
    }

    /// A tier denial records its own trace outcome and interrupts the
    /// run fail-closed — same contract as a permission denial.
    #[tokio::test]
    async fn tier_denied_step_interrupts_and_shows_in_the_trace() {
        let registry = Arc::new(CapabilityRegistry::new());
        let metadata = CapabilityMetadata::new("zz.pro_only", "0.1.0", "Pro-locked")
            .requiring_tier(crate::settings::Tier::Pro);
        registry
            .register(RegisteredCapability::new(
                metadata,
                |input: Value| async move { Ok(json!({ "echoed": input })) },
            ))
            .await
            .unwrap();
        let executor = exec(Arc::clone(&registry));

        let report = executor
            .execute(&Intent::new("run zz.pro_only"), &Principal::new("user"))
            .await
            .unwrap();

        assert_eq!(
            report.status,
            RunStatus::Interrupted {
                error: "tier_denied".to_string(),
            }
        );
        assert_eq!(report.trace.len(), 1);
        assert_eq!(
            report.trace[0].outcome,
            StepOutcome::TierDenied {
                required_tier: "pro".to_string(),
            }
        );
    }

    // D1.2: capabilities that count their own invocations — the
    // preview/executed distinction needs a side-effect witness. The
    // closure must be 'static, so each test owns a process-wide atomic
    // (tests run in parallel; a shared counter would race).
    fn counting_capability(counter: &'static AtomicUsize, name: &str) -> RegisteredCapability {
        let metadata = CapabilityMetadata::new(name, "0.1.0", "Counts its own invocations");
        RegisteredCapability::new(metadata, move |_input: Value| async move {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(json!({ "counted": true }))
        })
    }

    /// D1.2: preview plans and validates WITHOUT executing — no
    /// capability runs at preview time; the approved plan's execution
    /// is what increments the counter.
    #[tokio::test]
    async fn preview_plans_without_executing() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let registry = Arc::new(CapabilityRegistry::new());
        registry
            .register(counting_capability(&COUNT, "zz.counted"))
            .await
            .unwrap();
        let executor = exec(Arc::clone(&registry));

        let plan = executor
            .preview(&Intent::new("run zz.counted"))
            .await
            .unwrap();

        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "zz.counted");
        assert_eq!(
            COUNT.load(Ordering::Relaxed),
            0,
            "preview must not run any capability"
        );

        // Approval: the previewed plan executes.
        let report = executor
            .execute_plan(plan, &Principal::new("user"))
            .await
            .unwrap();
        assert_eq!(report.status, RunStatus::Completed);
        assert_eq!(COUNT.load(Ordering::Relaxed), 1);
    }

    /// D1.2: the user's reordering is honored — the executor runs the
    /// approved plan in the order it was approved, not catalog order.
    #[tokio::test]
    async fn reordered_plan_is_honored() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let registry = Arc::new(CapabilityRegistry::new());
        registry
            .register(counting_capability(&COUNT, "zz.counted_a"))
            .await
            .unwrap();
        registry
            .register(counting_capability(&COUNT, "zz.counted_b"))
            .await
            .unwrap();
        let executor = exec(Arc::clone(&registry));

        // Catalog order is a-first; the preview would return that.
        // Approval reorders: b before a.
        let reordered = Plan {
            steps: vec![
                PlanStep {
                    capability: "zz.counted_b".to_owned(),
                    input: json!({"which": "b"}),
                },
                PlanStep {
                    capability: "zz.counted_a".to_owned(),
                    input: json!({"which": "a"}),
                },
            ],
        };
        let report = executor
            .execute_plan(reordered, &Principal::new("user"))
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        let order: Vec<_> = report
            .trace
            .iter()
            .map(|record| record.capability.as_str())
            .collect();
        assert_eq!(order, vec!["zz.counted_b", "zz.counted_a"]);
    }

    /// D1.2: a reordered or edited plan that names an unregistered
    /// capability is rejected typed (InvalidPlan) and nothing runs —
    /// the other half of "honored or validated-rejected".
    #[tokio::test]
    async fn reordered_plan_with_unknown_capability_is_rejected_typed() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let registry = Arc::new(CapabilityRegistry::new());
        registry
            .register(counting_capability(&COUNT, "zz.counted"))
            .await
            .unwrap();
        let executor = exec(Arc::clone(&registry));

        let edited = Plan {
            steps: vec![PlanStep {
                capability: "zz.renamed_away".to_owned(),
                input: Value::Null,
            }],
        };
        let error = executor
            .execute_plan(edited, &Principal::new("user"))
            .await
            .unwrap_err();
        match error {
            CoreError::InvalidPlan(message) => {
                assert!(message.contains("zz.renamed_away"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
        assert_eq!(
            COUNT.load(Ordering::Relaxed),
            0,
            "a rejected plan must run no capability"
        );
    }
}
