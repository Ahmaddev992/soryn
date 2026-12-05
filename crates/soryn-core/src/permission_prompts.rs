//! Permission prompts (D6.3): first-run and changed-permission-set
//! approval for automations and Rhai plugins, remembered per subject
//! with a machine-local grant list.
//!
//! Trust shape: every automation and plugin *declares* its
//! capabilities (the automation manifest's `capabilities`, the plugin
//! manifest's `[capabilities]` section). The declared set is compared
//! against the grant record this module persists in `soryn.toml`:
//!
//! - no record → the first run prompts (`PromptFirst`);
//! - a record whose scopes differ from the declared set → the run
//!   re-prompts (`PromptChanged`) — a permission change is a new
//!   permission, however it arrived;
//! - a matching record → the run proceeds (`Granted`);
//! - a record the user revoked → the run is blocked with a typed
//!   denial (`Revoked`), and only a fresh approval from the settings
//!   grant list lifts it. Revocation wins over set changes: the user
//!   said no, and a manifest edit must not resurrect a dead grant.
//!
//! The prompt itself is not new plumbing: it goes through the existing
//! approval bridge — `PermissionStore::request` files a pending grant
//! per scope under the *subject's own principal* (the subject key,
//! e.g. `automation:nightly-sweep`), and the shell surfaces pending
//! grants exactly as it surfaces every other approval. Approval
//! remembers the record (that is the persistence the AC names);
//! rejection drops the request and leaves nothing remembered.
//!
//! "Exactly once": a pending request is filed only when none is open
//! for the subject's scopes — a re-run while the prompt is open never
//! duplicates it, and an approved subject never re-prompts (the
//! record matches). The record is machine-local and deliberately NOT
//! carried by the signed settings export: importing another machine's
//! grant ledger would authorize code without this machine's user ever
//! seeing the prompt.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::permission::{PendingGrant, PermissionStore, Principal, Scope};
use crate::settings::{Settings, SettingsError};

/// How many grant records `soryn.toml` holds — automations plus
/// plugins on one machine. Bounded like every other list section so a
/// churned install cannot grow the file unbounded; removing an
/// automation/plugin and re-approving replaces in place.
pub const PERMISSION_GRANTS_CAP: usize = 256;

/// What kind of subject a grant record describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionSubjectKind {
    /// A LuaJIT automation (the manifest's name).
    Automation,
    /// A Rhai plugin (the manifest's name).
    Plugin,
}

impl PermissionSubjectKind {
    /// Stable wire name, the key's prefix.
    pub fn as_str(&self) -> &'static str {
        match self {
            PermissionSubjectKind::Automation => "automation",
            PermissionSubjectKind::Plugin => "plugin",
        }
    }
}

/// The subject of a permission grant: an automation or plugin by name.
/// The key (`automation:nightly-sweep`) is the record's identity, the
/// pending-grant principal, and the settings surface's row id — one
/// string, everywhere.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PermissionSubject {
    pub kind: PermissionSubjectKind,
    pub name: String,
}

impl PermissionSubject {
    pub fn automation(name: impl Into<String>) -> Self {
        Self {
            kind: PermissionSubjectKind::Automation,
            name: name.into(),
        }
    }

    pub fn plugin(name: impl Into<String>) -> Self {
        Self {
            kind: PermissionSubjectKind::Plugin,
            name: name.into(),
        }
    }

    /// The stable key: `<kind>:<name>`.
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.name)
    }

    /// The principal the subject's pending grants file under — the
    /// approval bridge groups a subject's prompts by it.
    pub fn principal(&self) -> Principal {
        Principal::new(self.key())
    }

    /// Parse a key back into a subject. Unknown kinds and malformed
    /// keys are typed `None`, never a guessed subject.
    pub fn parse_key(key: &str) -> Option<Self> {
        let (kind, name) = key.split_once(':')?;
        let kind = match kind {
            "automation" => PermissionSubjectKind::Automation,
            "plugin" => PermissionSubjectKind::Plugin,
            _ => return None,
        };
        if name.is_empty() {
            return None;
        }
        Some(Self {
            kind,
            name: name.to_string(),
        })
    }
}

