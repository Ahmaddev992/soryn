//! Persisted local settings (D6.1): tier state, feature flags, and user
//! preferences, file-backed in the same `soryn.toml` the stage-5 model
//! config uses — its `[settings]` section, so one file serves both and
//! the stage-5 doc comment's promise ("the namespace leaves room for the
//! stage-6 settings store to grow other sections around it without a
//! format migration") holds.
//!
//! Local-only by design: no network reads anywhere in this module — the
//! settings file is the only I/O, and the entitlement model (D6.2) reads
//! tier state from here at `registry.invoke` time. Absent file: typed
//! defaults, not an error (the zero-config install is a normal state).
//! A present-but-unparsable file is a typed error naming the path, never
//! a silently ignored config the user thought was live.
//!
//! ```toml
//! [settings]
//! tier = "free"
//!
//! [settings.flags]
//! scene_effects = true
//!
//! [settings.preferences]
//! confirm_before_execute = false
//! ```
//!
//! Resolution mirrors the stage-5 model config: a pure [`Settings::resolve`]
//! takes the file-parsed settings and an env lookup, and `SORYN_TIER` wins
//! over the file when present — CI points a run at a tier without editing
//! files, exactly as `SORYN_*_MODEL_DIR` does for models.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::capability_policy::CAPABILITY_POLICIES_CAP;
use crate::config_path::default_config_path;
use crate::error::{CoreError, CoreResult};

impl Default for Settings {
    /// The zero-config install: Free tier, every analytics-privacy
    /// control at its honest default — recording ON (the feature works
    /// zero-config; the privacy stop is a user action, not a default).
    /// Hand-written so absent-file loads and serde-parsed files share
    /// one source of defaults (the derived Default would default the
    /// recording flag OFF — disagreeing with `default_true`).
    fn default() -> Self {
        Self {
            tier: Tier::default(),
            flags: Flags::default(),
            preferences: Preferences::default(),
            checkout_url: String::new(),
            catalog_url: String::new(),
            usage_recording: true,
            theme: String::new(),
            saved_searches: Vec::new(),
            saved_search_folders: Vec::new(),
            indexed_folders: Vec::new(),
            quick_action_pins: Vec::new(),
            search_history: Vec::new(),
            permission_grants: Vec::new(),
            capability_policies: Vec::new(),
        }
    }
}

/// The `[settings]` section of `soryn.toml`. Every field optional in the
/// file: a missing key falls back to its typed default, so new keys can
/// ship without migrating existing files; the typed default is the
/// zero-config install (Free tier, recording ON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// License tier state. Free until a signed license file (D6.3) says
    /// otherwise; `SORYN_TIER` overrides for CI.
    #[serde(default)]
    tier: Tier,
    /// Feature flags, string-keyed so the file never needs a format
    /// migration when a feature ships or retires.
    #[serde(default)]
    flags: Flags,
    /// User preferences, string-keyed for the same reason.
    #[serde(default)]
    preferences: Preferences,
    /// The Paddle checkout URL (D6.5): the hosted checkout page the
    /// upgrade action opens in the user's default browser. Configuration,
    /// not code — the owner points an install at the Paddle sandbox or
    /// production checkout by setting this value, no rebuild. Empty/absent
    /// means checkout is not set up; the panel says so honestly.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    checkout_url: String,
    /// The plugin catalog URL (D7.4): the static signed manifest the
    /// shell's catalog panel fetches. Configuration, not code — a
    /// self-hosted catalog is a file:// or https:// value here. Empty
    /// is the zero-config state; `SORYN_CATALOG_URL` overrides for CI
    /// (resolved in soryn-plugins, not here — the read happens at
    /// browse time, not store-open time).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    catalog_url: String,
    /// Analytics-privacy control (D9.1): whether the shell records its
    /// session usage events for the palette's quick actions and the
    /// lab timing pipelines. Default ON (the feature works zero-config);
    /// OFF stops recording — the in-memory log empties and stays empty,
    /// nothing is written anywhere (the log was never on disk), and the
    /// quick actions render their honest empty state. `SORYN_USAGE_OFF=1`
    /// overrides for CI. Session-local data only: no network anywhere.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    usage_recording: bool,
    /// The active scene theme (stage 8, D8.1): the name of the built-in
    /// scene preset the user selected — `aurora-default`, `calm`,
    /// `high-contrast`, or `reduced-motion`. Empty/absent is the default
    /// look. A name the current build does not ship is ignored at boot
    /// (warning log, default look) — a theme that fails to resolve must
    /// never block startup, matching the zero-config no-lockout rule.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    theme: String,
    /// Saved searches (D7.2 of the 0.3 plan): the user's named query +
    /// scoped-filter combinations, local to this machine's `soryn.toml`
    /// like every other setting here. Newest last; capped at 20 with
    /// replace-by-name so the section can never grow unbounded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    saved_searches: Vec<SavedSearch>,
    /// Saved-search folders (D5.5): the user's named organization
    /// groups for saved searches, in display order. The folder name is
    /// the join key — `SavedSearch::folder` references it; a delete
    /// unassigns members rather than deleting them, so organization
    /// changes can never cost a search. Capped at
    /// [`SAVED_SEARCH_FOLDERS_CAP`] with a typed error on overflow —
    /// a silently dropped folder would orphan member references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    saved_search_folders: Vec<String>,
    /// Indexed folders (D2.3): the machine-local folder scope the
    /// indexer covers, in add order. Paused folders keep their place
    /// and documents but are skipped by reindex/scan work. The status
    /// field is the indexer's own last-known outcome for the folder —
    /// written by the indexing run, never hand-edited (a hand-edited
    /// status is overwritten at the next scan, not trusted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    indexed_folders: Vec<IndexedFolder>,
    /// Pinned quick actions (D4.4): capability ids the user pinned to
    /// the palette's quick-action row, in pin order — re-pinning moves
    /// a pin to the end. Machine-local like every setting here; capped
    /// at [`QUICK_ACTION_PINS_CAP`] so the palette row cannot grow
    /// unbounded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    quick_action_pins: Vec<String>,
    /// Recent searches (D5.4): the queries the user actually ran,
    /// oldest first, machine-local in `soryn.toml` like every other
    /// setting here. Recorded automatically on a successful search and
    /// capped at [`SEARCH_HISTORY_CAP`] so the section can never grow
    /// unbounded; clearing wipes it in one user action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    search_history: Vec<SearchHistoryEntry>,
    /// Permission grants (D6.3): the approvals an automation or Rhai
    /// plugin's permission set earned, one record per subject with the
    /// approved scope set, the approval instant, and the revocation
    /// tombstone. The gate (soryn-core::permission_prompts) compares
    /// every run's declared set against this record: a match runs, a
    /// difference re-prompts, a revocation blocks typed. Machine-local
    /// like every setting here, and deliberately absent from the
    /// signed export — another machine's grants must never authorize
    /// code without that machine's own prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) permission_grants: Vec<crate::permission_prompts::PermissionGrantRecord>,
    /// Capability policies (0.4 D6.2): the user's per-capability
    /// allow/deny/ask effects, machine-local in `soryn.toml` like every
    /// setting here. Enforced at `registry.invoke` — the one gate every
    /// invocation path shares — and carried by the signed settings
    /// export like the rest of this section. Capped at
    /// [`crate::capability_policy::CAPABILITY_POLICIES_CAP`] with a
    /// typed error on overflow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    capability_policies: Vec<crate::capability_policy::CapabilityPolicyEntry>,
}

/// One recent search (D5.4): the query as submitted plus the wall-clock
/// instant it completed (unix ms). History is the automatic residue of
/// real searches — not curated, unlike [`SavedSearch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHistoryEntry {
    /// The query text as submitted (trimmed).
    pub query: String,
    /// Wall-clock instant the search completed, unix ms.
    pub timestamp_ms: u64,
}

/// One saved search (D7.2): a named query plus its scoped filters.
/// Every filter optional — a saved search can be just the query text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearch {
    /// Display name; the replace key when saving.
    pub name: String,
    /// The query text.
    pub query: String,
    /// Path-prefix filter on doc ids (e.g. `~/scans`), if scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Content-type key (document/note/image/code/other), if scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Inclusive ISO date lower bound (`YYYY-MM-DD`), if scoped. Stored
    /// as the ISO string the user typed — validated at query time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// The saved-search folder this search belongs to (D5.5), if any —
    /// a name in the settings' folder list. Absent means unassigned.
    /// The name is the join key: a folder rename rewrites its members,
    /// a folder delete unassigns them — the reference never dangles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// The indexer's last-known outcome for one indexed folder (D2.3).
/// Written by the indexing run itself — the settings surface renders
/// it, it never decides it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderStatus {
    /// A scan is running for this folder right now (or has not yet
    /// reported its outcome — a fresh record's state).
    #[default]
    Indexing,
    /// The last scan completed: the folder's documents are in the index.
    Indexed,
    /// The last scan could not read the folder (missing, permissions,
    /// or another I/O failure). The folder stays in the list so the
    /// user can act on it; re-adding or a later scan rewrites this.
    Error,
}

impl Tier {
    /// The indexed-folder scope size this tier grants (D6.1): Free
    /// promises one folder; Pro is unlimited (`None`). Pure so the
    /// folder-scope gate is table-testable per tier — the same shape
    /// as [`crate::entitlement::Entitlements::satisfies`].
    pub fn folder_limit(self) -> Option<usize> {
        match self {
            Tier::Free => Some(1),
            Tier::Pro => None,
        }
    }
}

