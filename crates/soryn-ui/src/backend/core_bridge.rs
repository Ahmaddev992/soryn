//! In-process [`ShellBackend`] over soryn-core: the stage-1 transport.
//!
//! Search and chat are capability invocations (`search.query`,
//! `chat.respond`). Since D4 the capabilities come from their owning
//! crates — soryn-ai registers the real hybrid search, soryn-native the
//! kernel capabilities — and this bridge only assembles the registry
//! ([`stage1_registry`]). Since D5.2 `chat.respond` is soryn-ai's real
//! Candle backend (the unavailable stub without a configured model —
//! typed degradation, no canned replies). Intents
//! run the full executor loop so the plan/execute/result strip shows
//! exactly what core did, permissions included.

use std::sync::Arc;

use futures::stream::{BoxStream, StreamExt};
use serde_json::{json, Value};
use soryn_core::streaming::StreamEvent;
use soryn_core::{CoreError, Intent, Planner, Principal};

use super::{
    parameter_prompt, parse_chat_response, parse_index_health, parse_ocr_lines,
    parse_search_response, parse_vision_answer, BackendError, BackendFuture, ChatResponse,
    NoteSaveOutcome, PaletteCapabilityState, PermissionState, PlanPreviewSnapshot, PlanPreviewStep,
    PluginCatalogSnapshot, PluginInstallOutcome, SearchBacklinks, SearchRequest, SearchResponse,
    ShellBackend, TierStateSnapshot,
};

use crate::scene::model::AuroraScene;
use crate::scene::preset::ScenePresetState;
use crate::view::theme::motion_for_theme;

use soryn_automation::{
    Automation, Capability as AutomationCapability, CapabilityBridge, TimeoutConfig,
};
use std::path::PathBuf;

/// The scope a capability must require for the shell principal to invoke
/// it, and the one the shell's own session is granted at startup.
pub const SHELL_SCOPE: &str = "shell.ui";

/// Registry capability names the shell drives, both owned by soryn-ai
/// (single source of truth).
pub const SEARCH_CAPABILITY: &str = soryn_ai::SEARCH_CAPABILITY;
pub const CHAT_CAPABILITY: &str = soryn_ai::CHAT_CAPABILITY;

/// The automation editor's backend surfaces (D3.2) — named for the
/// typed errors they carry, the same convention the other capability
/// constants follow.
pub const AUTOMATION_STORE_CAPABILITY: &str = "automation.store";
pub const AUTOMATION_DRY_RUN_CAPABILITY: &str = "automation.dry_run";

/// What a dry run reported (D3.2): the outcome of executing the
/// authored script against the stubbed capability environment —
/// invocations and result, nothing executed for real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationDryRun {
    /// The automation that was dry-run.
    pub automation: String,
    /// `true` when the script ran to completion; `false` on compile
    /// error, Lua error, timeout, or surfaced denial.
    pub completed: bool,
    /// The script's return value rendered (completed), or the typed
    /// failure reason (failed).
    pub result: String,
    /// Capability invocations in order, as
    /// `(capability, action, outcome)` — the same vocabulary the plan
    /// strip and audit log use.
    pub invocations: Vec<(String, String, String)>,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// The dry-run bridge (D3.2): the stubbed capability environment. It
/// grants exactly the automation's declared capabilities and answers
/// every call with a canned echo — the same stub contract the D3.1
/// lifecycle tests pin. Nothing here touches the registry, the
/// filesystem, or the network: a dry run is a rehearsal, and its
/// report is what WOULD run.
struct DryRunBridge {
    grants: Vec<AutomationCapability>,
}

impl CapabilityBridge for DryRunBridge {
    fn granted(&self, _script: &str) -> Vec<AutomationCapability> {
        self.grants.clone()
    }

    fn invoke(
        &self,
        _script: &str,
        capability: AutomationCapability,
        action: &str,
        _args: serde_json::Value,
    ) -> Result<serde_json::Value, soryn_automation::BridgeError> {
        if !self.grants.contains(&capability) {
            return Err(soryn_automation::BridgeError::Denied(capability));
        }
        Ok(json!({
            "stubbed": true,
            "capability": capability.as_str(),
            "action": action,
        }))
    }
}

/// In-process backend: everything through soryn-core's published API.
/// Clone (all-shared state) so futures can own a handle across awaits.
#[derive(Clone)]
pub struct CoreBackend {
    registry: Arc<soryn_core::CapabilityRegistry>,
    executor: Arc<soryn_core::Executor>,
    principal: Principal,
    /// The settings store (D6.1), for the tier panel's display tier —
    /// what `SORYN_TIER` overrides. Shared with the shell; never the
    /// enforcement source (that is the registry's entitlement handle).
    settings: Arc<soryn_core::SettingsStore>,
    /// The live scene state (stage 8, D8.1): the preset state the frame
    /// loop pumps and `scene.preset.apply` mutates. Held for the theme
    /// motion pairing (`set_scene_motion`) and the builtin list; applies
    /// themselves still go through the registry capability — the one
    /// gate — never through this handle directly.
    scene: Option<Arc<crate::scene::preset::ScenePresetState>>,
    /// The search index (D4.1), for the vision surface's save path —
    /// a saved exchange becomes a note document in this service, the
    /// same instance `search.query` reads. Assemblies that own the
    /// service attach it (`with_search`); registry-only constructions
    /// (tests, tooling) run without it and the save degrades typed.
    search: Option<Arc<soryn_ai::SearchService>>,
    /// The knowledge-notes store (D5.3), for the settings export's
    /// notes records and the import's restoration. Optional like
    /// `search`: without it the notes ride the export as an empty list
    /// and an import's notes records degrade to a logged skip.
    notes: Option<Arc<soryn_ai::NoteStore>>,
    /// D6.4: the resolved model configuration, injected by the
    /// composition root when it assembled the backends. When absent,
    /// the privacy rows re-resolve from config/env at read time —
    /// tests inject to keep the machine's real model config out of
    /// the assertion.
    model_dirs: Option<soryn_ai::ModelDirs>,
}

impl CoreBackend {
    /// Build on top of an existing registry; the planner is swappable so
    /// the local LLM planner slots in without shell changes. The
    /// settings store is opened here (default `soryn.toml` resolution,
    /// env override applied) — a failure to parse is a startup error,
    /// same contract as the model config.
    pub fn new(
        registry: Arc<soryn_core::CapabilityRegistry>,
        planner: Arc<dyn Planner>,
        principal: Principal,
    ) -> Self {
        let settings =
            soryn_core::SettingsStore::open().expect("soryn.toml [settings] section must parse");
        Self::with_settings(registry, planner, principal, Arc::new(settings))
    }

    /// Build with an explicit settings store — tests and multi-instance
    /// runs point at their own file; `new` is the shell's entry point.
    pub fn with_settings(
        registry: Arc<soryn_core::CapabilityRegistry>,
        planner: Arc<dyn Planner>,
        principal: Principal,
        settings: Arc<soryn_core::SettingsStore>,
    ) -> Self {
        let executor = Arc::new(soryn_core::Executor::new(Arc::clone(&registry), planner));
        Self {
            registry,
            executor,
            principal,
            settings,
            // Assemblies that own the scene state attach it (with_scene);
            // registry-only constructions (tests, tooling) run themeless.
            scene: None,
            // Assemblies that own the search index attach it
            // (with_search); without it the vision save degrades typed.
            search: None,
            // Assemblies that own the notes store attach it
            // (with_notes); without it notes export empty and imports
            // skip the carried records (logged).
            notes: None,
            // D6.4: the composition root injects the resolved model
            // configuration (with_model_dirs); without it the privacy
            // rows re-resolve from config/env at read time.
            model_dirs: None,
        }
    }

    /// Attach the live scene state — the same `Arc` the frame loop pumps
    /// and `scene.preset.apply` mutates. Called by the composition root
    /// right after `assemble_shell`; without it the theme motion pairing
    /// degrades typed (the capability's apply path still works).
    pub fn with_scene_state(&mut self, scene: Arc<crate::scene::preset::ScenePresetState>) {
        self.scene = Some(scene);
    }

    /// Attach the search index — the same `Arc` the assembly registered
    /// `search.query` and `vision.ask` against. Called by the
    /// composition root right after the backend's construction; without
    /// it the vision surface's save degrades typed (asking still works
    /// — it goes through the registry, not this handle).
    pub fn with_search(&mut self, search: Arc<soryn_ai::SearchService>) {
        self.search = Some(search);
    }

    /// Attach the knowledge-notes store (D5.3) — the same `Arc` the
    /// assembly registered `notes.manage` against. Called by the
    /// composition root right after the backend's construction; without
    /// it notes ride the signed export as an empty list and an import's
    /// note records are skipped with a log (the settings still apply).
    pub fn with_notes(&mut self, notes: Arc<soryn_ai::NoteStore>) {
        self.notes = Some(notes);
    }

    /// Attach the resolved model configuration (D6.4) — the same
    /// `ModelDirs` the composition root assembled the backends from.
    /// Called right after the backend's construction; without it the
    /// privacy dashboard's model rows re-resolve from config/env at
    /// read time (the same `ModelDirs::load` the assembly used, so
    /// both paths report the same directories).
    pub fn with_model_dirs(&mut self, dirs: soryn_ai::ModelDirs) {
        self.model_dirs = Some(dirs);
    }

    /// The built-in scene preset names, for the shell's theme row.
    pub fn scene_builtin_names(&self) -> Vec<String> {
        self.scene
            .as_ref()
            .map(|state| state.builtin_names())
            .unwrap_or_default()
    }

    /// Mirror the user's theme choice onto the scene's motion policy
    /// (stage 8, D8.1): `reduced-motion` sets [`MotionPolicy::Reduced`],
    /// any other theme restores [`MotionPolicy::Animated`]. The freeze
    /// stays structural in the model's `advance` — this only records the
    /// user's choice on the scene the frame loop pumps. A backend built
    /// without scene state is a typed no-op error, never a silent one.
    pub fn set_scene_motion(&self, theme: &str) -> Result<(), BackendError> {
        let scene = self
            .scene
            .as_ref()
            .ok_or_else(|| BackendError::Unavailable {
                reason: "scene state not attached to this backend".to_string(),
            })?;
        scene.set_motion(motion_for_theme(theme));
        Ok(())
    }

