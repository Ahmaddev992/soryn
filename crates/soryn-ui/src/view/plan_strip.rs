//! Plan/execute/result strip model: turns a core `ExecutionReport` into
//! what the strip under the command surface displays.

use soryn_core::{ExecutionReport, RunStatus, StepOutcome};

/// One strip row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripStep {
    pub capability: String,
    /// Stable outcome kind (`executed` / `permission_denied` / `failed`).
    pub kind: String,
    pub duration_ms: u64,
    /// Human-readable detail line.
    pub detail: String,
}

/// Where the run ended, for the strip's status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StripStatus {
    Completed,
    Interrupted(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStrip {
    pub steps: Vec<StripStep>,
    pub status: StripStatus,
}

impl PlanStrip {
    /// Pure conversion from core's report — the shell never inspects
    /// `StepOutcome` variants directly.
    pub fn from_report(report: &ExecutionReport) -> Self {
        let steps = report
            .trace
            .iter()
            .map(|record| StripStep {
                capability: record.capability.clone(),
                kind: record.outcome.kind().to_string(),
                duration_ms: record.duration_ms,
                detail: Self::detail(&record.outcome),
            })
            .collect();
        let status = match &report.status {
            RunStatus::Completed => StripStatus::Completed,
            RunStatus::Interrupted { error } => StripStatus::Interrupted(error.clone()),
        };
        Self { steps, status }
    }

    fn detail(outcome: &StepOutcome) -> String {
        match outcome {
            StepOutcome::Executed { .. } => "executed".to_string(),
            StepOutcome::PermissionDenied { missing_scope } => {
                format!("needs scope '{missing_scope}'")
            }
            StepOutcome::TierDenied { required_tier } => {
                format!("needs {required_tier} tier — upgrade to use this capability")
            }
            StepOutcome::Failed { message } => message.clone(),
        }
    }

    /// The last non-null executed output, serialized for the result line.
    /// A trailing step that produced nothing is not a result to show.
    pub fn last_output(&self, report: &ExecutionReport) -> Option<String> {
        report
            .trace
            .iter()
            .rev()
            .find_map(|record| match &record.outcome {
                StepOutcome::Executed { output } if !output.is_null() => Some(output.to_string()),
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use soryn_core::{ExecutionRecord, Plan, PlanStep};

    fn report(status: RunStatus, outcomes: Vec<StepOutcome>) -> ExecutionReport {
        let trace = outcomes
            .into_iter()
            .enumerate()
            .map(|(step, outcome)| ExecutionRecord {
                step,
                capability: format!("cap.{step}"),
                outcome,
                duration_ms: 3,
            })
            .collect();
        ExecutionReport {
            plan: Plan {
                steps: vec![PlanStep {
                    capability: "cap.0".to_string(),
                    input: json!(null),
                }],
            },
            status,
            trace,
        }
    }

    #[test]
    fn completed_report_maps_to_strip() {
        let report = report(
            RunStatus::Completed,
            vec![
                StepOutcome::Executed {
                    output: json!({"n": 2}),
                },
                StepOutcome::Executed {
                    output: json!(null),
                },
            ],
        );
        let strip = PlanStrip::from_report(&report);
        assert_eq!(strip.steps.len(), 2);
        assert_eq!(strip.status, StripStatus::Completed);
        assert_eq!(strip.steps[0].kind, "executed");
        assert_eq!(strip.last_output(&report).as_deref(), Some("{\"n\":2}"));
    }

    #[test]
    fn interrupted_report_names_the_blocker() {
        let report = report(
            RunStatus::Interrupted {
                error: "permission_denied".to_string(),
            },
            vec![StepOutcome::PermissionDenied {
                missing_scope: "fs.read".to_string(),
            }],
        );
        let strip = PlanStrip::from_report(&report);
        assert_eq!(
            strip.status,
            StripStatus::Interrupted("permission_denied".to_string())
        );
        assert_eq!(strip.steps[0].detail, "needs scope 'fs.read'");
    }

    #[test]
    fn failed_step_shows_capability_message() {
        let report = report(
            RunStatus::Interrupted {
                error: "failed".to_string(),
            },
            vec![StepOutcome::Failed {
                message: "index unavailable".to_string(),
            }],
        );
        let strip = PlanStrip::from_report(&report);
        assert_eq!(strip.steps[0].detail, "index unavailable");
        assert!(strip.last_output(&report).is_none());
    }

    /// D6.2: a tier-denied step renders its own detail — the upgrade
    /// path in the strip, not a generic failure message.
    #[test]
    fn tier_denied_step_names_the_required_tier() {
        let report = report(
            RunStatus::Interrupted {
                error: "tier_denied".to_string(),
            },
            vec![StepOutcome::TierDenied {
                required_tier: "pro".to_string(),
            }],
        );
        let strip = PlanStrip::from_report(&report);
        assert_eq!(
            strip.status,
            StripStatus::Interrupted("tier_denied".to_string())
        );
        assert_eq!(
            strip.steps[0].detail,
            "needs pro tier — upgrade to use this capability"
        );
        assert_eq!(strip.steps[0].kind, "tier_denied");
        assert!(strip.last_output(&report).is_none());
    }
}