impl FolderStatus {
    /// The stable string the capability protocol and the settings UI
    /// both render (`indexed` / `indexing` / `error`).
    pub fn key(self) -> &'static str {
        match self {
            FolderStatus::Indexing => "indexing",
            FolderStatus::Indexed => "indexed",
            FolderStatus::Error => "error",
        }
    }
}

/// One indexed folder (D2.3): a machine-local path in the index scope,
/// its pause flag, and the indexer's last-known status for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFolder {
    /// The folder path as added (trimmed). Machine-local by design —
    /// the signed settings export excludes nothing here because the
    /// list carries no user content, only paths.
    pub path: String,
    /// Paused folders keep their indexed documents but are skipped by
    /// scan work (the stage-6 tier enforcement reads this list too).
    #[serde(default)]
    pub paused: bool,
    /// The indexer's last-known outcome for this folder.
    #[serde(default)]
    pub status: FolderStatus,
}

/// License tier state. Runtime entitlements, not compile-time features —
/// one binary serves both tiers (the packaging surveys' open decision,
/// resolved in the 0.2 spec D6.2).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    /// The zero-config tier: base backends, one indexed folder, one
    /// automation. Every install starts here.
    #[default]
    #[serde(rename = "free")]
    Free,
    /// The paid tier. Reached only through a verified license file (D6.3);
    /// a lost license reverts here, never a lockout.
    #[serde(rename = "pro")]
    Pro,
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tier::Free => f.write_str("free"),
            Tier::Pro => f.write_str("pro"),
        }
    }
}

/// Feature flags map. String-keyed so the file format never migrates.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flags {
    #[serde(flatten)]
    entries: BTreeMap<String, bool>,
}

/// User preferences map. String-keyed for the same reason.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(flatten)]
    entries: BTreeMap<String, bool>,
}

impl Settings {
    /// Free-tier defaults: the zero-config install.
    pub fn defaults() -> Self {
        Self::default()
    }

    /// Tier state after resolution. D6.2's entitlement check reads this
    /// at `registry.invoke` time.
    pub fn tier(&self) -> Tier {
        self.tier
    }