impl fmt::Display for PermissionSubject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.key())
    }
}

/// The remembered approval for one subject: the exact scope set the
/// user approved, when, and whether it has since been revoked. The
/// scope list is the *set* the user saw in the prompt — a later
/// manifest that declares anything else no longer matches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionGrantRecord {
    /// The subject key (`automation:nightly-sweep`).
    pub subject: String,
    /// The approved scope names, in approval order (display order).
    pub scopes: Vec<String>,
    /// Unix ms of the approval.
    pub approved_at_ms: u64,
    /// A revoked record is a tombstone: it blocks with a typed denial
    /// instead of re-prompting, until a fresh approval clears it.
    pub revoked: bool,
}

/// What the gate decided about a run's declared permission set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionPromptDecision {
    /// A matching, non-revoked record exists — the run proceeds.
    Granted,
    /// No record — first run, prompt and file the pending grants.
    PromptFirst,
    /// A record exists but the declared set differs — re-prompt.
    PromptChanged,
    /// The user revoked the grant — block with a typed denial.
    Revoked,
}

impl PermissionPromptDecision {
    /// Stable machine-readable kind, for status lines and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            PermissionPromptDecision::Granted => "granted",
            PermissionPromptDecision::PromptFirst => "prompt-first",
            PermissionPromptDecision::PromptChanged => "prompt-changed",
            PermissionPromptDecision::Revoked => "revoked",
        }
    }

    /// True when the decision requires the approval bridge (a prompt).
    pub fn is_prompt(&self) -> bool {
        matches!(
            self,
            PermissionPromptDecision::PromptFirst | PermissionPromptDecision::PromptChanged
        )
    }
}

/// Order-insensitive scope-set equality: the same permissions declared
/// in a different order are the same permission set. Duplicates
/// collapse — a manifest listing `ai` twice declares one scope.
fn same_scope_set(a: &[String], b: &[String]) -> bool {
    fn normalized(v: &[String]) -> Vec<String> {
        let mut sorted: Vec<String> = v.to_vec();
        sorted.sort();
        sorted.dedup();
        sorted
    }
    normalized(a) == normalized(b)
}

/// The pure gate: compare the declared scope set against the record.
/// Every caller (backend run gates, tests, the settings surface's
/// status line) gets the same answer for the same inputs.
pub fn decide_permission_prompt(
    declared: &[String],
    record: Option<&PermissionGrantRecord>,
) -> PermissionPromptDecision {
    match record {
        Some(record) if record.revoked => PermissionPromptDecision::Revoked,
        Some(record) if same_scope_set(declared, &record.scopes) => {
            PermissionPromptDecision::Granted
        }
        Some(_) => PermissionPromptDecision::PromptChanged,
        None => PermissionPromptDecision::PromptFirst,
    }
}

/// Why the gate refused a run. Typed, user-visible, and distinct:
/// a prompt is recoverable by approving it, a revocation only by a
/// fresh approval from the grant list.
#[derive(Debug, thiserror::Error)]
pub enum PermissionPromptError {
    /// The subject needs approval before it runs; the pending grants
    /// are filed under its principal for the shell to surface.
    #[error("permission prompt open for {subject}: {} the requested scope(s) to run it",
            if *.first { "first run — approve" } else { "the declared permissions changed — re-approve" })]
    PromptOpen {
        subject: String,
        /// The scopes awaiting approval.
        scopes: Vec<String>,
        /// `true` on the first run, `false` when the declared set
        /// changed after an approval (the copy differs in the UI).
        first: bool,
    },
    /// The grant was revoked: the run is blocked until the user
    /// approves it again from the settings grant list.
    #[error(
        "grant for {subject} was revoked: approve it again from the settings permission list \
         to run it"
    )]
    Revoked { subject: String },
}

impl PermissionPromptError {
    /// Stable machine-readable kind, for status lines and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            PermissionPromptError::PromptOpen { .. } => "prompt-open",
            PermissionPromptError::Revoked { .. } => "revoked",
        }
    }
}