    /// Stage 8 (D8.1): apply a built-in theme by name and persist the
    /// choice. The apply goes through `registry.invoke` — the same gate
    /// every capability takes (policy, scope, tier) — then the motion
    /// pairing runs, then the settings store persists. Order matters:
    /// a denied apply never persists, and a failed save leaves the
    /// applied look live while surfacing the error typed.
    pub fn apply_theme(&self, theme: String) -> BackendFuture<String> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        let settings = Arc::clone(&self.settings);
        let scene = self.scene.clone();
        Box::pin(async move {
            registry
                .invoke(
                    crate::backend::scene_bridge::SCENE_PRESET_APPLY_CAPABILITY,
                    &principal,
                    json!({ "name": theme }),
                )
                .await
                .map_err(Self::map_core_error)?;
            if let Some(scene) = &scene {
                scene.set_motion(motion_for_theme(&theme));
            }
            settings
                .update(|s| s.set_theme(theme.clone()))
                .await
                .map_err(|error| BackendError::Unavailable {
                    reason: error.to_string(),
                })?;
            Ok(theme)
        })
    }

    /// Stage 8 (D8.1): the boot restore — re-apply the persisted theme
    /// so the look comes back without a restart-bound re-selection.
    /// `None` (not an error) when nothing is persisted or the persisted
    /// name no longer applies: a stale theme must never block startup,
    /// matching the zero-config no-lockout rule. The failure is logged,
    /// the shell stays on the default look.
    pub fn restore_theme(&self) -> BackendFuture<Option<String>> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        let settings = Arc::clone(&self.settings);
        let scene = self.scene.clone();
        Box::pin(async move {
            let Some(theme) = settings.get().await.theme().map(str::to_string) else {
                return Ok(None);
            };
            let applied = registry
                .invoke(
                    crate::backend::scene_bridge::SCENE_PRESET_APPLY_CAPABILITY,
                    &principal,
                    json!({ "name": theme }),
                )
                .await;
            if let Err(error) = applied {
                tracing::warn!(
                    theme = %theme,
                    error = %error,
                    "persisted scene theme did not apply; staying on the default look"
                );
                return Ok(None);
            }
            if let Some(scene) = &scene {
                scene.set_motion(motion_for_theme(&theme));
            }
            Ok(Some(theme))
        })
    }

    /// The principal this shell acts as.
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    /// Stage 9 (D9.1): one snapshot of what the settings view renders —
    /// persisted theme, checkout/catalog URLs, the usage-recording
    /// stop's resolved state (file value, `SORYN_USAGE_OFF` applied),
    /// and whether a lab endpoint is configured (`SORYN_LAB_ENDPOINT`
    /// read at assembly; unset is the honest unavailable state).
    /// D6.3 — the run gate every automation/plugin execution passes:
    /// compare the subject's declared permission set against the
    /// remembered grant. A matching grant runs; a first run or a
    /// changed set files pending requests under the subject's
    /// principal (exactly once) and denies typed with the prompt
    /// reason; a revoked grant denies until a fresh approval.
    pub async fn run_permission_gate(
        &self,
        subject: soryn_core::permission_prompts::PermissionSubject,
        declared_scopes: Vec<String>,
    ) -> Result<(), BackendError> {
        let decision = self
            .settings
            .get()
            .await
            .permission_prompt_decision(&subject, &declared_scopes);
        match decision {
            soryn_core::permission_prompts::PermissionPromptDecision::Granted => Ok(()),
            soryn_core::permission_prompts::PermissionPromptDecision::PromptFirst
            | soryn_core::permission_prompts::PermissionPromptDecision::PromptChanged => {
                let first = decision
                    == soryn_core::permission_prompts::PermissionPromptDecision::PromptFirst;
                let scopes: Vec<soryn_core::Scope> = declared_scopes
                    .iter()
                    .map(|scope| soryn_core::Scope::new(scope.clone()))
                    .collect();
                let permissions = self.registry.permissions();
                let mut store = permissions.write().map_err(|_| BackendError::Unavailable {
                    reason: "permission store poisoned".to_string(),
                })?;
                soryn_core::permission_prompts::file_permission_prompts(
                    &mut store, &subject, &scopes,
                );
                Err(BackendError::PermissionPromptOpen {
                    subject: subject.key(),
                    scopes: declared_scopes,
                    first,
                })
            }
            soryn_core::permission_prompts::PermissionPromptDecision::Revoked => {
                Err(BackendError::PermissionRevoked {
                    subject: subject.key(),
                })
            }
        }
    }

    /// D6.3 — the automation-run permission entry: maps the
    /// automation's declared capabilities to scope names and runs the
    /// gate. The run drivers call this before the first scripted
    /// invocation; a denial propagates typed and nothing runs.
    pub async fn automation_run_permission(
        &self,
        automation_name: String,
        capabilities: Vec<soryn_automation::Capability>,
    ) -> Result<(), BackendError> {
        let subject =
            soryn_core::permission_prompts::PermissionSubject::automation(&automation_name);
        let declared = capabilities.iter().map(|cap| cap.scope_name()).collect();
        self.run_permission_gate(subject, declared).await
    }

    /// D6.3 — the plugin invocation gate: a `plugin.<name>.run`
    /// capability invocation first resolves the installed manifest
    /// (manifest-first: no manifest, no run) and runs the D6.3 gate
    /// over its declared scopes — the run scope plus everything the
    /// manifest's capabilities request. Everything else passes
    /// through.
    async fn plugin_invocation_gate(&self, name: &str) -> Result<(), BackendError> {
        let Some(plugin_name) = name
            .strip_prefix("plugin.")
            .and_then(|rest| rest.strip_suffix(".run"))
        else {
            return Ok(());
        };
        let manifest =
            soryn_plugins::load_manifest(&soryn_plugins::default_plugin_dir().join(plugin_name))
                .map_err(|e| BackendError::Unavailable {
                    reason: format!(
                        "plugin '{plugin_name}' has no readable manifest; denying invocation: {e}"
                    ),
                })?;
        let subject = soryn_core::permission_prompts::PermissionSubject::plugin(plugin_name);
        let mut declared = manifest.capabilities.requested_scope_names();
        let run_scope = name.to_string();
        if !declared.contains(&run_scope) {
            declared.push(run_scope);
        }
        self.run_permission_gate(subject, declared).await
    }

    /// D6.3 — the grant-list snapshot: settings records plus open
    /// prompts merged per subject. A subject with an open prompt
    /// surfaces as `prompt-open` with the pending scopes (what the
    /// user is being asked about); otherwise the record's own status
    /// and scopes stand.
    pub async fn permission_grant_rows(
        &self,
    ) -> Result<Vec<super::PermissionGrantRow>, BackendError> {
        use soryn_core::permission_prompts::PermissionSubject;
        let live = self.settings.get().await;
        let mut rows: Vec<super::PermissionGrantRow> = live
            .permission_grants()
            .iter()
            .map(|record| super::PermissionGrantRow {
                subject: record.subject.clone(),
                scopes: record.scopes.clone(),
                status: if record.revoked {
                    "revoked".to_string()
                } else {
                    "granted".to_string()
                },
                approved_at_ms: record.approved_at_ms,
            })
            .collect();

        // Open prompts: group the pending queue by principal, parse
        // the subject back out, and override (or add) the subject's row.
        let permissions = self.registry.permissions();
        let store = permissions.read().map_err(|_| BackendError::Unavailable {
            reason: "permission store poisoned".to_string(),
        })?;
        let mut open_by_subject: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for pending in store.pending_all() {
            if let Some(subject) = PermissionSubject::parse_key(pending.principal.as_str()) {
                let entry = open_by_subject.entry(subject.key()).or_default();
                if !entry.contains(&pending.scope.to_string()) {
                    entry.push(pending.scope.to_string());
                }
            }
        }
        for (subject_key, scopes) in open_by_subject {
            if let Some(row) = rows.iter_mut().find(|row| row.subject == subject_key) {
                row.status = "prompt-open".to_string();
                row.scopes = scopes;
            } else {
                rows.push(super::PermissionGrantRow {
                    subject: subject_key,
                    scopes,
                    status: "prompt-open".to_string(),
                    approved_at_ms: 0,
                });
            }
        }
        rows.sort_by(|a, b| a.subject.cmp(&b.subject));
        Ok(rows)
    }

    /// D6.3 — approve a subject's open prompt: the pending grants are
    /// approved through the existing permission bridge and the union
    /// of their scopes is remembered in the settings. With no open
    /// prompt this restores a revoked record's own scope set (the
    /// re-approval path; a restored grant that no longer matches the
    /// manifest simply re-prompts on the next run).
    pub async fn permission_prompt_approve(
        &self,
        subject_key: String,
    ) -> Result<Vec<super::PermissionGrantRow>, BackendError> {
        use soryn_core::permission_prompts::PermissionSubject;
        let subject = PermissionSubject::parse_key(&subject_key).ok_or_else(|| {
            BackendError::InvalidPlan {
                message: format!("'{subject_key}' is not an automation/plugin subject key"),
            }
        })?;
        let permissions = self.registry.permissions();
        let open_scopes: Vec<String> = {
            let mut store = permissions.write().map_err(|_| BackendError::Unavailable {
                reason: "permission store poisoned".to_string(),
            })?;
            let open = store.pending_for_principal(&subject.principal());
            let scopes: Vec<String> = open.iter().map(|grant| grant.scope.to_string()).collect();
            for grant in &open {
                store.approve(grant.id).map_err(Self::map_core_error)?;
            }
            scopes
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        // With no open prompt the approval restores the record's own
        // scopes; restoring a subject with neither is typed. The
        // update closure is infallible, so the record outcome rides
        // back through this cell (cap overflow lands here too).
        let restore = self
            .settings
            .get()
            .await
            .permission_grant(&subject_key)
            .map(|record| record.scopes.clone());
        let record_error = std::sync::Mutex::new(None);
        self.settings
            .update(|live| {
                let scopes = if open_scopes.is_empty() {
                    match restore.clone() {
                        Some(scopes) => scopes,
                        None => {
                            record_error
                                .lock()
                                .expect("record-error cell")
                                .replace(format!(
                                    "'{subject_key}' has no open prompt and no remembered grant to restore"
                                ));
                            return;
                        }
                    }
                } else {
                    open_scopes.clone()
                };
                if let Err(e) = live.record_permission_grant(&subject, scopes, now) {
                    record_error
                        .lock()
                        .expect("record-error cell")
                        .replace(e.to_string());
                }
            })
            .await
            .map_err(|e| BackendError::Unavailable {
                reason: format!("permission grant could not be saved: {e}"),
            })?;
        if let Some(message) = record_error.into_inner().expect("record-error cell") {
            return Err(BackendError::CapabilityFailed {
                capability: "settings.permission_grants".to_string(),
                message,
            });
        }
        self.permission_grant_rows().await
    }

    /// D6.3 — revoke a subject's remembered grant: the record stays
    /// as a tombstone, and the run gate blocks with a typed denial
    /// until a fresh approval. Open prompts for the subject are left
    /// pending — the next run attempt re-files cleanly, and revocation
    /// wins at the gate regardless.
    pub async fn permission_grant_revoke(
        &self,
        subject_key: String,
    ) -> Result<Vec<super::PermissionGrantRow>, BackendError> {
        // Unknown subjects fail typed before any write (the store's
        // own rule; the infallible update closure cannot return it).
        let known = self
            .settings
            .get()
            .await
            .permission_grant(&subject_key)
            .is_some();
        if !known {
            return Err(BackendError::CapabilityFailed {
                capability: "settings.permission_grants".to_string(),
                message: format!("no permission grant for {subject_key:?}"),
            });
        }
        self.settings
            .update(|live| {
                if let Err(e) = live.revoke_permission_grant(&subject_key) {
                    // Unreachable after the pre-check; recorded rather
                    // than unwrapped so the closure stays infallible.
                    tracing::warn!("permission revocation failed: {e}");
                }
            })
            .await
            .map_err(|e| BackendError::Unavailable {
                reason: format!("permission revocation could not be saved: {e}"),
            })?;
        self.permission_grant_rows().await
    }

    pub fn settings_snapshot(&self) -> BackendFuture<crate::view::settings::SettingsSnapshot> {
        let settings = Arc::clone(&self.settings);
        // The audit log resolves synchronously from this store instance
        // — before the pin, so the future owns data, not borrows.
        let audit_log = self.automation_audit_log();
        let this = self.clone();
        Box::pin(async move {
            let live = settings.get().await;
            Ok(crate::view::settings::SettingsSnapshot {
                theme: live.theme().map(str::to_string),
                checkout_configured: live
                    .checkout_url()
                    .is_some_and(|url| !url.trim().is_empty()),
                catalog_url: live
                    .catalog_url()
                    .filter(|url| !url.trim().is_empty())
                    .map(str::to_string),
                usage_recording: live.usage_recording(),
                quick_action_pins: live.quick_action_pins().to_vec(),
                lab_endpoint_configured: std::env::var_os(soryn_lab::capability::LAB_ENDPOINT_ENV)
                    .is_some_and(|v| !v.is_empty()),
                folders: live
                    .indexed_folders()
                    .iter()
                    .map(|folder| crate::view::settings::FolderSnapshot {
                        path: folder.path.clone(),
                        paused: folder.paused,
                        status: folder.status.key().to_string(),
                    })
                    .collect(),
                // D3.5: the machine-local audit trail, as the backend
                // read it. An unreadable log renders the honest empty
                // state (logged) — the section says "no runs recorded",
                // never a guessed history.
                audit: audit_log
                    .ok()
                    .and_then(|log| log.records().ok())
                    .unwrap_or_default()
                    .iter()
                    .map(|record| crate::view::settings::AuditRowSnapshot {
                        automation: record.automation.clone(),
                        trigger: record.trigger.clone(),
                        status: record.status.clone(),
                        steps: record
                            .invocations
                            .iter()
                            .map(|invocation| {
                                format!(
                                    "{}/{} · {}",
                                    invocation.capability, invocation.action, invocation.outcome
                                )
                            })
                            .collect(),
                        duration_ms: record.duration_ms,
                        recorded_at_unix: record.recorded_at_unix,
                    })
                    .collect(),
                // D6.3: the grant list as the backend read it — records
                // plus open prompts merged. A poisoned permission store
                // degrades to the honest empty state, logged.
                grants: this
                    .permission_grant_rows()
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "permission grant list read failed");
                        Vec::new()
                    })
                    .into_iter()
                    .map(|row| crate::view::settings::GrantRowSnapshot {
                        subject: row.subject,
                        scopes: row.scopes,
                        status: row.status,
                    })
                    .collect(),
                // 0.4 D6.2: the user's authored capability policies, in
                // stored order — the order the gate evaluates in.
                policies: live
                    .capability_policies()
                    .iter()
                    .map(|entry| crate::view::settings::PolicyRowSnapshot {
                        capability: entry.capability.clone(),
                        effect: entry.effect.as_str().to_string(),
                    })
                    .collect(),
                // 0.4 D7.4: whether the first-run tour was completed —
                // the boot gate reads this, never a second file.
                first_run_complete: live
                    .preference(crate::view::first_run::FIRST_RUN_COMPLETE_PREFERENCE, false),
            })
        })
    }

    /// 0.4 D7.4: persist the first-run tour's completion. One
    /// preference write; the tour never re-runs once the store holds
    /// it. A failed write is the caller's typed error — the flag
    /// staying unset means the tour may open again next boot, which
    /// is the honest failure state, not one to paper over.
    pub fn complete_first_run(&self) -> BackendFuture<()> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            settings
                .update(|live| {
                    live.set_preference(
                        crate::view::first_run::FIRST_RUN_COMPLETE_PREFERENCE,
                        true,
                    );
                })
                .await
                .map(|_| ())
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("first-run completion could not be saved: {e}"),
                })
        })
    }

    /// Stage 9 (D9.1): persist the analytics-privacy stop. The store
    /// writes the file; the shell's recording gate reads the resolved
    /// value per event. No data is deleted — the stop is about the
    /// future, not the past.
    pub fn set_usage_recording(&self, enabled: bool) -> BackendFuture<()> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            settings
                .update(|live| {
                    live.set_usage_recording(enabled);
                })
                .await
                .map(|_| ())
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("usage-recording setting could not be saved: {e}"),
                })
        })
    }

    /// D4.4: persist the palette's pinned quick actions. The full list
    /// replaces the store's list; an invalid row is a typed error
    /// before any write (a blank pin could never be invoked).
    pub fn set_quick_action_pins(&self, pins: Vec<String>) -> BackendFuture<()> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            // Validation first (blank ids are typed errors before any
            // file write): input-derived, so the closure below cannot
            // fail it — the save_search pattern.
            let mut scratch = Vec::new();
            for pin in &pins {
                if pin.trim().is_empty() {
                    return Err(BackendError::CapabilityFailed {
                        capability: "settings.quick_action_pins".to_string(),
                        message: "quick-action pin needs a capability id".to_string(),
                    });
                }
                scratch.push(pin.trim().to_string());
            }
            settings
                .update(|live| {
                    live.set_quick_action_pins(scratch.clone())
                        .expect("validated above: input-derived check");
                })
                .await
                .map(|_| ())
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("quick-action pins could not be saved: {e}"),
                })
        })
    }

    /// 0.4 D6.2: the registry's user policy, rebuilt from the settings
    /// store's authored entries. Called at assembly (boot) and after
    /// every policy edit, so the gate and the editor agree without a
    /// restart. A blank/cap-invalid entry cannot be stored (the CRUD
    /// validates), so the rebuild itself cannot fail.
    async fn sync_user_policy(
        settings: &soryn_core::SettingsStore,
        registry: &soryn_core::CapabilityRegistry,
    ) {
        let live = settings.get().await;
        let policy = soryn_core::UserPolicy::new(live.capability_policies().to_vec());
        soryn_core::install_user_policy(registry, Some(policy));
    }

    fn policy_rows(
        settings: &soryn_core::Settings,
    ) -> Vec<crate::view::settings::PolicyRowSnapshot> {
        settings
            .capability_policies()
            .iter()
            .map(|entry| crate::view::settings::PolicyRowSnapshot {
                capability: entry.capability.clone(),
                effect: entry.effect.as_str().to_string(),
            })
            .collect()
    }

    /// 0.4 D6.2: set (upsert) one capability's effect. Validation is
    /// input-derived, so it is checked on a scratch snapshot before the
    /// store's update closure (the save_search discipline); a clean
    /// write re-installs the registry's user policy and answers the
    /// full list — a clean operation IS the refresh.
    pub fn set_capability_policy(
        &self,
        capability: String,
        effect: soryn_core::PolicyEffect,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>> {
        let settings = Arc::clone(&self.settings);
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            let mut scratch = settings.get().await;
            scratch
                .set_capability_policy(&capability, effect)
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: "settings.capability_policies".to_string(),
                    message: e.to_string(),
                })?;
            settings
                .update(|live| {
                    live.set_capability_policy(&capability, effect)
                        .expect("validated above: input-derived check");
                })
                .await
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("capability policy could not be saved: {e}"),
                })?;
            // The gate re-reads the registry policy on every invocation;
            // re-install so a save and the gate agree immediately.
            Self::sync_user_policy(&settings, &registry).await;
            let live = settings.get().await;
            Ok(Self::policy_rows(&live))
        })
    }

    /// 0.4 D6.2: remove a capability policy by name. Idempotent —
    /// removing an unlisted name answers the unchanged list.
    pub fn remove_capability_policy(
        &self,
        capability: String,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>> {
        let settings = Arc::clone(&self.settings);
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            settings
                .update(|live| {
                    live.remove_capability_policy(&capability);
                })
                .await
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("capability policy could not be saved: {e}"),
                })?;
            Self::sync_user_policy(&settings, &registry).await;
            let live = settings.get().await;
            Ok(Self::policy_rows(&live))
        })
    }

    /// 0.4 D6.2: approve an `ask` policy for this session — the
    /// approval surface's action after the user accepts the prompt.
    /// The approval is session state on the registry, never persisted.
    pub fn approve_capability_ask(&self, capability: String) -> BackendFuture<()> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            registry.approve_capability_ask(&capability);
            Ok(())
        })
    }
    /// D6.4: drive the privacy dashboard's rows — one per persistence
    /// surface the backend owns. Every count is a live read of the
    /// thing itself (the index's own `len`, the notes store's list,
    /// the settings store's history, the audit log's records, the
    /// model directories' resolved paths), never a cached or guessed
    /// number. The session-analytics row is the shell's in-memory
    /// state and is rendered by the shell, not here.
    pub fn privacy_snapshot(
        &self,
    ) -> BackendFuture<Vec<crate::view::settings::PrivacyRowSnapshot>> {
        let settings = Arc::clone(&self.settings);
        let search = self.search.clone();
        let notes = self.notes.clone();
        let audit_log = self.automation_audit_log();
        let model_dirs = self.model_dirs.clone();
        Box::pin(async move {
            let live = settings.get().await;
            let data_dir = soryn_ai::SearchService::default_data_dir();
            let mut rows = Vec::new();

            // Index — the durable BM25/vector corpus (D2.1).
            let (usage, location) = match &search {
                Some(service) => (
                    format!("{} documents", service.len()),
                    format!("{} (index.json)", data_dir.display()),
                ),
                None => (
                    "unavailable".to_string(),
                    "index not attached to this session".to_string(),
                ),
            };
            rows.push(crate::view::settings::PrivacyRowSnapshot {
                surface: "index".to_string(),
                label: "Indexed documents".to_string(),
                location,
                usage,
            });

            // Notes — the knowledge-notes store (D5.3).
            let (usage, location) = match &notes {
                Some(store) => (
                    format!("{} notes", store.list().len()),
                    format!("{} (notes)", data_dir.display()),
                ),
                None => (
                    "unavailable".to_string(),
                    "notes store not attached to this session".to_string(),
                ),
            };
            rows.push(crate::view::settings::PrivacyRowSnapshot {
                surface: "notes".to_string(),
                label: "Knowledge notes".to_string(),
                location,
                usage,
            });

            // History — the persisted recent-searches list (D5.4).
            rows.push(crate::view::settings::PrivacyRowSnapshot {
                surface: "history".to_string(),
                label: "Search history".to_string(),
                location: format!("{} (soryn.toml)", settings.path().display()),
                usage: format!("{} entries", live.search_history().len()),
            });

            // Audit — the machine-local automation run log (D3.5).
            let audit_usage = audit_log
                .as_ref()
                .ok()
                .and_then(|log| log.records().ok())
                .map(|records| format!("{} runs", records.len()))
                .unwrap_or_else(|| "unreadable".to_string());
            rows.push(crate::view::settings::PrivacyRowSnapshot {
                surface: "audit".to_string(),
                label: "Automation audit log".to_string(),
                location: audit_log
                    .as_ref()
                    .map(|log| log.path().display().to_string())
                    .unwrap_or_else(|_| "audit log unavailable".to_string()),
                usage: audit_usage,
            });

            // Model files — the resolved model directories (D6.4). A
            // machine with no models configured has no row: there is
            // nothing stored to answer for.
            let dirs = match &model_dirs {
                Some(dirs) => soryn_ai::ModelDirUsage::from_dirs(dirs),
                None => soryn_ai::SearchService::model_dirs(),
            };
            for dir in dirs {
                rows.push(crate::view::settings::PrivacyRowSnapshot {
                    surface: format!("models:{}", dir.kind),
                    label: format!("Model files — {}", dir.kind),
                    location: dir.path,
                    usage: format!("{} bytes", dir.size_bytes),
                });
            }

            Ok(rows)
        })
    }

    /// D6.4: clear one persistence surface by its row id — a real
    /// deletion of the underlying data, then the typed summary the
    /// row renders. The index and notes clears also persist the empty
    /// snapshot/store, so the deletion survives restart instead of
    /// resurrecting at the next boot's load.
    pub fn privacy_clear(&self, surface: String) -> BackendFuture<String> {
        let settings = Arc::clone(&self.settings);
        let search = self.search.clone();
        let notes = self.notes.clone();
        let audit_log = self.automation_audit_log();
        let model_dirs = self.model_dirs.clone();
        Box::pin(async move {
            match surface.as_str() {
                "index" => {
                    let service = search.ok_or_else(|| BackendError::Unavailable {
                        reason: "index not attached to this session".to_string(),
                    })?;
                    let cleared = service.remove_all_documents();
                    service
                        .save_at(&soryn_ai::SearchService::default_data_dir())
                        .map_err(|e| BackendError::Unavailable {
                            reason: format!("cleared index could not be persisted: {e}"),
                        })?;
                    Ok(format!("cleared {cleared} documents"))
                }
                "notes" => {
                    let store = notes.ok_or_else(|| BackendError::Unavailable {
                        reason: "notes store not attached to this session".to_string(),
                    })?;
                    let service = search.ok_or_else(|| BackendError::Unavailable {
                        reason: "index not attached to this session".to_string(),
                    })?;
                    // A failed persist is the typed failure — a stale
                    // file would resurrect the notes at the next boot.
                    let cleared =
                        store
                            .clear_all(&service)
                            .map_err(|e| BackendError::Unavailable {
                                reason: format!(
                                    "notes cleared in memory but could not be persisted: {e}"
                                ),
                            })?;
                    service
                        .save_at(&soryn_ai::SearchService::default_data_dir())
                        .map_err(|e| BackendError::Unavailable {
                            reason: format!("cleared notes could not be persisted: {e}"),
                        })?;
                    Ok(format!("cleared {cleared} notes"))
                }
                "history" => {
                    settings
                        .update(|s| {
                            s.clear_search_history();
                        })
                        .await
                        .map_err(Self::map_core_error)?;
                    Ok("cleared search history".to_string())
                }
                "audit" => {
                    let log = audit_log.map_err(|reason| BackendError::Unavailable { reason })?;
                    let cleared = log.clear().map_err(|e| BackendError::Unavailable {
                        reason: format!("audit log could not be deleted: {e}"),
                    })?;
                    Ok(format!("cleared {cleared} audit records"))
                }
                "analytics" => Err(BackendError::CapabilityFailed {
                    capability: "privacy.clear".to_string(),
                    message:
                        "session analytics is in-memory shell state — the shell clears it directly"
                            .to_string(),
                }),
                surface if surface.starts_with("models:") || surface == "models" => {
                    let dirs = match &model_dirs {
                        Some(dirs) => dirs.clone(),
                        None => {
                            soryn_ai::ModelDirs::load().map_err(|e| BackendError::Unavailable {
                                reason: format!("model configuration unreadable: {e}"),
                            })?
                        }
                    };
                    let bytes = dirs.delete_files().map_err(|e| BackendError::Unavailable {
                        reason: format!("model files could not be deleted: {e}"),
                    })?;
                    Ok(format!("deleted model files ({bytes} bytes)"))
                }
                _ => Err(BackendError::CapabilityFailed {
                    capability: "privacy.clear".to_string(),
                    message: format!("unknown privacy surface `{surface}`"),
                }),
            }
        })
    }

    /// D2.3: drive `folders.manage` through the registry — the one
    /// gate — and map the answer to the settings surface's folder
    /// snapshots. Every operation answers the full list, so a clean op
    /// IS the refresh; a typed failure carries the capability's reason.
    fn folders_manage_invoke(
        registry: Arc<soryn_core::CapabilityRegistry>,
        principal: Principal,
        input: Value,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Box::pin(async move {
            let out = registry
                .invoke(soryn_ai::FOLDERS_CAPABILITY, &principal, input)
                .await
                .map_err(Self::map_core_error)?;
            let folders = out["folders"]
                .as_array()
                .ok_or_else(|| BackendError::CapabilityFailed {
                    capability: soryn_ai::FOLDERS_CAPABILITY.to_string(),
                    message: "folders.manage returned no folder list".to_string(),
                })?
                .iter()
                .map(|folder| crate::view::settings::FolderSnapshot {
                    path: folder["path"].as_str().unwrap_or_default().to_string(),
                    paused: folder["paused"].as_bool().unwrap_or(false),
                    status: folder["status"].as_str().unwrap_or("indexing").to_string(),
                })
                .collect();
            Ok(folders)
        })
    }

    /// D2.3: add an indexed folder — persists in the settings store and
    /// indexes synchronously (the returned status is the scan's).
    pub fn add_folder(
        &self,
        path: String,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Self::folders_manage_invoke(
            Arc::clone(&self.registry),
            self.principal.clone(),
            json!({ "operation": "add", "path": path }),
        )
    }

    /// D2.3: remove an indexed folder and its documents from the index.
    pub fn remove_folder(
        &self,
        path: String,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Self::folders_manage_invoke(
            Arc::clone(&self.registry),
            self.principal.clone(),
            json!({ "operation": "remove", "path": path }),
        )
    }

    /// D2.3: pause or resume an indexed folder (kept, skipped by scans).
    pub fn set_folder_paused(
        &self,
        path: String,
        paused: bool,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        let operation = if paused { "pause" } else { "resume" };
        Self::folders_manage_invoke(
            Arc::clone(&self.registry),
            self.principal.clone(),
            json!({ "operation": operation, "path": path }),
        )
    }

    /// D3.2: every stored automation, validated, in name order. A
    /// store read failure is typed, never an empty list pretending
    /// nothing is saved.
    pub fn automations_list(&self) -> BackendFuture<Vec<Automation>> {
        let store = self
            .automation_store()
            .map_err(|reason| BackendError::Unavailable { reason });
        Box::pin(async move {
            let store = store?;
            let loaded = store
                .load_all()
                .map_err(|error| BackendError::Unavailable {
                    reason: error.to_string(),
                })?;
            let mut automations = Vec::new();
            for result in loaded {
                automations.push(result.map_err(|error| BackendError::CapabilityFailed {
                    capability: AUTOMATION_STORE_CAPABILITY.to_string(),
                    message: error.to_string(),
                })?);
            }
            automations.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(automations)
        })
    }

    /// D3.2: persist an authored automation (the editor's Save). The
    /// store validates before writing — an invalid automation is
    /// rejected typed and nothing touches the disk.
    pub fn automation_save(&self, automation: Automation) -> BackendFuture<()> {
        let store = self
            .automation_store()
            .map_err(|reason| BackendError::Unavailable { reason });
        Box::pin(async move {
            let store = store?;
            store
                .save(&automation)
                .map_err(|error| BackendError::CapabilityFailed {
                    capability: AUTOMATION_STORE_CAPABILITY.to_string(),
                    message: error.to_string(),
                })
        })
    }

    /// D3.2: the dry run — the authored script executes against a
    /// stubbed capability environment ([`DryRunBridge`]): every granted
    /// capability call answers a canned output and is recorded; an
    /// ungranted call is denied exactly as the real bridge would deny
    /// it. Nothing real runs: no registry, no filesystem, no network.
    /// The report is what WOULD happen.
    pub fn automation_dry_run(&self, automation: Automation) -> BackendFuture<AutomationDryRun> {
        let name = automation.name.clone();
        Box::pin(async move {
            // Blocking LuaJIT work off the async runtime: the run is
            // bounded by the same 2s budget every automation gets.
            // The fired event is synthetic but agrees with the
            // declared trigger — a schedule automation is dry-run
            // against its own schedule, a file-event one against its
            // own path and first declared kind — so the runner's
            // trigger match admits every kind, not just Manual.
            let event = automation.trigger.synthetic_event();
            let run_automation = move || {
                let bridge = Arc::new(DryRunBridge {
                    grants: automation.capabilities.clone(),
                });
                soryn_automation::run(
                    &automation,
                    &event,
                    Arc::clone(&bridge) as Arc<dyn CapabilityBridge>,
                    TimeoutConfig::default(),
                    &soryn_automation::MemoryAuditTrail::new(),
                )
            };
            // iced's executor polls backend futures outside any tokio
            // runtime, so spawn_blocking panics here (the live dry-run
            // press died exactly that way). The run is bounded by the
            // same 2s budget every automation gets — run it inline,
            // matching every other bridge method.
            let outcome = run_automation();
            // A trigger mismatch cannot happen (Manual event against
            // any trigger passes the runner's match for Manual), but a
            // mismatch is still typed, never swallowed.
            let outcome = outcome.map_err(|mismatch| BackendError::CapabilityFailed {
                capability: AUTOMATION_DRY_RUN_CAPABILITY.to_string(),
                message: mismatch.to_string(),
            })?;
            let (completed, result) = match outcome.status {
                soryn_automation::RunStatus::Completed { result } => (
                    true,
                    serde_json::to_string_pretty(&result).unwrap_or_default(),
                ),
                soryn_automation::RunStatus::Failed { kind, message } => {
                    (false, format!("{kind}: {message}"))
                }
            };
            Ok(AutomationDryRun {
                automation: name,
                completed,
                result,
                invocations: outcome
                    .invocations
                    .iter()
                    .map(|record| {
                        (
                            record.capability.clone(),
                            record.action.clone(),
                            record.outcome.clone(),
                        )
                    })
                    .collect(),
                duration_ms: outcome.duration_ms,
            })
        })
    }

    /// The automation store, rooted next to the settings file — the
    /// same machine-local data directory convention the settings
    /// store uses. Resolved from THIS backend's store instance, not a
    /// fresh env resolution: multi-instance runs (tests, two shells)
    /// each touch their own data directory. An unresolvable parent is
    /// a typed error.
    fn automation_store(&self) -> Result<soryn_automation::AutomationStore, String> {
        Ok(soryn_automation::AutomationStore::new(
            self.automation_dir()?.join("automations"),
        ))
    }

    /// The machine-local data directory the automation surfaces root
    /// under — the settings file's parent, one directory for the whole
    /// migration story (`SORYN_CONFIG` moves everything together).
    /// Resolved from this backend's own settings store instance.
    fn automation_dir(&self) -> Result<std::path::PathBuf, String> {
        let path = self.settings.path().to_path_buf();
        Ok(path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".")))
    }

    /// D3.5: the machine-local audit log, beside the automation store.
    /// One file (`audit.jsonl`) holds every run record; the settings
    /// surface reads it and the signed export carries it.
    fn automation_audit_log(&self) -> Result<soryn_automation::AuditLog, String> {
        self.automation_dir()
            .map(|dir| soryn_automation::AuditLog::in_dir(&dir.join("automations")))
    }

    /// Stage 9 (D9.2): signed export bytes for the settings backup
    /// file. The tier is dropped at the type level in soryn-core; the
    /// machine-local key is created on first export. No dialog I/O
    /// here — the shell owns the destination path. D3.5: the automation
    /// audit trail rides along as verbatim records — an unreadable log
    /// exports an empty trail (logged), never fails the backup.
    pub fn export_settings(&self) -> BackendFuture<Vec<u8>> {
        let settings = Arc::clone(&self.settings);
        let audit_log = self.automation_audit_log();
        let notes = self.notes.clone();
        Box::pin(async move {
            let live = settings.get().await;
            let key =
                soryn_core::settings_transfer::load_or_create_settings_key().map_err(|e| {
                    BackendError::Unavailable {
                        reason: format!("settings export key unavailable: {e}"),
                    }
                })?;
            let audit = match audit_log {
                Ok(log) => match log.records() {
                    Ok(records) => records
                        .iter()
                        .map(|record| {
                            serde_json::to_value(record).unwrap_or_else(|error| {
                                tracing::warn!("audit record failed to serialize: {error}");
                                serde_json::Value::Null
                            })
                        })
                        .collect(),
                    Err(error) => {
                        tracing::warn!("audit log unreadable, exporting an empty trail: {error}");
                        Vec::new()
                    }
                },
                Err(reason) => {
                    tracing::warn!("audit log unavailable, exporting an empty trail: {reason}");
                    Vec::new()
                }
            };
            // D5.3: the knowledge notes ride the signed export as
            // verbatim records. A backend without an attached store
            // (registry-only tests, tooling) exports an empty list —
            // the settings backup never fails on the notes surface.
            let notes_records = notes
                .map(|store| store.export_records())
                .unwrap_or_default();
            soryn_core::settings_transfer::export_settings_bytes(
                &live,
                &key,
                crate::view::usage::now_ms(),
                audit,
                notes_records,
            )
            .map_err(|e| BackendError::Unavailable {
                reason: format!("settings export failed: {e}"),
            })
        })
    }

    /// Stage 9 (D9.2): verify picked settings-backup bytes, then apply
    /// what they carry. Verify-before-apply is structural — the bytes
    /// are judged before a [`soryn_core::Settings`] value even exists
    /// to apply — so a mutated file leaves the store untouched and
    /// arrives here only as a typed error. On success the summary names
    /// what moved (the live tier is never among it).
    pub fn import_settings(&self, bytes: Vec<u8>) -> BackendFuture<String> {
        let settings = Arc::clone(&self.settings);
        let audit_log = self.automation_audit_log();
        let notes = self.notes.clone();
        let search = self.search.clone();
        Box::pin(async move {
            let (imported, audit, note_records) =
                soryn_core::settings_transfer::verify_settings_bytes(&bytes).map_err(|e| {
                    BackendError::CapabilityFailed {
                        capability: "settings.import".to_string(),
                        message: e.to_string(),
                    }
                })?;
            // D3.5: the carried audit trail restores the machine-local
            // log — appended, never replacing what this machine
            // already recorded (the union of both histories). A record
            // the current schema cannot parse is skipped with a log;
            // the rest restore. A log that cannot be written degrades
            // typed in the summary — the settings still applied.
            let mut restored = 0usize;
            if !audit.is_empty() {
                match audit_log {
                    Ok(log) => {
                        for record in &audit {
                            match serde_json::from_value::<soryn_automation::AuditRecord>(
                                record.clone(),
                            ) {
                                Ok(record) => {
                                    if log.append(&record).is_ok() {
                                        restored += 1;
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!("imported audit record skipped: {error}");
                                }
                            }
                        }
                    }
                    Err(reason) => {
                        tracing::warn!("audit log unavailable on import: {reason}");
                    }
                }
            }
            let summary = settings_import_summary(&imported);
            // D5.3: the carried notes restore through the notes store —
            // merge semantics (a duplicate id keeps the local note),
            // each restored note indexed into the live search service.
            // A backend without an attached store skips them with a log;
            // the settings still applied either way.
            let mut notes_restored = 0usize;
            if let Some(store) = &notes {
                if !note_records.is_empty() {
                    if let Some(service) = &search {
                        notes_restored = store.import_records(service, &note_records);
                    } else {
                        tracing::warn!("imported note records skipped: no search service attached");
                    }
                }
            } else if !note_records.is_empty() {
                tracing::warn!("imported note records skipped: no notes store attached");
            }
            soryn_core::settings_transfer::apply_imported_settings(&settings, imported)
                .await
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("imported settings could not be applied: {e}"),
                })?;
            match (restored, notes_restored) {
                (0, 0) => Ok(summary),
                (r, 0) => Ok(format!("{summary} · {r} audit record(s) restored")),
                (0, n) => Ok(format!("{summary} · {n} note(s) restored")),
                (r, n) => Ok(format!(
                    "{summary} · {r} audit record(s) restored · {n} note(s) restored"
                )),
            }
        })
    }

    /// D5.5: signed saved-search snippet bytes — the machine's saved
    /// searches plus their folder organization, signed with the same
    /// machine-local key the settings backup uses. No dialog I/O here —
    /// the shell owns the destination path. A snippet carries only the
    /// saved-search section: sharing a search never shares flags,
    /// preferences, theme, or the audit trail.
    pub fn export_saved_searches(&self) -> BackendFuture<Vec<u8>> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let live = settings.get().await;
            let key =
                soryn_core::settings_transfer::load_or_create_settings_key().map_err(|e| {
                    BackendError::Unavailable {
                        reason: format!("saved-search export key unavailable: {e}"),
                    }
                })?;
            soryn_core::search_transfer::export_saved_search_snippet_bytes(
                live.saved_searches(),
                live.saved_search_folders(),
                &key,
                crate::view::usage::now_ms(),
            )
            .map_err(|e| BackendError::Unavailable {
                reason: format!("saved-search export failed: {e}"),
            })
        })
    }

    /// D5.5: verify picked saved-search snippet bytes, then merge what
    /// they carry. Verify-before-apply is structural — the bytes are
    /// judged before a snippet value even exists — and the merge runs
    /// through the store's own validation, so a rejected file (mutated,
    /// wrong version, or carrying an invalid member) leaves the store
    /// untouched and arrives only as a typed error. The summary names
    /// what moved, for the search surface's outcome line.
    pub fn import_saved_searches(&self, bytes: Vec<u8>) -> BackendFuture<String> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let snippet = soryn_core::search_transfer::verify_saved_search_snippet_bytes(&bytes)
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: "settings.saved_searches".to_string(),
                    message: e.to_string(),
                })?;
            let summary = saved_search_import_summary(&snippet);
            soryn_core::search_transfer::apply_saved_search_snippet(&settings, snippet)
                .await
                .map_err(|e| BackendError::Unavailable {
                    reason: format!("imported saved searches could not be applied: {e}"),
                })?;
            Ok(summary)
        })
    }

    /// Grant the shell session its scope — the user-approval shortcut for
    /// the shell's own built-ins; plugins and automations get theirs
    /// through the approval flow instead. Stage 8 (D8.1): the shell's
    /// theme presses drive `scene.preset.apply`, so the scene scope is
    /// part of the shell grant — the registry gate (policy, tier) still
    /// runs on every press; a signed admin policy denying the capability
    /// renders as the palette's typed denial, never a bypass.
    /// D1.5: `chat.respond` requires its own scope (the capability name),
    /// so the shell grant covers it beside `shell.ui` — the chat pane's
    /// path stays granted while a policy can still deny chat
    /// per-capability.
    pub fn grant_shell_scope(&self) {
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(SHELL_SCOPE),
        );
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(CHAT_CAPABILITY),
        );
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(crate::backend::scene_bridge::SCENE_PRESET_APPLY_CAPABILITY),
        );
        // D2.3: the settings surface drives folder scope through the
        // capability (the one gate) — the shell principal needs its
        // scope beside the other built-ins.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::FOLDERS_CAPABILITY),
        );
        // D4.1: the vision surface drives ask-about-image through the
        // capability (the one gate) — the shell principal needs its
        // scope beside the other built-ins.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::VISION_ASK_CAPABILITY),
        );
        // D4.2: the OCR surface drives text extraction through the
        // capability (the one gate) — same grant convention.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
        );
        // D4.3: the transcribe surface drives file transcription
        // through the capability (the one gate) — the shell principal
        // needs its scope beside the other built-ins.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::TRANSCRIBE_FILE_CAPABILITY),
        );
        // D5.3: the knowledge-notes surface drives note CRUD through
        // the capability (the one gate) — same grant convention.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::NOTES_CAPABILITY),
        );
        // D2.4: the index's own maintenance surface is the shell's —
        // health reads and the full reindex ride the per-capability
        // scopes, so policy can still deny either one.
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::INDEX_HEALTH_CAPABILITY),
        );
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(soryn_ai::INDEX_REINDEX_CAPABILITY),
        );
    }

    /// Submit an intent whose payload carries the plan's capability
    /// inputs — the planner hands `intent.payload` to each planned step
    /// (stage-1 kernels receive ring names and byte payloads this way).
    pub fn submit_intent_with_payload(
        &self,
        text: String,
        payload: Value,
        principal: Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport> {
        let executor = Arc::clone(&self.executor);
        Box::pin(async move {
            let intent = Intent::new(text).with_payload(payload);
            executor
                .execute(&intent, &principal)
                .await
                .map_err(Self::map_core_error)
        })
    }

    /// D1.2: plan the intent and validate it WITHOUT executing — the
    /// preview the shell shows before approval. Every planned step is
    /// joined with its capability card and typed permission state,
    /// computed by the same [`permission_state_for`] the palette uses —
    /// the preview predicts the gate, it never decides permissions.
    pub fn preview_intent_impl(
        &self,
        text: String,
        payload: Value,
        principal: Principal,
    ) -> BackendFuture<PlanPreviewSnapshot> {
        let registry = Arc::clone(&self.registry);
        let executor = Arc::clone(&self.executor);
        Box::pin(async move {
            let intent = Intent::new(text).with_payload(payload);
            let plan = executor
                .preview(&intent)
                .await
                .map_err(Self::map_core_error)?;
            let catalog = registry.list().await;
            let permissions_guard = registry.permissions();
            let permissions = permissions_guard
                .read()
                .expect("permission store mutex poisoned");
            let entitlements = registry.current_entitlements();
            let policy = registry.current_policy();
            let user_policy = registry.current_user_policy();

            let steps = plan
                .steps
                .into_iter()
                .map(|step| {
                    // preview() just validated the plan against this same
                    // catalog, so the card is always found; the fallback
                    // arm keeps that invariant load-bearing, not assumed.
                    let metadata = catalog
                        .iter()
                        .find(|card| card.name == step.capability)
                        .cloned()
                        .unwrap_or_else(|| {
                            soryn_core::CapabilityMetadata::new(
                                step.capability.clone(),
                                "0.0.0",
                                "capability card missing at preview time",
                            )
                        });
                    PlanPreviewStep {
                        capability: step.capability,
                        description: metadata.description.clone(),
                        input: step.input,
                        permission: permission_state_for(
                            &metadata,
                            &principal,
                            &permissions,
                            &entitlements,
                            policy.as_ref(),
                            user_policy.as_ref(),
                        ),
                    }
                })
                .collect();
            Ok(PlanPreviewSnapshot { steps })
        })
    }

    /// D1.2: run the approved plan — the previewed steps in the order
    /// the user left them. The executor validates first (a reordered
    /// plan naming an unregistered capability is rejected typed and
    /// nothing runs); every step then passes the full registry gate.
    pub fn execute_plan_impl(
        &self,
        steps: Vec<soryn_core::PlanStep>,
        principal: Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport> {
        let executor = Arc::clone(&self.executor);
        Box::pin(async move {
            executor
                .execute_plan(soryn_core::Plan { steps }, &principal)
                .await
                .map_err(Self::map_core_error)
        })
    }

    fn map_core_error(error: CoreError) -> BackendError {
        match error {
            CoreError::UnknownIntent => BackendError::UnknownIntent,
            CoreError::InvalidPlan(message) => BackendError::InvalidPlan { message },
            CoreError::PermissionDenied { scope, .. } => BackendError::PermissionDenied {
                missing_scope: scope.to_string(),
            },
            CoreError::TierDenied { required, .. } => BackendError::TierDenied {
                required_tier: required.to_string(),
            },
            CoreError::PolicyDenied {
                capability,
                policy_id,
                rule,
            } => BackendError::PolicyDenied {
                capability,
                policy_id,
                rule,
            },
            CoreError::CapabilityPolicyDenied {
                capability,
                pattern,
            } => BackendError::CapabilityPolicyDenied {
                capability,
                pattern,
            },
            CoreError::CapabilityPolicyAsk { capability } => {
                BackendError::CapabilityPolicyAsk { capability }
            }
            CoreError::CapabilityFailed {
                capability,
                message,
            } => BackendError::CapabilityFailed {
                capability,
                message,
            },
            CoreError::UnknownCapability { name } => BackendError::CapabilityMissing { name },
            other => BackendError::Unavailable {
                reason: other.to_string(),
            },
        }
    }

    fn invoke_typed(&self, name: &'static str, input: Value) -> BackendFuture<Value> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            registry
                .invoke(name, &principal, input)
                .await
                .map_err(Self::map_core_error)
        })
    }

    /// The palette's one invocation path (D6.1): through
    /// `registry.invoke`, so the admin policy's deny rules, the scope
    /// check, and the tier check all apply exactly as they do to a
    /// plan step. There is no second gate and no bypass.
    fn invoke_by_name(&self, name: String, input: Value) -> BackendFuture<Value> {
        let this = self.clone();
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            // D6.3: plugin run capabilities pass the manifest-first
            // permission gate before the registry's own scope/policy
            // gates. Everything else invokes directly.
            this.plugin_invocation_gate(&name).await?;
            registry
                .invoke(&name, &principal, input)
                .await
                .map_err(Self::map_core_error)
        })
    }
}

