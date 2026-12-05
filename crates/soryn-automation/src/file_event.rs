//! The file-event trigger source (D3.4): routes stage-2 watch events
//! (`soryn-fsevents`' `FileEvent`) to the automations whose declared
//! `Trigger::FileEvent` scope covers them.
//!
//! Policy shape: an automation's declared trigger path *is* its folder
//! scope. A watch event fires an automation only when (a) the action
//! maps to a declared event kind, and (b) the event path is under the
//! declared path — component-boundary aware, the same rule the runner
//! enforces (`ensure_trigger_matches`). This module is the adapter that
//! speaks the watch pipeline's vocabulary; the runner stays the final
//! gate. Anything ambiguous (an unmapped action like `renamed`) is
//! skipped with a typed reason, never silently dropped.

use crate::model::{Automation, FileEventKind, Trigger, TriggerEvent};

/// Why a watch event did not fire an automation. Typed, so the delivery
/// log can record the reason instead of a silent no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventSkip {
    /// The action token is not one the automation vocabulary fires
    /// (`renamed`, source-specific tokens, …).
    UnmappedAction { action: String },
    /// The event path is outside the automation's declared folder
    /// scope — the policy refusal the AC's test exercises.
    OutsideScope {
        event_path: String,
        declared_path: String,
    },
    /// The event kind is declared, but for a different folder's
    /// automation; listed for the delivery log.
    NotDeclared { event_path: String },
}

impl EventSkip {
    /// Stable machine-readable kind, for status lines and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            EventSkip::UnmappedAction { .. } => "unmapped-action",
            EventSkip::OutsideScope { .. } => "outside-scope",
            EventSkip::NotDeclared { .. } => "not-declared",
        }
    }
}

/// A watch event as the stage-2 pipeline reports it: the same fields as
/// `soryn_fsevents::event::FileEvent`, restated so this crate needs no
/// dependency on the watcher (the orchestrator maps the struct in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEvent {
    /// Path of the changed file, as the source reports it.
    pub path: String,
    /// Source action token: `created`, `modified`, `deleted`, …
    pub action: String,
}

impl From<&soryn_fsevents::FileEvent> for WatchEvent {
    fn from(event: &soryn_fsevents::FileEvent) -> Self {
        Self {
            path: event.path.clone(),
            action: event.action.clone(),
        }
    }
}

/// Map a watch-pipeline action token to a declared event kind. Only the
/// three declared kinds fire; `renamed` and source-specific tokens do
/// not map (typed skip), because a rename is not honestly a create or a
/// delete.
pub fn action_to_event_kind(action: &str) -> Option<FileEventKind> {
    match action {
        "created" => Some(FileEventKind::Created),
        "modified" => Some(FileEventKind::Modified),
        "deleted" => Some(FileEventKind::Deleted),
        _ => None,
    }
}

/// Which automations does this watch event fire, and with what
/// [`TriggerEvent`]? Returns one entry per matching automation, plus the
/// typed skips for every automation the event did *not* fire (so the
/// delivery log can show why).
///
/// The runner's `ensure_trigger_matches` remains the final gate before
/// any script runs — this function is the routing decision, kept pure
/// and unit-testable.
///
/// The router's two answers: automation-name → trigger-event matches,
/// and automation-name → typed skip reasons.
pub type RouteOutcome = (Vec<(String, TriggerEvent)>, Vec<(String, EventSkip)>);

pub fn route(event: &WatchEvent, automations: &[Automation]) -> RouteOutcome {
    let Some(kind) = action_to_event_kind(&event.action) else {
        return (
            Vec::new(),
            automations
                .iter()
                .map(|a| {
                    (
                        a.name.clone(),
                        EventSkip::UnmappedAction {
                            action: event.action.clone(),
                        },
                    )
                })
                .collect(),
        );
    };
    let mut fired = Vec::new();
    let mut skipped = Vec::new();
    for automation in automations {
        let Trigger::FileEvent {
            path: declared_path,
            events,
        } = &automation.trigger
        else {
            // Not file-event triggered: not this source's concern (the
            // scheduler and the manual path own those); no skip record —
            // the delivery log only covers file-event traffic.
            continue;
        };
        if !events.contains(&kind) {
            skipped.push((
                automation.name.clone(),
                EventSkip::NotDeclared {
                    event_path: event.path.clone(),
                },
            ));
            continue;
        }
        if !path_under(&event.path, declared_path) {
            skipped.push((
                automation.name.clone(),
                EventSkip::OutsideScope {
                    event_path: event.path.clone(),
                    declared_path: declared_path.clone(),
                },
            ));
            continue;
        }
        fired.push((
            automation.name.clone(),
            TriggerEvent::FileEvent {
                path: event.path.clone(),
                kind,
            },
        ));
    }
    (fired, skipped)
}