/// Map a gate decision to the run's outcome: `Granted` passes the
/// declared scopes back; a prompt and a revocation fail typed with
/// the scopes the prompt carries. Pure — the shell files the pending
/// grants ( [`file_permission_prompts`] ) only when this returned a
/// prompt, so "exactly once" stays a property of the whole flow.
pub fn enforce_permission_prompt(
    subject: &PermissionSubject,
    declared: &[String],
    decision: &PermissionPromptDecision,
) -> Result<(), PermissionPromptError> {
    match decision {
        PermissionPromptDecision::Granted => Ok(()),
        PermissionPromptDecision::PromptFirst => Err(PermissionPromptError::PromptOpen {
            subject: subject.key(),
            scopes: declared.to_vec(),
            first: true,
        }),
        PermissionPromptDecision::PromptChanged => Err(PermissionPromptError::PromptOpen {
            subject: subject.key(),
            scopes: declared.to_vec(),
            first: false,
        }),
        PermissionPromptDecision::Revoked => Err(PermissionPromptError::Revoked {
            subject: subject.key(),
        }),
    }
}

/// File the subject's pending grants through the existing approval
/// bridge — but only for scopes with no open request yet. This is the
/// "exactly once" half: a second call while the prompt is open files
/// nothing (the returned vec is empty), and an approved subject's
/// pending queue is drained by approval before the record matches.
pub fn file_permission_prompts(
    store: &mut PermissionStore,
    subject: &PermissionSubject,
    scopes: &[Scope],
) -> Vec<PendingGrant> {
    let principal = subject.principal();
    let already_pending: Vec<String> = store
        .pending_for_principal(&principal)
        .into_iter()
        .map(|grant| grant.scope.to_string())
        .collect();
    scopes
        .iter()
        .filter(|scope| !already_pending.contains(&scope.to_string()))
        .map(|scope| store.request(principal.clone(), scope.clone()))
        .collect()
}

impl Settings {
    /// Every grant record, in approval order — the settings surface's
    /// grant list. Revoked records stay (tombstones, so a revoked
    /// subject cannot be silently re-prompted by a manifest edit).
    pub fn permission_grants(&self) -> &[PermissionGrantRecord] {
        &self.permission_grants
    }

    /// The record for one subject, if any.
    pub fn permission_grant(&self, subject_key: &str) -> Option<&PermissionGrantRecord> {
        self.permission_grants
            .iter()
            .find(|record| record.subject == subject_key)
    }

    /// The gate's decision for a subject's declared scopes — the same
    /// [`decide_permission_prompt`] answer, fed from the persisted
    /// record.
    pub fn permission_prompt_decision(
        &self,
        subject: &PermissionSubject,
        declared: &[String],
    ) -> PermissionPromptDecision {
        decide_permission_prompt(declared, self.permission_grant(&subject.key()))
    }

    /// Remember an approval: replace-by-subject (re-approving a
    /// changed set updates the record; re-approving a revoked one
    /// clears the tombstone). Overflow past
    /// [`PERMISSION_GRANTS_CAP`] is a typed error, never a silent
    /// drop — a silently dropped approval would be a grant nobody
    /// approved.
    pub fn record_permission_grant(
        &mut self,
        subject: &PermissionSubject,
        scopes: Vec<String>,
        approved_at_ms: u64,
    ) -> Result<(), SettingsError> {
        if scopes.is_empty() {
            return Err(SettingsError::InvalidPermissionGrant(
                "a grant must name at least one scope".to_string(),
            ));
        }
        let key = subject.key();
        let existing = self
            .permission_grants
            .iter_mut()
            .find(|record| record.subject == key);
        match existing {
            Some(record) => {
                record.scopes = scopes;
                record.approved_at_ms = approved_at_ms;
                record.revoked = false;
            }
            None => {
                if self.permission_grants.len() >= PERMISSION_GRANTS_CAP {
                    return Err(SettingsError::InvalidPermissionGrant(format!(
                        "the permission grant list is full ({PERMISSION_GRANTS_CAP}); \
                         revoke a grant to add another"
                    )));
                }
                self.permission_grants.push(PermissionGrantRecord {
                    subject: key,
                    scopes,
                    approved_at_ms,
                    revoked: false,
                });
            }
        }
        Ok(())
    }

