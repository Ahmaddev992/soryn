//! The first-run tour (0.4 D7.4): the state machine behind the welcome
//! overlay that introduces the surfaces 0.4 added — the indexed-folder
//! scope (stage 2), the multi-step planner (stage 1), the automation
//! editor and its bundled gallery (stage 3), and the privacy dashboard
//! (stage 6).
//!
//! Pure view-model, widget-free — the iced projection lives in
//! `crate::shell`. The rules the brief sets, and how this module
//! enforces each:
//!
//! - **Skippable, per step and all at once.** [`FirstRun::skip_step`]
//!   records the current step as skipped and moves on, and the shell's
//!   Escape/“Skip the tour” path ends the whole tour from anywhere. No
//!   step is a gate: every path out of the tour leaves the shell
//!   exactly as functional as before.
//! - **Keyboard-first.** Enter advances (the shell routes it), Escape
//!   skips the whole tour — one key, one exit, never a modal trap.
//!   The buttons mirror the same actions for the pointer user.
//! - **No dark patterns.** Every step's copy says what the surface
//!   does and what it does not (machine-local, no network); the only
//!   actions are Next, skip-this-step, and skip-tour. No dismiss
//!   guilt, no forced sequencing, no re-run: the completion flag is
//!   a settings-store preference ([`FIRST_RUN_COMPLETE_PREFERENCE`])
//!   written once, and [`FirstRun::should_start`] never opens the
//!   tour again once it is set — a user who skipped the tour is a
//!   user who declined it, not one to be asked again.

/// The persisted-completion preference key. `true` means the user
/// finished or explicitly skipped the tour: the shell never opens it
/// again on that machine. A missing key (the pre-0.4 file, a fresh
/// install) is the not-seen-yet state.
pub const FIRST_RUN_COMPLETE_PREFERENCE: &str = "first_run_complete";

/// The tour's steps, in presentation order.
pub const FIRST_RUN_STEPS: [FirstRunStep; 4] = [
    FirstRunStep::PickFolder,
    FirstRunStep::PlannerIntro,
    FirstRunStep::AutomationGallery,
    FirstRunStep::PrivacyDashboard,
];

/// One step of the tour. Each names a surface 0.4 shipped; a step
/// with a CTA can hand the user straight to it (the shell routes the
/// target), a step without one is pure introduction — the planner is
/// the intent bar already on screen, so there is nothing to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstRunStep {
    /// The indexed-folder scope (stage 2): what SORYN searches, and
    /// the one control the free tier limits. CTA deep-links to the
    /// settings' Indexed folders section.
    PickFolder,
    /// The multi-step planner (stage 1): type an intent in the bar,
    /// SORYN proposes a validated plan, the user approves, reorders,
    /// or rejects it before anything runs.
    PlannerIntro,
    /// The automation studio (stage 3): the editor plus the bundled
    /// first-party automations. CTA opens the editor.
    AutomationGallery,
    /// The privacy dashboard (stage 6): every persistence surface
    /// with a live count and a clear that deletes. CTA deep-links to
    /// the settings' Privacy section.
    PrivacyDashboard,
}

/// Where a step's call-to-action routes (the shell resolves each arm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtaTarget {
    /// Settings → Indexed folders (the stage-2 folder scope manager).
    FolderSettings,
    /// The automation editor overlay (the stage-3 studio).
    AutomationEditor,
    /// Settings → Privacy dashboard (the stage-6 one panel).
    PrivacyDashboard,
}

impl FirstRunStep {
    pub fn index(self) -> usize {
        FIRST_RUN_STEPS
            .iter()
            .position(|step| *step == self)
            .expect("every step appears in FIRST_RUN_STEPS")
    }