/// Separator-bounded prefix match — `/downloads` does not match
/// `/downloads-old`. The same rule as the runner's `path_under` and the
/// watch table's `path_is_under`; re-tested here because the policy
/// guarantee rides on it.
fn path_under(candidate: &str, declared: &str) -> bool {
    let declared = declared.trim_end_matches('/');
    candidate == declared
        || candidate
            .strip_prefix(declared)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Capability;

    fn automation(name: &str, path: &str, events: &[FileEventKind]) -> Automation {
        Automation {
            name: name.to_string(),
            trigger: Trigger::FileEvent {
                path: path.to_string(),
                events: events.to_vec(),
            },
            capabilities: vec![Capability::Files],
            script: "return 1".to_string(),
        }
    }

    fn event(path: &str, action: &str) -> WatchEvent {
        WatchEvent {
            path: path.to_string(),
            action: action.to_string(),
        }
    }

    #[test]
    fn action_vocabulary_maps_to_declared_kinds() {
        assert_eq!(
            action_to_event_kind("created"),
            Some(FileEventKind::Created)
        );
        assert_eq!(
            action_to_event_kind("modified"),
            Some(FileEventKind::Modified)
        );
        assert_eq!(
            action_to_event_kind("deleted"),
            Some(FileEventKind::Deleted)
        );
        assert_eq!(action_to_event_kind("renamed"), None);
        assert_eq!(action_to_event_kind("watch-renamed"), None);
    }

    #[test]
    fn fires_only_within_the_declared_folder_scope() {
        // The AC's policy test: an automation scoped to ~/Downloads
        // does not fire for events anywhere else — including sibling
        // directories whose names share a prefix.
        let automation = automation("tidy-downloads", "~/Downloads", &[FileEventKind::Created]);
        // Inside the scope: fires.
        let (fired, skipped) = route(
            &event("~/Downloads/report.pdf", "created"),
            std::slice::from_ref(&automation),
        );
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].0, "tidy-downloads");
        assert_eq!(skipped.len(), 0);
        // The scope root itself: fires (the root is in scope).
        let (fired, _) = route(
            &event("~/Downloads", "created"),
            std::slice::from_ref(&automation),
        );
        assert_eq!(fired.len(), 1);
        // A sibling with a shared prefix: NOT in scope.
        let (fired, skipped) = route(
            &event("~/Downloads-old/x.pdf", "created"),
            std::slice::from_ref(&automation),
        );
        assert!(fired.is_empty());
        assert_eq!(skipped[0].1.kind(), "outside-scope");
        // A parent event: not in scope.
        let (fired, _) = route(&event("~/", "created"), std::slice::from_ref(&automation));
        assert!(fired.is_empty());
        // An unrelated folder: not in scope.
        let (fired, _) = route(
            &event("~/Documents/diary.txt", "created"),
            std::slice::from_ref(&automation),
        );
        assert!(fired.is_empty());
    }

    #[test]
    fn fires_only_for_declared_event_kinds() {
        let automation = automation("on-create", "~/Downloads", &[FileEventKind::Created]);
        let (fired, skipped) = route(&event("~/Downloads/a.txt", "modified"), &[automation]);
        assert!(fired.is_empty());
        assert_eq!(skipped[0].1.kind(), "not-declared");
    }

    #[test]
    fn unmapped_actions_skip_every_automation_typed() {
        let automations = vec![
            automation("a", "~/Downloads", &[FileEventKind::Created]),
            automation("b", "~/Documents", &[FileEventKind::Deleted]),
        ];
        let (fired, skipped) = route(&event("~/Downloads/x", "renamed"), &automations);
        assert!(fired.is_empty());
        assert_eq!(skipped.len(), 2);
        assert!(skipped
            .iter()
            .all(|(_, skip)| skip.kind() == "unmapped-action"));
    }

    #[test]
    fn one_event_can_fire_multiple_scoped_automations() {
        let automations = vec![
            automation("on-create", "~/Downloads", &[FileEventKind::Created]),
            automation(
                "deep-watch",
                "~/Downloads/inbox",
                &[FileEventKind::Created, FileEventKind::Modified],
            ),
        ];
        let (fired, _) = route(&event("~/Downloads/inbox/a.txt", "created"), &automations);
        assert_eq!(fired.len(), 2);
    }

    #[test]
    fn non_file_event_automations_are_not_routed() {
        let manual = Automation {
            name: "manual-thing".to_string(),
            trigger: Trigger::Manual,
            capabilities: vec![],
            script: String::new(),
        };
        let (fired, skipped) = route(&event("~/Downloads/a.txt", "created"), &[manual]);
        assert!(fired.is_empty());
        assert!(
            skipped.is_empty(),
            "manual automations are not file-event traffic"
        );
    }

    #[test]
    fn windows_style_paths_honor_both_separators() {
        let automation = automation(
            "win-watch",
            "C:\\Users\\me\\Downloads",
            &[FileEventKind::Created],
        );
        let (fired, _) = route(
            &event("C:\\Users\\me\\Downloads\\a.txt", "created"),
            &[automation],
        );
        assert_eq!(fired.len(), 1);
    }
}
