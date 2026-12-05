//! Automation editor state (D3.2): the authoring surface's view-model.
//!
//! Widget-free by the shell's convention — the iced projection reads
//! these fields and routes messages back. The model owns the authoring
//! drafts (name, trigger, permissions, script), the permission
//! checklist mapped to the real policy model ([`soryn_automation::Capability`]
//! — the same grant vocabulary the bridge enforces at invocation), and
//! the dry-run state machine.
//!
//! Keyboard-first: every control is reachable — the permission
//! checklist is a cursor-navigable list (↑/↓ + Space, or the number
//! keys), the trigger cycles with `[`/`]`, and Save/Dry-run have
//! direct bindings. Nothing here requires a pointer.

use soryn_automation::{Automation, Capability, Trigger};

/// The editor's trigger draft: which trigger kind is selected plus the
/// kind-specific field drafts (schedule expression, watched path,
/// event kinds, capability-event subscription). The picker cycles the
/// kind; the fields render for the selected kind only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerDraft {
    /// The selected trigger kind, in [`TRIGGER_KINDS`] order.
    pub kind: TriggerKind,
    /// The schedule expression draft (schedule kind only).
    pub schedule: String,
    /// The watched-path draft (file-event kind only).
    pub path: String,
    /// The declared file-event kinds (file-event kind only); a new
    /// file-event trigger starts with Created declared.
    pub event_kinds: Vec<FileEventKindDraft>,
    /// The capability-event subscription drafts (capability-event
    /// kind only).
    pub capability: String,
    pub action: String,
}

impl Default for TriggerDraft {
    fn default() -> Self {
        Self {
            kind: TriggerKind::Manual,
            schedule: String::new(),
            path: String::new(),
            event_kinds: vec![FileEventKindDraft::Created],
            capability: String::new(),
            action: String::new(),
        }
    }
}

/// The trigger kinds the picker cycles, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Manual,
    Schedule,
    FileEvent,
    CapabilityEvent,
}

impl TriggerKind {
    /// Every kind, in cycle order.
    pub const ALL: [TriggerKind; 4] = [
        TriggerKind::Manual,
        TriggerKind::Schedule,
        TriggerKind::FileEvent,
        TriggerKind::CapabilityEvent,
    ];

    /// Stable label — the same vocabulary [`Trigger::kind`] reports.
    pub fn label(&self) -> &'static str {
        match self {
            TriggerKind::Manual => "manual",
            TriggerKind::Schedule => "schedule",
            TriggerKind::FileEvent => "file-event",
            TriggerKind::CapabilityEvent => "capability-event",
        }
    }

    /// The hint line for the selected kind's fields.
    pub fn hint(&self) -> &'static str {
        match self {
            TriggerKind::Manual => "Runs when you (or a plan step) run it.",
            TriggerKind::Schedule => "Cron-like expression, machine-local time.",
            TriggerKind::FileEvent => "Fires for declared event kinds under the path.",
            TriggerKind::CapabilityEvent => "Fires when the capability emits the action.",
        }
    }

    fn next(self) -> Self {
        let index = TriggerKind::ALL
            .iter()
            .position(|k| *k == self)
            .unwrap_or(0);
        TriggerKind::ALL[(index + 1) % TriggerKind::ALL.len()]
    }
}

/// The file-event kinds a file-event trigger can declare, as the
/// editor's checkbox state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEventKindDraft {
    Created,
    Modified,
    Deleted,
}

impl FileEventKindDraft {
    /// Every kind, in display order.
    pub const ALL: [FileEventKindDraft; 3] = [
        FileEventKindDraft::Created,
        FileEventKindDraft::Modified,
        FileEventKindDraft::Deleted,
    ];

    /// The stable wire name ([`soryn_automation::FileEventKind::as_str`]).
    pub fn label(&self) -> &'static str {
        match self {
            FileEventKindDraft::Created => "created",
            FileEventKindDraft::Modified => "modified",
            FileEventKindDraft::Deleted => "deleted",
        }
    }
}