    /// The step's heading.
    pub fn title(self) -> &'static str {
        match self {
            FirstRunStep::PickFolder => "Choose what SORYN searches",
            FirstRunStep::PlannerIntro => "Ask, then approve the plan",
            FirstRunStep::AutomationGallery => "Automations you can trust",
            FirstRunStep::PrivacyDashboard => "Everything stays on this machine",
        }
    }

    /// The step's body copy. Honest and short: what the surface does,
    /// what it does not, nothing that pressures.
    pub fn body(self) -> Vec<&'static str> {
        match self {
            FirstRunStep::PickFolder => vec![
                "SORYN only searches folders you add — nothing is scanned without your say-so.",
                "Free tier indexes one folder; Pro lifts the limit.",
            ],
            FirstRunStep::PlannerIntro => vec![
                "Type an intent in the bar below. SORYN proposes a plan of validated steps.",
                "Nothing runs until you approve it — reorder or reject the plan first.",
            ],
            FirstRunStep::AutomationGallery => vec![
                "Automations run capabilities on a trigger — schedule, file event, or one press.",
                "Each declares its permissions, asks once, and every run lands in the audit log.",
            ],
            FirstRunStep::PrivacyDashboard => vec![
                "Settings → Privacy dashboard shows what SORYN knows and where, with a clear for each.",
                "All local, all the time: no network on any user-data path.",
            ],
        }
    }

    /// The CTA's label, when the step points at a surface. `None`
    /// steps are introduction-only (the planner is the on-screen bar).
    pub fn cta_label(self) -> Option<&'static str> {
        match self {
            FirstRunStep::PickFolder => Some("Open folder settings"),
            FirstRunStep::PlannerIntro => None,
            FirstRunStep::AutomationGallery => Some("Open the automation editor"),
            FirstRunStep::PrivacyDashboard => Some("Open the privacy dashboard"),
        }
    }

    /// The CTA's routing target, paired with [`FirstRunStep::cta_label`].
    pub fn cta(self) -> Option<CtaTarget> {
        match self {
            FirstRunStep::PickFolder => Some(CtaTarget::FolderSettings),
            FirstRunStep::PlannerIntro => None,
            FirstRunStep::AutomationGallery => Some(CtaTarget::AutomationEditor),
            FirstRunStep::PrivacyDashboard => Some(CtaTarget::PrivacyDashboard),
        }
    }

    /// The keyboard hint line the step renders — the same two bindings
    /// the shell actually honors, so the hint can never lie.
    pub fn keyboard_hint(self) -> &'static str {
        let _ = self;
        "Enter — next · Esc — skip the tour"
    }
}

/// The tour's state: the current step and the steps the user skipped.
/// Completion is not modeled here — finishing (advancing past the
/// last step, skipping the last step, skipping all, or following a
/// CTA) is the shell's signal to persist the preference and drop the
/// tour; the machine only reports that the tour finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstRun {
    step: usize,
    skipped: Vec<FirstRunStep>,
}

impl FirstRun {
    /// A fresh tour at the first step.
    pub fn start() -> Self {
        Self {
            step: 0,
            skipped: Vec::new(),
        }
    }

    /// Whether the shell should open the tour: only when the
    /// persisted preference says the user has not completed it. A
    /// completed tour never re-runs — the settings store's flag is
    /// the single source of that truth. Returning `Option` keeps the
    /// shell's field honest (`None` = not showing).
    pub fn should_start(complete: bool) -> Option<Self> {
        (!complete).then(Self::start)
    }

    /// The step currently shown.
    pub fn step(&self) -> FirstRunStep {
        FIRST_RUN_STEPS[self.step]
    }

    /// The "Step N of 4" progress label.
    pub fn progress(&self) -> String {
        format!("Step {} of {}", self.step + 1, FIRST_RUN_STEPS.len())
    }

    /// Whether the current step is the last one (the button says
    /// "Finish" rather than "Next").
    pub fn is_last(&self) -> bool {
        self.step + 1 == FIRST_RUN_STEPS.len()
    }

    /// The steps skipped so far, in skip order. Diagnostic/rendering
    /// value: an honest record of what the user declined to see.
    pub fn skipped(&self) -> &[FirstRunStep] {
        &self.skipped
    }

    /// Advance to the next step. Returns `true` when the tour just
    /// finished (this was the last step) — the shell completes it.
    pub fn advance(&mut self) -> bool {
        self.finish_step(false)
    }

    /// Skip the current step (recorded) and move on. Returns `true`
    /// when the tour just finished — skipping the last step ends it.
    pub fn skip_step(&mut self) -> bool {
        self.finish_step(true)
    }