    /// Revoke a subject's grant: the record stays as a tombstone and
    /// the gate blocks with a typed denial. Unknown subjects fail
    /// typed — revoking a grant that was never given must not
    /// pretend it existed.
    pub fn revoke_permission_grant(&mut self, subject_key: &str) -> Result<(), SettingsError> {
        let record = self
            .permission_grants
            .iter_mut()
            .find(|record| record.subject == subject_key)
            .ok_or_else(|| {
                SettingsError::InvalidPermissionGrant(format!(
                    "no permission grant for {subject_key:?}"
                ))
            })?;
        record.revoked = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn record(subject: &str, names: &[&str], revoked: bool) -> PermissionGrantRecord {
        PermissionGrantRecord {
            subject: subject.to_string(),
            scopes: scopes(names),
            approved_at_ms: 1_700_000_000_000,
            revoked,
        }
    }

    /// `record` over already-built scope strings (tests sharing a
    /// declared set between the gate input and the record).
    fn record_scopes(subject: &str, names: Vec<String>, revoked: bool) -> PermissionGrantRecord {
        PermissionGrantRecord {
            subject: subject.to_string(),
            scopes: names,
            approved_at_ms: 1_700_000_000_000,
            revoked,
        }
    }

    #[test]
    fn subject_keys_round_trip_and_parse_typed() {
        for subject in [
            PermissionSubject::automation("nightly-sweep"),
            PermissionSubject::plugin("invoice-demo"),
        ] {
            let key = subject.key();
            assert_eq!(PermissionSubject::parse_key(&key), Some(subject.clone()));
            assert_eq!(subject.to_string(), key);
            assert_eq!(subject.principal().as_str(), key);
        }
        assert_eq!(PermissionSubject::parse_key("automation:"), None);
        assert_eq!(PermissionSubject::parse_key("cron:jobs"), None);
        assert_eq!(PermissionSubject::parse_key("no-separator"), None);
    }

    /// The AC-1 gate: no record → first-run prompt; a matching record
    /// → granted. The pure decision both the backend and the settings
    /// surface share.
    #[test]
    fn first_run_prompts_and_a_matching_record_is_granted() {
        let declared = scopes(&["automation.ai", "automation.files"]);
        let subject = PermissionSubject::automation("nightly-sweep");

        let decision = decide_permission_prompt(&declared, None);
        assert_eq!(decision, PermissionPromptDecision::PromptFirst);
        assert!(decision.is_prompt());

        let decision = decide_permission_prompt(
            &declared,
            Some(&record(
                &subject.key(),
                &["automation.files", "automation.ai"],
                false,
            )),
        );
        assert_eq!(decision, PermissionPromptDecision::Granted);
        assert!(!decision.is_prompt());
    }

    /// Set equality is order-insensitive and duplicate-collapsed: the
    /// user approved a set of permissions, not a sequence.
    #[test]
    fn scope_sets_compare_order_insensitively() {
        let record = record(
            "automation:x",
            &["automation.files", "automation.ai"],
            false,
        );
        assert_eq!(
            decide_permission_prompt(
                &scopes(&["automation.ai", "automation.files"]),
                Some(&record)
            ),
            PermissionPromptDecision::Granted
        );
        assert_eq!(
            decide_permission_prompt(
                &scopes(&["automation.ai", "automation.files", "automation.ai"]),
                Some(&record)
            ),
            PermissionPromptDecision::Granted
        );
    }

    /// The AC-2 gate: a declared set that differs from the remembered
    /// one re-prompts, and a revoked record denies — including when
    /// the set would otherwise match (revocation wins over changes).
    #[test]
    fn changed_sets_re_prompt_and_revocation_denies() {
        let declared = scopes(&["automation.ai", "automation.files"]);
        let subject = PermissionSubject::automation("nightly-sweep");

        let grown = decide_permission_prompt(
            &declared,
            Some(&record(&subject.key(), &["automation.ai"], false)),
        );
        assert_eq!(grown, PermissionPromptDecision::PromptChanged);
        assert!(grown.is_prompt());

        let revoked = decide_permission_prompt(
            &declared,
            Some(&record_scopes(&subject.key(), declared.clone(), true)),
        );
        assert_eq!(revoked, PermissionPromptDecision::Revoked);

        // A revoked record with a changed set still denies: the user
        // said no; the manifest edit must not resurrect a prompt.
        let revoked_changed = decide_permission_prompt(
            &scopes(&["automation.scene"]),
            Some(&record_scopes(&subject.key(), declared, true)),
        );
        assert_eq!(revoked_changed, PermissionPromptDecision::Revoked);
    }

    #[test]
    fn enforcement_maps_decisions_to_typed_outcomes() {
        let subject = PermissionSubject::plugin("invoice-demo");
        let declared = scopes(&["plugin.fs.read"]);

        assert!(
            enforce_permission_prompt(&subject, &declared, &PermissionPromptDecision::Granted)
                .is_ok()
        );

        let prompt =
            enforce_permission_prompt(&subject, &declared, &PermissionPromptDecision::PromptFirst)
                .expect_err("first run prompts");
        assert_eq!(prompt.kind(), "prompt-open");
        let PermissionPromptError::PromptOpen { first, .. } = &prompt else {
            panic!("expected PromptOpen")
        };
        assert!(first);

        let changed = enforce_permission_prompt(
            &subject,
            &declared,
            &PermissionPromptDecision::PromptChanged,
        )
        .expect_err("changed set re-prompts");
        let PermissionPromptError::PromptOpen { first, .. } = &changed else {
            panic!("expected PromptOpen")
        };
        assert!(!first);

        let revoked =
            enforce_permission_prompt(&subject, &declared, &PermissionPromptDecision::Revoked)
                .expect_err("revocation denies");
        assert_eq!(revoked.kind(), "revoked");
    }

    /// The AC-1 "exactly once" mechanics: the first filing creates one
    /// pending request per scope; a second filing while the prompt is
    /// open files nothing.
    #[test]
    fn pending_prompts_file_exactly_once() {
        let mut store = PermissionStore::new();
        let subject = PermissionSubject::automation("nightly-sweep");
        let requested = [Scope::new("automation.ai"), Scope::new("automation.files")];

        let first = file_permission_prompts(&mut store, &subject, &requested);
        assert_eq!(first.len(), 2);

        let second = file_permission_prompts(&mut store, &subject, &requested);
        assert!(
            second.is_empty(),
            "an open prompt is never duplicated: {second:?}"
        );

        // Approval drains the queue; the next filing is empty because
        // there is nothing new to ask (the caller's record check is
        // what gates the next prompt — here the scopes simply match
        // what was filed, and an approved subject stops being filed).
        for grant in first {
            store.approve(grant.id).unwrap();
        }
        assert!(store.pending_for_principal(&subject.principal()).is_empty());
        let after = file_permission_prompts(&mut store, &subject, &requested);
        assert_eq!(after.len(), 2, "a drained, unrecorded subject re-files");
    }

    /// A partially-open prompt is completed, not duplicated: filing
    /// after one scope's request is already open adds only the other.
    #[test]
    fn partially_open_prompts_file_only_the_missing_scope() {
        let mut store = PermissionStore::new();
        let subject = PermissionSubject::plugin("invoice-demo");
        let ai = vec![Scope::new("plugin.fs.read")];

        file_permission_prompts(&mut store, &subject, &ai);
        let both = vec![Scope::new("plugin.fs.read"), Scope::new("plugin.timers")];
        let added = file_permission_prompts(&mut store, &subject, &both);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].scope, Scope::new("plugin.timers"));
    }

    /// Persistence (AC 1): a recorded approval survives a settings
    /// round trip through the on-disk format, and the gate reads the
    /// reloaded file — no prompt on the run after restart.
    #[test]
    fn recorded_grants_persist_through_the_settings_file() {
        let path =
            std::env::temp_dir().join(format!("soryn-perm-grants-{}.toml", std::process::id()));
        std::fs::remove_file(&path).ok();

        let mut settings = crate::settings::load_settings_file(&path).expect("defaults");
        let subject = PermissionSubject::automation("nightly-sweep");
        settings
            .record_permission_grant(&subject, scopes(&["automation.ai"]), 1_700_000_000_000)
            .expect("record");
        crate::settings::save_settings_file(&path, settings).expect("save");

        let reloaded = crate::settings::load_settings_file(&path).expect("reload");
        assert_eq!(
            reloaded.permission_prompt_decision(&subject, &scopes(&["automation.ai"])),
            PermissionPromptDecision::Granted,
            "the approval survives the restart"
        );

        std::fs::remove_file(&path).ok();
    }

    /// Settings-level flow (AC 1 + 2): record → granted without a new
    /// prompt; changed set → re-prompt, and the re-approval replaces
    /// the record; revoke → tombstone that the gate reads as Revoked.
    #[test]
    fn settings_grant_flow_records_re_prompts_and_revokes() {
        let mut settings = Settings::default();
        let subject = PermissionSubject::plugin("invoice-demo");

        // First run: prompt, then the approval is remembered.
        assert_eq!(
            settings.permission_prompt_decision(&subject, &scopes(&["plugin.fs.read"])),
            PermissionPromptDecision::PromptFirst
        );
        settings
            .record_permission_grant(&subject, scopes(&["plugin.fs.read"]), 1)
            .expect("record");
        assert_eq!(
            settings.permission_prompt_decision(&subject, &scopes(&["plugin.fs.read"])),
            PermissionPromptDecision::Granted
        );
        assert_eq!(settings.permission_grants().len(), 1, "exactly one record");

        // Changed set: re-prompt; re-approval replaces in place.
        assert_eq!(
            settings.permission_prompt_decision(
                &subject,
                &scopes(&["plugin.fs.read", "plugin.timers"])
            ),
            PermissionPromptDecision::PromptChanged
        );
        settings
            .record_permission_grant(&subject, scopes(&["plugin.fs.read", "plugin.timers"]), 2)
            .expect("re-record");
        assert_eq!(settings.permission_grants().len(), 1, "replace, not append");
        assert_eq!(
            settings.permission_prompt_decision(
                &subject,
                &scopes(&["plugin.fs.read", "plugin.timers"])
            ),
            PermissionPromptDecision::Granted
        );

        // Revoke: tombstone, typed denial at the gate, no prompt.
        settings
            .revoke_permission_grant(&subject.key())
            .expect("revoke");
        assert_eq!(
            settings.permission_prompt_decision(
                &subject,
                &scopes(&["plugin.fs.read", "plugin.timers"])
            ),
            PermissionPromptDecision::Revoked
        );

        // Revoking an unknown subject fails typed.
        let err = settings
            .revoke_permission_grant("automation:never-seen")
            .expect_err("unknown subject");
        assert!(err.to_string().contains("no permission grant"));

        // A fresh approval clears the tombstone.
        settings
            .record_permission_grant(&subject, scopes(&["plugin.fs.read"]), 3)
            .expect("re-approve");
        assert_eq!(
            settings.permission_prompt_decision(&subject, &scopes(&["plugin.fs.read"])),
            PermissionPromptDecision::Granted
        );
    }

    #[test]
    fn empty_grants_and_cap_overflow_fail_typed() {
        let mut settings = Settings::default();
        let subject = PermissionSubject::automation("empty-grant");
        assert!(settings
            .record_permission_grant(&subject, Vec::new(), 1)
            .is_err());

        // The cap is typed, and replace-by-subject still works at the
        // cap (an existing subject's re-approval never fails on size).
        for index in 0..PERMISSION_GRANTS_CAP {
            let filler = PermissionSubject::plugin(format!("filler-{index}"));
            settings
                .record_permission_grant(&filler, scopes(&["plugin.timers"]), 1)
                .expect("filler");
        }
        let other = PermissionSubject::automation("one-too-many");
        let err = settings
            .record_permission_grant(&other, scopes(&["automation.ai"]), 1)
            .expect_err("cap overflow");
        assert!(err.to_string().contains("full"));
        assert_eq!(settings.permission_grants().len(), PERMISSION_GRANTS_CAP);

        let existing = PermissionSubject::plugin("filler-0");
        settings
            .record_permission_grant(&existing, scopes(&["plugin.fs.read"]), 2)
            .expect("re-approval at the cap replaces in place");
    }
}