    /// A feature flag's value: the map when set, else `default`.
    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.flags.entries.get(key).copied().unwrap_or(default)
    }

    /// Set a feature flag in memory; [`SettingsStore::save`] persists it.
    pub fn set_flag(&mut self, key: &str, value: bool) {
        self.flags.entries.insert(key.to_string(), value);
    }

    /// How many feature flags are set (stage-9 D9.2: the import
    /// summary's count — what moved, never its contents).
    pub fn flag_count(&self) -> usize {
        self.flags.entries.len()
    }

    /// A preference's value: the map when set, else `default`.
    pub fn preference(&self, key: &str, default: bool) -> bool {
        self.preferences
            .entries
            .get(key)
            .copied()
            .unwrap_or(default)
    }

    /// Set a preference in memory; [`SettingsStore::save`] persists it.
    pub fn set_preference(&mut self, key: &str, value: bool) {
        self.preferences.entries.insert(key.to_string(), value);
    }

    /// How many preferences are set (stage-9 D9.2: the import
    /// summary's count — what moved, never its contents).
    pub fn preference_count(&self) -> usize {
        self.preferences.entries.len()
    }

    /// The configured Paddle checkout URL (D6.5), if any. Read by the
    /// shell's upgrade action; validated at open time, not here.
    pub fn checkout_url(&self) -> Option<&str> {
        let url = self.checkout_url.trim();
        (!url.is_empty()).then_some(url)
    }

    /// Set the checkout URL in memory; [`SettingsStore::save`] persists
    /// it. Accepts anything — validation happens at open time so a
    /// value typed into the file is never silently rewritten.
    pub fn set_checkout_url(&mut self, url: impl Into<String>) {
        self.checkout_url = url.into();
    }

    /// The configured plugin catalog URL (D7.4), if any. Read by the
    /// shell's catalog panel as the settings input to
    /// `soryn_plugins::catalog_url` (the env override wins there).
    pub fn catalog_url(&self) -> Option<&str> {
        let url = self.catalog_url.trim();
        (!url.is_empty()).then_some(url)
    }

    /// The analytics-privacy setting (D9.1): whether the shell records
    /// session usage events. Default ON; OFF is the privacy stop.
    pub fn usage_recording(&self) -> bool {
        self.usage_recording
    }

    /// Set the analytics-privacy setting in memory;
    /// [`SettingsStore::update`] persists it.
    pub fn set_usage_recording(&mut self, enabled: bool) {
        self.usage_recording = enabled;
    }

    /// Reset tier to the free default — the export path's entitlement
    /// exclusion (D9.2): a settings backup never carries tier state.
    pub(crate) fn reset_tier(&mut self) {
        self.tier = Tier::Free;
    }

    /// Clear the permission grant records — the export path's second
    /// exclusion (D6.3): a settings backup never carries grants.
    /// Another machine's remembered approvals must not authorize code
    /// without that machine's own prompt; grants are machine-local by
    /// construction and re-earned by prompt on every new machine.
    pub(crate) fn clear_permission_grants(&mut self) {
        self.permission_grants = Vec::new();
    }

    /// Set the catalog URL in memory; [`SettingsStore::save`] persists
    /// it. Validation happens at browse time, for the same reason
    /// `set_checkout_url` defers to open time.
    pub fn set_catalog_url(&mut self, url: impl Into<String>) {
        self.catalog_url = url.into();
    }

    /// The active scene theme (stage 8, D8.1), if one is set. Read at
    /// boot and by the status line; the shell resolves the name against
    /// the built-in preset list at apply time.
    pub fn theme(&self) -> Option<&str> {
        let theme = self.theme.trim();
        (!theme.is_empty()).then_some(theme)
    }

    /// Set the scene theme in memory; [`SettingsStore::save`] persists
    /// it. Accepts anything — resolution against the built-in list
    /// happens at apply time (an unknown name is ignored at boot, never
    /// a startup failure).
    pub fn set_theme(&mut self, theme: impl Into<String>) {
        self.theme = theme.into();
    }

    /// Promote to Pro in memory. The license file (D6.3) is what earns
    /// this call; the store persists the outcome.
    pub fn set_tier(&mut self, tier: Tier) {
        self.tier = tier;
    }

    /// The saved searches (D7.2), oldest first, in file order.
    pub fn saved_searches(&self) -> &[SavedSearch] {
        &self.saved_searches
    }

    /// Add (or replace by name) a saved search in memory;
    /// [`SettingsStore::save`] persists it. A blank name or query is
    /// rejected — an unnamed search cannot be re-invoked. The list is
    /// capped at [`SAVED_SEARCHES_CAP`]; saving beyond the cap drops
    /// the oldest entry.
    pub fn add_saved_search(&mut self, search: SavedSearch) -> Result<(), SettingsError> {
        let name = search.name.trim();
        let query = search.query.trim();
        if name.is_empty() {
            return Err(SettingsError::InvalidSearch(
                "saved search needs a name".into(),
            ));
        }
        if query.is_empty() {
            return Err(SettingsError::InvalidSearch(
                "saved search needs a query".into(),
            ));
        }
        let search = SavedSearch {
            name: name.to_string(),
            query: query.to_string(),
            ..search
        };
        self.saved_searches
            .retain(|existing| existing.name != search.name);
        self.saved_searches.push(search);
        if self.saved_searches.len() > SAVED_SEARCHES_CAP {
            let overflow = self.saved_searches.len() - SAVED_SEARCHES_CAP;
            self.saved_searches.drain(..overflow);
        }
        Ok(())
    }

    /// The saved-search folders (D5.5), in display order.
    pub fn saved_search_folders(&self) -> &[String] {
        &self.saved_search_folders
    }

    /// Create a saved-search folder in memory; [`SettingsStore::update`]
    /// persists it. The name is trimmed, non-empty, and unique — the
    /// folder name is the join key member searches reference, so a
    /// duplicate create is a typed error, never a silent second entry.
    /// Overflow past [`SAVED_SEARCH_FOLDERS_CAP`] is a typed error, not
    /// a drop: a silently removed folder would orphan its members.
    pub fn create_saved_search_folder(&mut self, name: &str) -> Result<(), SettingsError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(SettingsError::InvalidSearchFolder(
                "saved-search folder needs a name".into(),
            ));
        }
        if self.saved_search_folders.iter().any(|f| f == name) {
            return Err(SettingsError::InvalidSearchFolder(format!(
                "'{name}' is already a saved-search folder"
            )));
        }
        if self.saved_search_folders.len() >= SAVED_SEARCH_FOLDERS_CAP {
            return Err(SettingsError::InvalidSearchFolder(format!(
                "saved-search folder list is full (cap {SAVED_SEARCH_FOLDERS_CAP})"
            )));
        }
        self.saved_search_folders.push(name.to_string());
        Ok(())
    }

    /// Rename a saved-search folder in place, keeping its position in
    /// the display order. Member searches are rewritten in the same
    /// mutation, so the join key never dangles. The new name follows
    /// [`Self::create_saved_search_folder`]'s rules.
    pub fn rename_saved_search_folder(
        &mut self,
        old: &str,
        new: &str,
    ) -> Result<(), SettingsError> {
        let old = old.trim();
        let new = new.trim();
        if new.is_empty() {
            return Err(SettingsError::InvalidSearchFolder(
                "saved-search folder needs a name".into(),
            ));
        }
        if new != old && self.saved_search_folders.iter().any(|f| f == new) {
            return Err(SettingsError::InvalidSearchFolder(format!(
                "'{new}' is already a saved-search folder"
            )));
        }
        self.saved_search_folders
            .iter_mut()
            .find(|f| f.as_str() == old)
            .ok_or_else(|| {
                SettingsError::InvalidSearchFolder(format!("'{old}' is not a saved-search folder"))
            })?
            .replace_range(.., new);
        for search in &mut self.saved_searches {
            if search.folder.as_deref() == Some(old) {
                search.folder = Some(new.to_string());
            }
        }
        Ok(())
    }

    /// Delete a saved-search folder by name. Member searches survive,
    /// unassigned — deleting organization never deletes the searches.
    /// Returns whether a folder was removed; deleting an unknown name
    /// is a no-op, not an error (idempotent like
    /// [`Settings::remove_indexed_folder`]).
    pub fn delete_saved_search_folder(&mut self, name: &str) -> bool {
        let name = name.trim();
        let before = self.saved_search_folders.len();
        self.saved_search_folders.retain(|f| f != name);
        let removed = self.saved_search_folders.len() != before;
        if removed {
            for search in &mut self.saved_searches {
                if search.folder.as_deref() == Some(name) {
                    search.folder = None;
                }
            }
        }
        removed
    }

    /// Assign a saved search to a folder, or unassign with `None`, in
    /// memory; [`SettingsStore::update`] persists it. An unknown search
    /// or an unknown target folder is a typed error — a silent miss
    /// would hide the drift between the editor and the list.
    pub fn assign_saved_search_to_folder(
        &mut self,
        search_name: &str,
        folder: Option<&str>,
    ) -> Result<(), SettingsError> {
        let search_name = search_name.trim();
        let folder = folder.map(str::trim).filter(|f| !f.is_empty());
        if let Some(folder) = folder {
            if !self.saved_search_folders.iter().any(|f| f == folder) {
                return Err(SettingsError::InvalidSearchFolder(format!(
                    "'{folder}' is not a saved-search folder"
                )));
            }
        }
        self.saved_searches
            .iter_mut()
            .find(|s| s.name == search_name)
            .ok_or_else(|| {
                SettingsError::InvalidSearch(format!("'{search_name}' is not a saved search"))
            })?
            .folder = folder.map(str::to_string);
        Ok(())
    }

    /// Move a saved search to a position in the list (D5.5 ordering) in
    /// memory; [`SettingsStore::update`] persists it. The position
    /// clamps to the list length; an unknown search is a typed error.
    pub fn move_saved_search(&mut self, name: &str, to: usize) -> Result<(), SettingsError> {
        let name = name.trim();
        let from = self
            .saved_searches
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| {
                SettingsError::InvalidSearch(format!("'{name}' is not a saved search"))
            })?;
        let to = to.min(self.saved_searches.len() - 1);
        let moved = self.saved_searches.remove(from);
        self.saved_searches.insert(to, moved);
        Ok(())
    }

    /// Move a saved-search folder to a position in the display order
    /// (D5.5), same contract as [`Self::move_saved_search`].
    pub fn move_saved_search_folder(&mut self, name: &str, to: usize) -> Result<(), SettingsError> {
        let name = name.trim();
        let from = self
            .saved_search_folders
            .iter()
            .position(|f| f == name)
            .ok_or_else(|| {
                SettingsError::InvalidSearchFolder(format!("'{name}' is not a saved-search folder"))
            })?;
        let to = to.min(self.saved_search_folders.len() - 1);
        let moved = self.saved_search_folders.remove(from);
        self.saved_search_folders.insert(to, moved);
        Ok(())
    }

    /// Merge a verified saved-search snippet (D5.5) in memory: folders
    /// by name — existing folders keep their position, new ones append
    /// — then searches by the same replace-by-name rule
    /// [`Self::add_saved_search`] applies. Every member is validated
    /// before anything mutates, so an invalid snippet is rejected whole,
    /// never half-applied.
    pub fn merge_saved_search_snippet(
        &mut self,
        folders: &[String],
        searches: &[SavedSearch],
    ) -> Result<(), SettingsError> {
        // Folders first: member searches reference these names, so the
        // folders must exist before any search lands.
        for folder in folders {
            if !self.saved_search_folders.iter().any(|f| f == folder) {
                self.create_saved_search_folder(folder)?;
            }
        }
        for search in searches {
            let name = search.name.trim();
            let query = search.query.trim();
            if name.is_empty() || query.is_empty() {
                return Err(SettingsError::InvalidSearch(format!(
                    "snippet search needs a name and a query (name: {name:?})"
                )));
            }
        }
        for search in searches {
            self.add_saved_search(search.clone())?;
        }
        Ok(())
    }

    /// The indexed folders (D2.3), in add order.
    pub fn indexed_folders(&self) -> &[IndexedFolder] {
        &self.indexed_folders
    }

    /// The pinned quick actions (D4.4), in pin order (oldest first).
    pub fn quick_action_pins(&self) -> &[String] {
        &self.quick_action_pins
    }

    /// Pin a capability to the quick-action row in memory;
    /// [`SettingsStore::update`] persists it. The id is trimmed and
    /// must be non-empty; pinning an already-pinned id moves it to the
    /// end (a re-pin is a refresh, not a duplicate). The list is
    /// capped at [`QUICK_ACTION_PINS_CAP`]; pinning beyond the cap
    /// drops the oldest entry.
    pub fn pin_quick_action(&mut self, capability: &str) -> Result<(), SettingsError> {
        let id = capability.trim();
        if id.is_empty() {
            return Err(SettingsError::InvalidQuickAction(
                "quick-action pin needs a capability id".into(),
            ));
        }
        self.quick_action_pins.retain(|existing| existing != id);
        self.quick_action_pins.push(id.to_string());
        if self.quick_action_pins.len() > QUICK_ACTION_PINS_CAP {
            let overflow = self.quick_action_pins.len() - QUICK_ACTION_PINS_CAP;
            self.quick_action_pins.drain(..overflow);
        }
        Ok(())
    }

    /// Unpin a capability from the quick-action row. Returns whether a
    /// pin was removed — unpinning an unknown id is a no-op, not an
    /// error (the toggle is idempotent by design).
    pub fn unpin_quick_action(&mut self, capability: &str) -> bool {
        let id = capability.trim();
        let before = self.quick_action_pins.len();
        self.quick_action_pins.retain(|existing| existing != id);
        self.quick_action_pins.len() != before
    }

    /// Replace the whole pin list in memory; [`SettingsStore::update`]
    /// persists it. Each id is validated like [`Self::pin_quick_action`]
    /// (trimmed, non-empty, deduped, capped) — the whole list is
    /// rejected when any id is invalid, so a half-written row can
    /// never persist.
    pub fn set_quick_action_pins(&mut self, pins: Vec<String>) -> Result<(), SettingsError> {
        let mut next = Vec::new();
        for pin in pins {
            let id = pin.trim();
            if id.is_empty() {
                return Err(SettingsError::InvalidQuickAction(
                    "quick-action pin needs a capability id".into(),
                ));
            }
            next.retain(|existing: &String| existing != id);
            next.push(id.to_string());
        }
        next.truncate(QUICK_ACTION_PINS_CAP);
        self.quick_action_pins = next;
        Ok(())
    }

    /// D6.1: the tier-gated add — enforcement reads the *entitlement*
    /// tier (the license), never the display tier. `SORYN_TIER` is the
    /// CI convenience for what the tier surface shows; an environment
    /// variable that lifted a gate would be a license bypass (the
    /// entitlement model's standing rule), so the folder-scope
    /// capability passes the entitlements tier here explicitly.
    pub fn add_indexed_folder_for_tier(
        &mut self,
        path: &str,
        tier: Tier,
    ) -> Result<(), SettingsError> {
        let path = path.trim();
        if path.is_empty() {
            return Err(SettingsError::InvalidFolder(
                "indexed folder needs a path".into(),
            ));
        }
        if self
            .indexed_folders
            .iter()
            .any(|existing| existing.path == path)
        {
            return Err(SettingsError::InvalidFolder(format!(
                "'{path}' is already in the indexed-folder list"
            )));
        }
        if let Some(limit) = tier.folder_limit() {
            if self.indexed_folders.len() >= limit {
                return Err(SettingsError::FolderLimitReached { tier, limit });
            }
        }
        self.indexed_folders.push(IndexedFolder {
            path: path.to_string(),
            paused: false,
            status: FolderStatus::Indexing,
        });
        Ok(())
    }

    /// Add an indexed folder in memory, gated by this settings file's
    /// own tier (the display tier). The folder-scope capability does
    /// not use this path — it enforces against the entitlements tier
    /// via [`Settings::add_indexed_folder_for_tier`] — but anything
    /// holding only the settings model gets the limit as defense in
    /// depth, so no add path can silently bypass the tier promise.
    pub fn add_indexed_folder(&mut self, path: &str) -> Result<(), SettingsError> {
        let tier = self.tier;
        self.add_indexed_folder_for_tier(path, tier)
    }

    /// Remove an indexed folder by path. Returns whether a record was
    /// removed — removing an unknown path is a no-op, not an error
    /// (removal is idempotent by design; the index-side document
    /// cleanup rides the same call in soryn-ai).
    pub fn remove_indexed_folder(&mut self, path: &str) -> bool {
        let path = path.trim();
        let before = self.indexed_folders.len();
        self.indexed_folders
            .retain(|existing| existing.path != path);
        self.indexed_folders.len() != before
    }

    /// The recent searches (D5.4), oldest first, in file order.
    pub fn search_history(&self) -> &[SearchHistoryEntry] {
        &self.search_history
    }

    /// Record one completed search in memory; [`SettingsStore::update`]
    /// persists it. A blank query is silently ignored — the pane never
    /// submits one, and history has nothing useful to say about a
    /// non-search. Repeating the most recent query refreshes its
    /// timestamp and moves it to the end (re-searching is recency); an
    /// older repeat keeps its place — history is a log of what ran and
    /// when, not a deduplicated set. The list is capped at
    /// [`SEARCH_HISTORY_CAP`]; recording beyond the cap drops the
    /// oldest entry.
    pub fn record_search(&mut self, query: impl Into<String>, timestamp_ms: u64) {
        let query = query.into().trim().to_string();
        if query.is_empty() {
            return;
        }
        if self.search_history.last().map(|e| e.query.as_str()) == Some(query.as_str()) {
            self.search_history.pop();
        }
        self.search_history.push(SearchHistoryEntry {
            query,
            timestamp_ms,
        });
        if self.search_history.len() > SEARCH_HISTORY_CAP {
            let overflow = self.search_history.len() - SEARCH_HISTORY_CAP;
            self.search_history.drain(..overflow);
        }
    }

    /// Clear the recent-search history in memory; [`SettingsStore::update`]
    /// persists the empty list. Returns the number of entries removed —
    /// the shell surfaces the count so a clear is never silent.
    pub fn clear_search_history(&mut self) -> usize {
        let cleared = self.search_history.len();
        self.search_history.clear();
        cleared
    }

    /// Set a folder's pause flag in memory; [`SettingsStore::update`]
    /// persists it. An unknown path is a typed error — a pause that
    /// silently did nothing would hide the drift between UI and list.
    pub fn set_folder_paused(&mut self, path: &str, paused: bool) -> Result<(), SettingsError> {
        let path = path.trim();
        self.indexed_folders
            .iter_mut()
            .find(|folder| folder.path == path)
            .map(|folder| folder.paused = paused)
            .ok_or_else(|| {
                SettingsError::InvalidFolder(format!("'{path}' is not in the indexed-folder list"))
            })
    }

    /// Record the indexer's outcome for a folder in memory;
    /// [`SettingsStore::update`] persists it. Only the indexing run
    /// calls this — the status is the indexer's own report, never a
    /// user-editable field.
    pub fn set_folder_status(
        &mut self,
        path: &str,
        status: FolderStatus,
    ) -> Result<(), SettingsError> {
        let path = path.trim();
        self.indexed_folders
            .iter_mut()
            .find(|folder| folder.path == path)
            .map(|folder| folder.status = status)
            .ok_or_else(|| {
                SettingsError::InvalidFolder(format!("'{path}' is not in the indexed-folder list"))
            })
    }

    /// The capability policies (0.4 D6.2), in stored order — the order
    /// the gate evaluates in (first match decides).
    pub fn capability_policies(&self) -> &[crate::capability_policy::CapabilityPolicyEntry] {
        &self.capability_policies
    }

    /// The policy effect that decides `capability`, if any — the same
    /// first-match-wins lookup `registry.invoke` runs, so the editor's
    /// display predicts the gate.
    pub fn capability_policy_effect(
        &self,
        capability: &str,
    ) -> Option<crate::capability_policy::PolicyEffect> {
        crate::capability_policy::UserPolicy::new(self.capability_policies.clone())
            .decides(capability)
            .map(|entry| entry.effect)
    }

    /// Set (upsert) one capability policy in memory;
    /// [`SettingsStore::update`] persists it. The name is trimmed and
    /// validated (exact name or trailing-`*` glob); setting an existing
    /// name replaces its effect — a change is an edit, not a duplicate.
    /// The list is capped at
    /// [`crate::capability_policy::CAPABILITY_POLICIES_CAP`] with a
    /// typed error on overflow.
    pub fn set_capability_policy(
        &mut self,
        capability: &str,
        effect: crate::capability_policy::PolicyEffect,
    ) -> Result<(), SettingsError> {
        let entry = crate::capability_policy::CapabilityPolicyEntry {
            capability: capability.trim().to_string(),
            effect,
        }
        .validated()
        .map_err(|e| SettingsError::InvalidCapabilityPolicy(e.to_string()))?;
        match self
            .capability_policies
            .iter_mut()
            .find(|existing| existing.capability == entry.capability)
        {
            Some(existing) => existing.effect = entry.effect,
            None => {
                if self.capability_policies.len() >= CAPABILITY_POLICIES_CAP {
                    return Err(SettingsError::InvalidCapabilityPolicy(format!(
                        "capability policy list is full: {CAPABILITY_POLICIES_CAP} entries is the cap"
                    )));
                }
                self.capability_policies.push(entry);
            }
        }
        Ok(())
    }

    /// Remove a capability policy by name. Returns whether an entry was
    /// removed — removing an unlisted name is a no-op, not an error
    /// (removal is idempotent by design, like
    /// [`Settings::remove_indexed_folder`]).
    pub fn remove_capability_policy(&mut self, capability: &str) -> bool {
        let name = capability.trim();
        let before = self.capability_policies.len();
        self.capability_policies
            .retain(|entry| entry.capability != name);
        self.capability_policies.len() != before
    }

    /// Pure resolution: file values first, `SORYN_TIER` wins when the
    /// env provides it. `env` receives the variable name so tests inject
    /// a lookup instead of touching process state.
    pub fn resolve(config: &Self, env: impl Fn(&str) -> Option<String>) -> Self {
        let mut resolved = config.clone();
        if let Some(tier) = env(TIER_ENV) {
            match tier.to_ascii_lowercase().as_str() {
                "pro" => resolved.tier = Tier::Pro,
                "free" => resolved.tier = Tier::Free,
                // An unrecognized value is ignored, not an error: the env
                // var is a CI convenience, and a typo there should not
                // take an install down.
                other => tracing::warn!(value = %other, "ignoring unrecognized {TIER_ENV}"),
            }
        }
        // Analytics-privacy override (D9.1): `SORYN_USAGE_OFF=1` stops
        // usage recording for the run, file or no file. The same
        // ignore-with-a-warning rule as the tier override — a typo in a
        // CI env var never takes an install down.
        if let Some(off) = env(USAGE_OFF_ENV) {
            match off.trim() {
                "1" | "true" => resolved.usage_recording = false,
                "0" | "false" | "" => {}
                other => {
                    tracing::warn!(value = %other, "ignoring unrecognized {USAGE_OFF_ENV}")
                }
            }
        }
        resolved
    }
}