/// Which trigger field a draft edit targets (D3.2) — the typed key
/// the shell's message carries so one message serves every
/// kind-specific field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerField {
    /// The schedule expression (schedule kind).
    Schedule,
    /// The watched path (file-event kind).
    Path,
    /// The capability-event subscription's capability name.
    CapabilityEventCapability,
    /// The capability-event subscription's action name.
    CapabilityEventAction,
}

/// One row of the permission checklist: the capability and whether the
/// automation declares it. The checklist IS the policy model's surface
/// — a checked row lands in the manifest's declared capabilities, and
/// the bridge denies any call outside the grant at run time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRow {
    /// The capability this row declares (or would).
    pub capability: Capability,
    /// Whether the automation declares this capability.
    pub checked: bool,
}

/// Why the editor refused a save or a dry-run. Typed, rendered as the
/// editor's notice line — never a silent no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorError {
    /// The name draft is empty or not a safe file stem.
    InvalidName(String),
    /// A trigger field is empty (schedule expression, watched path…).
    InvalidTrigger(String),
    /// The script draft is empty — nothing to run.
    EmptyScript,
    /// The backend refused the save; carries its typed reason.
    SaveRejected(String),
    /// The dry run failed; carries the runner's typed reason.
    DryRunFailed(String),
}

impl EditorError {
    /// Stable machine-readable kind, for tests and status lines.
    pub fn kind(&self) -> &'static str {
        match self {
            EditorError::InvalidName(_) => "invalid-name",
            EditorError::InvalidTrigger(_) => "invalid-trigger",
            EditorError::EmptyScript => "empty-script",
            EditorError::SaveRejected(_) => "save-rejected",
            EditorError::DryRunFailed(_) => "dry-run-failed",
        }
    }
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditorError::InvalidName(reason) => write!(f, "invalid name: {reason}"),
            EditorError::InvalidTrigger(reason) => write!(f, "invalid trigger: {reason}"),
            EditorError::EmptyScript => write!(f, "the script is empty — nothing to run"),
            EditorError::SaveRejected(reason) => write!(f, "save rejected: {reason}"),
            EditorError::DryRunFailed(reason) => write!(f, "dry run failed: {reason}"),
        }
    }
}

/// What a dry run reported. The stubbed environment answers every
/// capability call with a canned output, so the report is what WOULD
/// run — invocations and outcome, nothing executed for real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryRunReport {
    /// The script ran to completion against the stubs.
    Completed {
        /// Capability invocations the script made, in order —
        /// `capability · action · outcome` lines.
        invocations: Vec<String>,
        /// The script's return value, rendered.
        result: String,
    },
    /// The script failed (compile error, Lua error, timeout, denial).
    Failed { reason: String },
}

/// The automation editor's state: the drafts, the permission
/// checklist, and the last operation's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationEditor {
    open: bool,
    /// The automation-name draft. Also the file stem the store saves.
    name: String,
    /// The trigger draft (kind + kind-specific fields).
    trigger: TriggerDraft,
    /// The permission checklist, in [`Capability::ALL`] order.
    permissions: Vec<PermissionRow>,
    /// The cursor into the permission checklist (keyboard navigation).
    permission_cursor: usize,
    /// The LuaJIT script draft.
    script: String,
    /// The last save's outcome: `None` after a clean save (the notice
    /// line says so once), the typed rejection otherwise.
    last_save: Option<Result<String, EditorError>>,
    /// The last dry run's report, `None` until one runs.
    dry_run: Option<DryRunReport>,
}