/// One capability's typed permission state (D6.1), computed in the
/// registry's own gate order so the label predicts what
/// `CapabilityRegistry::invoke` will enforce for this principal:
/// policy deny first, then the first missing scope, then tier. Pure —
/// the agreement tests in this file run it against real `invoke` calls.
fn permission_state_for(
    metadata: &soryn_core::CapabilityMetadata,
    principal: &Principal,
    permissions: &soryn_core::PermissionStore,
    entitlements: &soryn_core::Entitlements,
    policy: Option<&soryn_core::EnforcedPolicy>,
    user_policy: Option<&soryn_core::UserPolicy>,
) -> PermissionState {
    if let Some(enforced) = policy {
        if enforced.denies(&metadata.name, principal).is_some() {
            return PermissionState::DeniedByPolicy {
                policy_id: enforced.policy_id.clone(),
            };
        }
    }
    if let Some(user) = user_policy {
        if let Some(matched) = user.decides(&metadata.name) {
            match matched.effect {
                soryn_core::PolicyEffect::Deny => {
                    // The row shows the matched rule — exact name or the
                    // glob that caught it — so the editor is findable.
                    return PermissionState::DeniedByUserPolicy {
                        pattern: matched.capability.clone(),
                    };
                }
                soryn_core::PolicyEffect::Ask => return PermissionState::AsksApproval,
                // Allow grants nothing: the ordinary gates stay in charge.
                soryn_core::PolicyEffect::Allow => {}
            }
        }
    }
    if let Some(scope) = metadata
        .required_scopes
        .iter()
        .find(|scope| !permissions.is_granted(principal, scope))
    {
        return PermissionState::NeedsApproval {
            scope: scope.to_string(),
        };
    }
    if let Some(required) = metadata
        .required_tier
        .filter(|tier| !entitlements.satisfies(Some(*tier)))
    {
        return PermissionState::TierLocked {
            required_tier: required.to_string(),
        };
    }
    PermissionState::Allowed
}

/// D1.1: the store's `Note` as the display-ready summary the notes
/// library renders — the one place soryn-ai's anchor types convert
/// to the shell's view-model types (the view stays soryn-ai-free).
fn note_summary(note: soryn_ai::Note) -> crate::view::notes::NoteSummary {
    use crate::view::notes::{NoteAnchorKind, NoteSummary};
    let (anchor_kind, anchor_label, anchor_start_ms) = match &note.anchor {
        soryn_ai::NoteAnchor::File { path } => (NoteAnchorKind::File, path.clone(), None),
        soryn_ai::NoteAnchor::Search { query } => (NoteAnchorKind::Search, query.clone(), None),
        soryn_ai::NoteAnchor::Transcript { path, start_ms } => {
            (NoteAnchorKind::Transcript, path.clone(), *start_ms)
        }
    };
    NoteSummary {
        id: note.id,
        title: note.title,
        body: note.body,
        tags: note.tags,
        anchor_kind,
        anchor_label,
        anchor_start_ms,
        created_at_ms: note.created_at_ms,
        updated_at_ms: note.updated_at_ms,
    }
}

/// D1.2: the editor draft's anchor as the store's type. A new note
/// must be anchored (the store has no unanchored variant) — an empty
/// value falls back to a file anchor on the note title so the store's
/// own validation sees a well-formed anchor and the typed rejection,
/// if any, names the real problem. Transcripts carry the draft's
/// offset (D1.3: blank means the start of the media).
fn editor_anchor(draft: &crate::view::note_editor::NoteDraft) -> soryn_ai::NoteAnchor {
    use crate::view::notes::NoteAnchorKind;
    match draft.anchor_kind {
        NoteAnchorKind::File => soryn_ai::NoteAnchor::File {
            path: if draft.anchor_value.trim().is_empty() {
                draft.title.clone()
            } else {
                draft.anchor_value.clone()
            },
        },
        NoteAnchorKind::Search => soryn_ai::NoteAnchor::Search {
            query: if draft.anchor_value.trim().is_empty() {
                draft.title.clone()
            } else {
                draft.anchor_value.clone()
            },
        },
        NoteAnchorKind::Transcript => soryn_ai::NoteAnchor::Transcript {
            path: draft.anchor_value.clone(),
            // D1.3: the create-time offset the editor drafts (blank =
            // start of the media).
            start_ms: draft.anchor_start_ms,
        },
    }
}

