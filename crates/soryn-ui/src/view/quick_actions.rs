//! Quick actions as data (D4.4): the palette's quick-action row is a
//! model, not two hardcoded lines. Its entries come from two sources —
//! lab-output derivation (the stage-2 `lab.usage_timings` rankings:
//! slowest capability by median gap, kinds ranked by recent use — the
//! pipeline's own "files ranked by recent use" report) and the user's
//! pinned capabilities (persisted in the settings store, restored at
//! boot). The view renders whatever this model lists; the shell routes
//! each entry's activation.

/// How many pins the model keeps. Mirrors the settings store's cap
/// ([soryn_core::QUICK_ACTION_PINS_CAP]) so the in-memory model can
/// never disagree with what the store would persist.
pub const QUICK_ACTION_PINS_CAP: usize = 6;

/// What activating a quick action does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickActionKind {
    /// Invoke a pinned capability now — through the same palette
    /// dispatch the catalog entries use (pane flows for `search.*` /
    /// `chat.*`, plan-previewed invocation for everything else).
    Pinned(String),
    /// Run the lab usage-timings summary for a derived ranking.
    Derived(DerivedKind),
}

/// Which lab ranking a derived quick action renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedKind {
    /// The slowest capability by median gap — the pipeline's own
    /// first row (rows arrive slowest-cadence first).
    Slowest,
    /// Kinds re-ranked by last-seen instant, descending.
    Recent,
}

/// One quick action as the row renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAction {
    /// Stable key for widget identity and test assertions:
    /// `derived:slowest`, `derived:recent`, or `pinned:<capability>`.
    pub key: String,
    /// The button label.
    pub label: String,
    /// What activation does.
    pub kind: QuickActionKind,
}

/// The quick-action row: derived entries first, pins in pin order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickActionsModel {
    pins: Vec<String>,
}

impl QuickActionsModel {
    pub fn new(pins: Vec<String>) -> Self {
        let mut pins: Vec<String> = pins
            .into_iter()
            .map(|pin| pin.trim().to_string())
            .filter(|pin| !pin.is_empty())
            .collect();
        pins.truncate(QUICK_ACTION_PINS_CAP);
        Self { pins }
    }

    pub fn pins(&self) -> &[String] {
        &self.pins
    }

    /// Pin a capability: appended (moved to the end when already
    /// pinned). Returns whether the model changed — the shell persists
    /// only on change.
    pub fn pin(&mut self, capability: &str) -> bool {
        let id = capability.trim();
        if id.is_empty() {
            return false;
        }
        self.pins.retain(|existing| existing != id);
        self.pins.push(id.to_string());
        if self.pins.len() > QUICK_ACTION_PINS_CAP {
            let overflow = self.pins.len() - QUICK_ACTION_PINS_CAP;
            self.pins.drain(..overflow);
        }
        true
    }

    /// Unpin a capability. Returns whether the model changed.
    pub fn unpin(&mut self, capability: &str) -> bool {
        let id = capability.trim();
        let before = self.pins.len();
        self.pins.retain(|existing| existing != id);
        self.pins.len() != before
    }

    pub fn is_pinned(&self, capability: &str) -> bool {
        self.pins.iter().any(|pin| pin == capability)
    }

    /// The row's entries, in render order: derived rankings first,
    /// then pins in pin order. `usage_present` gates the derived
    /// entries on the session having usage events at all — with an
    /// empty usage log there is nothing to derive from, and pressing
    /// the lab pipeline would be fake data. (Derivation degrades
    /// typed at the outcome, not here: a lab run that returns no rows
    /// answers with a denial that names the missing derivation —
    /// pressing again after real usage is never dead.)
    pub fn actions(&self, usage_present: bool) -> Vec<QuickAction> {
        let mut actions = Vec::new();
        if usage_present {
            actions.push(QuickAction {
                key: "derived:slowest".to_string(),
                label: "slowest capability".to_string(),
                kind: QuickActionKind::Derived(DerivedKind::Slowest),
            });
            actions.push(QuickAction {
                key: "derived:recent".to_string(),
                label: "top by recent use".to_string(),
                kind: QuickActionKind::Derived(DerivedKind::Recent),
            });
        }
        for pin in &self.pins {
            actions.push(QuickAction {
                key: format!("pinned:{pin}"),
                label: pin.clone(),
                kind: QuickActionKind::Pinned(pin.clone()),
            });
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_entries_gate_on_session_usage() {
        let model = QuickActionsModel::new(vec!["search.query".to_string()]);
        // No session usage: the derived entries stay off — deriving
        // from nothing would be fake data. Pins are user data and
        // still render.
        let actions = model.actions(false);
        assert_eq!(
            actions
                .iter()
                .map(|action| action.key.as_str())
                .collect::<Vec<_>>(),
            ["pinned:search.query"]
        );

        // Once capabilities have run, the derived entries are live and
        // pins render, in that order.
        let actions = model.actions(true);
        assert_eq!(
            actions
                .iter()
                .map(|action| action.key.as_str())
                .collect::<Vec<_>>(),
            ["derived:slowest", "derived:recent", "pinned:search.query"]
        );

        // Pins are user data, not lab output: they render even when
        // the session has no usage events — only the derived entries
        // gate on it.
        let actions = model.actions(false);
        assert_eq!(
            actions
                .iter()
                .map(|action| action.key.as_str())
                .collect::<Vec<_>>(),
            ["pinned:search.query"]
        );
    }

    #[test]
    fn pin_unpin_round_trips_through_the_model() {
        let mut model = QuickActionsModel::new(Vec::new());
        assert!(model.pin("search.query"));
        assert!(model.pin("chat.respond"));
        assert!(model.is_pinned("search.query"));
        // Re-pin refreshes order, no duplicate.
        assert!(model.pin("search.query"));
        assert_eq!(model.pins(), ["chat.respond", "search.query"]);
        // Unpin is exact-match; an unknown id changes nothing.
        assert!(model.unpin("chat.respond"));
        assert!(!model.unpin("chat.respond"));
        assert_eq!(model.pins(), ["search.query"]);
        // Blank ids never enter the model.
        assert!(!model.pin("   "));
        assert!(model.pins() == ["search.query"]);
    }

    #[test]
    fn pins_capped_and_restored_from_settings() {
        // Boot restore: the settings store's list flows in as-is.
        let model = QuickActionsModel::new(vec!["a.b".to_string(), "c.d".to_string()]);
        assert_eq!(model.pins(), ["a.b", "c.d"]);
        // A blank entry in a hand-edited file degrades off, never panics.
        let model = QuickActionsModel::new(vec!["a.b".to_string(), "  ".to_string()]);
        assert_eq!(model.pins(), ["a.b"]);

        let mut model = QuickActionsModel::new(Vec::new());
        for index in 0..QUICK_ACTION_PINS_CAP + 2 {
            model.pin(&format!("cap.test{index}"));
        }
        assert_eq!(model.pins().len(), QUICK_ACTION_PINS_CAP);
        assert_eq!(model.pins()[0], "cap.test2");
    }
}
