//! Settings view-model (D9.1): the one indexed settings view and its
//! deep-link targets.
//!
//! Pure view-model, widget-free — the iced projection lives in
//! `crate::shell`, same as the tier and catalog panels. The view is an
//! index of sections; every section is a deep-link target that resolves
//! to real configuration (the registry surfaces, catalog panel, theme
//! presets, analytics-privacy stop, lab endpoint), never a placeholder.
//! Each section documents its env override inline — the resolution
//! order lives in `soryn-core` (config path, tier, usage-off), and this
//! surface only reports it.
//!
//! Nothing here decides permissions: what a section shows is what the
//! backend read (a settings snapshot), and actions route through the
//! same backend bridge the rest of the shell uses.

/// The settings view's index. One section per deep-link target; the
/// order is the display order — tier first (the surface most linked
/// from), backup last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    /// Tier and upgrade — deep-links to the tier panel's surfaces: the
    /// current tier, the upgrade action, license import.
    #[default]
    TierUpgrade,
    /// Plugin catalog — the catalog URL setting and its override, with
    /// the browse action's home on the catalog panel.
    Catalog,
    /// Scene presets — the active theme, the four first-party choices,
    /// the `MotionPolicy::Reduced` note.
    Presets,
    /// Analytics privacy — the usage-recording stop. Session-local
    /// events only; off means the quick actions render their honest
    /// empty state.
    AnalyticsPrivacy,
    /// Indexed folders (D2.3) — the machine-local folder scope: add,
    /// remove, pause, and the per-folder status the indexer reports.
    Folders,
    /// Lab endpoint — the `SORYN_LAB_ENDPOINT` configuration the lab
    /// sidecar registers behind (unset is the honest unavailable state,
    /// not an error).
    LabEndpoint,
    /// Index health (D2.4) — the indexer's own counters, the recent
    /// error ring, and the one-command full reindex with progress.
    IndexHealth,
    /// Backup & migration (D9.2) — signed export/import of the local
    /// settings file.
    Backup,
    /// Automation audit (D3.5) — every automation run's record:
    /// trigger, capabilities invoked, duration, outcome.
    AutomationAudit,
    /// Permission grants (D6.3) — the remembered automation/plugin
    /// approvals, their revocations, and every open prompt, each with
    /// its approve/revoke action.
    PermissionGrants,
    /// Capability policies (0.4 D6.2) — the user's per-capability
    /// allow/deny/ask editor, with the export/import riding the
    /// Backup section's signed transfer.
    Capabilities,
    /// Privacy dashboard (D6.4) — the one panel answering "what does
    /// SORYN know and where": every persistence surface with its live
    /// count and a one-click clear that deletes the underlying data.
    Privacy,
}

impl SettingsSection {
    /// Every section, in display/index order.
    pub const ALL: [SettingsSection; 12] = [
        SettingsSection::TierUpgrade,
        SettingsSection::Catalog,
        SettingsSection::Presets,
        SettingsSection::AnalyticsPrivacy,
        SettingsSection::Folders,
        SettingsSection::Capabilities,
        SettingsSection::LabEndpoint,
        SettingsSection::IndexHealth,
        SettingsSection::Backup,
        SettingsSection::AutomationAudit,
        SettingsSection::PermissionGrants,
        SettingsSection::Privacy,
    ];

    /// The section's index label as the view renders it (`1.` … `12.`).
    pub fn index_number(self) -> usize {
        Self::ALL
            .iter()
            .position(|s| *s == self)
            .expect("every section appears in ALL")
            + 1
    }

