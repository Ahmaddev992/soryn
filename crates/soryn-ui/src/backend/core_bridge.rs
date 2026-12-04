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

use serde_json::{json, Value};
use soryn_core::{CoreError, Intent, Planner, Principal};

use super::{
    parse_chat_response, parse_search_response, BackendError, BackendFuture, ChatResponse,
    PluginCatalogSnapshot, PluginInstallOutcome, SearchResponse, ShellBackend, TierStateSnapshot,
};

use crate::scene::model::AuroraScene;
use crate::scene::preset::ScenePresetState;

/// The scope a capability must require for the shell principal to invoke
/// it, and the one the shell's own session is granted at startup.
pub const SHELL_SCOPE: &str = "shell.ui";

/// Registry capability names the shell drives, both owned by soryn-ai
/// (single source of truth).
pub const SEARCH_CAPABILITY: &str = soryn_ai::SEARCH_CAPABILITY;
pub const CHAT_CAPABILITY: &str = soryn_ai::CHAT_CAPABILITY;

/// In-process backend: everything through soryn-core's published API.
pub struct CoreBackend {
    registry: Arc<soryn_core::CapabilityRegistry>,
    executor: Arc<soryn_core::Executor>,
    principal: Principal,
    /// The settings store (D6.1), for the tier panel's display tier —
    /// what `SORYN_TIER` overrides. Shared with the shell; never the
    /// enforcement source (that is the registry's entitlement handle).
    settings: Arc<soryn_core::SettingsStore>,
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
        }
    }

    /// The principal this shell acts as.
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    /// Grant the shell session its scope — the user-approval shortcut for
    /// the shell's own built-ins; plugins and automations get theirs
    /// through the approval flow instead.
    pub fn grant_shell_scope(&self) {
        soryn_core::grant_scope(
            &self.registry,
            self.principal.clone(),
            soryn_core::Scope::new(SHELL_SCOPE),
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

    fn map_core_error(error: CoreError) -> BackendError {
        match error {
            CoreError::UnknownIntent => BackendError::UnknownIntent,
            CoreError::PermissionDenied { scope, .. } => BackendError::PermissionDenied {
                missing_scope: scope.to_string(),
            },
            CoreError::TierDenied { required, .. } => BackendError::TierDenied {
                required_tier: required.to_string(),
            },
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

    fn invoke_capability(&self, name: &'static str, input: Value) -> BackendFuture<Value> {
        let registry = Arc::clone(&self.registry);
        let principal = self.principal.clone();
        Box::pin(async move {
            registry
                .invoke(name, &principal, input)
                .await
                .map_err(Self::map_core_error)
        })
    }
}

impl ShellBackend for CoreBackend {
    fn search(&self, query: String) -> BackendFuture<SearchResponse> {
        let invocation = self.invoke_capability(SEARCH_CAPABILITY, json!({ "query": query }));
        Box::pin(async move {
            let payload = invocation.await?;
            let echoed_query = payload["query"].as_str().unwrap_or_default().to_string();
            parse_search_response(&echoed_query, payload)
        })
    }

    fn chat(&self, message: String) -> BackendFuture<ChatResponse> {
        let invocation = self.invoke_capability(CHAT_CAPABILITY, json!({ "message": message }));
        Box::pin(async move {
            let payload = invocation.await?;
            parse_chat_response(payload)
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

    fn catalog(&self) -> BackendFuture<Vec<soryn_core::CapabilityMetadata>> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move { Ok(registry.list().await) })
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
}

/// Stage-1 registry: the owning crates' capabilities assembled for the
/// shell. `search.query` is soryn-ai's real hybrid search (registered by
/// soryn-ai — the stage-0 UI stub is gone); the kernel capabilities are
/// registered by soryn-native. `chat.respond` remains a stage-0 stub,
/// flagged: the real chat is model-gated, out of scope for stage 1.
pub fn stage1_registry(
    search_service: Arc<soryn_ai::SearchService>,
) -> Arc<soryn_core::CapabilityRegistry> {
    assemble_shell(search_service, AuroraScene::default_scene()).registry
}

/// Assemble the shell over a specific scene model — the headless session
/// builds the scene its frame loop will pump; tests build their own.
pub fn assemble_shell(
    search_service: Arc<soryn_ai::SearchService>,
    scene: AuroraScene,
) -> ShellAssembly {
    let scene_state = Arc::new(ScenePresetState::new(scene));
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    let shell = soryn_core::Scope::new(SHELL_SCOPE);

    // Owning-crate registrations (stage-1 locked decision): the UI bridge
    // only assembles, it never defines another crate's capabilities.
    soryn_ai::register_search_capability(&registry, search_service, shell)
        .expect("search.query must register");
    soryn_native::register_kernel_capabilities(&registry)
        .expect("kernel capabilities must register");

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
    // design).
    soryn_lab::register_lab_capabilities(&registry, soryn_lab::lab_backend_from_env())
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

    // Chat (D5.2): the real Candle generation backend when the `chat`
    // feature is compiled and a chat model directory is configured
    // (`models.chat` in soryn.toml, or its env override — see the D5.4
    // resolution above); the unavailable stub otherwise (same
    // owning-crate pattern as the other model-backed capabilities).
    // Per-token deltas aggregate into the one-shot capability reply
    // until the registry carries a streaming transport; the shell
    // surfaces the typed failure when no model is configured — no
    // canned answers.
    soryn_ai::register_chat_capability(
        &registry,
        soryn_ai::chat_backend_from_dirs(&model_dirs),
        soryn_core::Scope::new(SHELL_SCOPE),
    )
    .expect("chat.respond must register");

    ShellAssembly {
        registry,
        scene: scene_state,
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

    fn backend() -> CoreBackend {
        let registry = stage1_registry(corpus_service());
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

    #[test]
    fn search_resolves_through_soryn_ai() {
        let backend = backend();
        let response = pollster::block_on(backend.search("globex".to_string())).unwrap();
        assert_eq!(response.query, "globex");
        // Only the Globex invoice contains the term; BM25 is lexical,
        // no stemming.
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].path, "~/scans/invoice-2024-002.pdf");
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
        let error = pollster::block_on(backend.search("q".to_string())).unwrap_err();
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
        let error = pollster::block_on(backend.search("q".to_string())).unwrap_err();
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
}