    /// Whether the tour is over after this move; shared tail of
    /// [`FirstRun::advance`] and [`FirstRun::skip_step`].
    fn finish_step(&mut self, skipped: bool) -> bool {
        if skipped {
            self.skipped.push(self.step());
        }
        let finished = self.is_last();
        if !finished {
            self.step += 1;
        }
        finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC (walk): the tour presents the four steps in the brief's
    /// order, and advancing past the last reports completion exactly
    /// once.
    #[test]
    fn advance_walks_every_step_and_finishes_on_the_last() {
        let mut tour = FirstRun::start();
        assert_eq!(tour.step(), FirstRunStep::PickFolder);
        assert_eq!(tour.progress(), "Step 1 of 4");

        assert!(!tour.advance());
        assert_eq!(tour.step(), FirstRunStep::PlannerIntro);
        assert!(!tour.advance());
        assert_eq!(tour.step(), FirstRunStep::AutomationGallery);
        assert!(!tour.advance());
        assert_eq!(tour.step(), FirstRunStep::PrivacyDashboard);
        assert!(tour.is_last());

        // Last step: advancing finishes the tour — and a further
        // advance cannot happen (the shell drops the tour on finish).
        assert!(tour.advance());
        assert!(tour.skipped().is_empty());
    }

    /// AC (each step skippable): skipping from every position walks
    /// the remaining steps, records the skipped ones, and still
    /// finishes the tour — a user who skips everything has completed
    /// it, not deferred it.
    #[test]
    fn every_step_is_skippable_and_skipping_all_finishes() {
        for start in 0..FIRST_RUN_STEPS.len() {
            let mut tour = FirstRun::start();
            for _ in 0..start {
                assert!(!tour.advance());
            }
            // Skip from here to the end; each skip records the step.
            for (i, expected) in FIRST_RUN_STEPS[start..].iter().enumerate() {
                assert_eq!(tour.step(), *expected);
                let is_last_skip = i + 1 == FIRST_RUN_STEPS.len() - start;
                assert_eq!(
                    tour.skip_step(),
                    is_last_skip,
                    "only the last skip finishes"
                );
                assert!(tour.skipped().contains(expected));
            }
            // The last skip finished the tour.
            assert_eq!(tour.skipped().len(), FIRST_RUN_STEPS.len() - start);
        }
    }

    /// AC (re-run never forced): the persisted-complete state never
    /// opens the tour; the not-complete state does.
    #[test]
    fn should_start_never_reruns_a_completed_tour() {
        assert!(FirstRun::should_start(true).is_none());
        let tour = FirstRun::should_start(false).expect("incomplete state opens the tour");
        assert_eq!(tour.step(), FirstRunStep::PickFolder);
    }

    /// AC (no dark patterns): every step declares its CTA honestly —
    /// the labels and targets pair, and the planner step (whose
    /// surface is already on screen) has none to fake a destination.
    #[test]
    fn cta_labels_pair_with_targets_and_planner_has_none() {
        for step in FIRST_RUN_STEPS {
            assert_eq!(
                step.cta_label().is_some(),
                step.cta().is_some(),
                "{step:?} advertises a CTA without a target (or the reverse)"
            );
        }
        assert_eq!(
            FirstRunStep::PickFolder.cta(),
            Some(CtaTarget::FolderSettings)
        );
        assert_eq!(
            FirstRunStep::AutomationGallery.cta(),
            Some(CtaTarget::AutomationEditor)
        );
        assert_eq!(
            FirstRunStep::PrivacyDashboard.cta(),
            Some(CtaTarget::PrivacyDashboard)
        );
        assert_eq!(FirstRunStep::PlannerIntro.cta(), None);
    }

    /// AC (keyboard-first): the hint names exactly the bindings the
    /// shell honors for the tour — Enter advances, Escape skips all.
    #[test]
    fn keyboard_hint_names_the_real_bindings() {
        for step in FIRST_RUN_STEPS {
            let hint = step.keyboard_hint();
            assert!(hint.contains("Enter"), "{hint:?} omits Enter");
            assert!(hint.contains("Esc"), "{hint:?} omits Esc");
        }
    }
}