    /// The section title.
    pub fn title(self) -> &'static str {
        match self {
            SettingsSection::TierUpgrade => "Tier & upgrade",
            SettingsSection::Catalog => "Plugin catalog",
            SettingsSection::Presets => "Scene presets",
            SettingsSection::AnalyticsPrivacy => "Analytics privacy",
            SettingsSection::Folders => "Indexed folders",
            SettingsSection::LabEndpoint => "Lab endpoint",
            SettingsSection::IndexHealth => "Index health",
            SettingsSection::Backup => "Backup & migration",
            SettingsSection::AutomationAudit => "Automation audit",
            SettingsSection::PermissionGrants => "Permissions",
            SettingsSection::Capabilities => "Capability policies",
            SettingsSection::Privacy => "Privacy dashboard",
        }
    }

    /// The env override that resolves this section's configuration,
    /// documented inline per the D9.1 acceptance — the same strings the
    /// docs table carries, derived from one place.
    pub fn env_override(self) -> &'static str {
        match self {
            SettingsSection::TierUpgrade => "SORYN_TIER overrides the persisted tier for a run; SORYN_CHECKOUT_URL points the upgrade action at another checkout; SORYN_CONFIG moves the whole soryn.toml",
            SettingsSection::Catalog => "SORYN_CATALOG_URL overrides the persisted catalog URL at browse time; SORYN_CONFIG moves the whole soryn.toml",
            SettingsSection::Presets => "SORYN_CONFIG moves the whole soryn.toml (the persisted theme lives in its [settings] section)",
            SettingsSection::AnalyticsPrivacy => "SORYN_USAGE_OFF=1 stops usage recording for the run, file or no file",
            SettingsSection::Folders => "SORYN_CONFIG moves the whole soryn.toml (the indexed-folder list lives in its [settings] section)",
            SettingsSection::LabEndpoint => "SORYN_LAB_ENDPOINT configures the lab sidecar (unix socket path or host:port); unset is the honest unavailable state",
            SettingsSection::IndexHealth => "The index lives in SORYN_INDEX_DIR (else beside soryn.toml); no env override — the health read is the indexer's own state, and the reindex runs through the index.reindex capability",
            SettingsSection::Backup => "SORYN_CONFIG moves the settings file and the machine-local export key together; SORYN_LICENSE_PUBKEY stays license-side and is never read here",
            SettingsSection::AutomationAudit => "SORYN_CONFIG moves the whole soryn.toml and the machine-local audit log beside it (the trail lives in automations/audit.jsonl)",
            SettingsSection::PermissionGrants => "SORYN_CONFIG moves the whole soryn.toml (the grant list lives in its [settings] section); grants never ride the signed export",
            SettingsSection::Capabilities => "SORYN_CONFIG moves the whole soryn.toml (the policy list lives in its [settings] section); policy export/import rides the Backup section's signed transfer",
            SettingsSection::Privacy => "SORYN_CONFIG moves the whole soryn.toml (settings, history, folders); the index, notes, and audit log live beside it in the machine-local data directory; model directories come from soryn.toml [models] or the SORYN_*_MODEL_DIR variables",
        }
    }

    /// The one-line summary of what the section's deep link resolves to.
    pub fn resolves_to(self) -> &'static str {
        match self {
            SettingsSection::TierUpgrade => {
                "tier panel: current tier, upgrade checkout, license import"
            }
            SettingsSection::Catalog => "catalog panel: browse/install the signed plugin catalog",
            SettingsSection::Presets => {
                "theme row + scene presets: calm, high-contrast, reduced-motion"
            }
            SettingsSection::AnalyticsPrivacy => {
                "usage-recording stop: session events stay in memory and stop being recorded"
            }
            SettingsSection::Folders => {
                "folder scope manager: add, remove, or pause indexed folders, with each folder's indexer-reported status"
            }
            SettingsSection::LabEndpoint => {
                "lab sidecar configuration: analytics pipelines register behind the endpoint"
            }
            SettingsSection::IndexHealth => {
                "index health panel: document count, pending queue, last update, errors, one-command reindex"
            }
            SettingsSection::Backup => "signed export/import of this machine's settings (no cloud)",
            SettingsSection::AutomationAudit => {
                "the machine-local run log: every automation's trigger, capabilities, duration, outcome"
            }
            SettingsSection::PermissionGrants => {
                "the grant list: each automation/plugin's remembered approval, open prompt, or revocation, with approve/revoke actions"
            }
            SettingsSection::Capabilities => {
                "capability policy editor: allow, deny, or ask per capability, carried by the signed backup"
            }
            SettingsSection::Privacy => {
                "one panel over every persistence surface: what is stored, where, and a working clear for each"
            }
        }
    }
}

