//! Plan preview state (D1.2): the model behind the shell's
//! approve / reorder / reject overlay.
//!
//! Before any planned intent executes, the shell shows the plan — steps,
//! capabilities, permission requirements — computed by the backend in
//! the registry's own gate order. The user approves it (Enter), rejects
//! it (Escape), or reorders steps (Alt+↑/↓) before approving. Pure
//! state; the widgets in `crate::shell` project it.

use crate::backend::{PermissionState, PlanPreviewSnapshot};
use serde_json::Value;
use soryn_core::{Plan, PlanStep};

/// One preview row: what the step invokes, what it is, and the typed
/// permission state the gate will enforce — plus the input the step
/// will carry, so approval runs exactly what was previewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewStep {
    pub capability: String,
    pub description: String,
    pub input: Value,
    pub permission: PermissionState,
}

/// The pending plan between preview and approval. `None` in the shell
/// means nothing is awaiting approval; a rejected preview disposes the
/// whole struct — no residue, nothing executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreview {
    steps: Vec<PreviewStep>,
    selected: usize,
}

impl PlanPreview {
    /// Pure conversion from the backend's snapshot.
    pub fn from_snapshot(snapshot: PlanPreviewSnapshot) -> Self {
        Self {
            steps: snapshot
                .steps
                .into_iter()
                .map(|step| PreviewStep {
                    capability: step.capability,
                    description: step.description,
                    input: step.input,
                    permission: step.permission,
                })
                .collect(),
            selected: 0,
        }
    }

    pub fn steps(&self) -> &[PreviewStep] {
        &self.steps
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Move the step cursor; wrapping navigation, same discipline as
    /// the palette's selection.
    pub fn move_selection(&mut self, delta: isize) {
        let count = self.steps.len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let current = self.selected.min(count - 1) as isize;
        self.selected = (current + delta).rem_euclid(count as isize) as usize;
    }

    /// Reorder: swap the selected step with its neighbor in `delta`
    /// direction. Bounded — the first step cannot move up, the last
    /// cannot move down. Returns whether the order changed, so a no-op
    /// keypress is distinguishable from a reordering.
    pub fn move_step(&mut self, delta: isize) -> bool {
        let target = match (self.selected as isize) + delta {
            t if t < 0 || t as usize >= self.steps.len() => return false,
            t => t as usize,
        };
        self.steps.swap(self.selected, target);
        self.selected = target;
        true
    }

    /// The plan approval hands the executor: the previewed steps in the
    /// order the user left them, inputs intact.
    pub fn approved_plan(&self) -> Plan {
        Plan {
            steps: self
                .steps
                .iter()
                .map(|step| PlanStep {
                    capability: step.capability.clone(),
                    input: step.input.clone(),
                })
                .collect(),
        }
    }
}

/// The inline permission label for a preview row — the same wording the
/// palette uses for the same states, so one permission reads the same
/// everywhere. `None` renders as plain "allowed".
pub fn permission_label(state: &PermissionState) -> Option<String> {
    match state {
        PermissionState::Allowed => None,
        PermissionState::NeedsApproval { scope } => Some(format!("needs approval · {scope}")),
        PermissionState::TierLocked { required_tier } => {
            Some(format!("tier-locked · requires {required_tier}"))
        }
        PermissionState::DeniedByPolicy { policy_id } => {
            Some(format!("denied by policy · {policy_id}"))
        }
        // 0.4 D6.2: the same wording the palette uses for the same
        // states — one permission reads the same everywhere.
        PermissionState::DeniedByUserPolicy { pattern } => {
            Some(format!("denied by your policy · {pattern}"))
        }
        PermissionState::AsksApproval => Some("asks for approval · set in Settings".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PlanPreviewStep;

    fn snapshot(capabilities: &[&str]) -> PlanPreviewSnapshot {
        PlanPreviewSnapshot {
            steps: capabilities
                .iter()
                .map(|name| PlanPreviewStep {
                    capability: name.to_string(),
                    description: format!("{name} description"),
                    input: serde_json::json!({"for": name}),
                    permission: PermissionState::Allowed,
                })
                .collect(),
        }
    }

    #[test]
    fn snapshot_maps_to_preview_rows() {
        let preview = PlanPreview::from_snapshot(snapshot(&["a.first", "b.second"]));
        assert_eq!(preview.steps().len(), 2);
        assert_eq!(preview.steps()[0].capability, "a.first");
        assert_eq!(preview.steps()[1].capability, "b.second");
        assert_eq!(preview.selected_index(), 0);
    }

    #[test]
    fn selection_wraps_both_directions() {
        let mut preview = PlanPreview::from_snapshot(snapshot(&["a", "b", "c"]));
        preview.move_selection(-1);
        assert_eq!(preview.selected_index(), 2);
        preview.move_selection(1);
        assert_eq!(preview.selected_index(), 0);
        preview.move_selection(1);
        assert_eq!(preview.selected_index(), 1);
    }

    #[test]
    fn reordering_swaps_adjacent_steps_and_is_bounded() {
        let mut preview = PlanPreview::from_snapshot(snapshot(&["a", "b", "c"]));
        // The first step cannot move up.
        assert!(!preview.move_step(-1));
        assert_eq!(preview.steps()[0].capability, "a");
        // Move it down: a and b swap, the cursor follows the moved step.
        assert!(preview.move_step(1));
        assert_eq!(preview.selected_index(), 1);
        let order: Vec<_> = preview
            .steps()
            .iter()
            .map(|s| s.capability.as_str())
            .collect();
        assert_eq!(order, vec!["b", "a", "c"]);
        // The last step cannot move down. (The cursor wraps like the
        // palette's; walk it forward to the last row from index 1.)
        preview.move_selection(1);
        assert_eq!(preview.selected_index(), 2);
        assert!(!preview.move_step(1));
        assert_eq!(preview.steps()[2].capability, "c");
    }

    #[test]
    fn approved_plan_preserves_display_order_and_inputs() {
        let mut preview = PlanPreview::from_snapshot(snapshot(&["a", "b"]));
        preview.move_selection(1);
        preview.move_step(-1);
        let plan = preview.approved_plan();
        let names: Vec<_> = plan.steps.iter().map(|s| s.capability.as_str()).collect();
        assert_eq!(names, vec!["b", "a"]);
        assert_eq!(plan.steps[0].input, serde_json::json!({"for": "b"}));
        assert_eq!(plan.steps[1].input, serde_json::json!({"for": "a"}));
    }

    #[test]
    fn permission_labels_match_the_palette_wording() {
        assert_eq!(permission_label(&PermissionState::Allowed), None);
        assert_eq!(
            permission_label(&PermissionState::NeedsApproval {
                scope: "fs.read".to_string(),
            }),
            Some("needs approval · fs.read".to_string())
        );
        assert_eq!(
            permission_label(&PermissionState::TierLocked {
                required_tier: "pro".to_string(),
            }),
            Some("tier-locked · requires pro".to_string())
        );
        assert_eq!(
            permission_label(&PermissionState::DeniedByPolicy {
                policy_id: "p1".to_string(),
            }),
            Some("denied by policy · p1".to_string())
        );
    }
}