/// Env override for tier state, the CI counterpart of `[settings] tier`.
pub const TIER_ENV: &str = "SORYN_TIER";

/// Env override for the analytics-privacy setting (D9.1): `SORYN_USAGE_OFF=1`
/// stops session usage recording for the run — the CI counterpart of
/// `[settings] usage_recording`. Any other value is ignored with a warning.
pub const USAGE_OFF_ENV: &str = "SORYN_USAGE_OFF";

/// Serde default for `usage_recording`: the field defaults ON.
fn default_true() -> bool {
    true
}

/// Serde skip condition for `usage_recording`: omit when at its default.
fn is_true(value: &bool) -> bool {
    *value
}

/// Saved-search list cap (D7.2): old entries drop oldest-first, so the
/// `[settings]` section stays bounded no matter how much it is used.
pub const SAVED_SEARCHES_CAP: usize = 20;

/// Saved-search folder cap (D5.5): creation past the cap is a typed
/// error, not a silent drop — a dropped folder would orphan the
/// member searches' join key.
pub const SAVED_SEARCH_FOLDERS_CAP: usize = 12;

/// The quick-action pin cap (D4.4): the palette's quick-action row
/// stays one row — pins beyond the cap drop the oldest.
pub const QUICK_ACTION_PINS_CAP: usize = 6;

/// The recent-search history cap (D5.4): the affordance stays a row and
/// the `[settings]` section stays bounded — entries beyond the cap drop
/// the oldest.
pub const SEARCH_HISTORY_CAP: usize = 20;

/// File-backed settings store: loads `[settings]` from `soryn.toml`,
/// applies the env override, and saves changes back without disturbing
/// the `[models]` section or any comments in the file (round-trip
/// editing, not re-serialization of a parsed subset).
///
/// The store is a shared handle: clones see the same in-memory state,
/// and saves serialize behind a mutex. File I/O is blocking and short —
/// a settings save is not on the async hot path, and the shell calls it
/// from its command context.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<Mutex<Settings>>,
    path: PathBuf,
}

impl SettingsStore {
    /// Open the store at the default `soryn.toml` location (env override
    /// included, same resolution as the model config) and apply the env
    /// tier override. Fallible on purpose: an unparsable file is a typed
    /// error naming the path, never silence.
    pub fn open() -> CoreResult<Self> {
        Self::open_at(&default_config_path())
    }