/// What the backend's settings read reported, as the sections render it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsSnapshot {
    /// The persisted theme name, if any (empty/absent = default look).
    pub theme: Option<String>,
    /// The configured checkout URL, if any — empty is the honest
    /// "checkout not set up" state, per the tier panel's rule.
    pub checkout_configured: bool,
    /// The configured catalog URL, if any.
    pub catalog_url: Option<String>,
    /// Whether session usage recording is on (the analytics-privacy
    /// stop's state). Default ON.
    pub usage_recording: bool,
    /// The palette's pinned quick actions (D4.4): capability ids in
    /// pin order, restored at boot so pins survive restart. Empty is
    /// the no-pins state.
    pub quick_action_pins: Vec<String>,
    /// Whether a lab sidecar endpoint is configured (env only — the
    /// lab reads `SORYN_LAB_ENDPOINT` at assembly).
    pub lab_endpoint_configured: bool,
    /// The indexed-folder scope (D2.3): one row per folder, in add
    /// order, with the indexer's last-known status. Empty is the
    /// honest zero-folder state — the section says so.
    pub folders: Vec<FolderSnapshot>,
    /// The automation audit trail (D3.5): the machine-local run log,
    /// newest last, as the backend read it from `audit.jsonl`. Empty
    /// is the honest no-runs-yet state — the section says so.
    pub audit: Vec<AuditRowSnapshot>,
    /// The permission grant list (D6.3): one row per automation/plugin
    /// subject — a remembered approval, an open prompt, or a
    /// revocation tombstone. Empty is the honest no-grants state.
    pub grants: Vec<GrantRowSnapshot>,
    /// The capability policies (0.4 D6.2): the user's authored
    /// entries, in stored order (the order the gate evaluates in).
    /// Empty is the honest zero-policy state — every capability is
    /// governed by the ordinary gates, as before.
    pub policies: Vec<PolicyRowSnapshot>,
    /// The first-run tour's persisted completion (0.4 D7.4). `true`
    /// means the user finished or skipped the tour — the shell never
    /// re-opens it. Rides the boot snapshot: one local read decides
    /// the welcome overlay, like every other persisted boot value.
    pub first_run_complete: bool,
}

/// One permission grant as the permissions section renders it (D6.3).
/// Mirrors the backend's `PermissionGrantRow`; the view renders the
/// reported status, never re-decides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRowSnapshot {
    /// The subject key (`automation:nightly-sweep`).
    pub subject: String,
    /// The remembered (or, on an open prompt, the requested) scope
    /// set.
    pub scopes: Vec<String>,
    /// `granted`, `revoked`, or `prompt-open`.
    pub status: String,
}

/// One capability policy as the editor renders it (0.4 D6.2). The
/// effect arrives as its wire word (`allow`/`deny`/`ask`) — the same
/// string the settings file and the denial messages use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRowSnapshot {
    /// The capability name (exact, or a trailing-`*` glob).
    pub capability: String,
    /// The authored effect's wire word.
    pub effect: String,
}

/// One automation run as the audit section renders it (D3.5). The
/// fields mirror soryn-automation's `AuditRecord` — the view renders
/// what was recorded, never a re-interpretation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRowSnapshot {
    /// The automation that ran.
    pub automation: String,
    /// The trigger kind that fired it.
    pub trigger: String,
    /// `ok` or the failure/denial kind.
    pub status: String,
    /// The capabilities the run invoked, in order (`capability/action
    /// · outcome`), already rendered by the backend.
    pub steps: Vec<String>,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Unix seconds when the run finished.
    pub recorded_at_unix: u64,
}

/// One indexed folder as the settings surface renders it (D2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSnapshot {
    /// The folder path as stored.
    pub path: String,
    /// Whether the folder is paused (kept, but skipped by scans).
    pub paused: bool,
    /// The indexer's last-known status: `indexed`, `indexing`, or
    /// `error` — rendered as reported, never decided here.
    pub status: String,
}

/// One persistence surface as the privacy dashboard renders it (D6.4).
/// The count is the backend's live read — the row never invents a
/// number — and `location` names where the data lives on disk, the
/// panel's "where" answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyRowSnapshot {
    /// The surface's stable id (`index`, `notes`, `history`,
    /// `analytics`, `audit`, `models`) — the clear action's routing key.
    pub surface: String,
    /// Human label (`Indexed documents`, `Knowledge notes`, …).
    pub label: String,
    /// Where the data lives, as the backend resolved it (a path, or a
    /// name for in-memory state).
    pub location: String,
    /// The live count or size summary the backend read (`12`, `3.2 MB`,
    /// `none`).
    pub usage: String,
}