impl ShellBackend for CoreBackend {
    /// D1.1: every stored knowledge note, display-ready, in the
    /// store's stable order. Without the store attached the read is a
    /// typed unavailable error — the overlay renders the degraded
    /// state, never a silent empty library. A local read, never a
    /// network call.
    fn notes_list(&self) -> BackendFuture<Vec<crate::view::notes::NoteSummary>> {
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            Ok(store.list().into_iter().map(note_summary).collect())
        })
    }

    /// D1.2: create from the editor's draft. The store's validation
    /// is the typed gate — empty title/body and malformed anchors
    /// come back as typed errors the editor surfaces verbatim; the
    /// note must be anchored (the store has no unanchored variant).
    fn notes_create(
        &self,
        draft: crate::view::note_editor::NoteDraft,
    ) -> BackendFuture<crate::view::notes::NoteSummary> {
        let search = self.search.clone();
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let service = search.ok_or_else(|| BackendError::Unavailable {
                reason: "search service not attached to the shell backend".to_string(),
            })?;
            let anchor = editor_anchor(&draft);
            let note = store
                .create(
                    &service,
                    None,
                    soryn_ai::NoteFields {
                        title: draft.title,
                        body: draft.body,
                        tags: draft.tags,
                        // A new note starts uncategorized.
                        notebook: None,
                        anchor,
                    },
                    crate::view::usage::now_ms(),
                )
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: e.to_string(),
                })?;
            Ok(note_summary(note))
        })
    }

    /// D1.2: save an edit under optimistic concurrency. The editor's
    /// base stamp is compared to the store's copy before anything is
    /// written — a mismatch answers the typed conflict with the
    /// store's current note and writes nothing.
    fn notes_update(
        &self,
        id: String,
        base_updated_at_ms: u64,
        draft: crate::view::note_editor::NoteDraft,
    ) -> BackendFuture<NoteSaveOutcome> {
        let search = self.search.clone();
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let service = search.ok_or_else(|| BackendError::Unavailable {
                reason: "search service not attached to the shell backend".to_string(),
            })?;
            let current = store
                .get(&id)
                .ok_or_else(|| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: format!("note `{id}` no longer exists — it may have been deleted"),
                })?;
            if current.updated_at_ms != base_updated_at_ms {
                return Ok(NoteSaveOutcome::Conflict(note_summary(current)));
            }
            let note = store
                .update(
                    &service,
                    &id,
                    soryn_ai::NoteFields {
                        title: draft.title,
                        body: draft.body,
                        tags: draft.tags,
                        // The editor edits text only — anchor and
                        // notebook are preserved from the store's
                        // copy (their surfaces own them).
                        notebook: current.notebook.clone(),
                        anchor: current.anchor.clone(),
                    },
                    // Strictly past the stored stamp: two saves in the
                    // same millisecond must not look like one — a stale
                    // base would otherwise silently overwrite.
                    crate::view::usage::now_ms().max(current.updated_at_ms + 1),
                )
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: e.to_string(),
                })?;
            Ok(NoteSaveOutcome::Saved(note_summary(note)))
        })
    }

    /// D1.3: re-anchor one note — the anchor is the only thing this
    /// write touches; title, body, tags, and notebook come from the
    /// store's copy, and the panel's base stamp gets the same
    /// optimistic-concurrency answer as the editor's save.
    fn notes_reanchor(
        &self,
        request: crate::view::note_anchor::ReanchorRequest,
    ) -> BackendFuture<NoteSaveOutcome> {
        let search = self.search.clone();
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let service = search.ok_or_else(|| BackendError::Unavailable {
                reason: "search service not attached to the shell backend".to_string(),
            })?;
            let current = store
                .get(&request.id)
                .ok_or_else(|| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: format!(
                        "note `{}` no longer exists — it may have been deleted",
                        request.id
                    ),
                })?;
            if current.updated_at_ms != request.base_updated_at_ms {
                return Ok(NoteSaveOutcome::Conflict(note_summary(current)));
            }
            let anchor = match (request.kind, request.value, request.start_ms) {
                (crate::view::notes::NoteAnchorKind::File, path, _) => {
                    soryn_ai::NoteAnchor::File { path }
                }
                (crate::view::notes::NoteAnchorKind::Search, query, _) => {
                    soryn_ai::NoteAnchor::Search { query }
                }
                (crate::view::notes::NoteAnchorKind::Transcript, path, start_ms) => {
                    soryn_ai::NoteAnchor::Transcript { path, start_ms }
                }
            };
            let note = store
                .update(
                    &service,
                    &request.id,
                    soryn_ai::NoteFields {
                        title: current.title.clone(),
                        body: current.body.clone(),
                        tags: current.tags.clone(),
                        notebook: current.notebook.clone(),
                        anchor,
                    },
                    // Strictly past the stored stamp, the notes_update
                    // discipline: same-millisecond saves stay distinct.
                    crate::view::usage::now_ms().max(current.updated_at_ms + 1),
                )
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: e.to_string(),
                })?;
            Ok(NoteSaveOutcome::Saved(note_summary(note)))
        })
    }

    /// D1.3: drain the store's file-move repair journal. Take-semantics
    /// store-side; without the store attached the answer is empty —
    /// the banner has nothing to show, and that is not an error.
    fn notes_repairs(&self) -> BackendFuture<Vec<crate::view::notes::AnchorRepairNotice>> {
        let notes = self.notes.clone();
        Box::pin(async move {
            let Some(store) = notes.as_ref() else {
                return Ok(Vec::new());
            };
            Ok(store
                .take_repairs()
                .into_iter()
                .map(|repair| crate::view::notes::AnchorRepairNotice {
                    note_id: repair.note_id,
                    note_title: repair.note_title,
                    from_label: repair.from_path,
                    to_label: repair.to_path,
                    at_ms: repair.at_ms,
                })
                .collect())
        })
    }

    /// D1.2: delete and hand back exactly what was deleted — the undo
    /// buffer's payload. Unknown ids are the store's typed errors.
    fn notes_delete(&self, id: String) -> BackendFuture<crate::view::note_editor::DeletedNote> {
        let search = self.search.clone();
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let service = search.ok_or_else(|| BackendError::Unavailable {
                reason: "search service not attached to the shell backend".to_string(),
            })?;
            let note = store
                .delete(&service, &id)
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: e.to_string(),
                })?;
            Ok(crate::view::note_editor::DeletedNote {
                id: note.id,
                title: note.title,
                body: note.body,
                tags: note.tags,
                notebook: note.notebook,
                created_at_ms: note.created_at_ms,
                // The anchor as the store's own serde value — the
                // restore hands it back untouched.
                anchor_json: serde_json::to_value(note.anchor).expect("a note anchor serializes"),
            })
        })
    }

    /// D1.4: the target→note answers for one search — the notes
    /// anchored to the query, plus the notes anchored (as files or
    /// transcripts) to each hit path, request order preserved. The
    /// index is a pure read over the store map, so there is nothing
    /// to refresh: the answer is always the store's current state.
    fn notes_backlinks(&self, query: String, paths: Vec<String>) -> BackendFuture<SearchBacklinks> {
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let row = |note: &soryn_ai::Note| crate::view::notes::BacklinkRow {
                id: note.id.clone(),
                title: note.title.clone(),
            };
            let query_notes = store.backlinks_for_query(&query).iter().map(&row).collect();
            let path_notes = paths
                .into_iter()
                .map(|path| {
                    // A hit path can carry notes anchored to it as a
                    // file or as a transcript target (disjoint anchor
                    // kinds, so no dedupe) — a media file shows both.
                    let rows = store
                        .backlinks_for_file(&path)
                        .into_iter()
                        .chain(store.backlinks_for_transcript(&path))
                        .map(|note| row(&note))
                        .collect();
                    (path, rows)
                })
                .collect();
            Ok(SearchBacklinks {
                query_notes,
                path_notes,
            })
        })
    }

    /// D1.2: undo a delete — recreate the note verbatim: same id,
    /// same anchor, original created stamp. A duplicate id (the note
    /// re-appeared meanwhile) is a typed failure; the buffer survives.
    fn notes_restore(
        &self,
        deleted: crate::view::note_editor::DeletedNote,
    ) -> BackendFuture<crate::view::notes::NoteSummary> {
        let search = self.search.clone();
        let notes = self.notes.clone();
        Box::pin(async move {
            let store = notes.ok_or_else(|| BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".to_string(),
            })?;
            let service = search.ok_or_else(|| BackendError::Unavailable {
                reason: "search service not attached to the shell backend".to_string(),
            })?;
            let anchor: soryn_ai::NoteAnchor = serde_json::from_value(deleted.anchor_json.clone())
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: format!("the deleted note's anchor did not restore: {e}"),
                })?;
            let note = store
                .create(
                    &service,
                    Some(deleted.id.clone()),
                    soryn_ai::NoteFields {
                        title: deleted.title,
                        body: deleted.body,
                        tags: deleted.tags,
                        notebook: deleted.notebook.clone(),
                        anchor,
                    },
                    deleted.created_at_ms,
                )
                .map_err(|e| BackendError::CapabilityFailed {
                    capability: soryn_ai::NOTES_CAPABILITY.to_string(),
                    message: e.to_string(),
                })?;
            Ok(note_summary(note))
        })
    }

    /// D1.1: the notes library's full-text search — the same
    /// `search.query` invocation the search pane drives (same gate,
    /// same history recording), scoped to the knowledge type: the
    /// notes-only filter, since `note://` docs are exactly the
    /// knowledge type and nothing else classifies as it. Hits map to
    /// note ids in retrieval rank order; a hit outside the scheme
    /// (none today) is skipped rather than mislabeled.
    fn notes_search(&self, query: String) -> BackendFuture<Vec<String>> {
        let response = self.search(SearchRequest {
            query,
            directory: None,
            // The key vocabulary lives in soryn-ai's content_type
            // (`from_key` accepts `knowledge`; `note` would also
            // match .md/.txt files).
            content_type: Some("knowledge".to_string()),
            after: None,
        });
        Box::pin(async move {
            let response = response.await?;
            Ok(response
                .hits
                .iter()
                .filter_map(|hit| {
                    hit.path
                        .strip_prefix(soryn_ai::NOTE_DOC_SCHEME)
                        .map(str::to_string)
                })
                .collect())
        })
    }

    fn search(&self, request: SearchRequest) -> BackendFuture<SearchResponse> {
        let settings = Arc::clone(&self.settings);
        let invocation = self.invoke_typed(SEARCH_CAPABILITY, request.to_capability_input());
        Box::pin(async move {
            let payload = invocation.await?;
            let echoed_query = payload["query"].as_str().unwrap_or_default().to_string();
            // D5.4: one successful search is one history entry — recorded
            // here, the single code path every search entry (pane,
            // palette prompt, saved-search run, retry) drives. Behind the
            // same usage_recording gate as every other recording; a
            // failed save must never fail the search it recorded.
            if settings.get().await.usage_recording() {
                let query = echoed_query.clone();
                let stamp = crate::view::usage::now_ms();
                if let Err(error) = settings.update(|s| s.record_search(query, stamp)).await {
                    tracing::warn!(%error, "search history write failed");
                }
            }
            parse_search_response(&echoed_query, payload)
        })
    }

    fn saved_searches(&self) -> BackendFuture<Vec<soryn_core::SavedSearch>> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move { Ok(settings.get().await.saved_searches().to_vec()) })
    }

    fn save_search(
        &self,
        name: String,
        request: SearchRequest,
    ) -> BackendFuture<Vec<soryn_core::SavedSearch>> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let saved = soryn_core::SavedSearch {
                name: name.trim().to_string(),
                query: request.query.trim().to_string(),
                // Empty filter fields persist as absent, not as empty
                // strings — a filter the user cleared stays cleared.
                directory: request.directory.filter(|d| !d.trim().is_empty()),
                content_type: request.content_type.filter(|t| !t.trim().is_empty()),
                after: request.after.filter(|a| !a.trim().is_empty()),
                folder: None,
            };
            // Validation first (blank name/query are typed errors before
            // any file write): the check is input-derived, not
            // state-derived, so the closure below cannot fail it again.
            let mut scratch = settings.get().await;
            scratch.add_saved_search(saved.clone()).map_err(|e| {
                BackendError::CapabilityFailed {
                    capability: "settings.saved_searches".to_string(),
                    message: e.to_string(),
                }
            })?;
            settings
                .update(|s| {
                    s.add_saved_search(saved)
                        .expect("validated above: input-derived check")
                })
                .await
                .map_err(Self::map_core_error)?;
            Ok(settings.get().await.saved_searches().to_vec())
        })
    }

    fn search_history(&self) -> BackendFuture<Vec<soryn_core::SearchHistoryEntry>> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move { Ok(settings.get().await.search_history().to_vec()) })
    }

    fn clear_search_history(&self) -> BackendFuture<Vec<soryn_core::SearchHistoryEntry>> {
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            settings
                .update(|s| {
                    s.clear_search_history();
                })
                .await
                .map_err(Self::map_core_error)?;
            Ok(Vec::new())
        })
    }

    fn chat(&self, message: String) -> BackendFuture<ChatResponse> {
        let invocation = self.invoke_typed(CHAT_CAPABILITY, json!({ "message": message }));
        Box::pin(async move {
            let payload = invocation.await?;
            parse_chat_response(payload)
        })
    }

    fn chat_streaming(
        &self,
        message: String,
    ) -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            // Denials (policy, scope, tier) surface here, before any
            // token — the same typed errors the one-shot path raises.
            let mut stream = registry
                .invoke_streaming(CHAT_CAPABILITY, &principal, json!({ "message": message }))
                .await
                .map_err(Self::map_core_error)?;
            // Adapt the poll-based CapabilityStream into a futures
            // Stream so iced's Task::run can consume it. The adapter
            // owns the stream: dropping the returned BoxStream drops
            // the CapabilityStream, which drops the producer future —
            // the structural cancellation path.
            Ok(futures::stream::poll_fn(move |cx| {
                stream.poll_next(cx).map(|event| {
                    event.map(|event| {
                        // Failed is a terminal event, not a transport
                        // error — the shell renders it from the event.
                        Ok::<_, BackendError>(event)
                    })
                })
            })
            .boxed())
        })
    }

    fn vision_ask(
        &self,
        image_bytes: Arc<Vec<u8>>,
        question: String,
    ) -> BackendFuture<crate::view::vision::VisionAnswer> {
        // The image rides as a byte array in the capability input, the
        // same shape `vision.embed_image` and `vision.extract_text`
        // take — and it stays in-process: `registry.invoke` hands it
        // to the local capability, no transport involved.
        let input = json!({
            "image": image_bytes.iter().map(|b| *b as u64).collect::<Vec<u64>>(),
            "question": question,
        });
        let invocation = self.invoke_typed(soryn_ai::VISION_ASK_CAPABILITY, input);
        Box::pin(async move { parse_vision_answer(invocation.await?) })
    }

    fn save_vision_exchange(
        &self,
        question: String,
        answer: String,
        citations: Vec<String>,
        image_path: Option<String>,
    ) -> BackendFuture<String> {
        let search = self.search.clone();
        Box::pin(async move {
            let search = search.ok_or_else(|| BackendError::Unavailable {
                reason: "no search index attached: the exchange cannot be saved here".to_string(),
            })?;
            // The note lands under the index's data directory (the
            // same place the index snapshot lives) so it survives and
            // re-indexes with the corpus; a save failure fails typed,
            // never a silent half-write.
            let notes_dir = soryn_ai::SearchService::default_data_dir().join("notes");
            std::fs::create_dir_all(&notes_dir).map_err(|error| {
                BackendError::CapabilityFailed {
                    capability: "vision.ask".to_string(),
                    message: format!("creating notes directory failed: {error}"),
                }
            })?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let note_path = notes_dir.join(format!("vision-{stamp}.md"));
            let note = crate::view::vision::vision_note_markdown(
                &question,
                &answer,
                &citations,
                image_path.as_deref(),
            );
            std::fs::write(&note_path, note).map_err(|error| BackendError::CapabilityFailed {
                capability: "vision.ask".to_string(),
                message: format!("writing the note failed: {error}"),
            })?;
            let display = note_path.display().to_string();
            search.add_document(&display, &format!("{question}\n{answer}"));
            Ok(display)
        })
    }

    fn capture_screen(
        &self,
        region_entry: String,
    ) -> BackendFuture<crate::view::ocr::CapturedImage> {
        Box::pin(async move {
            // Empty entry = whole screen: the capture layer resolves
            // the platform's virtual-screen bounds. Anything else is
            // the user's explicit `x,y,w,h`.
            let entry = region_entry.trim().to_string();
            let region = if entry.is_empty() {
                crate::capture::virtual_screen_region().map_err(|error| {
                    BackendError::Unavailable {
                        reason: format!(
                            "{error} — or enter a region as `x,y,w,h` and load an image where \
                             the platform backend is absent"
                        ),
                    }
                })?
            } else {
                crate::capture::Region::parse(&entry).map_err(|error| {
                    BackendError::Unavailable {
                        reason: error.to_string(),
                    }
                })?
            };
            let frame = crate::capture::capture_region(&region).map_err(|error| {
                BackendError::Unavailable {
                    reason: error.to_string(),
                }
            })?;
            crate::view::ocr::CapturedImage::from_frame(&frame, Some(region))
                .map_err(|reason| BackendError::Unavailable { reason })
        })
    }

    fn ocr_extract(&self, image_png: Arc<Vec<u8>>) -> BackendFuture<Vec<String>> {
        // The image rides as a byte array in the capability input, the
        // same shape the other vision capabilities take — and it stays
        // in-process: `registry.invoke` hands it to the local
        // capability, no transport involved.
        let input = json!({
            "image": image_png.iter().map(|b| *b as u64).collect::<Vec<u64>>(),
        });
        let invocation = self.invoke_typed(soryn_ai::VISION_OCR_CAPABILITY, input);
        Box::pin(async move { parse_ocr_lines(invocation.await?) })
    }

    fn index_ocr_result(&self, text: String) -> BackendFuture<String> {
        let search = self.search.clone();
        Box::pin(async move {
            let search = search.ok_or_else(|| BackendError::Unavailable {
                reason: "no search index attached: the result cannot be indexed here".to_string(),
            })?;
            if text.trim().is_empty() {
                return Err(BackendError::CapabilityFailed {
                    capability: soryn_ai::VISION_OCR_CAPABILITY.to_string(),
                    message: "no text to index".to_string(),
                });
            }
            // An OCR result is not a file on disk — the doc id says so
            // honestly (`ocr://`), the text itself is what is indexed.
            // `add_document` lands it in the same service every search
            // reads; the debounce window applies to the watch pipeline,
            // and a direct add is visible on the next query.
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default();
            let doc_id = format!("ocr://{stamp}");
            search.add_document(&doc_id, &text);
            Ok(doc_id)
        })
    }

    fn save_ocr_note(&self, text: String, source: String) -> BackendFuture<String> {
        let search = self.search.clone();
        Box::pin(async move {
            let search = search.ok_or_else(|| BackendError::Unavailable {
                reason: "no search index attached: the note cannot be saved here".to_string(),
            })?;
            if text.trim().is_empty() {
                return Err(BackendError::CapabilityFailed {
                    capability: soryn_ai::VISION_OCR_CAPABILITY.to_string(),
                    message: "no text to save".to_string(),
                });
            }
            // The note lands under the index's data directory (the
            // same place the vision notes live) so it survives and
            // re-indexes with the corpus; a save failure fails typed,
            // never a silent half-write.
            let notes_dir = soryn_ai::SearchService::default_data_dir().join("notes");
            std::fs::create_dir_all(&notes_dir).map_err(|error| {
                BackendError::CapabilityFailed {
                    capability: soryn_ai::VISION_OCR_CAPABILITY.to_string(),
                    message: format!("creating notes directory failed: {error}"),
                }
            })?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let note_path = notes_dir.join(format!("ocr-{stamp}.md"));
            let note = crate::view::ocr::ocr_note_markdown(&text, &source);
            std::fs::write(&note_path, note).map_err(|error| BackendError::CapabilityFailed {
                capability: soryn_ai::VISION_OCR_CAPABILITY.to_string(),
                message: format!("writing the note failed: {error}"),
            })?;
            let display = note_path.display().to_string();
            search.add_document(&display, &text);
            Ok(display)
        })
    }

    /// D4.3: streaming file transcription — the chat_streaming
    /// pattern with the transcribe capability: denials surface before
    /// any chunk, the poll-based CapabilityStream is adapted into a
    /// futures Stream so iced's Task::run can consume it, and the
    /// adapter owning the stream is the structural cancellation path
    /// (dropping it drops the producer future mid-await).
    fn transcribe_file_streaming(
        &self,
        path: String,
    ) -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            let mut stream = registry
                .invoke_streaming(
                    soryn_ai::TRANSCRIBE_FILE_CAPABILITY,
                    &principal,
                    json!({ "path": path }),
                )
                .await
                .map_err(Self::map_core_error)?;
            Ok(futures::stream::poll_fn(move |cx| {
                stream
                    .poll_next(cx)
                    .map(|event| event.map(Ok::<_, BackendError>))
            })
            .boxed())
        })
    }

    /// D4.3: persist the transcript as a searchable note — the exact
    /// save_vision_exchange contract (D4.2's): the note lands under
    /// the index's data directory, the write fails typed (never a
    /// silent half-write), and the indexed body is what the user saw.
    fn save_transcript(
        &self,
        source_path: String,
        transcript_text: String,
        segments_json: String,
    ) -> BackendFuture<String> {
        let search = self.search.clone();
        Box::pin(async move {
            let search = search.ok_or_else(|| BackendError::Unavailable {
                reason: "no search index attached: the transcript cannot be saved here".to_string(),
            })?;
            let notes_dir = soryn_ai::SearchService::default_data_dir().join("notes");
            std::fs::create_dir_all(&notes_dir).map_err(|error| {
                BackendError::CapabilityFailed {
                    capability: soryn_ai::TRANSCRIBE_FILE_CAPABILITY.to_string(),
                    message: format!("creating notes directory failed: {error}"),
                }
            })?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let note_path = notes_dir.join(format!("transcript-{stamp}.md"));
            let note = crate::view::transcribe::transcript_note_markdown(
                &source_path,
                &transcript_text,
                &segments_json,
            );
            std::fs::write(&note_path, note).map_err(|error| BackendError::CapabilityFailed {
                capability: soryn_ai::TRANSCRIBE_FILE_CAPABILITY.to_string(),
                message: format!("writing the transcript note failed: {error}"),
            })?;
            let display = note_path.display().to_string();
            search.add_document(&display, &transcript_text);
            Ok(display)
        })
    }

    fn submit_intent(
        &self,
        text: String,
        principal: Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport> {
        // Everything the future touches is owned: clone the executor
        // handle, own the intent and principal inside the block.
        let executor = Arc::clone(&self.executor);
        Box::pin(async move {
            let intent = Intent::new(text);
            executor
                .execute(&intent, &principal)
                .await
                .map_err(Self::map_core_error)
        })
    }

    fn preview_intent(
        &self,
        text: String,
        payload: Value,
        principal: Principal,
    ) -> BackendFuture<PlanPreviewSnapshot> {
        self.preview_intent_impl(text, payload, principal)
    }

    fn execute_plan(
        &self,
        steps: Vec<soryn_core::PlanStep>,
        principal: Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport> {
        self.execute_plan_impl(steps, principal)
    }

    fn catalog(&self) -> BackendFuture<Vec<soryn_core::CapabilityMetadata>> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move { Ok(registry.list().await) })
    }

    fn palette_state(&self) -> BackendFuture<Vec<PaletteCapabilityState>> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            let catalog = registry.list().await;
            let permissions_guard = registry.permissions();
            let permissions = permissions_guard
                .read()
                .expect("permission store mutex poisoned");
            let entitlements = registry.current_entitlements();
            let policy = registry.current_policy();
            let user_policy = registry.current_user_policy();
            Ok(catalog
                .iter()
                .map(|metadata| PaletteCapabilityState {
                    id: metadata.name.clone(),
                    description: metadata.description.clone(),
                    state: permission_state_for(
                        metadata,
                        &principal,
                        &permissions,
                        &entitlements,
                        policy.as_ref(),
                        user_policy.as_ref(),
                    ),
                    // D4.5: the row's parameter prompt, straight off the
                    // catalog card's schema — the palette never invents
                    // a parameter the card does not declare.
                    parameters: parameter_prompt(metadata),
                })
                .collect())
        })
    }

    fn invoke_capability(&self, name: String, input: Value) -> BackendFuture<Value> {
        self.invoke_by_name(name, input)
    }

    fn permission_grants(&self) -> BackendFuture<Vec<super::PermissionGrantRow>> {
        let this = self.clone();
        Box::pin(async move { this.permission_grant_rows().await })
    }

    fn permission_prompt_approve(
        &self,
        subject: String,
    ) -> BackendFuture<Vec<super::PermissionGrantRow>> {
        let this = self.clone();
        Box::pin(async move { this.permission_prompt_approve(subject).await })
    }

    fn permission_grant_revoke(
        &self,
        subject: String,
    ) -> BackendFuture<Vec<super::PermissionGrantRow>> {
        let this = self.clone();
        Box::pin(async move { this.permission_grant_revoke(subject).await })
    }

    fn apply_theme(&self, theme: String) -> BackendFuture<String> {
        self.apply_theme(theme)
    }

    fn restore_theme(&self) -> BackendFuture<Option<String>> {
        self.restore_theme()
    }

    fn settings_snapshot(&self) -> BackendFuture<crate::view::settings::SettingsSnapshot> {
        self.settings_snapshot()
    }

    fn set_usage_recording(&self, enabled: bool) -> BackendFuture<()> {
        self.set_usage_recording(enabled)
    }

    fn complete_first_run(&self) -> BackendFuture<()> {
        CoreBackend::complete_first_run(self)
    }

    fn set_quick_action_pins(&self, pins: Vec<String>) -> BackendFuture<()> {
        self.set_quick_action_pins(pins)
    }

    fn privacy_snapshot(&self) -> BackendFuture<Vec<crate::view::settings::PrivacyRowSnapshot>> {
        CoreBackend::privacy_snapshot(self)
    }

    fn privacy_clear(&self, surface: String) -> BackendFuture<String> {
        CoreBackend::privacy_clear(self, surface)
    }

    fn export_settings(&self) -> BackendFuture<Vec<u8>> {
        self.export_settings()
    }

    fn import_settings(&self, bytes: Vec<u8>) -> BackendFuture<String> {
        self.import_settings(bytes)
    }

    fn export_saved_searches(&self) -> BackendFuture<Vec<u8>> {
        self.export_saved_searches()
    }

    fn import_saved_searches(&self, bytes: Vec<u8>) -> BackendFuture<String> {
        self.import_saved_searches(bytes)
    }

    fn add_folder(
        &self,
        path: String,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Self::add_folder(self, path)
    }

    fn remove_folder(
        &self,
        path: String,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Self::remove_folder(self, path)
    }

    fn set_folder_paused(
        &self,
        path: String,
        paused: bool,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>> {
        Self::set_folder_paused(self, path, paused)
    }

    fn set_capability_policy(
        &self,
        capability: String,
        effect: soryn_core::PolicyEffect,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>> {
        Self::set_capability_policy(self, capability, effect)
    }

    fn remove_capability_policy(
        &self,
        capability: String,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>> {
        Self::remove_capability_policy(self, capability)
    }

    fn approve_capability_ask(&self, capability: String) -> BackendFuture<()> {
        Self::approve_capability_ask(self, capability)
    }

    fn automations_list(&self) -> BackendFuture<Vec<Automation>> {
        Self::automations_list(self)
    }

    fn automation_save(&self, automation: Automation) -> BackendFuture<()> {
        Self::automation_save(self, automation)
    }

    fn automation_dry_run(&self, automation: Automation) -> BackendFuture<AutomationDryRun> {
        Self::automation_dry_run(self, automation)
    }

    fn index_health(&self) -> BackendFuture<crate::view::settings::IndexHealthSnapshot> {
        let invocation = self.invoke_typed(soryn_ai::INDEX_HEALTH_CAPABILITY, json!({}));
        Box::pin(async move {
            let payload = invocation.await?;
            parse_index_health(payload)
        })
    }

    fn index_reindex(
        &self,
    ) -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            // Denials surface before any progress event — the same
            // typed errors the one-shot path raises (the chat_streaming
            // pattern, D1.4).
            let mut stream = registry
                .invoke_streaming(soryn_ai::INDEX_REINDEX_CAPABILITY, &principal, json!({}))
                .await
                .map_err(Self::map_core_error)?;
            // Same poll-based adapter as chat: dropping the returned
            // stream drops the CapabilityStream, whose producer future
            // dies at the next document boundary — the reindex
            // engine's own cancellation rule, not a second one.
            Ok(futures::stream::poll_fn(move |cx| {
                stream.poll_next(cx).map(|event| {
                    event.map(|event| {
                        // Failed is a terminal event, not a transport
                        // error — the shell renders it from the event.
                        Ok::<_, BackendError>(event)
                    })
                })
            })
            .boxed())
        })
    }

    fn tier_state(&self) -> BackendFuture<TierStateSnapshot> {
        // Both reads are cheap shared-state snapshots: the registry's
        // entitlement handle (installed once at assembly, D6.2) and the
        // settings store's resolved tier (D6.1, `SORYN_TIER` applied).
        // No license re-evaluation happens here — enforcement state is
        // fixed at assembly; the panel only displays it.
        let registry = Arc::clone(&self.registry);
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let entitlements = registry.current_entitlements();
            let settings_tier = settings.get().await.tier();
            Ok(TierStateSnapshot {
                entitlements,
                settings_tier,
            })
        })
    }

    fn open_checkout(&self) -> BackendFuture<soryn_core::CheckoutOutcome> {
        // The URL is configuration: the settings store's `checkout_url`,
        // overridden by `SORYN_CHECKOUT_URL` (CI). Resolved and validated
        // per press — the owner can flip sandbox/production mid-session
        // without a restart. The app itself makes no connection; the OS
        // browser launcher is the only network touch.
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let settings_value = settings.get().await.checkout_url().map(str::to_string);
            let env_value = std::env::var(soryn_core::CHECKOUT_URL_ENV).ok();
            match soryn_core::resolve_checkout_url(settings_value.as_deref(), env_value.as_deref())
            {
                Ok(url) => match soryn_core::open_checkout(&url) {
                    Ok(()) => Ok(soryn_core::CheckoutOutcome::Opened),
                    Err(e) => Ok(soryn_core::CheckoutOutcome::Failed(e)),
                },
                Err(e) => Ok(soryn_core::CheckoutOutcome::Failed(e)),
            }
        })
    }

    fn import_license(&self, bytes: Vec<u8>) -> BackendFuture<soryn_core::ImportOutcome> {
        // Validate first, write second (the checkout module's rule): a
        // rejected license never replaces the installed one. On success
        // the install's enforcement state is re-evaluated from the new
        // file — the same evaluation the D6.2 assembly ran at startup —
        // and the settings tier follows it, so the flip survives a
        // restart. The pubkey is the deploy-time configuration the
        // assembly used; without it no license can verify and the
        // import is refused up front.
        let registry = Arc::clone(&self.registry);
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let pubkey = std::env::var(soryn_core::config_path::LICENSE_PUBKEY_ENV).ok();
            let destination = soryn_core::LicenseDestination::Default;
            let outcome = soryn_core::import_license_bytes(
                &bytes,
                pubkey.as_deref(),
                &destination,
                now_unix(),
            );

            if matches!(outcome, soryn_core::ImportOutcome::Installed { .. }) {
                // Re-evaluate from disk (not from the imported bytes) so
                // enforcement and any later restart see exactly the same
                // state.
                let license_path = destination.path();
                let state =
                    soryn_core::tier_after_import(pubkey.as_deref(), &license_path, now_unix());
                soryn_core::install_entitlements(
                    &registry,
                    soryn_core::Entitlements::from_license_state(&state),
                );
                let tier = if state.is_pro() {
                    soryn_core::Tier::Pro
                } else {
                    soryn_core::Tier::Free
                };
                if let Err(e) = settings.update(|s| s.set_tier(tier)).await {
                    eprintln!(
                        "soryn-ui: license installed but the settings tier could not be \
                         persisted: {e}; enforcement is live, the display tier may revert on restart"
                    );
                }
            }
            Ok(outcome)
        })
    }

    fn plugin_catalog(&self) -> BackendFuture<PluginCatalogSnapshot> {
        // The catalog read is the product's one documented network
        // touch. URL: settings `catalog_url`, overridden by
        // `SORYN_CATALOG_URL` (the same resolution the tests pin).
        // Verification uses the deploy-time publisher key — the same
        // one licenses verify against; without it the app cannot
        // vouch for a catalog, and that is a typed failure, not an
        // unverified listing.
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let settings_value = settings.get().await.catalog_url().map(str::to_string);
            let Some(url) = soryn_plugins::catalog_url(settings_value.as_deref()) else {
                // Zero-config is the honest empty state: the panel
                // says "no catalog configured", nothing is fetched.
                return Ok(PluginCatalogSnapshot {
                    entries: Vec::new(),
                    installed: Vec::new(),
                    url: None,
                });
            };
            let pubkey = std::env::var(soryn_core::config_path::LICENSE_PUBKEY_ENV)
                .ok()
                .ok_or_else(|| BackendError::Unavailable {
                    reason: "no plugin publisher key configured (SORYN_LICENSE_PUBKEY); \
                            the catalog cannot be verified, so it is not shown"
                        .to_string(),
                })?;
            // iced's executor polls backend futures outside any tokio
            // runtime, so spawn_blocking panics here. The catalog work
            // is small local file reads — run it inline, matching
            // every other bridge method.
            let snapshot = (move || {
                let trust = soryn_plugins::trust_store_for(&pubkey, "soryn-first-party")?;
                let fetcher = soryn_plugins::fetcher_for_url(&url)?;
                let manifest =
                    soryn_plugins::fetch_verified_catalog(&url, fetcher.as_ref(), &trust)?;
                let installed =
                    soryn_plugins::read_installed(&soryn_plugins::default_plugin_dir())?;
                Ok::<_, soryn_plugins::PluginError>(PluginCatalogSnapshot {
                    entries: manifest.plugins,
                    installed,
                    url: Some(url),
                })
            })()
            .map_err(plugin_error)?;
            Ok(snapshot)
        })
    }

    fn plugin_catalog_install(&self, name: String) -> BackendFuture<PluginInstallOutcome> {
        // The manifest is re-verified at press time: the panel's copy
        // could be stale, and a stale listing must not be an install
        // oracle. Then the four-gate install path — name, digest,
        // publisher signature, identity — runs before anything writes.
        let settings = Arc::clone(&self.settings);
        Box::pin(async move {
            let settings_value = settings.get().await.catalog_url().map(str::to_string);
            let Some(url) = soryn_plugins::catalog_url(settings_value.as_deref()) else {
                return Err(BackendError::Unavailable {
                    reason: "no catalog URL configured — nothing to install from".to_string(),
                });
            };
            let pubkey = std::env::var(soryn_core::config_path::LICENSE_PUBKEY_ENV)
                .ok()
                .ok_or_else(|| BackendError::Unavailable {
                    reason: "no plugin publisher key configured (SORYN_LICENSE_PUBKEY); \
                            catalog packages cannot be verified"
                        .to_string(),
                })?;
            // Inline for the same reason as browse: no tokio runtime
            // context exists under iced's executor.
            let outcome = (move || {
                let trust = soryn_plugins::trust_store_for(&pubkey, "soryn-first-party")?;
                let fetcher = soryn_plugins::fetcher_for_url(&url)?;
                let manifest =
                    soryn_plugins::fetch_verified_catalog(&url, fetcher.as_ref(), &trust)?;
                let entry = manifest.entry(&name).ok_or_else(|| {
                    soryn_plugins::PluginError::Catalog(format!(
                        "catalog no longer lists '{name}' — refresh the panel"
                    ))
                })?;
                let (package, sig) =
                    soryn_plugins::fetch_entry_package(&url, entry, fetcher.as_ref())?;
                let installed = soryn_plugins::install_from_catalog(
                    entry,
                    &package,
                    Some(&sig),
                    &trust,
                    &soryn_plugins::default_plugin_dir(),
                    now_unix(),
                )?;
                let version = installed.manifest.version.clone();
                if installed.updated {
                    Ok(PluginInstallOutcome::Updated { name, version })
                } else {
                    Ok(PluginInstallOutcome::Installed { name, version })
                }
            })()
            .map_err(plugin_error)?;
            Ok(outcome)
        })
    }
}

/// Unix seconds now — the injected-clock contract's caller side. The
/// import path is the one place wall-clock time is read: import is a
/// user action, not a test.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Stage 9 (D9.2): the one honest line about what a verified import
/// moved. Counts only — flags, preferences, URLs, theme, saved
/// searches — never a tier (the import re-excludes it), never content
/// invented from the payload.
fn settings_import_summary(settings: &soryn_core::Settings) -> String {
    let mut parts: Vec<String> = Vec::new();
    if settings.flag_count() > 0 {
        parts.push(format!("{} flag(s)", settings.flag_count()));
    }
    if settings.preference_count() > 0 {
        parts.push(format!("{} preference(s)", settings.preference_count()));
    }
    if settings.checkout_url().is_some() {
        parts.push("checkout URL".to_string());
    }
    if settings.catalog_url().is_some() {
        parts.push("catalog URL".to_string());
    }
    if settings.theme().is_some() {
        parts.push("theme".to_string());
    }
    if !settings.saved_searches().is_empty() {
        parts.push(format!(
            "{} saved search(es)",
            settings.saved_searches().len()
        ));
    }
    if parts.is_empty() {
        "settings imported · nothing user-configured moved".to_string()
    } else {
        format!("settings imported · {}", parts.join(", "))
    }
}