    /// Open the store at an explicit path — tests and multi-instance
    /// runs; `open` is the shell's entry point.
    pub fn open_at(path: &Path) -> CoreResult<Self> {
        let settings = load_settings_file(path)?;
        let settings = Settings::resolve(&settings, |key| std::env::var(key).ok());
        Ok(Self {
            inner: Arc::new(Mutex::new(settings)),
            path: path.to_path_buf(),
        })
    }

    /// The file this store persists to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A snapshot of the current settings.
    pub async fn get(&self) -> Settings {
        self.inner.lock().await.clone()
    }

    /// Mutate settings in memory and persist to disk in one call: the
    /// closure runs under the lock, then the file is written. A save
    /// failure is a typed error; the in-memory change is rolled back so
    /// memory and disk never disagree.
    pub async fn update(&self, apply: impl FnOnce(&mut Settings)) -> CoreResult<Settings> {
        let mut inner = self.inner.lock().await;
        let before = inner.clone();
        apply(&mut inner);
        if let Err(e) = save_settings_file(&self.path, inner.clone()) {
            *inner = before;
            return Err(e);
        }
        Ok(inner.clone())
    }
}

/// Parse the `[settings]` section out of a `soryn.toml`. Absent file:
/// defaults. Present but unparsable: a typed error naming the path.
pub fn load_settings_file(path: &Path) -> CoreResult<Settings> {
    if !path.exists() {
        return Ok(Settings::default());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        CoreError::Settings(SettingsError::Read(format!("{}: {e}", path.display())))
    })?;
    parse_settings(&raw)
        .map_err(|e| CoreError::Settings(SettingsError::Parse(format!("{}: {e}", path.display()))))
}

/// Write the `[settings]` section back into a `soryn.toml`, preserving
/// the rest of the document byte-for-byte — `[models]`, comments, and
/// formatting survive a settings save. Creates the file when absent.
pub fn save_settings_file(path: &Path, settings: Settings) -> CoreResult<()> {
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc = raw.parse::<toml_edit::DocumentMut>().map_err(|e| {
        CoreError::Settings(SettingsError::Parse(format!("{}: {e}", path.display())))
    })?;
    let section = toml_edit::ser::to_document(&settings)
        .map_err(|e| CoreError::Settings(SettingsError::Serialize(e.to_string())))?;
    doc["settings"] = toml_edit::Item::Table(section.into_table());
    let serialized = doc.to_string();
    std::fs::write(path, serialized)
        .map_err(|e| CoreError::Settings(SettingsError::Write(format!("{}: {e}", path.display()))))
}

/// Parse `[settings]` from TOML text. Unknown top-level sections are
/// ignored (the `[models]` table lives beside it); unknown keys inside
/// `[settings]` are ignored too, so older binaries read newer files.
fn parse_settings(raw: &str) -> CoreResult<Settings> {
    let doc: toml::Table = toml::from_str(raw)
        .map_err(|e| CoreError::Settings(SettingsError::Parse(e.to_string())))?;
    let section = doc
        .get("settings")
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
    section
        .try_into()
        .map_err(|e| CoreError::Settings(SettingsError::Parse(format!("[settings]: {e}"))))
}