/// The privacy dashboard's last clear outcome (D6.4): the surface that
/// was cleared and what the backend reported deleting. Rendered beside
/// the rows — a clear is never silent, and a failure shows its typed
/// reason.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PrivacyClearState {
    /// Nothing attempted yet (or the section was reopened).
    #[default]
    Idle,
    /// The clear succeeded; the message names the surface and the
    /// deleted amount (`cleared 12 documents`).
    Cleared(String),
    /// The clear failed; the typed reason is rendered and nothing was
    /// deleted.
    Failed(String),
}

/// The index health panel's data (D2.4), read from the backend — the
/// indexer's own counters, not a re-derivation. Rendered verbatim by
/// the section body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexHealthSnapshot {
    /// Currently indexed documents.
    pub document_count: u64,
    /// Ingested-but-not-yet-embedded documents.
    pub pending_count: u64,
    /// Unix seconds of the last completed index write, `None` on a
    /// never-touched index (the honest fresh-install state).
    pub last_update_unix: Option<i64>,
    /// Recent indexing errors, oldest first.
    pub errors: Vec<IndexErrorLine>,
}

/// One rendered error line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexErrorLine {
    pub source: String,
    pub message: String,
    pub at_unix: i64,
}

/// The reindex action's UI state (D2.4): idle, running with live
/// progress, or the terminal outcome — completed or cancelled with the
/// count actually built. A failure carries the typed reason.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReindexUiState {
    /// Nothing attempted (or the section was reopened).
    #[default]
    Idle,
    /// A run is in progress: `processed` of `total` documents built.
    Running { processed: u64, total: u64 },
    /// The run completed: the corpus now holds `documents` documents.
    Completed { documents: u64 },
    /// The run was cancelled mid-build: the live index was untouched
    /// (the engine's contract) and still holds what it held before.
    Cancelled { documents: u64 },
    /// The run failed typed (plan enumeration, transport). The live
    /// index is untouched here too.
    Failed(String),
}

/// The signed transfer's last outcome (D9.2). Each state maps to a
/// visible line in the Backup section; nothing here applies bytes —
/// verification and application live in soryn-core and the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TransferState {
    /// Nothing attempted yet (or the section was reopened).
    #[default]
    Idle,
    /// An export succeeded; the message carries the written path.
    Exported(String),
    /// An export failed; the typed reason is rendered.
    ExportFailed(String),
    /// An import verified and applied; the summary says what moved.
    Imported(String),
    /// An import was rejected — mutated, wrong version, malformed. The
    /// typed reason is rendered and nothing was applied (verify-before-
    /// apply in soryn-core).
    ImportRejected(String),
    /// A picked file could not be read at all (permissions, removal).
    /// Distinct from a rejection: the file never got far enough to be
    /// judged.
    ImportUnreadable(String),
}

/// The settings view's state: open/closed, the active section, the
/// snapshot the sections render, the transfer state, the folder
/// section's draft state (D2.3), and the D2.4 index-health state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsView {
    open: bool,
    active: SettingsSection,
    snapshot: Option<SettingsSnapshot>,
    transfer: TransferState,
    /// The Folders section's path-input draft (D2.3). Lives here, not
    /// in the snapshot — it is the user's in-progress typing, not
    /// backend state.
    folder_draft: String,
    /// The Folders section's last operation outcome line: a typed
    /// failure reason, or None after a clean op (the refreshed list is
    /// the success display).
    folder_notice: Option<String>,
    /// The Permissions section's last operation outcome line (D6.3):
    /// a typed failure reason, or None after a clean op.
    grant_notice: Option<String>,
    /// The Capabilities section's name draft (0.4 D6.2) — the user's
    /// in-progress typing, not backend state, like the folder draft.
    policy_draft: String,
    /// The Capabilities section's last operation outcome line: a typed
    /// failure reason, or None after a clean op.
    policy_notice: Option<String>,
    /// The Privacy section's last clear outcome (D6.4). Lives in the
    /// view, not the snapshot — it is the outcome of a press this
    /// session, not backend state.
    privacy_clear: PrivacyClearState,
    /// The index-health section's data and reindex action state
    /// (D2.4). `None` until the first backend read lands — the honest
    /// loading state, same rule as the settings snapshot.
    health: Option<IndexHealthSnapshot>,
    reindex: ReindexUiState,
}