/// D5.5: the one honest line about what a verified snippet import
/// moved — the counts of searches and folders, never their contents.
fn saved_search_import_summary(
    snippet: &soryn_core::search_transfer::SavedSearchSnippet,
) -> String {
    if snippet.searches.is_empty() && snippet.folders.is_empty() {
        "saved searches imported · nothing to move (empty snippet)".to_string()
    } else {
        format!(
            "saved searches imported · {} search(s), {} folder(s)",
            snippet.searches.len(),
            snippet.folders.len()
        )
    }
}

/// Map a plugin-crate error onto the shell's typed backend taxonomy.
/// CapabilityFailed preserves the full typed message (digest mismatch,
/// wrong signer, unsigned, identity mismatch — each names its gate)
/// instead of stringly-flattening into Unavailable.
fn plugin_error(err: soryn_plugins::PluginError) -> BackendError {
    BackendError::CapabilityFailed {
        capability: "plugin.catalog".to_string(),
        message: err.to_string(),
    }
}

/// What one shell assembly holds: the registry (with every owning crate's
/// capabilities registered) and the live scene state behind
/// `scene.preset.apply` (D4.2) — the frame loop and the capability share
/// the same model, so an applied preset is what the next frame renders.
pub struct ShellAssembly {
    pub registry: Arc<soryn_core::CapabilityRegistry>,
    pub scene: Arc<ScenePresetState>,
    /// The shell's planner (D1.1): the local-LLM planner when the build
    /// and configuration allow, the deterministic fallback otherwise.
    /// Callers hand it to `CoreBackend::new` beside the registry.
    pub planner: Arc<dyn soryn_core::Planner>,
    /// The settings store the assembly opened — the SAME instance the
    /// `folders.manage` capability was registered against (D2.3), so a
    /// folder add through the capability is visible to the backend's
    /// settings snapshot with no second in-memory copy to drift.
    pub settings: Arc<soryn_core::SettingsStore>,
    /// The search index the assembly registered `search.query` and
    /// `vision.ask` against (D4.1) — the backend's save path indexes a
    /// saved vision exchange into this same service, one instance, no
    /// drift.
    pub search: Arc<soryn_ai::SearchService>,
    /// The knowledge-notes store (D5.3), opened beside the index in the
    /// same data directory and registered as `notes.manage` against the
    /// assembly's registry. The backend's export/import paths read it
    /// through the same instance the capability drives.
    pub notes: Arc<soryn_ai::NoteStore>,
}

/// Stage-1 registry: the owning crates' capabilities assembled for the
/// shell. `search.query` is soryn-ai's real hybrid search (registered by
/// soryn-ai — the stage-0 UI stub is gone); the kernel capabilities are
/// registered by soryn-native. `chat.respond` remains a stage-0 stub,
/// flagged: the real chat is model-gated, out of scope for stage 1.
/// Registry-only — callers that also need the settings store (main) use
/// [`stage1_assembly`].
pub fn stage1_registry(
    search_service: Arc<soryn_ai::SearchService>,
) -> Arc<soryn_core::CapabilityRegistry> {
    stage1_assembly(search_service).registry
}

/// Stage-1 assembly: the registry plus the settings store it opened —
/// the shell's composition root builds the backend over both, so the
/// folders capability and the settings surface share one store (D2.3).
pub fn stage1_assembly(search_service: Arc<soryn_ai::SearchService>) -> ShellAssembly {
    let settings = Arc::new(
        soryn_core::SettingsStore::open().expect("soryn.toml [settings] section must parse"),
    );
    assemble_shell(
        search_service,
        Arc::clone(&settings),
        AuroraScene::default_scene(),
    )
}

/// The shell's planner (D1.1): the local-LLM planner when the build has
/// the Candle stack and a planner/chat model directory is configured
/// (`models.planner` / `models.chat` in soryn.toml, or their env
/// overrides — one model stack serves both roles); the deterministic
/// fallback otherwise (zero-config default, never an error). Both paths
/// validate every step against the catalog before anything executes.
fn shell_planner_from_dirs(dirs: &soryn_ai::ModelDirs) -> Arc<dyn soryn_core::Planner> {
    // Forward to soryn-ai's selection: its `planner` feature (implied
    // by `chat`) compiles the LLM path; without it this collapses to
    // the fallback — cfg on the UI crate's own feature name, which is
    // the one rustc knows here.
    #[cfg(feature = "planner")]
    if let Some(planner) = soryn_ai::CandlePlanner::from_dirs(dirs) {
        return planner;
    }
    let _ = dirs;
    Arc::new(soryn_core::FallbackPlanner)
}

/// Planner selection off the process config path — the entry points
/// that build the backend beside (not inside) `assemble_shell` use
/// this so every construction site resolves one contract the same way.
pub fn shell_planner_from_config() -> Arc<dyn soryn_core::Planner> {
    // An unparsable soryn.toml is a startup failure naming the path —
    // the same contract `assemble_shell` enforces for the capabilities.
    let dirs = soryn_ai::ModelDirs::load().expect("soryn.toml [models] section must parse");
    shell_planner_from_dirs(&dirs)
}

/// Assemble the shell over a specific scene model — the headless session
/// builds the scene its frame loop will pump; tests build their own.
/// The settings store is passed in (not opened here) so the composition
/// root hands the SAME instance to `CoreBackend::with_settings` — the
/// folders capability (D2.3) and the settings surface share one store.
pub fn assemble_shell(
    search_service: Arc<soryn_ai::SearchService>,
    settings: Arc<soryn_core::SettingsStore>,
    scene: AuroraScene,
) -> ShellAssembly {
    assemble_shell_with_lab(
        search_service,
        settings,
        scene,
        soryn_lab::lab_backend_from_env(),
    )
}