impl AutomationEditor {
    pub fn new() -> Self {
        Self {
            open: false,
            name: String::new(),
            trigger: TriggerDraft {
                kind: TriggerKind::Manual,
                schedule: String::new(),
                path: String::new(),
                event_kinds: vec![FileEventKindDraft::Created],
                capability: String::new(),
                action: String::new(),
            },
            permissions: Capability::ALL
                .iter()
                .map(|capability| PermissionRow {
                    capability: *capability,
                    checked: false,
                })
                .collect(),
            permission_cursor: 0,
            script: String::new(),
            last_save: None,
            dry_run: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Open the editor on a blank automation (or re-open over the
    /// current drafts — a closed editor keeps its work in progress).
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Close the editor; drafts persist for the next open.
    pub fn close(&mut self) {
        self.open = false;
    }

    /// Reset every draft to the blank-automation state (New press).
    pub fn reset(&mut self) {
        *self = Self::new();
        self.open = true;
    }

    /// Load an existing automation into the editor (Edit flow). Every
    /// draft is set from the automation; the outcome lines clear.
    pub fn load_automation(&mut self, automation: &Automation) {
        let (kind, schedule, path, event_kinds, capability, action) = match &automation.trigger {
            Trigger::Manual => (
                TriggerKind::Manual,
                String::new(),
                String::new(),
                Vec::new(),
                String::new(),
                String::new(),
            ),
            Trigger::Schedule { schedule } => (
                TriggerKind::Schedule,
                schedule.clone(),
                String::new(),
                Vec::new(),
                String::new(),
                String::new(),
            ),
            Trigger::FileEvent { path, events } => (
                TriggerKind::FileEvent,
                String::new(),
                path.clone(),
                events
                    .iter()
                    .map(|kind| match kind {
                        soryn_automation::FileEventKind::Created => FileEventKindDraft::Created,
                        soryn_automation::FileEventKind::Modified => FileEventKindDraft::Modified,
                        soryn_automation::FileEventKind::Deleted => FileEventKindDraft::Deleted,
                    })
                    .collect(),
                String::new(),
                String::new(),
            ),
            Trigger::CapabilityEvent { capability, action } => (
                TriggerKind::CapabilityEvent,
                String::new(),
                String::new(),
                Vec::new(),
                capability.clone(),
                action.clone(),
            ),
        };
        self.open = true;
        self.name = automation.name.clone();
        self.trigger = TriggerDraft {
            kind,
            schedule,
            path,
            event_kinds,
            capability,
            action,
        };
        self.permissions = Capability::ALL
            .iter()
            .map(|capability| PermissionRow {
                capability: *capability,
                checked: automation.capabilities.contains(capability),
            })
            .collect();
        self.permission_cursor = 0;
        self.script = automation.script.clone();
        self.last_save = None;
        self.dry_run = None;
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_name(&mut self, name: String) {
        self.name = name;
    }

    pub fn trigger(&self) -> &TriggerDraft {
        &self.trigger
    }

    /// Cycle the trigger kind forward (`]`); fields for the new kind
    /// keep their drafts.
    pub fn cycle_trigger(&mut self) {
        self.trigger.kind = self.trigger.kind.next();
    }

    /// Cycle the trigger kind backward (`[`), wrapping — the keyboard
    /// picker's reverse direction.
    pub fn cycle_trigger_back(&mut self) {
        let all = TriggerKind::ALL;
        let index = all
            .iter()
            .position(|k| *k == self.trigger.kind)
            .unwrap_or(0);
        self.trigger.kind = all[(index + all.len() - 1) % all.len()];
    }

    pub fn set_schedule(&mut self, schedule: String) {
        self.trigger.schedule = schedule;
    }

    pub fn set_path(&mut self, path: String) {
        self.trigger.path = path;
    }

    /// Set one trigger field by the typed key — the shell's single
    /// message routes here.
    pub fn set_trigger_field(&mut self, field: TriggerField, value: String) {
        match field {
            TriggerField::Schedule => self.trigger.schedule = value,
            TriggerField::Path => self.trigger.path = value,
            TriggerField::CapabilityEventCapability => self.trigger.capability = value,
            TriggerField::CapabilityEventAction => self.trigger.action = value,
        }
    }

    /// Toggle one file-event kind in the checklist.
    pub fn toggle_event_kind(&mut self, kind: FileEventKindDraft) {
        let events = &mut self.trigger.event_kinds;
        if let Some(position) = events.iter().position(|k| *k == kind) {
            events.remove(position);
        } else {
            events.push(kind);
        }
    }

    pub fn set_capability_event(&mut self, capability: String, action: String) {
        self.trigger.capability = capability;
        self.trigger.action = action;
    }

    /// The permission checklist, in display order.
    pub fn permissions(&self) -> &[PermissionRow] {
        &self.permissions
    }

    /// The keyboard cursor into the checklist.
    pub fn permission_cursor(&self) -> usize {
        self.permission_cursor
    }

    /// Move the checklist cursor (↑/↓), wrapping.
    pub fn move_permission_cursor(&mut self, delta: isize) {
        let count = self.permissions.len() as isize;
        if count == 0 {
            return;
        }
        let current = self.permission_cursor as isize;
        self.permission_cursor = (current + delta).rem_euclid(count) as usize;
    }

    /// Toggle the capability at the checklist cursor (Space).
    pub fn toggle_permission_at_cursor(&mut self) {
        if let Some(row) = self.permissions.get_mut(self.permission_cursor) {
            row.checked = !row.checked;
        }
    }

    /// Toggle the named capability's checkbox (the pointer path and
    /// the number-key path both land here).
    pub fn toggle_permission(&mut self, capability: Capability) {
        if let Some(row) = self
            .permissions
            .iter_mut()
            .find(|row| row.capability == capability)
        {
            row.checked = !row.checked;
        }
    }

    pub fn script(&self) -> &str {
        &self.script
    }

    pub fn set_script(&mut self, script: String) {
        self.script = script;
    }

    /// The last save's outcome: `Some(Ok(name))` after a clean save,
    /// `Some(Err(reason))` after a rejection, `None` before any save.
    pub fn last_save(&self) -> Option<&Result<String, EditorError>> {
        self.last_save.as_ref()
    }

    /// Record a save's outcome (the backend's answer landed).
    pub fn save_finished(&mut self, outcome: Result<String, EditorError>) {
        self.last_save = Some(outcome);
    }

    /// The last dry run's report, if one has run.
    pub fn dry_run(&self) -> Option<&DryRunReport> {
        self.dry_run.as_ref()
    }

    /// Record a dry run's report (the backend's answer landed).
    pub fn dry_run_finished(&mut self, report: Result<DryRunReport, EditorError>) {
        self.dry_run = Some(report.unwrap_or_else(|error| DryRunReport::Failed {
            reason: error.to_string(),
        }));
    }

    /// Build the [`Automation`] the current drafts describe, validating
    /// first — the same validation the store's save runs, so the editor
    /// refuses before the backend ever sees a bad automation. The
    /// returned error is typed and rendered as the notice line.
    pub fn build(&self) -> Result<Automation, EditorError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(EditorError::InvalidName("name is empty".to_string()));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || name.contains("..")
        {
            return Err(EditorError::InvalidName(
                "name must be ASCII letters, digits, '-' or '_'".to_string(),
            ));
        }
        let trigger = match &self.trigger.kind {
            TriggerKind::Manual => Trigger::Manual,
            TriggerKind::Schedule => {
                let schedule = self.trigger.schedule.trim().to_string();
                if schedule.is_empty() {
                    return Err(EditorError::InvalidTrigger(
                        "schedule expression must not be empty".to_string(),
                    ));
                }
                Trigger::Schedule { schedule }
            }
            TriggerKind::FileEvent => {
                let path = self.trigger.path.trim().to_string();
                if path.is_empty() {
                    return Err(EditorError::InvalidTrigger(
                        "watched path must not be empty".to_string(),
                    ));
                }
                if self.trigger.event_kinds.is_empty() {
                    return Err(EditorError::InvalidTrigger(
                        "at least one event kind must be declared".to_string(),
                    ));
                }
                Trigger::FileEvent {
                    path,
                    events: self
                        .trigger
                        .event_kinds
                        .iter()
                        .map(|kind| match kind {
                            FileEventKindDraft::Created => soryn_automation::FileEventKind::Created,
                            FileEventKindDraft::Modified => {
                                soryn_automation::FileEventKind::Modified
                            }
                            FileEventKindDraft::Deleted => soryn_automation::FileEventKind::Deleted,
                        })
                        .collect(),
                }
            }
            TriggerKind::CapabilityEvent => {
                let capability = self.trigger.capability.trim().to_string();
                let action = self.trigger.action.trim().to_string();
                if capability.is_empty() || action.is_empty() {
                    return Err(EditorError::InvalidTrigger(
                        "capability-event needs both a capability and an action".to_string(),
                    ));
                }
                Trigger::CapabilityEvent { capability, action }
            }
        };
        if self.script.trim().is_empty() {
            return Err(EditorError::EmptyScript);
        }
        let capabilities = self
            .permissions
            .iter()
            .filter(|row| row.checked)
            .map(|row| row.capability)
            .collect();
        Ok(Automation {
            name,
            trigger,
            capabilities,
            script: self.script.clone(),
        })
    }
}

/// Render one [`soryn_automation::InvocationRecord`]-shaped row as the
/// dry-run report's `capability · action · outcome` line. Pure — the
/// same vocabulary the plan strip and audit log use.
pub fn invocation_line(capability: &str, action: &str, outcome: &str) -> String {
    format!("{capability} · {action} · {outcome}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D3.2: the checklist maps to the real policy model — every
    /// capability appears exactly once, in stable order, unchecked.
    #[test]
    fn permission_checklist_maps_the_policy_model() {
        let editor = AutomationEditor::new();
        let rows = editor.permissions();
        assert_eq!(rows.len(), Capability::ALL.len());
        for (row, capability) in rows.iter().zip(Capability::ALL) {
            assert_eq!(row.capability, capability);
            assert!(!row.checked, "{capability:?} starts unchecked");
        }
    }

    /// D3.2: the trigger picker cycles every kind and keeps drafts.
    #[test]
    fn trigger_picker_cycles_and_keeps_drafts() {
        let mut editor = AutomationEditor::new();
        assert_eq!(editor.trigger().kind, TriggerKind::Manual);
        editor.set_schedule("0 9 * * *".to_string());
        editor.cycle_trigger();
        assert_eq!(editor.trigger().kind, TriggerKind::Schedule);
        assert_eq!(editor.trigger().schedule, "0 9 * * *");
        for _ in 0..3 {
            editor.cycle_trigger();
        }
        assert_eq!(editor.trigger().kind, TriggerKind::Manual);
    }

    /// D3.2: keyboard checklist navigation — the cursor wraps and
    /// Space toggles the row under it.
    #[test]
    fn keyboard_checklist_navigation_wraps_and_toggles() {
        let mut editor = AutomationEditor::new();
        editor.move_permission_cursor(-1);
        assert_eq!(
            editor.permission_cursor(),
            Capability::ALL.len() - 1,
            "Up from the top wraps to the last row"
        );
        editor.toggle_permission_at_cursor();
        assert!(editor.permissions()[Capability::ALL.len() - 1].checked);
        editor.move_permission_cursor(1);
        assert_eq!(
            editor.permission_cursor(),
            0,
            "Down from the last wraps to the first"
        );
    }

    /// D3.2: build() validates before the backend sees anything —
    /// empty name, empty schedule, no event kinds, empty script.
    #[test]
    fn build_validates_before_the_backend_sees_it() {
        let mut editor = AutomationEditor::new();
        assert_eq!(editor.build().unwrap_err().kind(), "invalid-name");

        editor.set_name("nightly-sweep".to_string());
        assert_eq!(editor.build().unwrap_err().kind(), "empty-script");

        editor.set_script("return 1".to_string());
        editor.cycle_trigger(); // schedule
        assert_eq!(editor.build().unwrap_err().kind(), "invalid-trigger");

        editor.set_schedule("0 9 * * *".to_string());
        let automation = editor.build().expect("valid automation");
        assert_eq!(automation.name, "nightly-sweep");
        assert_eq!(automation.trigger.kind(), "schedule");
        assert!(automation.capabilities.is_empty());
    }

    /// D3.2: a built automation round-trips through the D3.1 manifest
    /// format identically — the editor's output is the store's input,
    /// byte-for-byte in structure.
    #[test]
    fn built_automation_round_trips_through_the_manifest_format() {
        let mut editor = AutomationEditor::new();
        editor.set_name("tidy-downloads".to_string());
        editor.cycle_trigger();
        editor.cycle_trigger(); // file-event
        editor.set_path("~/Downloads".to_string());
        editor.toggle_event_kind(FileEventKindDraft::Created);
        editor.toggle_event_kind(FileEventKindDraft::Modified);
        editor.toggle_permission(Capability::Files);
        editor.set_script("return automation.files.list()".to_string());
        let automation = editor.build().expect("valid automation");

        let manifest = automation.manifest();
        let json = serde_json::to_string(&manifest).unwrap();
        let parsed: soryn_automation::AutomationManifest = serde_json::from_str(&json).unwrap();
        let reloaded =
            soryn_automation::validate_manifest(parsed, automation.script.clone()).unwrap();
        assert_eq!(reloaded, automation);
    }

    /// D3.2: loading an existing automation fills every draft — the
    /// Edit flow starts where the automation actually is.
    #[test]
    fn loading_an_automation_fills_every_draft() {
        let automation = Automation {
            name: "invoice-summary".into(),
            trigger: Trigger::CapabilityEvent {
                capability: "ocr".into(),
                action: "finished".into(),
            },
            capabilities: vec![Capability::Ai, Capability::Files],
            script: "return 1".into(),
        };
        let mut editor = AutomationEditor::new();
        editor.load_automation(&automation);
        assert!(editor.is_open());
        assert_eq!(editor.name(), "invoice-summary");
        assert_eq!(editor.trigger().kind, TriggerKind::CapabilityEvent);
        assert_eq!(editor.trigger().capability, "ocr");
        let checked: Vec<_> = editor
            .permissions()
            .iter()
            .filter(|row| row.checked)
            .map(|row| row.capability)
            .collect();
        assert_eq!(checked, vec![Capability::Files, Capability::Ai]);
        assert_eq!(editor.script(), "return 1");
    }

    /// D3.2: a dry-run failure lands as the report's Failed case —
    /// the editor renders the reason, never a fake success.
    #[test]
    fn dry_run_failure_is_typed_and_rendered() {
        let mut editor = AutomationEditor::new();
        editor.dry_run_finished(Err(EditorError::DryRunFailed(
            "compile: unexpected symbol near ')'".to_string(),
        )));
        match editor.dry_run() {
            Some(DryRunReport::Failed { reason }) => {
                assert!(reason.contains("unexpected symbol"));
            }
            other => panic!("expected a failed report, got {other:?}"),
        }
    }

    /// D3.2: invocation lines use the shared vocabulary.
    #[test]
    fn invocation_lines_use_the_shared_vocabulary() {
        assert_eq!(
            invocation_line("ai", "capability", "ok"),
            "ai · capability · ok"
        );
    }

    /// D3.2 acceptance (1) — the editor round-trip, golden: author an
    /// automation through the editor's own mutation surface, persist
    /// it through the real store, reload it, load it back into a
    /// fresh editor, and assert the reloaded drafts rebuild the same
    /// automation. Persisted == authored, byte for byte in structure.
    #[test]
    fn authored_automation_persists_and_reloads_identically() {
        let dir = tempfile::TempDir::new().expect("temp store dir");
        let store = soryn_automation::AutomationStore::new(dir.path());

        // Author through the editor: name, file-event trigger with
        // two declared kinds, two granted capabilities, a script.
        let mut author = AutomationEditor::new();
        author.set_name("tidy-downloads".to_string());
        author.cycle_trigger();
        author.cycle_trigger(); // file-event
        author.set_path("~/Downloads".to_string());
        author.toggle_event_kind(FileEventKindDraft::Created);
        author.toggle_event_kind(FileEventKindDraft::Modified);
        author.toggle_permission(Capability::Files);
        author.toggle_permission(Capability::Ui);
        author.set_script("return automation.call(\"files\", \"list\", {})".to_string());
        let authored = author.build().expect("the drafts are valid");

        // Persist through the real store (the Save press's backend).
        store.save(&authored).expect("the store accepts it");

        // Reload from disk (the settings list's load path).
        let reloaded = store.load(&authored.name).expect("the store returns it");
        assert_eq!(reloaded, authored, "persisted == authored");

        // Load into a fresh editor (the Edit flow) and rebuild: the
        // drafts carry everything the automation needs, nothing less.
        let mut reopened = AutomationEditor::new();
        reopened.load_automation(&reloaded);
        let rebuilt = reopened.build().expect("the reloaded drafts are valid");
        assert_eq!(rebuilt, authored, "reloaded drafts rebuild the same");
    }
}