impl SettingsView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Deep-link entry: open the view directly on a section. This is
    /// the resolution path the acceptance names — a deep link from any
    /// surface lands on the indexed view at the right section.
    pub fn deep_link(&mut self, section: SettingsSection) {
        self.open = true;
        self.active = section;
    }

    /// Toggle the view from the status-bar button (opens at the index).
    pub fn toggle(&mut self) {
        self.open = !self.open;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn active_section(&self) -> SettingsSection {
        self.active
    }

    /// Navigate the index.
    pub fn select(&mut self, section: SettingsSection) {
        self.active = section;
    }

    /// The backend snapshot landed.
    pub fn snapshot_loaded(&mut self, snapshot: SettingsSnapshot) {
        self.snapshot = Some(snapshot);
    }

    /// The snapshot the sections render, if a read has landed. A
    /// section renders its honest loading state before that — nothing
    /// guessed.
    pub fn snapshot(&self) -> Option<&SettingsSnapshot> {
        self.snapshot.as_ref()
    }

    /// The transfer state (the Backup section's outcome line).
    pub fn transfer(&self) -> &TransferState {
        &self.transfer
    }

    /// Record a transfer outcome (export/import states above).
    pub fn transfer_finished(&mut self, state: TransferState) {
        self.transfer = state;
    }

    /// The Folders section's path-input draft (D2.3).
    pub fn folder_draft(&self) -> &str {
        &self.folder_draft
    }

    /// Record the user's folder-path typing.
    pub fn set_folder_draft(&mut self, draft: String) {
        self.folder_draft = draft;
    }

    /// The Folders section's last operation outcome line, if any.
    pub fn folder_notice(&self) -> Option<&str> {
        self.folder_notice.as_deref()
    }

    /// Record a folder-operation outcome. A clean op clears the
    /// notice — the refreshed list is the success display; a failure
    /// renders its typed reason.
    pub fn set_folder_notice(&mut self, notice: Option<String>) {
        self.folder_notice = notice;
    }

    /// The Capabilities section's name draft (0.4 D6.2).
    pub fn policy_draft(&self) -> &str {
        &self.policy_draft
    }

    /// Record the user's capability-name typing.
    pub fn set_policy_draft(&mut self, draft: String) {
        self.policy_draft = draft;
    }

    /// The Capabilities section's last operation outcome line, if any.
    pub fn policy_notice(&self) -> Option<&str> {
        self.policy_notice.as_deref()
    }

    /// Record a policy-operation outcome. A clean op clears the
    /// notice — the refreshed rows are the success display; a failure
    /// renders its typed reason.
    pub fn set_policy_notice(&mut self, notice: Option<String>) {
        self.policy_notice = notice;
    }

    /// D6.1: whether the current notice is the typed folder-limit
    /// denial — the Folders section renders its one upgrade affordance
    /// beside exactly this notice and nowhere else (never nags). The
    /// match is on the typed tag the settings error formats, arriving
    /// wrapped in the backend's capability-failure display.
    pub fn folder_limit_denied(&self) -> bool {
        self.folder_notice
            .as_deref()
            .map(|notice| notice.contains("indexed-folder limit reached"))
            .unwrap_or(false)
    }

    /// Patch the snapshot's folder list (D2.3): a folder operation's
    /// fresh list lands here without a full snapshot reload. No
    /// snapshot yet (the op raced the boot read) is a no-op — the next
    /// settings open reads the full snapshot anyway.
    pub fn folders_updated(&mut self, folders: Vec<FolderSnapshot>) {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.folders = folders;
        }
    }

    /// The Permissions section's last operation outcome line, if any
    /// (D6.3).
    pub fn grant_notice(&self) -> Option<&str> {
        self.grant_notice.as_deref()
    }

    /// Record a permission-grant operation outcome. A clean op clears
    /// the notice — the refreshed list is the success display; a
    /// failure renders its typed reason.
    pub fn set_grant_notice(&mut self, notice: Option<String>) {
        self.grant_notice = notice;
    }

    /// Patch the snapshot's grant list (D6.3): an approve/revoke's
    /// fresh rows land here without a full snapshot reload. No
    /// snapshot yet (the op raced the boot read) is a no-op — the
    /// next settings open reads the full snapshot anyway.
    pub fn grants_updated(&mut self, grants: Vec<GrantRowSnapshot>) {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.grants = grants;
        }
    }

    /// 0.4 D6.2: a policy operation's fresh list landed — same
    /// discipline as the folder list: a clean op IS the refresh, so
    /// the rows update without a full snapshot re-read.
    pub fn policies_updated(&mut self, policies: Vec<PolicyRowSnapshot>) {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.policies = policies;
        }
    }
    /// The Privacy section's last clear outcome (D6.4).
    pub fn privacy_clear(&self) -> &PrivacyClearState {
        &self.privacy_clear
    }

    /// Record a privacy-clear outcome (D6.4): the cleared amount on
    /// success, the typed reason on failure.
    pub fn privacy_clear_finished(&mut self, state: PrivacyClearState) {
        self.privacy_clear = state;
    }

    // -- D2.4: the index-health section ----------------------------------

    /// The index-health read landed.
    pub fn health_loaded(&mut self, health: IndexHealthSnapshot) {
        self.health = Some(health);
    }

    /// The health data the section renders, if a read has landed.
    pub fn health(&self) -> Option<&IndexHealthSnapshot> {
        self.health.as_ref()
    }

    /// The reindex action's state.
    pub fn reindex(&self) -> &ReindexUiState {
        &self.reindex
    }

    /// A reindex run started (the user pressed Rebuild).
    pub fn reindex_started(&mut self) {
        self.reindex = ReindexUiState::Running {
            processed: 0,
            total: 0,
        };
    }

    /// A progress chunk landed: `processed` of `total`.
    pub fn reindex_progress(&mut self, processed: u64, total: u64) {
        self.reindex = ReindexUiState::Running { processed, total };
    }

    /// The run finished: completed or cancelled, with the count
    /// actually built.
    pub fn reindex_finished(&mut self, cancelled: bool, documents: u64) {
        self.reindex = if cancelled {
            ReindexUiState::Cancelled { documents }
        } else {
            ReindexUiState::Completed { documents }
        };
    }

    /// The run failed typed; the reason renders and the live index is
    /// untouched.
    pub fn reindex_failed(&mut self, reason: String) {
        self.reindex = ReindexUiState::Failed(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_lists_every_section_in_order() {
        let sections = SettingsSection::ALL;
        assert_eq!(sections.len(), 12);
        assert_eq!(sections[0], SettingsSection::TierUpgrade);
        assert_eq!(sections[4], SettingsSection::Folders);
        // 0.4 D6.2: the capability-policy editor sits between the
        // folder scope and the lab endpoint.
        assert_eq!(sections[5], SettingsSection::Capabilities);
        assert_eq!(sections[6], SettingsSection::LabEndpoint);
        // D2.4: the index-health section sits between the lab
        // endpoint and backup.
        assert_eq!(sections[7], SettingsSection::IndexHealth);
        assert_eq!(sections[8], SettingsSection::Backup);
        assert_eq!(sections[9], SettingsSection::AutomationAudit);
        assert_eq!(sections[10], SettingsSection::PermissionGrants);
        assert_eq!(sections[11], SettingsSection::Privacy);
        // Index numbers are 1-based and complete.
        for (position, section) in sections.iter().enumerate() {
            assert_eq!(section.index_number(), position + 1);
        }
    }

    #[test]
    fn every_section_documents_an_env_override_and_target() {
        for section in SettingsSection::ALL {
            assert!(!section.env_override().is_empty());
            assert!(!section.resolves_to().is_empty());
            // The lab section's override names the real env var.
        }
        assert!(SettingsSection::LabEndpoint
            .env_override()
            .contains("SORYN_LAB_ENDPOINT"));
        assert!(SettingsSection::AnalyticsPrivacy
            .env_override()
            .contains("SORYN_USAGE_OFF"));
    }

    #[test]
    fn deep_link_opens_at_the_requested_section() {
        let mut view = SettingsView::new();
        assert!(!view.is_open());
        view.deep_link(SettingsSection::AnalyticsPrivacy);
        assert!(view.is_open());
        assert_eq!(view.active_section(), SettingsSection::AnalyticsPrivacy);
        // A second deep link re-targets without closing.
        view.deep_link(SettingsSection::Backup);
        assert!(view.is_open());
        assert_eq!(view.active_section(), SettingsSection::Backup);
        view.close();
        assert!(!view.is_open());
    }

    #[test]
    fn snapshot_lands_once_and_sections_render_it() {
        let mut view = SettingsView::new();
        assert!(view.snapshot().is_none());
        view.snapshot_loaded(SettingsSnapshot {
            theme: Some("calm".to_string()),
            checkout_configured: false,
            catalog_url: Some("https://catalog.example.test/catalog.json".to_string()),
            usage_recording: false,
            quick_action_pins: Vec::new(),
            lab_endpoint_configured: false,
            folders: Vec::new(),
            audit: Vec::new(),
            grants: Vec::new(),
            policies: Vec::new(),
            first_run_complete: false,
        });
        let snapshot = view.snapshot().expect("snapshot loaded");
        assert_eq!(snapshot.theme.as_deref(), Some("calm"));
        assert!(!snapshot.checkout_configured);
        assert!(!snapshot.usage_recording);
    }

    /// D3.5: the audit trail rides the snapshot — the rows the audit
    /// section renders are exactly what the backend read from the
    /// machine-local log, in recorded order.
    #[test]
    fn audit_rows_ride_the_snapshot() {
        let mut view = SettingsView::new();
        let rows = vec![AuditRowSnapshot {
            automation: "tidy-downloads".to_string(),
            trigger: "file-event".to_string(),
            status: "ok".to_string(),
            steps: vec!["files/watch · ok".to_string()],
            duration_ms: 12,
            recorded_at_unix: 1_700_000_000,
        }];
        view.snapshot_loaded(SettingsSnapshot {
            theme: None,
            checkout_configured: false,
            catalog_url: None,
            usage_recording: true,
            quick_action_pins: Vec::new(),
            lab_endpoint_configured: false,
            folders: Vec::new(),
            audit: rows.clone(),
            grants: Vec::new(),
            policies: Vec::new(),
            first_run_complete: false,
        });
        let snapshot = view.snapshot().expect("snapshot loaded");
        assert_eq!(snapshot.audit, rows);
    }

    /// D2.3: the Folders section's draft and notice state — typing
    /// persists across snapshot refreshes, a clean operation clears
    /// the notice, and a failure's reason is the notice.
    #[test]
    fn folder_draft_and_notice_round_trip() {
        let mut view = SettingsView::new();
        assert_eq!(view.folder_draft(), "");
        assert!(view.folder_notice().is_none());

        view.set_folder_draft("/home/user/scans".to_string());
        assert_eq!(view.folder_draft(), "/home/user/scans");

        view.set_folder_notice(Some(
            "indexed folder '/nope' is not in the indexed-folder list".into(),
        ));
        assert!(view
            .folder_notice()
            .expect("notice set")
            .contains("not in the indexed-folder list"),);

        // A clean operation clears the notice.
        view.set_folder_notice(None);
        assert!(view.folder_notice().is_none());
    }

    /// 0.4 D6.2: the Capabilities section's draft and notice state —
    /// the same draft discipline as the folder section: typing
    /// persists across snapshot refreshes, a clean operation clears
    /// the notice, a failure renders its typed reason.
    #[test]
    fn policy_draft_and_notice_round_trip() {
        let mut view = SettingsView::new();
        assert_eq!(view.policy_draft(), "");
        assert!(view.policy_notice().is_none());

        view.set_policy_draft("chat.respond".to_string());
        assert_eq!(view.policy_draft(), "chat.respond");

        view.set_policy_notice(Some(
            "invalid capability policy: capability policy needs a capability name".into(),
        ));
        assert!(view
            .policy_notice()
            .expect("notice set")
            .contains("needs a capability name"));

        view.set_policy_notice(None);
        assert!(view.policy_notice().is_none());
    }

    #[test]
    fn transfer_state_round_trips() {
        let mut view = SettingsView::new();
        assert_eq!(view.transfer(), &TransferState::Idle);
        view.transfer_finished(TransferState::Imported(
            "flags, preferences, catalog, theme, saved searches".to_string(),
        ));
        assert!(matches!(view.transfer(), TransferState::Imported(_)));
        view.transfer_finished(TransferState::ImportRejected(
            "settings export failed signature verification".to_string(),
        ));
        assert!(matches!(view.transfer(), TransferState::ImportRejected(_)));
    }

    /// D6.4: the privacy clear outcome round-trips — Idle before any
    /// press, the deleted amount after a clean clear, the typed reason
    /// after a failure.
    #[test]
    fn privacy_clear_state_round_trips() {
        let mut view = SettingsView::new();
        assert_eq!(view.privacy_clear(), &PrivacyClearState::Idle);
        view.privacy_clear_finished(PrivacyClearState::Cleared(
            "cleared 12 documents".to_string(),
        ));
        assert!(matches!(
            view.privacy_clear(),
            PrivacyClearState::Cleared(_)
        ));
        view.privacy_clear_finished(PrivacyClearState::Failed(
            "audit log could not be deleted: permission denied".to_string(),
        ));
        assert!(matches!(view.privacy_clear(), PrivacyClearState::Failed(_)));
    }

    // D2.4 fixtures -------------------------------------------------------

    fn health_snapshot() -> IndexHealthSnapshot {
        IndexHealthSnapshot {
            document_count: 42,
            pending_count: 7,
            last_update_unix: Some(1_700_000_000),
            errors: vec![IndexErrorLine {
                source: "~/docs/locked.txt".to_string(),
                message: "read failed: permission denied".to_string(),
                at_unix: 1_700_000_100,
            }],
        }
    }

    #[test]
    fn index_health_section_is_in_the_index_with_metadata() {
        // Eighth section, between Lab endpoint and Backup.
        assert_eq!(SettingsSection::ALL.len(), 12);
        assert_eq!(SettingsSection::ALL[7], SettingsSection::IndexHealth);
        assert_eq!(SettingsSection::IndexHealth.title(), "Index health");
        assert!(!SettingsSection::IndexHealth.env_override().is_empty());
        assert!(SettingsSection::IndexHealth
            .resolves_to()
            .contains("reindex"));
        // Deep link lands on it like any other section.
        let mut view = SettingsView::new();
        view.deep_link(SettingsSection::IndexHealth);
        assert!(view.is_open());
        assert_eq!(view.active_section(), SettingsSection::IndexHealth);
    }

    #[test]
    fn health_rendering_waits_for_the_backend_read() {
        let view = SettingsView::new();
        assert!(
            view.health().is_none(),
            "no data guessed before the backend read lands"
        );
    }

    /// The landed read is stored verbatim — the panel renders exactly
    /// the indexer's counters it was handed, never a re-derivation.
    #[test]
    fn health_loaded_stores_the_read_verbatim() {
        let mut view = SettingsView::new();
        let fixture = health_snapshot();
        view.health_loaded(fixture.clone());
        assert_eq!(view.health(), Some(&fixture));
    }

    #[test]
    fn reindex_action_lifecycle_round_trips() {
        let mut view = SettingsView::new();
        assert_eq!(view.reindex(), &ReindexUiState::Idle);

        // Start: running at zero.
        view.reindex_started();
        assert!(matches!(
            view.reindex(),
            ReindexUiState::Running {
                processed: 0,
                total: 0
            }
        ));

        // Progress lands: the panel shows the run's real counters.
        view.reindex_progress(3, 12);
        assert!(matches!(
            view.reindex(),
            ReindexUiState::Running {
                processed: 3,
                total: 12
            }
        ));

        // Completion.
        view.reindex_finished(false, 12);
        assert!(matches!(
            view.reindex(),
            ReindexUiState::Completed { documents: 12 }
        ));

        // A new run, cancelled mid-build this time.
        view.reindex_started();
        view.reindex_progress(4, 12);
        view.reindex_finished(true, 4);
        assert!(matches!(
            view.reindex(),
            ReindexUiState::Cancelled { documents: 4 }
        ));

        // A typed failure carries its reason.
        view.reindex_started();
        view.reindex_failed("plan failed: no indexed folders".to_string());
        assert!(matches!(view.reindex(), ReindexUiState::Failed(reason)
            if reason.contains("no indexed folders")));
    }
}