/// Typed settings failures. Its own enum rather than `CoreError`
/// variants: the UI bridge matches `CoreError` exhaustively, and
/// settings failures should not ripple into capability errors.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum SettingsError {
    #[error("settings file could not be read: {0}")]
    Read(String),
    #[error("settings file could not be parsed: {0}")]
    Parse(String),
    #[error("settings could not be serialized: {0}")]
    Serialize(String),
    #[error("settings file could not be written: {0}")]
    Write(String),
    /// A saved search needs a name/query before it can be re-invoked.
    #[error("invalid saved search: {0}")]
    InvalidSearch(String),
    /// A saved-search folder operation was invalid (D5.5): a blank or
    /// duplicate name, an operation naming a folder that is not in the
    /// list, or a full folder list.
    #[error("invalid saved-search folder: {0}")]
    InvalidSearchFolder(String),
    /// A folder-scope operation was invalid: a blank path, a duplicate
    /// add, or a pause/status change naming a folder that is not in
    /// the list.
    #[error("invalid indexed folder: {0}")]
    InvalidFolder(String),
    /// The tier's indexed-folder limit is full (D6.1): the Free tier
    /// grants one folder; adding another is blocked until a folder is
    /// removed or the tier is upgraded. Typed — never a stringly
    /// "something went wrong" — and paired in the UI with the upgrade
    /// affordance (the Folders section's one calm link, no nagging).
    #[error("indexed-folder limit reached: the {tier} tier grants {limit} indexed folder(s); remove one or upgrade to add more")]
    FolderLimitReached { tier: Tier, limit: usize },
    /// A quick-action pin was invalid: a blank capability id.
    #[error("invalid quick-action pin: {0}")]
    InvalidQuickAction(String),
    /// A permission-grant operation was invalid (D6.3): an empty
    /// scope set, a full grant list, or a revoke naming a subject
    /// with no record.
    #[error("invalid permission grant: {0}")]
    InvalidPermissionGrant(String),
    /// A capability-policy operation was invalid (0.4 D6.2): a blank
    /// capability name, a full list, or another shape failure the
    /// user-policy model reports.
    #[error("invalid capability policy: {0}")]
    InvalidCapabilityPolicy(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    fn tmp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{name}-{}.toml", std::process::id()))
    }

    #[test]
    fn absent_settings_file_is_defaults_not_an_error() {
        let path = tmp_path("soryn-settings-absent");
        std::fs::remove_file(&path).ok();
        let settings = load_settings_file(&path).expect("absent file is defaults");
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.tier(), Tier::Free);
    }

    #[test]
    fn settings_section_parses_with_models_section_present() {
        let path = tmp_path("soryn-settings-with-models");
        std::fs::write(
            &path,
            "[models]\nchat = 'm/chat'\n\n[settings]\ntier = 'pro'\n\n[settings.flags]\nscene_effects = true\n",
        )
        .expect("write config");
        let settings = load_settings_file(&path).expect("parses");
        assert_eq!(settings.tier(), Tier::Pro);
        assert!(settings.flag("scene_effects", false));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn unparsable_settings_fail_typed_with_the_path() {
        let path = tmp_path("soryn-settings-bad");
        std::fs::write(&path, "[settings\ntier = ").expect("write config");
        let err = load_settings_file(&path).expect_err("bad toml is a typed error");
        assert!(
            matches!(err, CoreError::Settings(SettingsError::Parse(ref m)) if m.contains(path.to_string_lossy().as_ref())),
            "error names the settings path, got {err:?}"
        );
        std::fs::remove_file(&path).ok();
    }

    /// The override-precedence contract: `SORYN_TIER` wins over the
    /// file, and an unrecognized value is ignored rather than fatal.
    #[test]
    fn env_tier_overrides_file_value() {
        let mut file = Settings::default();
        file.set_tier(Tier::Free);
        let resolved = Settings::resolve(&file, env_from(&[(TIER_ENV, "pro")]));
        assert_eq!(resolved.tier(), Tier::Pro);

        let mut file = Settings::default();
        file.set_tier(Tier::Pro);
        let resolved = Settings::resolve(&file, env_from(&[(TIER_ENV, "free")]));
        assert_eq!(resolved.tier(), Tier::Free);
    }

    #[test]
    fn unrecognized_env_tier_is_ignored_not_fatal() {
        let resolved = Settings::resolve(&Settings::default(), env_from(&[(TIER_ENV, "galactic")]));
        assert_eq!(resolved.tier(), Tier::Free);
    }

    #[test]
    fn no_env_leaves_file_values_alone() {
        let mut file = Settings::default();
        file.set_tier(Tier::Pro);
        let resolved = Settings::resolve(&file, env_from(&[]));
        assert_eq!(resolved.tier(), Tier::Pro);
    }

    /// Save round-trip: settings land, and the `[models]` section plus
    /// a comment survive byte-for-byte — a settings save never clobbers
    /// the model config sharing the file.
    #[test]
    fn save_preserves_models_section_and_comments() {
        let path = tmp_path("soryn-settings-roundtrip");
        std::fs::write(
            &path,
            "# my config\n[models]\nchat = 'm/chat'\n\n[settings]\ntier = 'free'\n",
        )
        .expect("write config");
        let settings = load_settings_file(&path).expect("parses");
        save_settings_file(&path, {
            let mut s = settings;
            s.set_tier(Tier::Pro);
            s.set_flag("scene_effects", true);
            s
        })
        .expect("save");
        let raw = std::fs::read_to_string(&path).expect("read back");
        assert!(raw.contains("# my config"), "comment survived: {raw}");
        assert!(raw.contains("chat = 'm/chat'"), "[models] survived: {raw}");
        let reloaded = load_settings_file(&path).expect("re-parse");
        assert_eq!(reloaded.tier(), Tier::Pro);
        assert!(reloaded.flag("scene_effects", false));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_creates_the_file_when_absent() {
        let path = tmp_path("soryn-settings-create");
        std::fs::remove_file(&path).ok();
        let mut settings = Settings::default();
        settings.set_preference("confirm_before_execute", false);
        save_settings_file(&path, settings).expect("save creates");
        let reloaded = load_settings_file(&path).expect("re-parse");
        assert!(!reloaded.preference("confirm_before_execute", true));
        std::fs::remove_file(&path).ok();
    }

    /// Stage 8 (D8.1) persistence round-trip: the theme lands in the
    /// `[settings]` section, survives a store reopen, and a save into a
    /// file holding sibling sections and comments preserves them —
    /// a theme switch never disturbs the model config sharing the file.
    #[test]
    fn theme_setting_round_trips_and_preserves_siblings() {
        let path = tmp_path("soryn-settings-theme");
        std::fs::write(
            &path,
            "# my config\n[models]\nchat = 'm/chat'\n\n[settings]\ntier = 'free'\n",
        )
        .expect("write config");
        let settings = load_settings_file(&path).expect("parses");
        assert_eq!(settings.theme(), None, "no theme set is the None state");

        save_settings_file(&path, {
            let mut s = settings;
            s.set_theme("calm");
            s
        })
        .expect("save");

        let raw = std::fs::read_to_string(&path).expect("read back");
        assert!(raw.contains("# my config"), "comment survived: {raw}");
        assert!(raw.contains("chat = 'm/chat'"), "[models] survived: {raw}");
        assert!(raw.contains("calm"), "theme value survived: {raw}");

        let reloaded = load_settings_file(&path).expect("re-parse");
        assert_eq!(reloaded.theme(), Some("calm"));

        // Clearing the theme returns to the None state (skip-serializing
        // keeps the file free of an empty key).
        save_settings_file(&path, {
            let mut s = reloaded;
            s.set_theme("");
            s
        })
        .expect("save cleared");
        let cleared = load_settings_file(&path).expect("re-parse");
        assert_eq!(cleared.theme(), None);
        std::fs::remove_file(&path).ok();
    }

    /// The store's update path: mutate + persist under one lock, and a
    /// failed save rolls the in-memory change back so memory and disk
    /// never disagree.
    #[tokio::test]
    async fn update_persists_and_failed_save_rolls_back() {
        let dir = std::env::temp_dir().join(format!("soryn-settings-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("soryn.toml");
        std::fs::remove_file(&path).ok();

        let store = SettingsStore::open_at(&path).expect("opens as defaults");
        store
            .update(|s| s.set_flag("scene_effects", true))
            .await
            .expect("save");
        assert!(store.get().await.flag("scene_effects", false));

        // Replace the file with a directory: the next save's write
        // fails typed, and the in-memory change rolls back so the
        // store never claims state the disk does not hold.
        std::fs::remove_file(&path).expect("remove file");
        std::fs::create_dir(&path).expect("directory blocks the write");
        let err = store
            .update(|s| s.set_tier(Tier::Pro))
            .await
            .expect_err("write to a directory path fails");
        assert!(
            matches!(err, CoreError::Settings(SettingsError::Write(_))),
            "{err:?}"
        );
        // Rolled back: the in-memory tier never claimed Pro.
        assert_eq!(store.get().await.tier(), Tier::Free);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn sample_search(name: &str, query: &str) -> SavedSearch {
        SavedSearch {
            name: name.to_string(),
            query: query.to_string(),
            directory: Some("~/scans".to_string()),
            content_type: Some("document".to_string()),
            after: Some("2026-01-01".to_string()),
            folder: None,
        }
    }

    /// D7.2 acceptance: a saved search round-trips through the settings
    /// store — save → reload → identical, filters included.
    #[tokio::test]
    async fn saved_searches_round_trip_through_the_store() {
        let path = tmp_path("soryn-saved-searches-roundtrip");
        std::fs::remove_file(&path).ok();
        let store = SettingsStore::open_at(&path).expect("opens as defaults");

        let updated = store
            .update(|s| {
                s.add_saved_search(sample_search("invoices", "invoice total"))
                    .expect("valid search")
            })
            .await
            .expect("save");
        assert_eq!(updated.saved_searches().len(), 1);
        assert_eq!(updated.saved_searches()[0].name, "invoices");
        assert_eq!(
            updated.saved_searches()[0].content_type.as_deref(),
            Some("document")
        );

        // A fresh store over the same file sees the same entry.
        let reloaded = SettingsStore::open_at(&path).expect("re-opens");
        let searches = reloaded.get().await.saved_searches().to_vec();
        assert_eq!(searches, vec![sample_search("invoices", "invoice total")]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn saving_replaces_by_name_and_rejects_blanks() {
        let mut settings = Settings::default();
        settings
            .add_saved_search(sample_search("invoices", "invoice total"))
            .expect("first save");
        settings
            .add_saved_search(sample_search("invoices", "invoice overdue"))
            .expect("replace");
        assert_eq!(settings.saved_searches().len(), 1);
        assert_eq!(settings.saved_searches()[0].query, "invoice overdue");

        let mut blank = sample_search("  ", "query");
        blank.query = "q".to_string();
        assert!(matches!(
            settings.add_saved_search(blank),
            Err(SettingsError::InvalidSearch(_))
        ));
        let mut no_query = sample_search("name", "   ");
        no_query.name = "name".to_string();
        assert!(matches!(
            settings.add_saved_search(no_query),
            Err(SettingsError::InvalidSearch(_))
        ));
        assert_eq!(settings.saved_searches().len(), 1);
    }

    #[test]
    fn saved_searches_cap_at_twenty_dropping_oldest() {
        let mut settings = Settings::default();
        for index in 0..SAVED_SEARCHES_CAP as i32 + 5 {
            settings
                .add_saved_search(sample_search(&format!("s{index}"), "q"))
                .expect("save");
        }
        assert_eq!(settings.saved_searches().len(), SAVED_SEARCHES_CAP);
        // The five oldest are gone; the newest twenty remain in order.
        assert_eq!(settings.saved_searches()[0].name, "s5");
        assert_eq!(
            settings.saved_searches().last().expect("non-empty").name,
            "s24"
        );
    }

    /// D5.4 acceptance: search history round-trips through the settings
    /// store — record → drop the store → reopen at the same path →
    /// identical entries and order. Restart is the point.
    #[tokio::test]
    async fn search_history_round_trips_through_the_store() {
        let path = tmp_path("soryn-search-history-roundtrip");
        std::fs::remove_file(&path).ok();
        let store = SettingsStore::open_at(&path).expect("opens as defaults");

        store
            .update(|s| {
                s.record_search("invoice total", 1_000);
                s.record_search("ocr notes", 2_000);
            })
            .await
            .expect("save");

        // A fresh store over the same file — the restart stand-in —
        // sees both entries, oldest first, timestamps intact.
        let reloaded = SettingsStore::open_at(&path).expect("re-opens");
        let history = reloaded.get().await.search_history().to_vec();
        assert_eq!(
            history,
            vec![
                SearchHistoryEntry {
                    query: "invoice total".to_string(),
                    timestamp_ms: 1_000,
                },
                SearchHistoryEntry {
                    query: "ocr notes".to_string(),
                    timestamp_ms: 2_000,
                },
            ]
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn recording_refreshes_recency_ignores_blanks() {
        let mut settings = Settings::default();
        settings.record_search("invoice total", 1_000);
        settings.record_search("ocr notes", 2_000);
        // Repeating the most recent query refreshes its timestamp and
        // moves it to the end — one entry, not a duplicate.
        settings.record_search("ocr notes", 3_000);
        assert_eq!(settings.search_history().len(), 2);
        assert_eq!(
            settings.search_history().last().expect("non-empty").query,
            "ocr notes"
        );
        assert_eq!(
            settings
                .search_history()
                .last()
                .expect("non-empty")
                .timestamp_ms,
            3_000
        );
        // An older repeat keeps its original place and the new run is
        // appended at the end: history is a log of what ran and when,
        // not a deduplicated set.
        settings.record_search("invoice total", 4_000);
        assert_eq!(settings.search_history().len(), 3);
        assert_eq!(settings.search_history()[0].query, "invoice total");
        assert_eq!(settings.search_history()[0].timestamp_ms, 1_000);
        assert_eq!(
            settings.search_history().last().expect("non-empty").query,
            "invoice total"
        );
        assert_eq!(
            settings
                .search_history()
                .last()
                .expect("non-empty")
                .timestamp_ms,
            4_000
        );

        // Blanks are never recorded (the pane never submits one).
        settings.record_search("   ", 5_000);
        assert_eq!(settings.search_history().len(), 3);
    }

    #[test]
    fn search_history_caps_at_twenty_dropping_oldest() {
        let mut settings = Settings::default();
        for index in 0..SEARCH_HISTORY_CAP as i32 + 5 {
            settings.record_search(format!("q{index}"), index as u64);
        }
        assert_eq!(settings.search_history().len(), SEARCH_HISTORY_CAP);
        // The five oldest are gone; the newest twenty remain in order.
        assert_eq!(settings.search_history()[0].query, "q5");
        assert_eq!(
            settings.search_history().last().expect("non-empty").query,
            "q24"
        );
    }

    /// D5.4 acceptance: clear-history works — the list empties, the
    /// empty list persists, and the count is reported so the shell can
    /// surface it.
    #[tokio::test]
    async fn clearing_history_persists_and_reports_the_count() {
        let path = tmp_path("soryn-search-history-clear");
        std::fs::remove_file(&path).ok();
        let store = SettingsStore::open_at(&path).expect("opens as defaults");
        store
            .update(|s| {
                s.record_search("invoice total", 1_000);
                s.record_search("ocr notes", 2_000);
            })
            .await
            .expect("save");

        let cleared = store
            .update(|s| {
                let cleared = s.clear_search_history();
                assert_eq!(cleared, 2, "both entries were on the list");
            })
            .await
            .expect("save");
        assert!(cleared.search_history().is_empty());

        // The empty list survived the "restart": a fresh store sees it.
        let reloaded = SettingsStore::open_at(&path).expect("re-opens");
        assert!(reloaded.get().await.search_history().is_empty());
        std::fs::remove_file(&path).ok();
    }

    /// A settings file without saved searches (pre-stage-7) parses with
    /// an empty list — no migration.
    #[test]
    fn older_files_without_saved_searches_parse() {
        let path = tmp_path("soryn-saved-searches-legacy");
        std::fs::write(&path, "[settings]\ntier = 'pro'\n").expect("write config");
        let settings = load_settings_file(&path).expect("parses");
        assert!(settings.saved_searches().is_empty());
        assert_eq!(settings.tier(), Tier::Pro);
        std::fs::remove_file(&path).ok();
    }

    /// D5.5 acceptance (1): saved-search folder CRUD — create appends,
    /// a duplicate create is a typed error, rename rewrites member
    /// searches in the same mutation, delete unassigns members without
    /// deleting them — and the whole organization survives a
    /// save/reload (the restart-persistence contract).
    #[test]
    fn saved_search_folder_crud_round_trips_through_the_file() {
        let path = tmp_path("soryn-saved-search-folders");
        std::fs::remove_file(&path).ok();

        let mut settings = load_settings_file(&path).expect("absent file is defaults");
        assert!(settings.saved_search_folders().is_empty());

        settings
            .create_saved_search_folder("  work ")
            .expect("create trims");
        settings
            .create_saved_search_folder("personal")
            .expect("second create");
        assert_eq!(settings.saved_search_folders(), ["work", "personal"]);

        // Duplicate create is a typed error — the name is the join key.
        assert!(matches!(
            settings.create_saved_search_folder("work"),
            Err(SettingsError::InvalidSearchFolder(_))
        ));
        // Blank name likewise.
        assert!(matches!(
            settings.create_saved_search_folder("   "),
            Err(SettingsError::InvalidSearchFolder(_))
        ));

        // Assign a search to a folder; unknown search or folder is typed.
        settings
            .add_saved_search(sample_search("invoices", "invoice total"))
            .expect("save");
        settings
            .assign_saved_search_to_folder("invoices", Some("work"))
            .expect("assign");
        assert!(matches!(
            settings.assign_saved_search_to_folder("invoices", Some("nope")),
            Err(SettingsError::InvalidSearchFolder(_))
        ));
        assert!(matches!(
            settings.assign_saved_search_to_folder("nope", Some("work")),
            Err(SettingsError::InvalidSearch(_))
        ));

        // Rename rewrites the members — the join key never dangles.
        settings
            .rename_saved_search_folder("work", "invoices-work")
            .expect("rename");
        assert_eq!(
            settings.saved_search_folders(),
            ["invoices-work", "personal"]
        );
        assert_eq!(
            settings.saved_searches()[0].folder.as_deref(),
            Some("invoices-work")
        );

        // Delete unassigns members; the searches survive.
        assert!(settings.delete_saved_search_folder("invoices-work"));
        assert!(!settings.delete_saved_search_folder("invoices-work"));
        assert_eq!(settings.saved_search_folders(), ["personal"]);
        assert_eq!(settings.saved_searches()[0].folder, None);
        assert_eq!(settings.saved_searches().len(), 1);

        // Persist everything, then reload: the organization survives.
        save_settings_file(&path, settings).expect("save");
        let reloaded = load_settings_file(&path).expect("re-opens");
        assert_eq!(reloaded.saved_search_folders(), ["personal"]);
        assert_eq!(reloaded.saved_searches()[0].name, "invoices");
        std::fs::remove_file(&path).ok();
    }

    /// D5.5 acceptance (1), ordering: a saved search and a folder can
    /// move to a position in their lists, positions clamp, and the
    /// order survives a save/reload.
    #[test]
    fn saved_search_ordering_moves_persist() {
        let path = tmp_path("soryn-saved-search-ordering");
        std::fs::remove_file(&path).ok();

        let mut settings = Settings::default();
        for name in ["a", "b", "c"] {
            settings
                .add_saved_search(sample_search(name, "q"))
                .expect("save");
            settings.create_saved_search_folder(name).expect("create");
        }

        // Move the last search to the front; move the first folder last.
        settings.move_saved_search("c", 0).expect("move");
        settings.move_saved_search_folder("a", 99).expect("clamps");
        assert_eq!(
            settings
                .saved_searches()
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert_eq!(settings.saved_search_folders(), ["b", "c", "a"]);

        // Moving an unknown name is a typed error, not a silent miss.
        assert!(matches!(
            settings.move_saved_search("nope", 0),
            Err(SettingsError::InvalidSearch(_))
        ));
        assert!(matches!(
            settings.move_saved_search_folder("nope", 0),
            Err(SettingsError::InvalidSearchFolder(_))
        ));

        save_settings_file(&path, settings).expect("save");
        let reloaded = load_settings_file(&path).expect("re-opens");
        assert_eq!(
            reloaded
                .saved_searches()
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert_eq!(reloaded.saved_search_folders(), ["b", "c", "a"]);
        std::fs::remove_file(&path).ok();
    }

    /// A settings file without saved-search folders (pre-D5.5) parses
    /// with an empty list — no migration; and a search carrying a
    /// folder in its file entry round-trips the folder field.
    #[test]
    fn saved_search_folder_field_round_trips_through_the_file() {
        let path = tmp_path("soryn-saved-search-folder-field");
        std::fs::remove_file(&path).ok();
        let mut settings = load_settings_file(&path).expect("absent file is defaults");
        settings.create_saved_search_folder("work").expect("create");
        let mut search = sample_search("invoices", "invoice total");
        search.folder = Some("work".to_string());
        settings.add_saved_search(search).expect("save");

        save_settings_file(&path, settings).expect("save");
        let reloaded = load_settings_file(&path).expect("re-opens");
        assert_eq!(
            reloaded.saved_searches()[0].folder.as_deref(),
            Some("work"),
            "the folder field is file-persistent, not memory-only"
        );
        std::fs::remove_file(&path).ok();
    }

    /// D2.3 folder-scope CRUD: add appends a fresh record, pause/resume
    /// flip only the flag, remove drops the record, and every mutation
    /// survives a save/reload (the restart-persistence contract).
    #[test]
    fn indexed_folder_crud_round_trips_through_the_file() {
        let path = tmp_path("soryn-settings-folders");
        std::fs::remove_file(&path).ok();

        let mut settings = load_settings_file(&path).expect("absent file is defaults");
        // CRUD is tier-independent, but the list it exercises is
        // two-folder — above Free's D6.1 limit. Pro tier keeps this
        // test about CRUD; the limit's own behavior is covered by
        // `folder_limit_is_enforced_per_tier` and the pre-0.4
        // migration test.
        settings.set_tier(Tier::Pro);
        assert!(settings.indexed_folders().is_empty());

        settings
            .add_indexed_folder("/home/user/scans")
            .expect("add");
        settings
            .add_indexed_folder(" /home/user/notes ")
            .expect("add trims");
        assert_eq!(settings.indexed_folders().len(), 2);
        assert_eq!(settings.indexed_folders()[1].path, "/home/user/notes");
        assert!(!settings.indexed_folders()[0].paused);
        assert_eq!(
            settings.indexed_folders()[0].status,
            FolderStatus::Indexing,
            "a fresh record is Indexing until a scan reports"
        );

        // Duplicate add is a typed error, not a silent second record.
        assert!(matches!(
            settings.add_indexed_folder("/home/user/scans"),
            Err(SettingsError::InvalidFolder(_))
        ));
        // Blank path likewise.
        assert!(matches!(
            settings.add_indexed_folder("   "),
            Err(SettingsError::InvalidFolder(_))
        ));

        settings
            .set_folder_paused("/home/user/scans", true)
            .expect("pause");
        // The indexer reports its outcome — only it writes status.
        settings
            .set_folder_status("/home/user/scans", FolderStatus::Indexed)
            .expect("status");
        // Unknown paths are typed errors on both flag and status writes.
        assert!(matches!(
            settings.set_folder_paused("/nope", true),
            Err(SettingsError::InvalidFolder(_))
        ));
        assert!(matches!(
            settings.set_folder_status("/nope", FolderStatus::Error),
            Err(SettingsError::InvalidFolder(_))
        ));

        save_settings_file(&path, settings).expect("save");

        // Restart: a fresh store reads the same list back.
        let mut reloaded = load_settings_file(&path).expect("re-parse");
        assert_eq!(reloaded.indexed_folders().len(), 2);
        assert_eq!(reloaded.indexed_folders()[0].path, "/home/user/scans");
        assert!(reloaded.indexed_folders()[0].paused);
        assert_eq!(
            reloaded.indexed_folders()[0].status,
            FolderStatus::Indexed,
            "last-known indexer status persists"
        );
        assert_eq!(reloaded.indexed_folders()[1].path, "/home/user/notes");
        assert!(!reloaded.indexed_folders()[1].paused);

        // Removal is exact-match and idempotent.
        assert!(reloaded.remove_indexed_folder("/home/user/scans"));
        assert!(!reloaded.remove_indexed_folder("/home/user/scans"));
        assert_eq!(reloaded.indexed_folders().len(), 1);
        std::fs::remove_file(&path).ok();
    }

    /// D6.1 AC 1 + 2, parametrized across tiers: the folder limit on
    /// the settings model itself — the one choke point every add path
    /// flows through. Free blocks the second add with the typed
    /// `FolderLimitReached`; Pro has no limit; removing a folder frees
    /// the slot (the calm path, no nagging).
    #[test]
    fn folder_limit_is_enforced_per_tier() {
        // Free: one folder, then the typed block.
        let mut free = Settings::default();
        assert_eq!(Tier::Free.folder_limit(), Some(1));
        free.add_indexed_folder("/home/user/scans")
            .expect("first add is free");
        match free.add_indexed_folder("/home/user/notes") {
            Err(SettingsError::FolderLimitReached { tier, limit }) => {
                assert_eq!(tier, Tier::Free);
                assert_eq!(limit, 1);
            }
            other => panic!("second add must be the typed tier denial, got {other:?}"),
        }
        // The block must not have half-applied: one folder, still.
        assert_eq!(free.indexed_folders().len(), 1);

        // Removing the folder frees the slot — a calm recovery path,
        // never an upsell wall.
        free.remove_indexed_folder("/home/user/scans");
        free.add_indexed_folder("/home/user/notes")
            .expect("freed slot adds again");

        // Pro: unlimited (`None`), exercised past the free limit.
        let mut pro = Settings::default();
        pro.set_tier(Tier::Pro);
        assert_eq!(Tier::Pro.folder_limit(), None);
        for i in 0..3 {
            pro.add_indexed_folder(&format!("/home/user/folder-{i}"))
                .expect("pro adds without a limit");
        }
        assert_eq!(pro.indexed_folders().len(), 3);
    }

    /// D6.1 AC 3, the migration rule: a pre-0.4 Free install restored
    /// with several folders keeps working — no data loss, no lockout
    /// (the entitlement model's standing rule) — and enforcement
    /// applies only to new additions.
    #[test]
    fn pre_04_free_multi_folder_installs_keep_working() {
        let mut settings = Settings::default();
        assert_eq!(settings.tier(), Tier::Free);
        // Simulate the pre-0.4 state directly through the model the
        // import path uses: several folders on a Free tier, as the
        // old (limit-less) binary wrote them.
        settings
            .add_indexed_folder("/home/user/scans")
            .expect("first add");
        settings.indexed_folders.push(IndexedFolder {
            path: "/home/user/notes".to_string(),
            paused: false,
            status: FolderStatus::Indexed,
        });
        settings.indexed_folders.push(IndexedFolder {
            path: "/home/user/records".to_string(),
            paused: false,
            status: FolderStatus::Indexed,
        });
        assert_eq!(settings.indexed_folders().len(), 3);

        // The existing folders all keep working: pause and status
        // writes still land on every record.
        settings
            .set_folder_paused("/home/user/notes", true)
            .expect("pre-0.4 folder still pauseable");
        settings
            .set_folder_status("/home/user/records", FolderStatus::Indexed)
            .expect("pre-0.4 folder still status-writable");

        // Enforcement applies to new additions only: the next add is
        // the typed tier denial.
        match settings.add_indexed_folder("/home/user/more") {
            Err(SettingsError::FolderLimitReached { .. }) => {}
            other => panic!("new additions are tier-gated, got {other:?}"),
        }
        // And the legacy folders were untouched by the denial.
        assert_eq!(settings.indexed_folders().len(), 3);

        // Upgrading the tier (D6.3's license flow) lifts the block on
        // the same install — the existing folders stay, the add lands.
        settings.set_tier(Tier::Pro);
        settings
            .add_indexed_folder("/home/user/more")
            .expect("pro lifts the limit for the same install");
        assert_eq!(settings.indexed_folders().len(), 4);
    }

    #[test]
    fn quick_action_pins_round_trip_across_restart() {
        let path = tmp_path("soryn-settings-pins");
        std::fs::remove_file(&path).ok();
        let mut settings = load_settings_file(&path).expect("absent file is defaults");
        assert!(
            settings.quick_action_pins().is_empty(),
            "zero-config install has no pins"
        );

        settings.pin_quick_action("search.query").expect("pin");
        settings.pin_quick_action("chat.respond").expect("pin");
        // A blank id is a typed error, never a silent empty pin.
        assert!(matches!(
            settings.pin_quick_action("   "),
            Err(SettingsError::InvalidQuickAction(_))
        ));
        // Re-pinning refreshes order (moves to the end), not a duplicate.
        settings.pin_quick_action(" search.query ").expect("re-pin");
        assert_eq!(
            settings.quick_action_pins(),
            ["chat.respond", "search.query"]
        );

        save_settings_file(&path, settings).expect("save");

        // Restart: a fresh store reads the same pins back in order.
        let mut reloaded = load_settings_file(&path).expect("re-parse");
        assert_eq!(
            reloaded.quick_action_pins(),
            ["chat.respond", "search.query"]
        );

        // Unpin is exact-match and idempotent.
        assert!(reloaded.unpin_quick_action("chat.respond"));
        assert!(!reloaded.unpin_quick_action("chat.respond"));
        assert_eq!(reloaded.quick_action_pins(), ["search.query"]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn quick_action_pins_capped_oldest_drops_first() {
        let mut settings = Settings::default();
        for index in 0..QUICK_ACTION_PINS_CAP + 2 {
            settings
                .pin_quick_action(&format!("cap.test{index}"))
                .expect("pin");
        }
        assert_eq!(settings.quick_action_pins().len(), QUICK_ACTION_PINS_CAP);
        assert_eq!(
            settings.quick_action_pins()[0],
            "cap.test2",
            "the two oldest pins dropped"
        );
        assert_eq!(
            settings.quick_action_pins().last(),
            Some(&"cap.test7".to_string())
        );
    }

    // --- Capability policies (0.4 D6.2) ---

    #[tokio::test]
    async fn capability_policy_crud_round_trips_through_the_file() {
        let path = tmp_path("soryn-capability-policies");
        std::fs::remove_file(&path).ok();

        // CRUD: create (set), read (effect lookup), update (upsert
        // replaces the effect), delete (remove) — with persistence at
        // every step, since the store round-trips the whole section.
        let store = SettingsStore::open_at(&path).expect("fresh store");
        store
            .update(|s| {
                s.set_capability_policy("chat.respond", crate::capability_policy::PolicyEffect::Ask)
                    .expect("set");
                s.set_capability_policy("fs.*", crate::capability_policy::PolicyEffect::Deny)
                    .expect("set");
            })
            .await
            .expect("save");

        // Restart: a fresh store reads the same entries back in order.
        let reloaded = load_settings_file(&path).expect("re-parse");
        assert_eq!(
            reloaded.capability_policy_effect("chat.respond"),
            Some(crate::capability_policy::PolicyEffect::Ask)
        );
        assert_eq!(
            reloaded.capability_policy_effect("fs.watch"),
            Some(crate::capability_policy::PolicyEffect::Deny),
            "the glob covers the family"
        );
        assert_eq!(reloaded.capability_policy_effect("search.query"), None);

        // Update: setting an existing name replaces its effect.
        let mut edited = reloaded;
        edited
            .set_capability_policy(
                "chat.respond",
                crate::capability_policy::PolicyEffect::Deny,
            )
            .expect("upsert");
        assert_eq!(edited.capability_policies().len(), 2);
        assert_eq!(
            edited.capability_policy_effect("chat.respond"),
            Some(crate::capability_policy::PolicyEffect::Deny)
        );

        // Delete: exact-name removal, idempotent on a miss.
        assert!(edited.remove_capability_policy("chat.respond"));
        assert!(!edited.remove_capability_policy("chat.respond"));
        assert_eq!(edited.capability_policy_effect("chat.respond"), None);
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn capability_policy_crud_errors_are_typed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = SettingsStore::open_at(&temp.path().join("soryn.toml")).expect("fresh store");

        // Blank name: typed, nothing written. Validation is
        // input-derived, so it is checked on a scratch snapshot before
        // the store's update closure — the same discipline
        // `save_search` uses (the closure is infallible).
        let mut scratch = store.get().await;
        let err = scratch
            .set_capability_policy("   ", crate::capability_policy::PolicyEffect::Allow)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid capability policy"),
            "unexpected error: {err}"
        );
        assert!(
            store.get().await.capability_policies().is_empty(),
            "a rejected write leaves the list untouched"
        );

        // Cap overflow: typed, never a silent drop.
        store
            .update(|s| {
                for index in 0..CAPABILITY_POLICIES_CAP {
                    s.set_capability_policy(
                        &format!("cap.test{index}"),
                        crate::capability_policy::PolicyEffect::Allow,
                    )
                    .expect("within cap");
                }
            })
            .await
            .expect("save");
        let mut scratch = store.get().await;
        let err = scratch
            .set_capability_policy(
                "cap.overflow",
                crate::capability_policy::PolicyEffect::Deny,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("full"),
            "the cap denial names the cap: {err}"
        );
        assert_eq!(store.get().await.capability_policies().len(), CAPABILITY_POLICIES_CAP);
    }
}