/// D5.4: [`assemble_shell`] with the lab backend chosen by the caller —
/// the headless session pins the reference/mock backend so the
/// analytics loop is exercisable without a sidecar process; the
/// production assembly keeps env-based selection.
pub fn assemble_shell_with_lab(
    search_service: Arc<soryn_ai::SearchService>,
    settings: Arc<soryn_core::SettingsStore>,
    scene: AuroraScene,
    lab_backend: Arc<dyn soryn_lab::LabBackend>,
) -> ShellAssembly {
    let scene_state = Arc::new(ScenePresetState::new(scene));
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    // A handle for the folder-scope registration at the end of the
    // assembly — `search_service` moves into the search capability
    // registration first.
    let folder_service = Arc::clone(&search_service);
    // D4.1: the ask-about-image capability grounds over the same index;
    // the assembly hands the service to the backend too (save path).
    let vision_service = Arc::clone(&search_service);
    let assembly_search = Arc::clone(&search_service);
    // D5.3: the notes capability and the backend's export/import paths
    // all drive the same index instance.
    let notes_service = Arc::clone(&search_service);
    let shell = soryn_core::Scope::new(SHELL_SCOPE);

    // D5.3: the knowledge-notes store, opened beside the index in the
    // same data directory. A corrupt notes file degrades typed (logged
    // reason, empty store, the file left in place) — never a failed
    // launch. Every restored note is indexed into the search service
    // so notes are searchable from the first frame.
    let notes_store =
        soryn_ai::NoteStore::open_at(soryn_ai::SearchService::default_data_dir().as_path());
    if let soryn_ai::NotesLoad::Rebuilt { reason } = &notes_store.1 {
        tracing::warn!(%reason, "knowledge notes rebuilt — the notes file was unusable");
    }
    notes_store.0.index_all(&search_service);

    // Owning-crate registrations (stage-1 locked decision): the UI bridge
    // only assembles, it never defines another crate's capabilities.
    soryn_ai::register_search_capability(&registry, Arc::clone(&search_service), shell)
        .expect("search.query must register");
    soryn_native::register_kernel_capabilities(&registry)
        .expect("kernel capabilities must register");

    // D2.4: index health and the full reindex — the index's own
    // maintenance surface, each behind its own capability scope (the
    // D1.5 rule: per-capability policy). The health read is total; the
    // reindex's corpus enumeration comes from the indexed-folder store
    // (D2.3 substrate, not landed on this branch), so the shell's plan
    // degrades typed — the capability, its gate, its streaming
    // transport and its cancellation contract are all real, and the
    // plan slot fills the moment a source store lands.
    soryn_ai::register_index_health_capability(
        &registry,
        Arc::clone(&search_service),
        soryn_core::Scope::new(soryn_ai::INDEX_HEALTH_CAPABILITY),
    )
    .expect("index.health must register");
    soryn_ai::register_index_reindex_capability(
        &registry,
        Arc::clone(&search_service),
        soryn_core::Scope::new(soryn_ai::INDEX_REINDEX_CAPABILITY),
        || async {
            Err(soryn_ai::AiError::InvalidInput(
                "no indexed-folder source is configured yet — folder scope management (D2.3) provides the reindex corpus".to_owned(),
            ))
        },
    )
    .expect("index.reindex must register");

    // Stage-2 model-backed capabilities (D5): transcription and vision
    // follow the same owning-crate registration pattern. Without a
    // configured model directory they register behind the unavailable
    // stub — the catalog is identical either way (degradation is the
    // design); each capability requires its own scope, granted through
    // the approval flow like the kernel scopes. Model directories
    // resolve once for all AI capabilities (D5.4): the `soryn.toml`
    // `[models]` table, overridden per kind by the `SORYN_*_MODEL_DIR`
    // env vars (CI). A config file that fails to parse is a startup
    // failure naming the path — never a silently ignored config.
    let model_dirs = soryn_ai::ModelDirs::load().expect("soryn.toml [models] section must parse");
    soryn_ai::register_transcribe_capability(
        &registry,
        soryn_ai::transcription_backend_from_dirs(&model_dirs),
        soryn_core::Scope::new(soryn_ai::TRANSCRIBE_CAPABILITY),
    )
    .expect("transcribe.audio must register");
    // D4.3: file-path transcription — the transcribe surface's entry.
    // Same backend, same degradation contract: without model files the
    // capability registers and answers typed (catalog identical).
    soryn_ai::register_transcribe_file_capability(
        &registry,
        soryn_ai::transcription_backend_from_dirs(&model_dirs),
        soryn_core::Scope::new(soryn_ai::TRANSCRIBE_FILE_CAPABILITY),
    )
    .expect("transcribe.file must register");
    soryn_ai::register_vision_embed_capability(
        &registry,
        soryn_ai::vision_embedding_backend_from_dirs(&model_dirs),
        soryn_core::Scope::new(soryn_ai::VISION_EMBED_CAPABILITY),
    )
    .expect("vision.embed_image must register");
    soryn_ai::register_vision_ocr_capability(
        &registry,
        soryn_ai::ocr_backend_from_dirs(&model_dirs),
        soryn_core::Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
    )
    .expect("vision.extract_text must register");

    // Stage-2 lab capabilities (D4/D6): the three analytics pipelines are
    // plannable shell work, each gated by its own `lab.*` scope granted
    // through the approval flow. Without a configured sidecar
    // (`SORYN_LAB_ENDPOINT`) they register behind the unavailable stub —
    // the catalog is identical either way; a call degrades into a typed
    // `lab.unavailable:` failure, never a panic (degradation is the
    // design). The caller-chosen backend (D5.4's explicit-lab variant)
    // replaces the env selection.
    soryn_lab::register_lab_capabilities(&registry, lab_backend)
        .expect("lab capabilities must register");

    // Stage 4 (D4.2): the scene preset capability — the renderer's one
    // registry surface. Scope-gated like every other owning-crate
    // capability; the live scene state is shared with the frame loop.
    crate::backend::scene_bridge::register_scene_preset_capability(
        &registry,
        Arc::clone(&scene_state),
    )
    .expect("scene.preset.apply must register");

    // Stage-3 fs-event capabilities (D1): watch rules, event query, and
    // the delivery pump, behind the env-selected source
    // (`SORYN_FS_SOURCE`; the unavailable stub when nothing is configured
    // — the catalog is identical either way). The pump only delivers when
    // a real source is configured; spawning is best-effort at assembly
    // time (no runtime here means no events can flow yet — the pump crate
    // records the gap; a runtime host owns delivery).
    let fs_events = soryn_fsevents::register_fs_event_capabilities(
        &registry,
        soryn_fsevents::fs_event_source_from_env(),
    )
    .expect("fs event capabilities must register");
    fs_events.spawn_pump(Arc::clone(&registry));

    // D6.2: the entitlement check's source — evaluate the install's
    // license once at assembly (blocking file read, off the async path)
    // and install the result on the registry. License validates → Pro;
    // every failure mode → free with its reason. With no deploy-time
    // public key configured (`SORYN_LICENSE_PUBKEY`) the install is
    // free — the zero-config state. A configured key that does not
    // parse is a startup error naming the problem (the D5.4 config
    // precedent), never a silent degradation of a paying install.
    let entitlements = soryn_core::entitlement::evaluate_install_from_env()
        .expect("SORYN_LICENSE_PUBKEY must parse as hex Ed25519 when set");
    soryn_core::install_entitlements(&registry, entitlements);

    // D8.2: the admin policy's source — evaluate the machine-local
    // policy file once at assembly (blocking file read, off the async
    // path) and install the result on the registry. Signed and unexpired
    // → enforced at invoke, ahead of the scope and tier checks; absent,
    // forged, or expired → nothing enforced, reason logged. Policy is
    // never an error path: an unenforceable policy must not take the
    // machine down (the no-lockout rule), and the permission model
    // alone governs the unmanaged state.
    let policy_state = soryn_core::policy::evaluate_policy_from_env();
    let enforced_policy = match policy_state {
        soryn_core::policy::PolicyState::Active(enforced) => Some(enforced),
        // The unmanaged state: the permission model alone governs this
        // machine. The unusable-policy cases already warned in soryn-core.
        soryn_core::policy::PolicyState::Inactive { .. } => None,
    };
    soryn_core::install_policy(&registry, enforced_policy);

    // 0.4 D6.2: the user's own capability policies — the settings
    // editor's entries — install beside the admin policy at boot, so
    // the first invocation already honors what the user authored on
    // this machine. Blocking store read, off the async path, same as
    // the admin policy evaluation above.
    {
        let settings_store =
            soryn_core::SettingsStore::open().expect("settings store opens for the shell assembly");
        let live = pollster::block_on(settings_store.get());
        let user_policy = soryn_core::UserPolicy::new(live.capability_policies().to_vec());
        soryn_core::install_user_policy(&registry, Some(user_policy));
    }

    // Chat (D5.2): the real Candle generation backend when the `chat`
    // feature is compiled and a chat model directory is configured
    // (`models.chat` in soryn.toml, or its env override — see the D5.4
    // resolution above); the unavailable stub otherwise (same
    // owning-crate pattern as the other model-backed capabilities).
    // D1.4: the capability registers its streaming handler — token
    // chunks over the D1.3 transport, the Final carrying the composed
    // reply — and the shell's chat pane consumes it; the one-shot
    // aggregation path stays as the fallback for non-streaming
    // callers. The shell surfaces the typed failure when no model is
    // configured — no canned answers. `SORYN_CHAT_DEMO=1` selects the
    // scripted demo backend ahead of model resolution (the env-selected
    // backend pattern): QA evidence and demos without a model, always
    // a deliberate act, never the default.
    let chat_backend: soryn_ai::SharedChatBackend =
        if std::env::var_os("SORYN_CHAT_DEMO").is_some_and(|v| v == "1") {
            Arc::new(soryn_ai::DemoChatBackend {
                pacing_ms: std::env::var("SORYN_CHAT_DEMO_PACING_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(120),
            })
        } else {
            soryn_ai::chat_backend_from_dirs(&model_dirs)
        };
    soryn_ai::register_chat_capability(
        &registry,
        Arc::clone(&chat_backend),
        soryn_core::Scope::new(CHAT_CAPABILITY),
    )
    .expect("chat.respond must register");

    // D4.1: vision.ask — ask-about-image, grounded on the image's own
    // OCR text plus the index's relevant documents, composed by the
    // same local chat model (one stack serves both). The OCR backend
    // is the same user-supplied-model PaddleOCR backend
    // `vision.extract_text` uses; without model files the capability
    // registers behind the unavailable stubs and degrades typed — the
    // catalog is identical either way.
    soryn_ai::register_vision_ask_capability(
        &registry,
        soryn_ai::ocr_backend_from_dirs(&model_dirs),
        Arc::clone(&chat_backend),
        vision_service,
        soryn_core::Scope::new(soryn_ai::VISION_ASK_CAPABILITY),
    )
    .expect("vision.ask must register");

    // D2.3: the folder-scope capability — add/remove/pause indexed
    // folders with the indexer-reported status — registered against
    // the assembly's settings store, the same instance the backend
    // renders from.
    soryn_ai::register_folders_capability(
        &registry,
        folder_service,
        Arc::clone(&settings),
        soryn_core::Scope::new(soryn_ai::FOLDERS_CAPABILITY),
    )
    .expect("folders.manage must register");

    // D5.3: the knowledge-notes capability — note CRUD, listing, and
    // move-following through the one registry gate, its own scope like
    // every other capability (the D1.5 lesson: never the shell scope).
    soryn_ai::register_notes_capability(
        &registry,
        notes_service,
        Arc::clone(&notes_store.0),
        soryn_core::Scope::new(soryn_ai::NOTES_CAPABILITY),
    )
    .expect("notes.manage must register");

    ShellAssembly {
        registry,
        scene: scene_state,
        planner: shell_planner_from_dirs(&model_dirs),
        settings,
        search: assembly_search,
        notes: notes_store.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::{CapabilityRegistry, FallbackPlanner, Principal, RegisteredCapability, Scope};

    /// A corpus-backed search service, so the tests exercise the real
    /// soryn-ai capability rather than an empty index.
    fn corpus_service() -> Arc<soryn_ai::SearchService> {
        let service = Arc::new(soryn_ai::SearchService::new());
        service.add_document(
            "~/scans/invoice-2024-002.pdf",
            "Invoice 2024-002 from Globex, total due 900",
        );
        service.add_document(
            "~/scans/invoice-2024-001.pdf",
            "Invoice 2024-001 from Acme Corp, total due 1500",
        );
        service
    }

    fn backend_with_service(service: Arc<soryn_ai::SearchService>) -> CoreBackend {
        let registry = stage1_registry(service);
        // D6.2: the model-backed capabilities are Pro-locked; these tests
        // exercise the no-model degradation contract, not the tier gate
        // (the tier boundary is soryn-core's registry test suite), so the
        // helper installs a Pro entitlement.
        soryn_core::install_entitlements(
            &registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-license".to_string(),
                expires_at: None,
            }),
        );
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        backend.grant_shell_scope();
        backend
    }

    fn backend() -> CoreBackend {
        backend_with_service(corpus_service())
    }

    #[test]
    fn search_resolves_through_soryn_ai() {
        let backend = backend();
        let response = pollster::block_on(backend.search(SearchRequest {
            query: "globex".to_string(),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(response.query, "globex");
        // Only the Globex invoice contains the term; BM25 is lexical,
        // no stemming.
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].path, "~/scans/invoice-2024-002.pdf");
    }

    #[test]
    fn notes_list_serves_the_library_and_search_ranks_note_ids() {
        let _index_dir = soryn_index_dir_guard();
        // ONE service, the way the real assembly builds it: the
        // notes' indexed text and the backend's notes_search share
        // the same instance search.query reads.
        let service = Arc::new(soryn_ai::SearchService::new());
        let mut backend = backend_with_service(Arc::clone(&service));
        backend.with_search(Arc::clone(&service));
        let (store, load) =
            soryn_ai::NoteStore::open_at(soryn_ai::SearchService::default_data_dir().as_path());
        assert_eq!(load, soryn_ai::NotesLoad::Absent);
        store
            .create(
                &service,
                Some("n1".into()),
                soryn_ai::NoteFields {
                    title: "Invoice follow-up".into(),
                    body: "check the total".into(),
                    tags: Vec::new(),
                    notebook: None,
                    anchor: soryn_ai::NoteAnchor::File {
                        path: "~/scans/invoice.pdf".into(),
                    },
                },
                1_700_000_000_000,
            )
            .expect("create");
        store
            .create(
                &service,
                Some("n2".into()),
                soryn_ai::NoteFields {
                    title: "Standup".into(),
                    body: "weekly notes".into(),
                    tags: Vec::new(),
                    notebook: None,
                    anchor: soryn_ai::NoteAnchor::Transcript {
                        path: "~/media/interview.wav".into(),
                        start_ms: Some(90_000),
                    },
                },
                1_700_000_001_000,
            )
            .expect("create other");
        backend.with_notes(store);

        // The list answers every note, metadata verbatim — anchor
        // kinds and labels mapped by the backend's one conversion.
        let summaries = pollster::block_on(backend.notes_list()).expect("notes list");
        assert_eq!(summaries.len(), 2);
        let n1 = summaries.iter().find(|s| s.id == "n1").expect("n1");
        assert_eq!(n1.title, "Invoice follow-up");
        assert_eq!(n1.anchor_kind, crate::view::notes::NoteAnchorKind::File);
        assert_eq!(n1.anchor_label, "~/scans/invoice.pdf");
        assert_eq!(n1.created_at_ms, 1_700_000_000_000);
        let n2 = summaries.iter().find(|s| s.id == "n2").expect("n2");
        assert_eq!(
            n2.anchor_kind,
            crate::view::notes::NoteAnchorKind::Transcript
        );
        assert_eq!(n2.anchor_label, "~/media/interview.wav");
        // D1.3: the offset travels structured — the decorated text is
        // render-time (`anchor_display`), the label stays editable.
        assert_eq!(n2.anchor_start_ms, Some(90_000));

        // The full-text search rides the same search.query gate the
        // pane drives, scoped to knowledge, mapped to note ids.
        let ranked =
            pollster::block_on(backend.notes_search("total".into())).expect("notes search");
        assert_eq!(ranked, vec!["n1".to_string()]);
    }

    #[test]
    fn notes_list_without_a_store_fails_typed() {
        let backend = backend();
        let error = pollster::block_on(backend.notes_list()).unwrap_err();
        assert!(
            matches!(error, BackendError::Unavailable { .. }),
            "a missing store is a typed unavailable, got: {error}"
        );
    }

    /// D1.2: the editor draft as the backend receives it — tags
    /// normalized by the view-model's `parse_tags`.
    fn editor_draft(title: &str, body: &str, tags: &str) -> crate::view::note_editor::NoteDraft {
        crate::view::note_editor::NoteDraft {
            title: title.to_string(),
            body: body.to_string(),
            tags: crate::view::note_editor::parse_tags(tags),
            anchor_kind: crate::view::notes::NoteAnchorKind::File,
            anchor_value: "~/scans/invoice.pdf".to_string(),
            anchor_start_ms: None,
        }
    }

    fn notes_backend() -> (CoreBackend, Arc<soryn_ai::NoteStore>) {
        let _index_dir = soryn_index_dir_guard();
        let service = Arc::new(soryn_ai::SearchService::new());
        let mut backend = backend_with_service(Arc::clone(&service));
        backend.with_search(Arc::clone(&service));
        let (store, load) =
            soryn_ai::NoteStore::open_at(soryn_ai::SearchService::default_data_dir().as_path());
        assert_eq!(load, soryn_ai::NotesLoad::Absent);
        backend.with_notes(store.clone());
        (backend, store)
    }

    /// D1.2 acceptance (golden, backend leg): the editor's typed
    /// content is byte-identical through create → store → summary →
    /// update — unicode, newlines, tabs, and the messy tag draft
    /// included; the tags come back exactly as `parse_tags`
    /// normalized them (the editor's and the store's normalizations
    /// are pinned identical).
    #[test]
    fn note_editor_round_trips_content_byte_identically_through_the_store() {
        const TITLE: &str = "Résumé — invoices 明细";
        const BODY: &str = "line one\n\nline three\t(tabbed) — ✓";
        const TAGS: &str = "  invoices , march , invoices , 明细 ";

        let (backend, _store) = notes_backend();

        // Create from the editor's draft: the summary is the exact
        // typed bytes.
        let created = pollster::block_on(backend.notes_create(editor_draft(TITLE, BODY, TAGS)))
            .expect("created");
        assert_eq!(created.title, TITLE);
        assert_eq!(created.body, BODY);
        assert_eq!(
            created.tags,
            crate::view::note_editor::parse_tags(TAGS),
            "the store's normalization and the editor's parse_tags agree"
        );

        // Save an edit on the fresh base: the round trip is again
        // byte-exact.
        let edited_body = format!("{BODY}\nappended — ✓");
        let saved = pollster::block_on(backend.notes_update(
            created.id.clone(),
            created.updated_at_ms,
            editor_draft(TITLE, &edited_body, TAGS),
        ))
        .expect("saved");
        match saved {
            NoteSaveOutcome::Saved(note) => {
                assert_eq!(note.body, edited_body);
                assert!(note.updated_at_ms >= created.updated_at_ms);
            }
            NoteSaveOutcome::Conflict(_) => panic!("a fresh base never conflicts"),
        }
    }

    /// D1.2: a stale base answers the typed conflict carrying the
    /// store's current copy and writes nothing; the overwrite re-based
    /// on the conflict's stamp lands.
    #[test]
    fn note_editor_conflict_is_typed_and_the_rebased_overwrite_lands() {
        let (backend, _store) = notes_backend();
        let created =
            pollster::block_on(backend.notes_create(editor_draft("t", "b", ""))).expect("created");

        // The store's copy moves under the editor (a scripted change
        // through the same backend).
        pollster::block_on(backend.notes_update(
            created.id.clone(),
            created.updated_at_ms,
            editor_draft("t", "theirs", ""),
        ))
        .expect("the scripted change landed");

        // The editor's now-stale save: a typed conflict with the
        // store's copy — never a silent overwrite.
        let stale = pollster::block_on(backend.notes_update(
            created.id.clone(),
            created.updated_at_ms,
            editor_draft("t", "mine", ""),
        ))
        .expect("the answer");
        match stale {
            NoteSaveOutcome::Conflict(ref theirs) => {
                assert_eq!(theirs.body, "theirs");
                assert!(theirs.updated_at_ms > created.updated_at_ms);
            }
            NoteSaveOutcome::Saved(_) => panic!("a stale base must not overwrite"),
        }

        // Keep mine, re-based on the conflict's stamp: it lands.
        let rebased = pollster::block_on(backend.notes_update(
            created.id.clone(),
            stale_conflict_stamp(&stale),
            editor_draft("t", "mine", ""),
        ))
        .expect("rebased save");
        assert!(matches!(rebased, NoteSaveOutcome::Saved(ref note) if note.body == "mine"));
    }

    fn stale_conflict_stamp(outcome: &NoteSaveOutcome) -> u64 {
        match outcome {
            NoteSaveOutcome::Conflict(theirs) | NoteSaveOutcome::Saved(theirs) => {
                theirs.updated_at_ms
            }
        }
    }

    /// D1.2 acceptance (delete & undo, backend leg): the delete hands
    /// back exactly what was deleted; the restore recreates the note
    /// verbatim — same id, anchor, and created stamp — and a second
    /// restore is a typed duplicate-id failure (the buffer survives
    /// in the view-model).
    #[test]
    fn note_editor_delete_returns_the_note_and_restore_recreates_it_verbatim() {
        let (backend, store) = notes_backend();
        let created = pollster::block_on(backend.notes_create(editor_draft(
            "Remember this",
            "A body worth keeping",
            " invoices , march ",
        )))
        .expect("created");

        let deleted =
            pollster::block_on(backend.notes_delete(created.id.clone())).expect("deleted");
        assert_eq!(deleted.id, created.id);
        assert_eq!(deleted.title, "Remember this");
        assert_eq!(deleted.body, "A body worth keeping");
        assert_eq!(
            deleted.tags,
            vec!["invoices".to_string(), "march".to_string()]
        );
        assert_eq!(deleted.created_at_ms, created.created_at_ms);
        assert_eq!(deleted.anchor_json["kind"], "file");
        assert!(store.get(&created.id).is_none(), "the note left the store");

        // The undo: verbatim.
        let restored =
            pollster::block_on(backend.notes_restore(deleted.clone())).expect("restored");
        assert_eq!(restored.id, created.id);
        assert_eq!(restored.title, deleted.title);
        assert_eq!(restored.body, deleted.body);
        assert_eq!(restored.tags, deleted.tags);
        assert_eq!(restored.created_at_ms, deleted.created_at_ms);
        assert_eq!(restored.anchor_label, "~/scans/invoice.pdf");

        // A second restore is the store's typed duplicate — the undo
        // buffer surviving is the view-model's job; the backend must
        // fail loudly, never silently no-op.
        let error = pollster::block_on(backend.notes_restore(deleted)).unwrap_err();
        assert!(
            matches!(error, BackendError::CapabilityFailed { .. }),
            "a duplicate restore is typed, got: {error}"
        );
    }

    /// D1.2: an edit of a note deleted underneath the editor is a
    /// typed failure naming the situation — never a silent loss of
    /// the draft.
    #[test]
    fn note_editor_update_of_a_missing_note_fails_typed() {
        let (backend, _store) = notes_backend();
        let error = pollster::block_on(backend.notes_update(
            "no-such-note".into(),
            0,
            editor_draft("t", "b", ""),
        ))
        .unwrap_err();
        assert!(
            matches!(error, BackendError::CapabilityFailed { .. }),
            "a missing note is typed, got: {error}"
        );
    }

    #[test]
    fn saving_a_vision_exchange_persists_a_note_and_indexes_it() {
        let _index_dir = soryn_index_dir_guard();
        // ONE service, the way the real assembly builds it: the
        // registry's search.query and the backend's save path share
        // the same instance, so a saved note is searchable.
        let service = Arc::new(soryn_ai::SearchService::new());
        service.add_document(
            "~/scans/invoice-2024-002.pdf",
            "Invoice 2024-002 from Globex, total due 900",
        );
        service.add_document(
            "~/scans/invoice-2024-001.pdf",
            "Invoice 2024-001 from Acme Corp, total due 1500",
        );
        let mut backend = backend_with_service(Arc::clone(&service));
        backend.with_search(Arc::clone(&service));

        let note_path = pollster::block_on(backend.save_vision_exchange(
            "what is the total due?".to_string(),
            "900".to_string(),
            vec!["~/scans/invoice-2024-002.pdf".to_string()],
            Some("~/pictures/receipt.png".to_string()),
        ))
        .expect("a save with an attached index");

        // The note exists on disk and carries the exchange.
        let note = std::fs::read_to_string(&note_path).expect("the saved note exists");
        assert!(note.contains("## Question"));
        assert!(note.contains("what is the total due?"));
        assert!(note.contains("## Answer"));
        assert!(note.contains("900"));

        // Saving persists, and persisting is searchable: the note is a
        // document in the SAME service `search.query` reads.
        let response = pollster::block_on(backend.search(SearchRequest {
            query: "total due".to_string(),
            ..Default::default()
        }))
        .unwrap();
        assert!(
            response.hits.iter().any(|hit| hit.path == note_path),
            "the saved note is searchable; hits: {:?}",
            response
                .hits
                .iter()
                .map(|h| h.path.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn saving_without_an_attached_index_fails_typed() {
        // The registry-only construction (no `with_search`) cannot
        // persist — the save degrades typed instead of silently
        // dropping the exchange.
        let backend = backend();
        let error = pollster::block_on(backend.save_vision_exchange(
            "q".to_string(),
            "a".to_string(),
            vec![],
            None,
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("no search index attached"),
            "typed degradation, got {error}"
        );
    }

    /// D4.3: the file-transcription stream degrades typed without a
    /// model — the stream opens (granted, tier met, file exists), the
    /// run fails inside it, and the failure arrives as one `Failed`
    /// event naming the reason: never a hang, never a transport
    /// error, never a canned transcript. The completion path (fixture
    /// clip, scripted backend, chunk-by-chunk progress, one-shot
    /// parity, cancellation) is the capability's own acceptance suite
    /// in soryn-ai, feature-gated where the decode lives.
    #[test]
    fn transcribe_file_degrades_typed_without_a_model() {
        let backend = backend();
        // A real file on disk: the capability judges existence before
        // the backend status, so the fixture must pass that gate.
        let clip = tempfile::tempdir().expect("clip tempdir");
        let clip_path = clip.path().join("fixture.wav");
        std::fs::write(&clip_path, b"not really audio").expect("fixture written");

        let stream =
            pollster::block_on(backend.transcribe_file_streaming(clip_path.display().to_string()))
                .expect("the stream opens");

        use futures::StreamExt;
        let mut stream = Box::pin(stream);
        let mut failures = Vec::new();
        while let Some(event) = pollster::block_on(stream.next()) {
            match event.expect("no transport error in this run") {
                StreamEvent::Failed { message } => failures.push(message),
                other => panic!("no chunk or final without a model, got {other:?}"),
            }
        }
        assert_eq!(failures.len(), 1, "one typed failure, then the stream ends");
        assert!(
            failures[0].contains("backend unavailable"),
            "the degradation names its reason: {}",
            failures[0]
        );
    }

    /// D4.3 AC (2): save persists the transcript as a note under the
    /// index's data directory and indexes it into the SAME service
    /// `search.query` reads — the D4.2 save contract, transcript-
    /// shaped (segments ride along).
    #[test]
    fn saving_a_transcript_persists_a_note_and_indexes_it() {
        let _index_dir = soryn_index_dir_guard();
        let service = Arc::new(soryn_ai::SearchService::new());
        let mut backend = backend_with_service(Arc::clone(&service));
        backend.with_search(Arc::clone(&service));

        let note_path = pollster::block_on(backend.save_transcript(
            "~/media/standup.wav".to_string(),
            "quarterly numbers are in the deck".to_string(),
            r#"[{"timestamp":"[0:00–0:30]","text":"quarterly numbers"}]"#.to_string(),
        ))
        .expect("a save with an attached index");

        let note = std::fs::read_to_string(&note_path).expect("the saved note exists");
        assert!(note.contains("## Source"));
        assert!(note.contains("~/media/standup.wav"));
        assert!(note.contains("## Segments"));
        assert!(note.contains("[0:00–0:30] quarterly numbers"));
        assert!(note.contains("## Transcript"));
        assert!(note.contains("quarterly numbers are in the deck"));

        let response = pollster::block_on(backend.search(SearchRequest {
            query: "quarterly".to_string(),
            ..Default::default()
        }))
        .unwrap();
        assert!(
            response.hits.iter().any(|hit| hit.path == note_path),
            "the saved transcript is searchable; hits: {:?}",
            response
                .hits
                .iter()
                .map(|h| h.path.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn saving_a_transcript_without_an_attached_index_fails_typed() {
        let backend = backend();
        let error = pollster::block_on(backend.save_transcript(
            "~/media/standup.wav".to_string(),
            "text".to_string(),
            "[]".to_string(),
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("no search index attached"),
            "typed degradation, got {error}"
        );
    }

    #[test]
    fn kernel_capabilities_are_in_the_shell_catalog() {
        let backend = backend();
        let catalog = pollster::block_on(backend.catalog()).unwrap();
        let names: Vec<&str> = catalog.iter().map(|c| c.name.as_str()).collect();
        for kernel in [
            soryn_native::SCAN_TOKENS_CAPABILITY,
            soryn_native::DOT_F32_CAPABILITY,
            soryn_native::CHUNK_HASH_CAPABILITY,
        ] {
            assert!(names.contains(&kernel), "{kernel} missing from catalog");
        }
    }

    #[test]
    fn chat_degrades_typed_without_a_model() {
        let backend = backend();
        // D5.2: the stage-0 stub is gone. Without a configured chat
        // model (never set in tests) the capability fails typed with
        // the backend's reason — never a canned reply.
        let error = pollster::block_on(backend.chat("summarize scans".to_string())).unwrap_err();
        match error {
            BackendError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, CHAT_CAPABILITY);
                assert!(message.contains("unavailable"), "{message}");
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    // ---- D1.5: chat's own scope, policy-deniable per-capability ----

    #[test]
    fn chat_requires_its_own_scope_not_the_shell_scope() {
        // D1.5: the registration seam. `chat.respond` no longer requires
        // `shell.ui` — a principal holding only the shell scope cannot
        // invoke chat, which is what makes a per-capability chat policy
        // and permission story possible at all.
        let registry = stage1_registry(corpus_service());
        // Pro entitlements (the `backend()` helper's shape): this test
        // exercises the scope gate, not the tier gate.
        soryn_core::install_entitlements(
            &registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-license".to_string(),
                expires_at: None,
            }),
        );
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell-only"),
        );
        backend.grant_shell_scope();
        let shell_only = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell-scope-only"),
        );
        // The shell-scope-only principal gets exactly the scopes the
        // shell grant carries minus chat — the pre-D1.5 grant shape.
        soryn_core::grant_scope(
            &registry,
            shell_only.principal().clone(),
            soryn_core::Scope::new(SHELL_SCOPE),
        );

        let error = pollster::block_on(shell_only.chat("hello".to_string())).unwrap_err();
        match error {
            BackendError::PermissionDenied { missing_scope } => {
                // The missing scope is chat's own, not the shell's.
                assert_eq!(missing_scope, CHAT_CAPABILITY, "{missing_scope}");
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
        // The full shell grant (chat scope included) goes through the
        // gate to the handler, which degrades typed without a model.
        let error = pollster::block_on(backend.chat("hello".to_string())).unwrap_err();
        assert!(
            matches!(error, BackendError::CapabilityFailed { .. }),
            "granted chat reaches the handler: {error:?}"
        );
    }

    #[test]
    fn chat_policy_denial_agrees_between_palette_and_chat() {
        // D1.5 AC: a deny policy on chat blocks invocation with the
        // typed denial surfaced in the palette (denied-by-policy state)
        // and in the chat pane (typed PolicyDenied error) — computed in
        // the registry's gate order, so the label predicts the gate.
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(&registry, free_entitlements());
        soryn_core::install_policy(
            &registry,
            Some(soryn_core::EnforcedPolicy::from_payload(
                soryn_core::PolicyPayload {
                    policy_id: "deny-chat".to_string(),
                    issued_at: 0,
                    expires_at: None,
                    rules: vec![soryn_core::PolicyRule {
                        capability: CHAT_CAPABILITY.to_string(),
                        principal: None,
                    }],
                },
            )),
        );
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        backend.grant_shell_scope();

        // Palette: chat renders denied-by-policy with the policy id.
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let chat = states
            .iter()
            .find(|s| s.id == CHAT_CAPABILITY)
            .expect("chat.respond in the palette snapshot");
        assert_eq!(
            chat.state,
            PermissionState::DeniedByPolicy {
                policy_id: "deny-chat".to_string()
            }
        );
        // The denial is per-capability: search is untouched.
        let search = states
            .iter()
            .find(|s| s.id == SEARCH_CAPABILITY)
            .expect("search.query in the palette snapshot");
        assert_ne!(
            search.state,
            PermissionState::DeniedByPolicy {
                policy_id: "deny-chat".to_string()
            }
        );

        // Chat pane: the same policy denies typed, rule quoted.
        let error = pollster::block_on(backend.chat("hello".to_string())).unwrap_err();
        match error {
            BackendError::PolicyDenied {
                capability,
                policy_id,
                rule,
            } => {
                assert_eq!(capability, CHAT_CAPABILITY);
                assert_eq!(policy_id, "deny-chat");
                assert!(rule.contains("any principal"), "{rule}");
            }
            other => panic!("expected PolicyDenied, got {other:?}"),
        }
    }

    #[test]
    fn user_policy_deny_agrees_between_palette_and_chat() {
        // 0.4 D6.2 AC: the user's own deny policy blocks invocation
        // with the typed denial surfaced in the palette
        // (denied-by-your-policy state, rule quoted) and in the chat
        // pane (typed CapabilityPolicyDenied) — the same registry gate
        // order as every other transport.
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(&registry, free_entitlements());
        soryn_core::install_user_policy(
            &registry,
            Some(soryn_core::UserPolicy::new(vec![
                soryn_core::CapabilityPolicyEntry {
                    capability: CHAT_CAPABILITY.to_string(),
                    effect: soryn_core::PolicyEffect::Deny,
                },
            ])),
        );
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        backend.grant_shell_scope();

        // Palette: chat renders denied-by-your-policy with the matched
        // rule; search, untouched by the policy, stays untouched.
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let chat = states
            .iter()
            .find(|s| s.id == CHAT_CAPABILITY)
            .expect("chat.respond in the palette snapshot");
        assert_eq!(
            chat.state,
            PermissionState::DeniedByUserPolicy {
                pattern: CHAT_CAPABILITY.to_string()
            }
        );
        let search = states
            .iter()
            .find(|s| s.id == SEARCH_CAPABILITY)
            .expect("search.query in the palette snapshot");
        assert_ne!(
            search.state,
            PermissionState::DeniedByUserPolicy {
                pattern: CHAT_CAPABILITY.to_string()
            }
        );

        // Chat pane: the same policy denies typed, rule quoted.
        let error = pollster::block_on(backend.chat("hello".to_string())).unwrap_err();
        match error {
            BackendError::CapabilityPolicyDenied {
                capability,
                pattern,
            } => {
                assert_eq!(capability, CHAT_CAPABILITY);
                assert_eq!(pattern, CHAT_CAPABILITY);
            }
            other => panic!("expected CapabilityPolicyDenied, got {other:?}"),
        }

        // The plain invoke transport (the palette's action path) is the
        // same gate — nothing second-guesses the policy.
        let error = pollster::block_on(backend.invoke_capability(
            CHAT_CAPABILITY.to_string(),
            serde_json::json!({ "messages": [] }),
        ))
        .unwrap_err();
        assert!(
            matches!(error, BackendError::CapabilityPolicyDenied { .. }),
            "the palette invoke path denies typed too: {error:?}"
        );
    }

    #[test]
    fn user_policy_ask_gates_until_session_approval() {
        // 0.4 D6.2 AC, the ask half: `ask` blocks typed, the session
        // approval (never persisted) lets the invocation through, and
        // the palette label flips to allowed-after-approval semantics.
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(&registry, free_entitlements());
        soryn_core::install_user_policy(
            &registry,
            Some(soryn_core::UserPolicy::new(vec![
                soryn_core::CapabilityPolicyEntry {
                    capability: SEARCH_CAPABILITY.to_string(),
                    effect: soryn_core::PolicyEffect::Ask,
                },
            ])),
        );
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        backend.grant_shell_scope();

        // Palette: chat asks.
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let search = states
            .iter()
            .find(|s| s.id == SEARCH_CAPABILITY)
            .expect("search.query in the palette snapshot");
        assert_eq!(search.state, PermissionState::AsksApproval);

        // Invocation refuses until the session approval exists.
        let error = pollster::block_on(backend.search(SearchRequest {
            query: "globex".to_string(),
            ..Default::default()
        }))
        .unwrap_err();
        assert!(
            matches!(error, BackendError::CapabilityPolicyAsk { .. }),
            "expected the typed ask denial: {error:?}"
        );

        // The approval surface's accept: session-scoped, un-persisted.
        pollster::block_on(backend.approve_capability_ask(SEARCH_CAPABILITY.to_string()))
            .expect("session approval succeeds");
        let response = pollster::block_on(backend.search(SearchRequest {
            query: "globex".to_string(),
            ..Default::default()
        }))
        .expect("approved ask runs");
        assert_eq!(response.query, "globex");
    }

    #[test]
    fn search_denied_without_scope() {
        let registry = stage1_registry(corpus_service());
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.unprivileged"),
        );
        // No grant: the permission gate refuses, typed, and the
        // capability never runs.
        let error = pollster::block_on(backend.search(SearchRequest {
            query: "q".to_string(),
            ..Default::default()
        }))
        .unwrap_err();
        assert_eq!(
            error,
            BackendError::PermissionDenied {
                missing_scope: SHELL_SCOPE.to_string()
            }
        );
    }

    #[test]
    fn intent_plans_and_executes_real_search_capability() {
        let backend = backend();
        let report = pollster::block_on(
            backend.submit_intent("run search.query".to_string(), backend.principal().clone()),
        )
        .unwrap();
        assert_eq!(report.status, soryn_core::RunStatus::Completed);
        assert_eq!(report.trace.len(), 1);
        assert_eq!(report.trace[0].capability, SEARCH_CAPABILITY);
    }

    #[test]
    fn unknown_intent_is_typed() {
        let backend = backend();
        let error = pollster::block_on(backend.submit_intent(
            "no capability mentioned".to_string(),
            backend.principal().clone(),
        ))
        .unwrap_err();
        assert_eq!(error, BackendError::UnknownIntent);
    }

    #[test]
    fn missing_capability_is_typed() {
        // Registry with no capabilities at all: the bridge reports the gap
        // instead of crashing.
        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        let error = pollster::block_on(backend.search(SearchRequest {
            query: "q".to_string(),
            ..Default::default()
        }))
        .unwrap_err();
        assert!(matches!(error, BackendError::CapabilityMissing { .. }));
    }

    #[test]
    fn custom_capability_registers_and_runs() {
        let registry = stage1_registry(corpus_service());
        let metadata = soryn_core::CapabilityMetadata::new("test.pulse", "0.1.0", "echo test");
        pollster::block_on(registry.register(RegisteredCapability::new(
            metadata,
            |input: Value| async move { Ok(input) },
        )))
        .unwrap();
        let output = pollster::block_on(registry.invoke(
            "test.pulse",
            &Principal::new("anyone"),
            json!({"ok": true}),
        ))
        .unwrap();
        assert_eq!(output, json!({"ok": true}));
        // Scope independence: a capability with no requirements is open.
        assert!(Scope::new("shell.ui") != Scope::new("other"));
    }

    fn free_entitlements() -> soryn_core::Entitlements {
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Free {
            reason: soryn_core::FreeReason::NoLicenseFile,
        })
    }

    #[test]
    fn palette_snapshot_agrees_with_invoke_gates() {
        // D6.1 agreement discipline: every palette label predicts what
        // `invoke` enforces for the same principal — the registry's own
        // gate order. An Allowed label means the gate lets the call
        // through (a handler's own failure is honest in any state).
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(&registry, free_entitlements());
        pollster::block_on(registry.register(RegisteredCapability::new(
            soryn_core::CapabilityMetadata::new("test.open", "0.1.0", "open echo"),
            |input: Value| async move { Ok(input) },
        )))
        .unwrap();
        pollster::block_on(
            registry.register(RegisteredCapability::new(
                soryn_core::CapabilityMetadata::new("test.gated", "0.1.0", "scope-gated echo")
                    .requiring(Scope::new("secret.scope")),
                |input: Value| async move { Ok(input) },
            )),
        )
        .unwrap();
        pollster::block_on(
            registry.register(RegisteredCapability::new(
                soryn_core::CapabilityMetadata::new("test.pro", "0.1.0", "pro echo")
                    .requiring_tier(soryn_core::Tier::Pro),
                |input: Value| async move { Ok(input) },
            )),
        )
        .unwrap();

        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let state_of = |name: &str| {
            states
                .iter()
                .find(|s| s.id == name)
                .unwrap_or_else(|| panic!("{name} missing from the palette snapshot"))
                .state
                .clone()
        };
        assert_eq!(state_of("test.open"), PermissionState::Allowed);
        assert_eq!(
            state_of("test.gated"),
            PermissionState::NeedsApproval {
                scope: "secret.scope".to_string()
            }
        );
        assert_eq!(
            state_of("test.pro"),
            PermissionState::TierLocked {
                required_tier: "pro".to_string()
            }
        );

        // The same principal's invocations agree, typed.
        let denied =
            pollster::block_on(backend.invoke_capability("test.gated".to_string(), json!({})))
                .unwrap_err();
        assert_eq!(
            denied,
            BackendError::PermissionDenied {
                missing_scope: "secret.scope".to_string()
            }
        );
        let tiered =
            pollster::block_on(backend.invoke_capability("test.pro".to_string(), json!({})))
                .unwrap_err();
        assert_eq!(
            tiered,
            BackendError::TierDenied {
                required_tier: "pro".to_string()
            }
        );
        let open = pollster::block_on(
            backend.invoke_capability("test.open".to_string(), json!({"ok": true})),
        )
        .unwrap();
        assert_eq!(open, json!({"ok": true}));
    }

    /// D4.5: the palette snapshot carries the parameter prompt of every
    /// schema-carrying capability — read off the REAL registered cards
    /// (vision.ask / vision.extract_text / transcribe.audio), never
    /// invented — and empty for a schemaless capability.
    #[test]
    fn palette_snapshot_carries_parameter_prompts_for_schema_capabilities() {
        // stage1_registry is the shell's real assembly: the four
        // model-backed capabilities register with their D4.5 schemas.
        let registry = stage1_registry(corpus_service());
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let parameters_of = |name: &str| {
            states
                .iter()
                .find(|s| s.id == name)
                .unwrap_or_else(|| panic!("{name} missing from the palette snapshot"))
                .parameters
                .clone()
        };

        // vision.ask: image bytes (array, required) + question (string,
        // required) — the exact contract the card declares.
        let vision = parameters_of("vision.ask");
        assert!(vision.contains("image: array · required"), "{vision}");
        assert!(vision.contains("question: string · required"), "{vision}");

        // The OCR sibling carries its image contract.
        let ocr = parameters_of("vision.extract_text");
        assert!(ocr.contains("image: array · required"), "{ocr}");

        // Transcribe: required samples, optional sample rate.
        let transcribe = parameters_of("transcribe.audio");
        assert!(
            transcribe.contains("samples: array · required"),
            "{transcribe}"
        );
        assert!(transcribe.contains("sample_rate: number"), "{transcribe}");
        assert!(
            !transcribe.contains("sample_rate: number · required"),
            "{transcribe}"
        );

        // A schemaless capability (no declared contract) renders no
        // prompt — the palette never invents a parameter.
        pollster::block_on(registry.register(RegisteredCapability::new(
            soryn_core::CapabilityMetadata::new("test.nocontract", "0.1.0", "schemaless"),
            |input: Value| async move { Ok(input) },
        )))
        .unwrap();
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let schemaless = states
            .iter()
            .find(|s| s.id == "test.nocontract")
            .expect("schemaless capability in the snapshot");
        assert_eq!(schemaless.parameters, "");
    }

    /// D4.5 unit: the pure prompt builder — names, types, and the
    /// required marker, in schema order; empty without a schema.
    #[test]
    fn parameter_prompt_renders_names_types_and_requiredness() {
        let card =
            soryn_core::CapabilityMetadata::new("x.y", "0.1.0", "card").with_input_schema(json!({
                "properties": {
                    "image": {"type": "array", "required": true},
                    "sample_rate": {"type": "number", "required": false}
                }
            }));
        assert_eq!(
            super::parameter_prompt(&card),
            "image: array · required, sample_rate: number"
        );
        // No properties → no prompt.
        let schemaless = soryn_core::CapabilityMetadata::new("x.z", "0.1.0", "card");
        assert_eq!(super::parameter_prompt(&schemaless), "");
    }

    #[test]
    fn policy_denied_capability_agrees_with_invoke() {
        // D6.1: a machine policy's deny rule renders denied-by-policy
        // in the palette and denies typed at invoke — the rule quoted,
        // never a silent failure.
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(&registry, free_entitlements());
        pollster::block_on(registry.register(RegisteredCapability::new(
            soryn_core::CapabilityMetadata::new("test.open", "0.1.0", "open echo"),
            |input: Value| async move { Ok(input) },
        )))
        .unwrap();
        soryn_core::install_policy(
            &registry,
            Some(soryn_core::EnforcedPolicy::from_payload(
                soryn_core::PolicyPayload {
                    policy_id: "test-policy".to_string(),
                    issued_at: 0,
                    expires_at: None,
                    rules: vec![soryn_core::PolicyRule {
                        capability: "test.open".to_string(),
                        principal: None,
                    }],
                },
            )),
        );

        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        let states = pollster::block_on(backend.palette_state()).unwrap();
        let state = states
            .iter()
            .find(|s| s.id == "test.open")
            .expect("test.open in the palette snapshot");
        assert_eq!(
            state.state,
            PermissionState::DeniedByPolicy {
                policy_id: "test-policy".to_string()
            }
        );

        let denied =
            pollster::block_on(backend.invoke_capability("test.open".to_string(), json!({})))
                .unwrap_err();
        match denied {
            BackendError::PolicyDenied {
                capability,
                policy_id,
                rule,
            } => {
                assert_eq!(capability, "test.open");
                assert_eq!(policy_id, "test-policy");
                assert!(rule.contains("any principal"), "{rule}");
            }
            other => panic!("expected PolicyDenied, got {other:?}"),
        }
    }

    // ---- Stage 9 (D9.1/D9.2): settings snapshot and signed transfer ----

    /// Holds `SORYN_CONFIG` at a temp file path for the guard's
    /// lifetime — the settings signing key resolves beside the config
    /// file, so the machine-local key never lands in a real config
    /// directory while the export tests run. A static lock serializes
    /// the env-touching tests: the env is process-global and the rest
    /// of the suite runs in parallel.
    static SORYN_CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ConfigDirGuard {
        /// A file path inside the temp dir — `SORYN_CONFIG` names the
        /// `soryn.toml`, and the key file lands beside it.
        _lock: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
        previous: Option<String>,
    }

    impl Drop for ConfigDirGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(prev) => std::env::set_var("SORYN_CONFIG", prev),
                None => std::env::remove_var("SORYN_CONFIG"),
            }
        }
    }

    fn soryn_config_dir_guard() -> ConfigDirGuard {
        let dir = tempfile::tempdir().expect("config tempdir");
        let previous = std::env::var("SORYN_CONFIG").ok();
        let lock = SORYN_CONFIG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("SORYN_CONFIG", dir.path().join("soryn.toml"));
        ConfigDirGuard {
            _lock: lock,
            _dir: dir,
            previous,
        }
    }

    /// Same contract as [`ConfigDirGuard`], for `SORYN_INDEX_DIR` —
    /// the vision save path reads the default data dir to place the
    /// saved note, so the test points it at a tempdir.
    static SORYN_INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct IndexDirGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
        previous: Option<String>,
    }

    impl Drop for IndexDirGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(prev) => std::env::set_var("SORYN_INDEX_DIR", prev),
                None => std::env::remove_var("SORYN_INDEX_DIR"),
            }
        }
    }

    fn soryn_index_dir_guard() -> IndexDirGuard {
        let dir = tempfile::tempdir().expect("index tempdir");
        let previous = std::env::var("SORYN_INDEX_DIR").ok();
        let lock = SORYN_INDEX_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("SORYN_INDEX_DIR", dir.path());
        IndexDirGuard {
            _lock: lock,
            _dir: dir,
            previous,
        }
    }

    /// A capability bridge for the audit tests' scripted runs: grants
    /// exactly the listed capabilities and answers every granted call
    /// with a canned echo — the same contract the lifecycle tests'
    /// stub keeps.
    struct AuditTestBridge {
        granted: Vec<AutomationCapability>,
    }

    impl AuditTestBridge {
        fn granted(granted: &[AutomationCapability]) -> Self {
            Self {
                granted: granted.to_vec(),
            }
        }
    }

    impl soryn_automation::CapabilityBridge for AuditTestBridge {
        fn granted(&self, _script: &str) -> Vec<AutomationCapability> {
            self.granted.clone()
        }
        fn invoke(
            &self,
            _script: &str,
            capability: AutomationCapability,
            _action: &str,
            _args: serde_json::Value,
        ) -> Result<serde_json::Value, soryn_automation::BridgeError> {
            if !self.granted.contains(&capability) {
                return Err(soryn_automation::BridgeError::Denied(capability));
            }
            Ok(serde_json::json!({ "echoed": capability.as_str() }))
        }
    }

    /// A temp-dir-backed backend with usage recording off, so the
    /// snapshot's resolved value is observable without env-var races.
    /// Never touches the machine's real config directory.
    async fn settings_backend() -> (CoreBackend, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        store
            .update(|s| s.set_usage_recording(false))
            .await
            .expect("save");
        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );
        (backend, temp)
    }

    /// D9.1: the snapshot reports the store's resolved values — theme,
    /// URLs, the recording stop — and the lab endpoint's env presence.
    #[test]
    fn settings_snapshot_reports_the_store() {
        let (backend, _temp) = pollster::block_on(async {
            let temp = tempfile::tempdir().expect("tempdir");
            let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
                .expect("fresh store");
            store
                .update(|s| {
                    s.set_theme("calm");
                    s.set_catalog_url("https://catalog.example.test/catalog.json");
                })
                .await
                .expect("save");
            let registry = Arc::new(CapabilityRegistry::new());
            let backend = CoreBackend::with_settings(
                registry,
                Arc::new(FallbackPlanner),
                Principal::new("test.shell"),
                Arc::new(store),
            );
            (backend, temp)
        });
        let snapshot = pollster::block_on(backend.settings_snapshot()).unwrap();
        assert_eq!(snapshot.theme.as_deref(), Some("calm"));
        assert_eq!(
            snapshot.catalog_url.as_deref(),
            Some("https://catalog.example.test/catalog.json")
        );
        assert!(!snapshot.checkout_configured);
        assert!(snapshot.usage_recording, "default is on");
    }

    /// D7.4: the tour's completion persists — a fresh store reports
    /// incomplete, one write flips it, and a store reopened from the
    /// same file (the restart path) still reports it. That reloaded
    /// read is the "re-run never forced" contract's other half: the
    /// next boot's gate reads the file, and the file now says done.
    #[tokio::test]
    async fn first_run_completion_persists_across_restart() {
        let (backend, temp) = settings_backend().await;
        assert!(
            !pollster::block_on(backend.settings_snapshot())
                .unwrap()
                .first_run_complete,
            "a fresh install has not seen the tour"
        );
        pollster::block_on(backend.complete_first_run()).expect("persist");
        assert!(
            pollster::block_on(backend.settings_snapshot())
                .unwrap()
                .first_run_complete,
            "the snapshot reports completion in-session"
        );
        // The restart path: a fresh store over the same file.
        let reloaded = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("reopened store");
        assert!(
            reloaded
                .get()
                .await
                .preference(crate::view::first_run::FIRST_RUN_COMPLETE_PREFERENCE, false),
            "completion survives restart"
        );
    }

    // ---- D2.4: index health read and the one-command reindex ----

    /// AC 1's backend-side contract: the `index.health` read through
    /// the shell backend matches the indexer's own counters in BOTH
    /// directions — the parsed snapshot equals the service's own
    /// `health()` state dump at every step, and every counter mutation
    /// (add, error) is visible on the next read. The capability goes
    /// through the registry's full gate, so this exercises the same
    /// path the settings panel drives.
    #[test]
    fn index_health_read_matches_the_indexers_own_counters() {
        let service = Arc::new(soryn_ai::SearchService::new());
        let registry = stage1_registry(Arc::clone(&service));
        let backend = CoreBackend::new(
            Arc::clone(&registry),
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
        );
        backend.grant_shell_scope();

        // Fresh install: zeros, no timestamp guessed.
        let snapshot = pollster::block_on(backend.index_health()).expect("health read");
        assert_eq!(snapshot.document_count, 0);
        assert_eq!(snapshot.pending_count, 0);
        assert_eq!(snapshot.last_update_unix, None);
        assert!(snapshot.errors.is_empty());

        // Mutate the index; the next read follows the indexer's own
        // counters — the state dump, not a re-derivation.
        service.add_document_with_meta(
            "~/a",
            "alpha text",
            soryn_ai::capability::DocMeta::default(),
        );
        service.add_document_with_meta(
            "~/b",
            "beta text",
            soryn_ai::capability::DocMeta::default(),
        );
        let snapshot = pollster::block_on(backend.index_health()).expect("health read");
        let own = service.health();
        assert_eq!(snapshot.document_count, own.document_count);
        assert_eq!(snapshot.pending_count, own.pending_count);
        assert_eq!(snapshot.last_update_unix, own.last_update_unix);
        assert_eq!(snapshot.document_count, 2);
        assert_eq!(snapshot.pending_count, 2);

        // An error ring entry carries through verbatim — source,
        // message, timestamp.
        service.record_index_error(
            "~/missing.pdf",
            "read failed: permission denied",
            1_700_000_000,
        );
        let snapshot = pollster::block_on(backend.index_health()).expect("health read");
        assert_eq!(snapshot.errors.len(), 1);
        assert_eq!(snapshot.errors[0].source, "~/missing.pdf");
        assert_eq!(snapshot.errors[0].message, "read failed: permission denied");
        assert_eq!(snapshot.errors[0].at_unix, 1_700_000_000);
    }

    /// A malformed `index.health` payload fails typed in the parser,
    /// not in a widget — the missing counters name themselves.
    #[test]
    fn malformed_health_payload_fails_typed() {
        for payload in [json!({}), json!([]), json!({ "document_count": 1 })] {
            let error = parse_index_health(payload).expect_err("must fail typed");
            match error {
                BackendError::CapabilityFailed { capability, .. } => {
                    assert_eq!(capability, "index.health")
                }
                other => panic!("expected CapabilityFailed, got {other:?}"),
            }
        }
    }

    /// This branch has no indexed-folder corpus source yet (D2.3's
    /// substrate), so the assembly's reindex plan degrades typed: the
    /// stream starts, then reports the typed plan failure — never a
    /// silent hang, never a successful Final, never a touched index.
    #[tokio::test]
    async fn reindex_stream_degrades_typed_without_a_corpus_source() {
        let backend = backend();
        let mut stream = backend.index_reindex().await.expect("stream starts");
        let mut saw_failure = false;
        let mut saw_success = false;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::Failed { .. }) => saw_failure = true,
                Ok(StreamEvent::Final { .. }) => saw_success = true,
                Ok(StreamEvent::Chunk { .. }) => {}
                Err(error) => panic!("transport errors arrive typed: {error:?}"),
            }
        }
        assert!(saw_failure, "the plan-less run must fail typed");
        assert!(!saw_success, "a plan-less reindex cannot succeed");
    }

    /// D9.1: the stop persists — a set of `false` flips the store, and
    /// the next snapshot reports it.
    #[tokio::test]
    async fn usage_recording_stop_persists() {
        let (backend, _temp) = settings_backend().await;
        pollster::block_on(backend.set_usage_recording(true)).unwrap();
        let snapshot = pollster::block_on(backend.settings_snapshot()).unwrap();
        assert!(snapshot.usage_recording);
        pollster::block_on(backend.set_usage_recording(false)).unwrap();
        let snapshot = pollster::block_on(backend.settings_snapshot()).unwrap();
        assert!(!snapshot.usage_recording);
    }

    /// D9.2 acceptance: export → verify → apply round-trips what the
    /// user configured, through the backend methods — and the live
    /// tier survives an import that claims a different one.
    #[tokio::test]
    async fn export_import_round_trips_through_the_backend() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        // The exporting machine's configuration (tier stays Free —
        // tier never rides an export; see the reset at the type level).
        store
            .update(|s| {
                s.set_theme("calm");
                s.set_preference("confirm_before_execute", true);
                s.set_catalog_url("https://catalog.example.test/catalog.json");
            })
            .await
            .expect("save");

        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );

        // The destination machine (a different store) imports the
        // bytes: same paths, new file.
        let dest_temp = tempfile::tempdir().expect("tempdir");
        let dest = soryn_core::SettingsStore::open_at(&dest_temp.path().join("soryn.toml"))
            .expect("fresh store");
        let dest_registry = Arc::new(CapabilityRegistry::new());
        let dest_backend = CoreBackend::with_settings(
            dest_registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(dest),
        );

        let bytes = {
            // The export key resolves beside the config file
            // (`SORYN_CONFIG`); the test points it at a temp dir so the
            // machine-local key never lands in a real config directory.
            let _guard = soryn_config_dir_guard();
            pollster::block_on(backend.export_settings()).unwrap()
        };
        let summary = pollster::block_on(dest_backend.import_settings(bytes)).unwrap();
        assert!(summary.contains("theme"), "summary: {summary}");

        let live = dest_backend.settings.get().await;
        assert_eq!(live.theme(), Some("calm"));
        assert!(live.preference("confirm_before_execute", false));
        assert_eq!(
            live.catalog_url(),
            Some("https://catalog.example.test/catalog.json")
        );
        // The tier is the destination machine's own (Free — both
        // machines here are default installs); an export never moves it.
        assert_eq!(live.tier(), soryn_core::Tier::Free);
    }

    /// D9.2 acceptance: a mutated backup file is a typed rejection and
    /// the destination store is untouched — nothing applied.
    #[tokio::test]
    async fn mutated_import_is_typed_rejection_and_applies_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        store
            .update(|s| {
                s.set_theme("calm");
                s.set_preference("confirm_before_execute", true);
            })
            .await
            .expect("save");
        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );
        let bytes = {
            // Same isolation as the round-trip test: the export key
            // lands beside `SORYN_CONFIG`, never a real config dir.
            let _guard = soryn_config_dir_guard();
            pollster::block_on(backend.export_settings()).unwrap()
        };

        // Hand-edit the backup: swap the theme value in the payload.
        let raw = String::from_utf8(bytes.clone()).unwrap();
        let mutated = raw.replace("\"calm\"", "\"high-contrast\"");

        // The destination machine starts from its own defaults.
        let dest_temp = tempfile::tempdir().expect("tempdir");
        let dest = soryn_core::SettingsStore::open_at(&dest_temp.path().join("soryn.toml"))
            .expect("fresh store");
        dest.update(|s| s.set_theme("aurora-default"))
            .await
            .expect("save");
        let dest_registry = Arc::new(CapabilityRegistry::new());
        let dest_backend = CoreBackend::with_settings(
            dest_registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(dest),
        );

        let error =
            pollster::block_on(dest_backend.import_settings(mutated.into_bytes())).unwrap_err();
        assert!(
            error.to_string().contains("failed signature verification"),
            "unexpected error: {error}"
        );
        // Nothing applied: the destination still holds its own theme.
        let live = dest_backend.settings.get().await;
        assert_eq!(live.theme(), Some("aurora-default"));
        assert!(!live.preference("confirm_before_execute", false));
        // The original export still imports fine — the rejection
        // judged only the mutated bytes.
        let _ = pollster::block_on(dest_backend.import_settings(bytes)).unwrap();
        let live = dest_backend.settings.get().await;
        assert_eq!(live.theme(), Some("calm"));
    }

    // ---- D5.5: saved-search snippets ----

    /// A saved-search fixture for the snippet tests: no filters, the
    /// folder assignment set per-test (the settings-crate tests'
    /// `sample_search` convention, scoped to this module).
    fn sample_ui_search(name: &str, query: &str) -> soryn_core::SavedSearch {
        soryn_core::SavedSearch {
            name: name.to_string(),
            query: query.to_string(),
            directory: None,
            content_type: None,
            after: None,
            folder: None,
        }
    }

    /// D5.5 acceptance (2): a clean snippet round-trips through the
    /// backend methods — export on one machine, import on another —
    /// carrying the searches, their folder assignments, and the folder
    /// order, while the destination's own settings survive the merge.
    #[tokio::test]
    async fn saved_search_snippet_round_trips_through_the_backend() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        store
            .update(|s| {
                s.create_saved_search_folder("work").expect("create");
                s.create_saved_search_folder("personal").expect("create");
                let mut search = sample_ui_search("invoices", "invoice total");
                search.folder = Some("work".to_string());
                s.add_saved_search(search).expect("save");
                s.add_saved_search(sample_ui_search("notes", "type:note"))
                    .expect("save");
            })
            .await
            .expect("save");
        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );

        let bytes = {
            // The export key resolves beside the config file
            // (`SORYN_CONFIG`); the test points it at a temp dir (the
            // round-trip test's isolation).
            let _guard = soryn_config_dir_guard();
            pollster::block_on(backend.export_saved_searches()).unwrap()
        };

        // The destination machine: fresh store, its own theme.
        let dest_temp = tempfile::tempdir().expect("tempdir");
        let dest = soryn_core::SettingsStore::open_at(&dest_temp.path().join("soryn.toml"))
            .expect("fresh store");
        dest.update(|s| s.set_theme("calm")).await.expect("save");
        let dest_registry = Arc::new(CapabilityRegistry::new());
        let dest_backend = CoreBackend::with_settings(
            dest_registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(dest),
        );

        let summary = pollster::block_on(dest_backend.import_saved_searches(bytes)).unwrap();
        assert!(
            summary.contains("2 search(s)") && summary.contains("2 folder(s)"),
            "summary: {summary}"
        );

        let live = dest_backend.settings.get().await;
        assert_eq!(live.saved_search_folders(), ["work", "personal"]);
        assert_eq!(live.saved_searches().len(), 2);
        assert_eq!(live.saved_searches()[0].name, "invoices");
        assert_eq!(live.saved_searches()[0].folder.as_deref(), Some("work"));
        // The destination's own settings survive the merge — a snippet
        // composes into them, never replaces them.
        assert_eq!(live.theme(), Some("calm"));
    }

    /// D5.5 acceptance (2): a mutated snippet is a typed rejection and
    /// the destination store is untouched — nothing applied. The same
    /// Ed25519 transfer path the settings backup uses, pointed at a
    /// focused payload.
    #[tokio::test]
    async fn mutated_saved_search_snippet_is_typed_rejection_and_applies_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        store
            .update(|s| {
                s.create_saved_search_folder("work").expect("create");
                s.add_saved_search(sample_ui_search("invoices", "invoice total"))
                    .expect("save");
            })
            .await
            .expect("save");
        let registry = Arc::new(CapabilityRegistry::new());
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );
        let bytes = {
            let _guard = soryn_config_dir_guard();
            pollster::block_on(backend.export_saved_searches()).unwrap()
        };

        // Hand-edit the snippet: swap the carried query text.
        let raw = String::from_utf8(bytes.clone()).unwrap();
        let mutated = raw.replace("invoice total", "invoice OVERDUE");

        let dest_temp = tempfile::tempdir().expect("tempdir");
        let dest = soryn_core::SettingsStore::open_at(&dest_temp.path().join("soryn.toml"))
            .expect("fresh store");
        let dest_registry = Arc::new(CapabilityRegistry::new());
        let dest_backend = CoreBackend::with_settings(
            dest_registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(dest),
        );

        let error = pollster::block_on(dest_backend.import_saved_searches(mutated.into_bytes()))
            .unwrap_err();
        assert!(
            error.to_string().contains("failed signature verification"),
            "unexpected error: {error}"
        );
        // Nothing applied: the destination holds no searches, no folders.
        let live = dest_backend.settings.get().await;
        assert!(live.saved_searches().is_empty());
        assert!(live.saved_search_folders().is_empty());
        // The original snippet still imports — the rejection judged
        // only the mutated bytes.
        let _ = pollster::block_on(dest_backend.import_saved_searches(bytes)).unwrap();
        let live = dest_backend.settings.get().await;
        assert_eq!(live.saved_searches().len(), 1);
    }

    // ---- D2.3: folder scope management ----

    /// A folders-capability backend over an isolated settings file.
    /// The registry carries ONLY `folders.manage` — the restart test
    /// reopens the same file as a second store instance.
    fn folders_backend(store: soryn_core::SettingsStore) -> CoreBackend {
        let settings = Arc::new(store);
        let registry = Arc::new(CapabilityRegistry::new());
        let service = Arc::new(soryn_ai::SearchService::new());
        soryn_ai::register_folders_capability(
            &registry,
            Arc::clone(&service),
            Arc::clone(&settings),
            Scope::new(soryn_ai::FOLDERS_CAPABILITY),
        )
        .expect("folders.manage must register");
        let backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            settings,
        );
        backend.grant_shell_scope();
        backend
    }

    /// D2.3 acceptance: folder CRUD through the backend's capability
    /// path persists across a restart (the same file reopened as a
    /// second store sees the list), and the settings snapshot renders
    /// the same list the ops returned.
    #[tokio::test]
    async fn folder_scope_crud_persists_across_restart() {
        let temp = tempfile::tempdir().expect("tempdir");
        let settings_path = temp.path().join("soryn.toml");
        let store = soryn_core::SettingsStore::open_at(&settings_path).expect("fresh store");
        let backend = folders_backend(store);

        let corpus_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            corpus_dir.path().join("memo.txt"),
            "Quarterly memo about onboarding budgets",
        )
        .expect("write fixture");
        let path = corpus_dir.path().to_string_lossy().to_string();

        let folders = pollster::block_on(backend.add_folder(path.clone())).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].status, "indexed");

        let paused = pollster::block_on(backend.set_folder_paused(path.clone(), true)).unwrap();
        assert!(paused[0].paused);

        // The settings snapshot — what the Folders section renders —
        // carries the same list the operations returned.
        let snapshot = pollster::block_on(backend.settings_snapshot()).unwrap();
        assert_eq!(snapshot.folders.len(), 1);
        assert!(snapshot.folders[0].paused);
        assert_eq!(snapshot.folders[0].status, "indexed");

        // Restart: the same file reopened as a second store sees the
        // folder with its pause flag — persistence, not session state.
        let reopened = soryn_core::SettingsStore::open_at(&settings_path).expect("reopened store");
        let live = reopened.get().await;
        assert_eq!(live.indexed_folders().len(), 1);
        assert_eq!(live.indexed_folders()[0].path, path);
        assert!(live.indexed_folders()[0].paused);

        // Remove: the list empties and the removal persists too.
        let after = pollster::block_on(backend.remove_folder(path)).unwrap();
        assert!(after.is_empty());
        let reopened = soryn_core::SettingsStore::open_at(&settings_path).expect("reopened store");
        assert!(reopened.get().await.indexed_folders().is_empty());
    }

    /// D2.3 acceptance: a folder the indexer cannot read lands with
    /// the indexer's own Error status, not a phantom success. (Skipped
    /// under root — root reads through permissions.)
    #[tokio::test]
    async fn folder_add_reports_indexer_error_status() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = tempfile::tempdir().expect("tempdir");
            std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            if std::fs::read_dir(locked.path()).is_ok() {
                eprintln!("skipped: running as root, permission denial cannot be simulated");
                return;
            }
            let temp = tempfile::tempdir().expect("tempdir");
            let backend = folders_backend(
                soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
                    .expect("fresh store"),
            );

            let folders =
                pollster::block_on(backend.add_folder(locked.path().to_string_lossy().to_string()))
                    .unwrap();
            assert_eq!(folders[0].status, "error");

            std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
        }
    }

    /// A missing path is a typed rejection, never a ghost record.
    #[tokio::test]
    async fn folder_add_missing_path_is_typed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let backend = folders_backend(
            soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml"))
                .expect("fresh store"),
        );
        let error =
            pollster::block_on(backend.add_folder("/definitely/not/here".to_string())).unwrap_err();
        match error {
            BackendError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, soryn_ai::FOLDERS_CAPABILITY);
                assert!(
                    message.contains("not a readable directory on this machine"),
                    "{message}"
                );
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    /// D3.2 acceptance (2): the dry run executes the authored script
    /// against the stubbed capability environment and reports what
    /// WOULD run — the granted call is answered by the stub and
    /// recorded as an invocation line; nothing real executes.
    #[tokio::test]
    async fn dry_run_reports_what_would_run() {
        let backend = backend();
        let automation = Automation {
            name: "on-request".into(),
            trigger: soryn_automation::Trigger::Manual,
            capabilities: vec![AutomationCapability::Ui],
            script: r#"return automation.call("ui", "notify", { text = "done" })"#.into(),
        };
        let report = CoreBackend::automation_dry_run(&backend, automation)
            .await
            .unwrap();
        assert!(report.completed, "{:?}", report.result);
        assert_eq!(report.invocations.len(), 1);
        assert_eq!(report.invocations[0].0, "ui");
        assert_eq!(report.invocations[0].1, "notify");
        assert_eq!(report.invocations[0].2, "ok");
        // The stub's canned answer is visible in the result — the
        // report is what would run, honestly labeled as stubbed.
        assert!(report.result.contains("stubbed"), "{}", report.result);
    }

    /// D3.2: an ungranted capability call is denied exactly as the
    /// real bridge would deny it — the report is Failed with the
    /// typed denial, never a fake success.
    #[tokio::test]
    async fn dry_run_denies_ungranted_calls_like_the_real_bridge() {
        let backend = backend();
        let automation = Automation {
            name: "overreach".into(),
            trigger: soryn_automation::Trigger::Manual,
            // Only Ui is granted; the script calls files.
            capabilities: vec![AutomationCapability::Ui],
            script: r#"return automation.call("files", "list", {})"#.into(),
        };
        let report = CoreBackend::automation_dry_run(&backend, automation)
            .await
            .unwrap();
        assert!(!report.completed, "a denial is not a completion");
        assert!(report.result.contains("denied"), "{}", report.result);
    }

    /// D3.2: the dry run fires a synthetic event agreeing with the
    /// declared trigger — a schedule automation dry-runs against its
    /// own schedule instead of mismatching on a hardcoded Manual
    /// event. Every trigger kind passes this shape of test.
    #[tokio::test]
    async fn dry_run_fires_a_trigger_agreeing_with_the_declaration() {
        let backend = backend();
        let automation = Automation {
            name: "morning-brief".into(),
            trigger: soryn_automation::Trigger::Schedule {
                schedule: "0 9 * * *".into(),
            },
            capabilities: vec![AutomationCapability::Timers],
            script: r#"return automation.call("timers", "schedule", { every = 300 })"#.into(),
        };
        let report = CoreBackend::automation_dry_run(&backend, automation)
            .await
            .unwrap();
        assert!(
            report.completed,
            "schedule dry run must complete: {:?}",
            report.result
        );
        assert_eq!(report.invocations[0].0, "timers");
    }

    /// D3.5: the signed settings export carries the machine-local
    /// audit trail — a run recorded in the log rides the backup bytes
    /// verbatim, and the settings snapshot renders it.
    #[tokio::test]
    async fn export_carries_the_audit_trail_and_the_snapshot_renders_it() {
        let _guard = soryn_config_dir_guard();
        let backend = backend();

        // A run lands in the machine-local log (the orchestrator's
        // tee: persistent log + memory). The dry-run path is the one
        // live run surface the backend owns; its trail is deliberately
        // memory-only (a dry run is a rehearsal, not a run), so the
        // test records a real-shaped run the way the orchestrator
        // does — through the tee into the same log the backend reads.
        let dir = backend
            .automation_dir()
            .expect("automation dir under SORYN_CONFIG");
        let log = soryn_automation::AuditLog::in_dir(&dir.join("automations"));
        let tee = soryn_automation::TeeAuditTrail::new(vec![
            Box::new(soryn_automation::AuditLog::in_dir(&dir.join("automations"))),
            Box::new(soryn_automation::MemoryAuditTrail::new()),
        ]);
        let automation = Automation {
            name: "on-request".into(),
            trigger: soryn_automation::Trigger::Manual,
            capabilities: vec![AutomationCapability::Ui],
            script: r#"return automation.call("ui", "notify", { text = "done" })"#.into(),
        };
        let bridge: Arc<dyn soryn_automation::CapabilityBridge> =
            Arc::new(AuditTestBridge::granted(&automation.capabilities));
        soryn_automation::run(
            &automation,
            &soryn_automation::TriggerEvent::Manual,
            bridge,
            soryn_automation::TimeoutConfig::default(),
            &tee,
        )
        .unwrap();
        drop(tee);

        // The snapshot renders the recorded run.
        let snapshot = pollster::block_on(backend.settings_snapshot()).unwrap();
        assert_eq!(snapshot.audit.len(), 1, "the run renders in settings");
        let row = &snapshot.audit[0];
        assert_eq!(row.automation, "on-request");
        assert_eq!(row.trigger, "manual");
        assert_eq!(row.status, "ok");
        assert_eq!(row.steps, vec!["ui/notify · ok".to_string()]);

        // The signed export carries the same trail.
        let bytes = pollster::block_on(backend.export_settings()).unwrap();
        let (_settings, audit, _notes) =
            soryn_core::settings_transfer::verify_settings_bytes(&bytes).unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["automation"], "on-request");
        assert_eq!(audit[0]["status"], "ok");
        assert_eq!(
            log.records().unwrap().len(),
            1,
            "the source log is untouched by export"
        );
    }

    /// D3.5: an import restores the carried audit trail into the
    /// machine-local log — appended to what this machine already
    /// recorded, and the summary names the restoration.
    #[tokio::test]
    async fn import_restores_the_carried_audit_trail() {
        let _guard = soryn_config_dir_guard();

        // The exporting machine: one recorded run.
        let source = backend();
        let dir = source
            .automation_dir()
            .expect("automation dir under SORYN_CONFIG");
        let tee = soryn_automation::TeeAuditTrail::new(vec![Box::new(
            soryn_automation::AuditLog::in_dir(&dir.join("automations")),
        )]);
        let automation = Automation {
            name: "tidy-downloads".into(),
            trigger: soryn_automation::Trigger::FileEvent {
                path: "~/Downloads".into(),
                events: vec![soryn_automation::FileEventKind::Created],
            },
            capabilities: vec![AutomationCapability::Files],
            script: r#"return automation.call("files", "watch", { path = "~/Downloads" })"#.into(),
        };
        let bridge: Arc<dyn soryn_automation::CapabilityBridge> =
            Arc::new(AuditTestBridge::granted(&automation.capabilities));
        soryn_automation::run(
            &automation,
            &soryn_automation::TriggerEvent::FileEvent {
                path: "~/Downloads/inv.pdf".into(),
                kind: soryn_automation::FileEventKind::Created,
            },
            bridge,
            soryn_automation::TimeoutConfig::default(),
            &tee,
        )
        .unwrap();
        drop(tee);
        let bytes = pollster::block_on(source.export_settings()).unwrap();

        // The destination machine: its own prior record, then the
        // import — the histories union, nothing replaced.
        let dest_temp = tempfile::tempdir().expect("tempdir");
        let dest_store = soryn_core::SettingsStore::open_at(&dest_temp.path().join("soryn.toml"))
            .expect("fresh store");
        let dest_registry = Arc::new(CapabilityRegistry::new());
        let dest = CoreBackend::with_settings(
            dest_registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(dest_store),
        );
        let dest_dir = dest_temp.path().join("automations");
        std::fs::create_dir_all(&dest_dir).unwrap();
        soryn_automation::AuditLog::in_dir(&dest_dir)
            .append(&soryn_automation::AuditRecord::now(
                "local-run",
                "manual",
                "ok",
                None,
                Vec::new(),
                1,
            ))
            .unwrap();

        let summary = pollster::block_on(dest.import_settings(bytes)).unwrap();
        assert!(
            summary.contains("1 audit record(s) restored"),
            "summary: {summary}"
        );
        let restored = soryn_automation::AuditLog::in_dir(&dest_dir)
            .records()
            .unwrap();
        assert_eq!(restored.len(), 2, "the destination's own record stays");
        assert_eq!(restored[0].automation, "local-run");
        assert_eq!(restored[1].automation, "tidy-downloads");
    }

    /// The manifest-declared scopes for the gate tests below.
    fn declared_scopes() -> Vec<String> {
        vec!["automation.ai".to_string(), "automation.files".to_string()]
    }

    /// The open pending requests one subject currently has filed.
    fn open_prompt_count(backend: &CoreBackend, subject_key: &str) -> usize {
        let subject = soryn_core::permission_prompts::PermissionSubject::parse_key(subject_key)
            .expect("parseable subject");
        let permissions = backend.registry.permissions();
        let store = permissions.read().expect("permission store");
        store.pending_for_principal(&subject.principal()).len()
    }

    /// D6.3 acceptance, first gate: the first run prompts exactly
    /// once, approval through the backend surface remembers the
    /// grant (persisted to disk), and the remembered grant runs
    /// without prompting again — including after a settings reload
    /// from the same file (the restart path).
    #[test]
    fn first_run_prompts_once_the_grant_persists_and_reruns_stay_silent() {
        let (backend, temp) = pollster::block_on(settings_backend());
        let subject =
            soryn_core::permission_prompts::PermissionSubject::automation("nightly-sweep");
        let declared = declared_scopes();

        // First run: typed prompt-open, marked as the first run.
        let error =
            pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()))
                .expect_err("first run prompts");
        let crate::backend::BackendError::PermissionPromptOpen {
            subject: reported,
            scopes: requested,
            first,
        } = &error
        else {
            panic!("expected a prompt-open denial, got: {error}")
        };
        assert_eq!(reported, "automation:nightly-sweep");
        assert!(*first);
        assert!(requested.contains(&"automation.ai".to_string()));

        // Exactly once: a second run attempt files nothing new (the
        // prompt dedupe, not a growing queue).
        let _ = pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()));
        assert_eq!(open_prompt_count(&backend, "automation:nightly-sweep"), 2);

        // The open prompt is visible in the grant list.
        let rows = pollster::block_on(backend.permission_grant_rows()).expect("rows");
        let row = rows
            .iter()
            .find(|r| r.subject == "automation:nightly-sweep")
            .expect("row");
        assert_eq!(row.status, "prompt-open");

        // Approval remembers the grant and clears the queue.
        let rows =
            pollster::block_on(backend.permission_prompt_approve(subject.key())).expect("approve");
        let row = rows
            .iter()
            .find(|r| r.subject == "automation:nightly-sweep")
            .expect("row");
        assert_eq!(row.status, "granted");
        assert_eq!(open_prompt_count(&backend, "automation:nightly-sweep"), 0);

        // The remembered grant runs without prompting.
        pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()))
            .expect("granted run passes");

        // Persistence: a store reopened from the same file sees the
        // grant (the restart path — no re-prompt after reboot).
        let reloaded =
            soryn_core::SettingsStore::open_at(&temp.path().join("soryn.toml")).expect("reload");
        assert_eq!(
            pollster::block_on(reloaded.get()).permission_prompt_decision(&subject, &declared),
            soryn_core::permission_prompts::PermissionPromptDecision::Granted
        );

        // AC-2's first half: a changed declared set re-prompts, typed
        // as the changed case (the record no longer matches).
        let mut grown = declared.clone();
        grown.push("automation.scene".to_string());
        let error = pollster::block_on(backend.run_permission_gate(subject.clone(), grown))
            .expect_err("changed set re-prompts");
        let crate::backend::BackendError::PermissionPromptOpen { first, .. } = &error else {
            panic!("expected a prompt-open denial, got: {error}")
        };
        assert!(!*first, "the changed case is not the first run");
    }

    /// D6.3 acceptance, second gate: revoking the remembered grant
    /// blocks the run with the typed revocation denial — even when
    /// the declared set would match — and the grant list shows the
    /// tombstone until a fresh approval restores it.
    #[test]
    fn revoked_grant_blocks_invocation_with_typed_denial() {
        let (backend, _temp) = pollster::block_on(settings_backend());
        let subject = soryn_core::permission_prompts::PermissionSubject::plugin("invoice-demo");
        let declared = vec!["plugin.fs.read".to_string()];

        // Grant first: first run prompts, then approval remembers.
        let _ = pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()))
            .expect_err("first run prompts");
        pollster::block_on(backend.permission_prompt_approve(subject.key())).expect("approve");
        pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()))
            .expect("granted run passes");

        // Revoke through the settings surface: the row becomes a
        // tombstone.
        let rows =
            pollster::block_on(backend.permission_grant_revoke(subject.key())).expect("revoke");
        let row = rows
            .iter()
            .find(|r| r.subject == "plugin:invoice-demo")
            .expect("row");
        assert_eq!(row.status, "revoked");

        // The invocation is blocked with the typed revocation denial.
        let error =
            pollster::block_on(backend.run_permission_gate(subject.clone(), declared.clone()))
                .expect_err("revoked grant blocks");
        let crate::backend::BackendError::PermissionRevoked { subject: reported } = &error else {
            panic!("expected a typed revocation denial, got: {error}")
        };
        assert_eq!(reported, "plugin:invoice-demo");

        // And a fresh approval (no open prompt — revocation wins
        // before filing) restores the remembered set.
        let rows = pollster::block_on(backend.permission_prompt_approve(subject.key()))
            .expect("re-approve");
        let row = rows
            .iter()
            .find(|r| r.subject == "plugin:invoice-demo")
            .expect("row");
        assert_eq!(row.status, "granted");
        pollster::block_on(backend.run_permission_gate(subject, declared))
            .expect("restored grant runs");
    }

    /// The plugin invocation gate rides `invoke_by_name`: a plugin
    /// run capability with no installed manifest denies typed (the
    /// manifest-first rule), a non-plugin capability passes through
    /// untouched.
    #[test]
    fn plugin_invocations_gate_manifest_first_and_everything_else_passes() {
        let (backend, _temp) = pollster::block_on(settings_backend());

        // No installed manifest → typed unavailability, before the
        // registry ever sees the name.
        let error = pollster::block_on(
            backend.invoke_by_name("plugin.ghost.run".to_string(), serde_json::json!({})),
        )
        .expect_err("missing manifest denies");
        assert!(
            error.to_string().contains("no readable manifest"),
            "unexpected denial: {error}"
        );

        // A non-plugin capability passes the gate (the gate is silent
        // for every name outside `plugin.<name>.run`); the registry's
        // own missing-capability error surfaces instead.
        let error = pollster::block_on(
            backend.invoke_by_name("not.a.capability".to_string(), serde_json::json!({})),
        )
        .expect_err("unregistered capability fails typed");
        assert!(
            error.to_string().contains("not registered"),
            "unexpected denial: {error}"
        );
    }
    // ------------------------------------------------------------------
    // D6.4 — the privacy dashboard. One state-dump test per row: the
    // clear action must verifiably delete the underlying data, read
    // back from the thing itself (the store, the file, the directory)
    // — never from the dashboard's own numbers.
    // ------------------------------------------------------------------

    /// A fully-wired backend over temp directories: the index and
    /// notes live in `SORYN_INDEX_DIR`, the settings store in its own
    /// temp file, the audit log beside the store, and the model dirs
    /// injected (the machine's real config must never leak in). The
    /// guard keeps the env override alive for the backend's reads.
    struct PrivacyBackend {
        backend: CoreBackend,
        _index_guard: IndexDirGuard,
        _settings_dir: tempfile::TempDir,
        _model_dir: tempfile::TempDir,
    }

    fn privacy_backend() -> PrivacyBackend {
        let _index_guard = soryn_index_dir_guard();
        let settings_dir = tempfile::tempdir().expect("settings tempdir");
        let store = soryn_core::SettingsStore::open_at(&settings_dir.path().join("soryn.toml"))
            .expect("fresh store");
        let registry = stage1_registry(corpus_service());
        soryn_core::install_entitlements(
            &registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-license".to_string(),
                expires_at: None,
            }),
        );
        let mut backend = CoreBackend::with_settings(
            registry,
            Arc::new(FallbackPlanner),
            Principal::new("test.shell"),
            Arc::new(store),
        );
        backend.grant_shell_scope();

        let service = Arc::new(soryn_ai::SearchService::new());
        service.add_document(
            "~/scans/invoice-2024-002.pdf",
            "Invoice 2024-002 from Globex, total due 900",
        );
        backend.with_search(Arc::clone(&service));

        let (notes, _) =
            soryn_ai::NoteStore::open_at(soryn_ai::SearchService::default_data_dir().as_path());
        backend.with_notes(notes);

        let model_dir = tempfile::tempdir().expect("model tempdir");
        std::fs::write(model_dir.path().join("model.safetensors"), b"weights").expect("model file");
        let mut dirs = soryn_ai::ModelDirs {
            chat: None,
            embedding: None,
            transcribe: None,
            vision: None,
            planner: None,
        };
        dirs.chat = Some(model_dir.path().to_path_buf());
        backend.with_model_dirs(dirs);

        PrivacyBackend {
            backend,
            _index_guard,
            _settings_dir: settings_dir,
            _model_dir: model_dir,
        }
    }

    fn row<'a>(
        rows: &'a [crate::view::settings::PrivacyRowSnapshot],
        surface: &str,
    ) -> &'a crate::view::settings::PrivacyRowSnapshot {
        rows.iter()
            .find(|row| row.surface == surface)
            .unwrap_or_else(|| panic!("no `{surface}` row in the snapshot"))
    }

    #[test]
    fn privacy_snapshot_reports_every_surface() {
        let wired = privacy_backend();
        let rows = pollster::block_on(wired.backend.privacy_snapshot()).unwrap();

        // The five backend-owned surfaces are present with live reads.
        assert_eq!(row(&rows, "index").usage, "1 documents");
        assert_eq!(row(&rows, "notes").usage, "0 notes");
        assert_eq!(row(&rows, "history").usage, "0 entries");
        assert_eq!(row(&rows, "audit").usage, "0 runs");
        assert_eq!(row(&rows, "models:chat").usage, "7 bytes");
        // Every row answers "where" — a non-empty location.
        for surface in ["index", "notes", "history", "audit", "models:chat"] {
            assert!(
                !row(&rows, surface).location.is_empty(),
                "{surface} row has no location"
            );
        }
    }

    #[test]
    fn privacy_clear_index_deletes_documents() {
        let wired = privacy_backend();
        let service = wired.backend.search.as_ref().unwrap();
        assert_eq!(service.len(), 1, "precondition: one indexed document");

        let summary = pollster::block_on(wired.backend.privacy_clear("index".to_string())).unwrap();
        assert_eq!(summary, "cleared 1 documents");
        // State dump: the index itself is empty, and the empty state
        // is persisted — a reload from disk sees zero documents too.
        assert_eq!(service.len(), 0);
        let (reloaded, load) =
            soryn_ai::SearchService::open_at(&soryn_ai::SearchService::default_data_dir());
        assert!(matches!(load, soryn_ai::IndexLoad::Loaded(_)));
        assert_eq!(reloaded.len(), 0, "the deletion survives restart");
    }

    #[test]
    fn privacy_clear_notes_deletes_notes() {
        let wired = privacy_backend();
        let service = wired.backend.search.as_ref().unwrap();
        let notes = wired.backend.notes.as_ref().unwrap();
        notes
            .create(
                service,
                Some("privacy-test-note".to_string()),
                soryn_ai::NoteFields {
                    title: "Remember this".to_string(),
                    body: "A body worth keeping".to_string(),
                    tags: Vec::new(),
                    notebook: None,
                    anchor: soryn_ai::NoteAnchor::File {
                        path: "~/scans/invoice-2024-002.pdf".to_string(),
                    },
                },
                0,
            )
            .expect("note created");
        assert_eq!(notes.list().len(), 1, "precondition: one note");

        let summary = pollster::block_on(wired.backend.privacy_clear("notes".to_string())).unwrap();
        assert_eq!(summary, "cleared 1 notes");
        // State dump: the store is empty and the empty store persisted.
        assert!(notes.list().is_empty());
        let (reloaded, _) =
            soryn_ai::NoteStore::open_at(soryn_ai::SearchService::default_data_dir().as_path());
        assert!(reloaded.list().is_empty(), "the deletion survives restart");
    }

    #[test]
    fn privacy_clear_history_deletes_entries() {
        let wired = privacy_backend();
        let settings = Arc::clone(&wired.backend.settings);
        pollster::block_on(settings.update(|s| {
            s.record_search("invoice", 0);
            s.record_search("globe", 1);
        }))
        .expect("history recorded");
        let live = pollster::block_on(settings.get());
        assert_eq!(live.search_history().len(), 2, "precondition: two entries");

        let summary =
            pollster::block_on(wired.backend.privacy_clear("history".to_string())).unwrap();
        assert_eq!(summary, "cleared search history");
        // State dump: the store's list is empty, and the persisted
        // file (a fresh open) has no entries either.
        let live = pollster::block_on(settings.get());
        assert!(live.search_history().is_empty());
        let reloaded =
            soryn_core::SettingsStore::open_at(&wired._settings_dir.path().join("soryn.toml"))
                .expect("reload");
        assert!(
            pollster::block_on(reloaded.get())
                .search_history()
                .is_empty(),
            "the deletion survives restart"
        );
    }

    #[test]
    fn privacy_clear_audit_deletes_records() {
        let wired = privacy_backend();
        let log =
            soryn_automation::AuditLog::in_dir(&wired._settings_dir.path().join("automations"));
        log.append(&soryn_automation::AuditRecord::now(
            "tidy-downloads",
            "manual",
            "ok",
            None,
            vec![],
            12,
        ))
        .expect("record appended");
        assert_eq!(log.records().unwrap().len(), 1, "precondition: one run");

        let summary = pollster::block_on(wired.backend.privacy_clear("audit".to_string())).unwrap();
        assert_eq!(summary, "cleared 1 audit records");
        // State dump: the file is gone — a fresh log over the same
        // path reads zero records.
        let fresh =
            soryn_automation::AuditLog::in_dir(&wired._settings_dir.path().join("automations"));
        assert_eq!(
            fresh.records().unwrap().len(),
            0,
            "the deletion survives restart"
        );
    }

    #[test]
    fn privacy_clear_models_deletes_model_files() {
        let wired = privacy_backend();
        let model_file = wired._model_dir.path().join("model.safetensors");
        assert!(model_file.exists(), "precondition: the model file exists");

        let summary =
            pollster::block_on(wired.backend.privacy_clear("models".to_string())).unwrap();
        assert_eq!(summary, "deleted model files (7 bytes)");
        // State dump: the file is gone; the directory (user-owned)
        // remains; a subdirectory and its contents were never touched.
        assert!(!model_file.exists());
        assert!(wired._model_dir.path().exists());
    }

    #[test]
    fn privacy_clear_unknown_surface_fails_typed() {
        let wired = privacy_backend();
        let error = pollster::block_on(wired.backend.privacy_clear("nope".to_string()))
            .expect_err("unknown surface is a typed error");
        assert!(error.to_string().contains("nope"));
    }

    #[test]
    fn privacy_clear_analytics_is_the_shells_state() {
        let wired = privacy_backend();
        let error = pollster::block_on(wired.backend.privacy_clear("analytics".to_string()))
            .expect_err("analytics never routes through the backend");
        assert!(error.to_string().contains("in-memory"));
    }

    /// D6.4 integration: the dashboard reflects the stage-2/5
    /// persistence surfaces — the same service the registry's
    /// search.query reads is the one the rows count, and a note
    /// created through the notes capability shows in the notes row.
    #[test]
    fn privacy_dashboard_reflects_the_persistence_surfaces() {
        let wired = privacy_backend();
        let service = wired.backend.search.as_ref().unwrap();
        let notes = wired.backend.notes.as_ref().unwrap();

        notes
            .create(
                service,
                None,
                soryn_ai::NoteFields {
                    title: "Follow up".to_string(),
                    body: "Ask about the invoice total".to_string(),
                    tags: Vec::new(),
                    notebook: None,
                    anchor: soryn_ai::NoteAnchor::Search {
                        query: "invoice".to_string(),
                    },
                },
                0,
            )
            .expect("note created");

        let rows = pollster::block_on(wired.backend.privacy_snapshot()).unwrap();
        // The note is indexed into the SAME service the index row
        // counts: 1 corpus document + 1 note = 2 documents. That
        // sharing IS the stage-2/5 integration — one store, both rows.
        assert_eq!(row(&rows, "index").usage, "2 documents");
        assert_eq!(row(&rows, "notes").usage, "1 notes");
        // The location lines name the real stage-2/5 stores.
        assert!(row(&rows, "index").location.contains("index.json"));
        assert!(row(&rows, "notes").location.contains("notes"));
    }
}
