//! Registry-backed bridges: the orchestrator-side implementations of the
//! automation and plugin capability bridges, both forwarding to
//! `CapabilityRegistry::invoke` (spec: art_F65AXbqf, "Automatic use").
//!
//! The "automatic use" rule is structural, not new plumbing: automations
//! and plugins are first-class registry citizens, so every call either one
//! makes is scope-checked, planned, and traced exactly like a shell intent.
//! These bridges are that rule's wiring — neither adds a power of its own:
//!
//! - [`RegistryAutomationBridge`] gives a LuaJIT automation one action
//!   (`ai` + `capability`) that invokes a named registry capability with a
//!   JSON payload. A registry denial maps to the automation host's typed
//!   [`BridgeError::Denied`], so scripts `pcall`-match
//!   `automation.denied` exactly as for any other gate refusal.
//! - [`FsPluginBridge`] is the host side behind the `app.v1` facade: file
//!   reads run host-side over `std::fs`, strictly under the plugin's
//!   approved path grants — the plugin never touches the filesystem
//!   itself.
//!
//! Runtime note: the bridges are sync traits (script hosts are blocking
//! runtimes), so they cross into the async registry with
//! `pollster::block_on`. That is safe from a plain (non-async) thread —
//! the e2e drives scripts on ordinary test threads — and the registry
//! future needs no ambient tokio runtime (no timers, no spawns).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use soryn_automation::{BridgeError, Capability, CapabilityBridge};
use soryn_core::{CapabilityRegistry, CoreError, Principal};
use soryn_plugins::{PluginBridge, PluginBridgeError};

/// The one action the automation bridge exposes on its `ai` namespace: a
/// pass-through capability invocation into the registry. Args carry the
/// registry capability name (`capability`) and its JSON input (`input`).
pub const AUTOMATION_INVOKE_ACTION: &str = "capability";

/// Per-script automation grants, wired at approval time. Scripts get
/// nothing they were not granted — the bridge checks the script's own
/// grants before touching the registry, and the registry's scope check
/// applies again on every invocation.
pub type ScriptGrants = BTreeMap<String, Vec<Capability>>;

/// The automation host's bridge, implemented over the registry.
pub struct RegistryAutomationBridge {
    registry: Arc<CapabilityRegistry>,
    principal: Principal,
    grants: ScriptGrants,
}

impl RegistryAutomationBridge {
    /// Assemble over a registry, acting as `principal` with per-script
    /// capability grants already approved through the permission flow.
    pub fn new(
        registry: Arc<CapabilityRegistry>,
        principal: Principal,
        grants: ScriptGrants,
    ) -> Self {
        Self {
            registry,
            principal,
            grants,
        }
    }
}

impl CapabilityBridge for RegistryAutomationBridge {
    fn granted(&self, script: &str) -> Vec<Capability> {
        self.grants.get(script).cloned().unwrap_or_default()
    }

    fn invoke(
        &self,
        script: &str,
        capability: Capability,
        action: &str,
        args: Value,
    ) -> Result<Value, BridgeError> {
        // Per-script approval first: an ungranted script never reaches the
        // registry, mirroring the stub-bridge contract the automation host
        // tests pin.
        if !self.granted(script).contains(&capability) {
            return Err(BridgeError::Denied(capability));
        }
        let name = args
            .get("capability")
            .and_then(Value::as_str)
            .ok_or_else(|| BridgeError::Failed {
                capability,
                action: action.to_string(),
                message: "args missing string field 'capability'".to_string(),
            })?;
        // `ai` and `scene` share the invoke action: both are pass-through
        // namespaces over the registry's capability surface, and the real
        // gate is the registry's own scope/tier/policy check on the named
        // capability (`scene.preset.apply` included). A script granted
        // `scene` can therefore apply presets — and nothing else — while
        // one granted only `ai` never reaches the scene capability.
        if !matches!(capability, Capability::Ai | Capability::Scene)
            || action != AUTOMATION_INVOKE_ACTION
        {
            return Err(BridgeError::UnknownAction {
                capability,
                action: action.to_string(),
            });
        }
        let input = args.get("input").cloned().unwrap_or_else(|| json!({}));

        // The gate itself: scope check, execution, and trace are the
        // registry's, not ours. A registry denial maps to the automation
        // host's typed `Denied` — from the script's seat the outcome is
        // the same refusal shape as any other ungranted call, so scripts
        // pcall-match one tag (`automation.denied`) for the whole gate.
        match pollster::block_on(self.registry.invoke(name, &self.principal, input)) {
            Ok(output) => Ok(output),
            // Scope, tier, and now user-policy denials (0.4 D6.2) are the
            // same gate from the script's seat: one typed refusal shape
            // (`automation.denied`) covers all of them, so scripts
            // pcall-match one tag for the whole gate. The user policy's
            // ask blocks the run until the session approval exists — the
            // same refusal, for the same reason: not granted right now.
            Err(CoreError::PermissionDenied { .. })
            | Err(CoreError::TierDenied { .. })
            | Err(CoreError::CapabilityPolicyDenied { .. })
            | Err(CoreError::CapabilityPolicyAsk { .. }) => Err(BridgeError::Denied(capability)),
            Err(other) => Err(BridgeError::Failed {
                capability,
                action: action.to_string(),
                message: other.to_string(),
            }),
        }
    }
}

/// The plugin host's bridge, implemented over the host filesystem. The
/// `fs_read` roots are the manifest grants a user approved (via
/// `PermissionStore::request`/`approve`); every read re-checks its path
/// against them — checks happen at the operation, not at load.
pub struct FsPluginBridge {
    fs_read_grants: Vec<String>,
}

impl FsPluginBridge {
    /// Assemble with the approved fs-read path roots.
    pub fn new(fs_read_grants: Vec<String>) -> Self {
        Self { fs_read_grants }
    }
}

impl PluginBridge for FsPluginBridge {
    fn granted(&self, _plugin: &str) -> Vec<String> {
        if self.fs_read_grants.is_empty() {
            Vec::new()
        } else {
            // The facade's scope for the fs namespace (hostapi.rs `scope_for`).
            vec!["plugin.fs".to_string()]
        }
    }

    fn invoke(
        &self,
        _plugin: &str,
        capability: &str,
        action: &str,
        args: Value,
    ) -> Result<Value, PluginBridgeError> {
        match (capability, action) {
            ("fs", "read") => {
                let path = args.get("path").and_then(Value::as_str).ok_or_else(|| {
                    PluginBridgeError::Failed {
                        capability: capability.to_string(),
                        action: action.to_string(),
                        message: "args missing string field 'path'".to_string(),
                    }
                })?;
                // Deny at the operation: the path must sit under an
                // approved grant, re-checked on every read.
                if !self
                    .fs_read_grants
                    .iter()
                    .any(|grant| soryn_plugins::path_is_under_grant(path, grant))
                {
                    return Err(PluginBridgeError::Denied {
                        capability: capability.to_string(),
                    });
                }
                std::fs::read_to_string(path)
                    .map(|text| json!({ "path": path, "text": text }))
                    .map_err(|error| PluginBridgeError::Failed {
                        capability: capability.to_string(),
                        action: action.to_string(),
                        message: error.to_string(),
                    })
            }
            _ => Err(PluginBridgeError::UnknownAction {
                capability: capability.to_string(),
                action: action.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::Scope;
    use soryn_plugins::parse_manifest;

    /// The demo assembly the e2e pins: lab capabilities from soryn-lab's
    /// reference backend plus a real Rhai plugin run through its manifest
    /// quotas, both registered as plannable registry capabilities.
    fn demo_registry(grant_root: &str, invoices: &str) -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        soryn_lab::register_lab_capabilities(&registry, Arc::new(soryn_lab::LocalLab))
            .expect("lab capabilities must register");

        // A real plugin: manifest parsed, source compiled and run under
        // its quotas, reading the granted file through the facade.
        let manifest_text = format!(
            "name = \"invoice-demo\"\nversion = \"0.1.0\"\ndescription = \"Counts invoice lines in the granted scans file\"\n\n[capabilities]\nfs_read = [\"{grant_root}\"]\n"
        );
        let manifest = parse_manifest(&manifest_text).expect("demo manifest parses");
        let source = format!(
            "let content = app.v1.fs.read(\"{invoices}\")\nlet parts = content.text.split(\"Invoice\")\nlet invoices = parts.len() - 1\n#{{ invoices: invoices, read_from: content.path }}\n"
        );
        let bridge = Arc::new(FsPluginBridge::new(vec![grant_root.to_string()]));
        let bridge: Arc<dyn soryn_plugins::PluginBridge> = bridge;
        let register = soryn_plugins::register_plugin_capability(
            &registry,
            "invoice-demo",
            move |_input| {
                let mut runtime = soryn_plugins::PluginRuntime::new(&manifest, Arc::clone(&bridge));
                runtime
                    .compile(&source)
                    .map_err(|error| error.to_string())?;
                let result = runtime.run().map_err(|error| error.to_string())?;
                let invocations: Vec<Value> = runtime
                    .invocations()
                    .iter()
                    .map(|record| {
                        json!({
                            "capability": record.capability,
                            "action": record.action,
                            "outcome": record.outcome,
                        })
                    })
                    .collect();
                Ok(
                    json!({ "plugin": "invoice-demo", "result": result, "invocations": invocations }),
                )
            },
        );
        pollster::block_on(register).expect("plugin capability must register");
        registry
    }

    fn grant(registry: &CapabilityRegistry, principal: &Principal, scope: &str) {
        soryn_core::grant_scope(registry, principal.clone(), Scope::new(scope));
    }

    #[test]
    fn automation_bridge_runs_a_registry_capability_end_to_end() {
        let root = std::env::temp_dir().join("soryn-e2e-bridge-ok");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("invoices.txt");
        std::fs::write(&file, "Invoice 0012\nnote\nInvoice 0013\n").unwrap();
        let registry = demo_registry(root.to_str().unwrap(), file.to_str().unwrap());

        let principal = Principal::new("soryn.shell");
        let mut grants: ScriptGrants = BTreeMap::new();
        grants.insert("invoice-summary".to_string(), vec![Capability::Ai]);
        let bridge = Arc::new(RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            grants,
        ));
        grant(&registry, &principal, "lab.usage_analytics");
        grant(&registry, &principal, "plugin.invoice-demo.run");

        // Drive the bridge the way a script host does — synchronously.
        let outcome = bridge
            .invoke(
                "invoice-summary",
                Capability::Ai,
                "capability",
                json!({
                    "capability": "lab.usage_analytics",
                    "input": { "events": [
                        { "kind": "open", "timestamp_ms": 1000 },
                        { "kind": "open", "timestamp_ms": 2000 },
                        { "kind": "search", "timestamp_ms": 3000 }
                    ] }
                }),
            )
            .expect("granted call passes the gate");
        assert_eq!(outcome["counts"][0]["kind"], "open");
        assert_eq!(outcome["counts"][0]["count"], 2);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn automation_denial_is_typed_not_silent() {
        let root = std::env::temp_dir().join("soryn-e2e-bridge-denied");
        std::fs::create_dir_all(&root).unwrap();
        let registry = demo_registry(root.to_str().unwrap(), root.join("x.txt").to_str().unwrap());
        let principal = Principal::new("soryn.shell");
        // The lab scope is deliberately NOT granted: the registry gate
        // denies, and the bridge maps it to the automation host's typed
        // denial so the script sees `automation.denied`.
        let bridge = RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            BTreeMap::from([("invoice-summary".to_string(), vec![Capability::Ai])]),
        );
        grant(&registry, &principal, "plugin.invoice-demo.run");

        let bridge = Arc::new(bridge);
        let outcome = bridge.invoke(
            "invoice-summary",
            Capability::Ai,
            "capability",
            json!({ "capability": "lab.usage_analytics", "input": {} }),
        );
        match outcome {
            Err(BridgeError::Denied(capability)) => assert_eq!(capability, Capability::Ai),
            other => panic!("expected a typed denial, got {other:?}"),
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn automation_user_policy_deny_blocks_the_run_typed() {
        // 0.4 D6.2 AC: the user's own deny policy blocks the automation
        // path like every other transport — the registry gate refuses,
        // and the bridge maps it to the same typed `automation.denied`
        // the script pcall-matches. Granted scope changes nothing: the
        // policy deny sits ahead of the scope check by design.
        let root = std::env::temp_dir().join("soryn-e2e-bridge-user-policy");
        std::fs::create_dir_all(&root).unwrap();
        let registry = demo_registry(root.to_str().unwrap(), root.join("x.txt").to_str().unwrap());
        let principal = Principal::new("soryn.shell");
        let bridge = Arc::new(RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            BTreeMap::from([("invoice-summary".to_string(), vec![Capability::Ai])]),
        ));
        grant(&registry, &principal, "lab.usage_analytics");
        soryn_core::install_user_policy(
            &registry,
            Some(soryn_core::UserPolicy::new(vec![
                soryn_core::CapabilityPolicyEntry {
                    capability: "lab.*".to_string(),
                    effect: soryn_core::PolicyEffect::Deny,
                },
            ])),
        );

        let outcome = bridge.invoke(
            "invoice-summary",
            Capability::Ai,
            "capability",
            json!({ "capability": "lab.usage_analytics", "input": {} }),
        );
        match outcome {
            Err(BridgeError::Denied(capability)) => assert_eq!(capability, Capability::Ai),
            other => panic!("expected the typed automation denial, got {other:?}"),
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scene_grant_drives_the_registry_capability_and_denial_stays_typed() {
        // Stage 5: a script granted `scene` reaches the registry through
        // the same invoke action — the scene capability's own scope gate
        // decides, exactly as it does for the shell principal.
        let root = std::env::temp_dir().join("soryn-e2e-bridge-scene");
        std::fs::create_dir_all(&root).unwrap();
        let registry = demo_registry(root.to_str().unwrap(), root.join("x.txt").to_str().unwrap());
        let principal = Principal::new("soryn.shell");

        let mut grants: ScriptGrants = BTreeMap::new();
        grants.insert("scene-pack".to_string(), vec![Capability::Scene]);
        let bridge = Arc::new(RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            grants,
        ));

        // The scene scope is deliberately NOT granted first: the typed
        // denial is the pack-without-grant acceptance case.
        let denied = bridge.invoke(
            "scene-pack",
            Capability::Scene,
            "capability",
            json!({ "capability": "lab.usage_analytics", "input": {} }),
        );
        match denied {
            Err(BridgeError::Denied(capability)) => assert_eq!(capability, Capability::Scene),
            other => panic!("expected a typed denial, got {other:?}"),
        }

        // Granting the scope lets the same call through the gate.
        grant(&registry, &principal, "lab.usage_analytics");
        let outcome = bridge
            .invoke(
                "scene-pack",
                Capability::Scene,
                "capability",
                json!({ "capability": "lab.usage_analytics", "input": { "events": [
                    { "kind": "open", "timestamp_ms": 1000 }
                ] } }),
            )
            .expect("granted scene call passes the gate");
        assert_eq!(outcome["total"], 1, "registry output passes through");

        std::fs::remove_dir_all(&root).ok();
    }

    // ---- D1.5: notes through the automation bridge ----

    /// A registry with the real `notes.manage` capability over a tempdir
    /// store — the same registration the shell assembly runs
    /// (core_bridge.rs), minus the model-backed capabilities.
    fn notes_registry(
        root: &std::path::Path,
    ) -> (
        Arc<CapabilityRegistry>,
        Arc<soryn_ai::NoteStore>,
        std::path::PathBuf,
    ) {
        let data_dir = root.join("notes-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (store, load) = soryn_ai::NoteStore::open_at(&data_dir);
        assert_eq!(load, soryn_ai::NotesLoad::Absent);
        let registry = Arc::new(CapabilityRegistry::new());
        soryn_ai::register_notes_capability(
            &registry,
            Arc::new(soryn_ai::SearchService::new()),
            Arc::clone(&store),
            Scope::new(soryn_ai::NOTES_CAPABILITY),
        )
        .expect("notes.manage registers");
        (registry, store, data_dir)
    }

    /// The canonical notes-creating automation: one `automation.call`
    /// under the `ai` grant, returning the created note's id.
    const NOTE_CREATE_SCRIPT: &str = r#"
local result = automation.call("ai", "capability", {
  capability = "notes.manage",
  input = {
    operation = "create",
    title = "Follow up",
    body = "Re-check the March duplicate",
    anchor = { kind = "file", path = "~/scans/invoice.pdf" }
  }
})
return { id = result.note.id }
"#;

    #[test]
    fn automation_creates_a_note_through_the_bridge_and_audits_it() {
        let root = std::env::temp_dir().join(format!(
            "soryn-bridge-notes-ok-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let (registry, store, _data_dir) = notes_registry(&root);
        let principal = Principal::new("soryn.shell");
        let bridge = Arc::new(RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            BTreeMap::from([("note-taker".to_string(), vec![Capability::Ai])]),
        ));
        grant(&registry, &principal, soryn_ai::NOTES_CAPABILITY);

        // Drive the script the way the automation host does: a LuaJIT
        // run over the bridge-backed capability API.
        let runtime = soryn_automation::ScriptRuntime::new(
            "note-taker",
            Arc::clone(&bridge) as Arc<dyn CapabilityBridge>,
            soryn_automation::TimeoutConfig::default(),
        )
        .expect("runtime assembles");
        let result = runtime.run(NOTE_CREATE_SCRIPT).expect("the script runs");
        let id = result["id"].as_str().expect("the script returns the id");
        assert!(id.starts_with("note-"), "generated note id, got {id}");

        // The note really exists in the store the capability owns.
        assert!(store.get(id).is_some(), "the note was created");

        // The run is audited: one invocation record, outcome ok.
        let records = runtime.invocations();
        assert_eq!(records.len(), 1, "one audited invocation");
        assert_eq!(records[0].capability, "ai");
        assert_eq!(records[0].action, "capability");
        assert_eq!(records[0].outcome, "ok");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn automation_notes_deny_policy_blocks_the_note_typed() {
        let root = std::env::temp_dir().join(format!(
            "soryn-bridge-notes-denied-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let (registry, store, _data_dir) = notes_registry(&root);
        let principal = Principal::new("soryn.shell");
        let bridge = Arc::new(RegistryAutomationBridge::new(
            Arc::clone(&registry),
            principal.clone(),
            BTreeMap::from([("note-taker".to_string(), vec![Capability::Ai])]),
        ));
        // The scope is granted — the deny comes from the user's own
        // policy, which sits ahead of the scope check by design.
        grant(&registry, &principal, soryn_ai::NOTES_CAPABILITY);
        soryn_core::install_user_policy(
            &registry,
            Some(soryn_core::UserPolicy::new(vec![
                soryn_core::CapabilityPolicyEntry {
                    capability: "notes.*".to_string(),
                    effect: soryn_core::PolicyEffect::Deny,
                },
            ])),
        );

        let runtime = soryn_automation::ScriptRuntime::new(
            "note-taker",
            Arc::clone(&bridge) as Arc<dyn CapabilityBridge>,
            soryn_automation::TimeoutConfig::default(),
        )
        .expect("runtime assembles");
        let outcome = runtime.run(NOTE_CREATE_SCRIPT);
        match outcome {
            Err(soryn_automation::AutomationError::Script(message)) => {
                assert!(
                    message.contains(soryn_automation::DENIED_ERROR_TAG),
                    "the script sees the typed denial tag: {message}"
                );
            }
            other => panic!("expected a typed script denial, got {other:?}"),
        }

        // Nothing was written: the deny is fail-closed.
        assert!(store.list().is_empty(), "a denied create writes no note");

        // The denial is audited like every invocation.
        let records = runtime.invocations();
        assert_eq!(records.len(), 1, "one audited invocation");
        assert_eq!(records[0].outcome, "denied");

        std::fs::remove_dir_all(&root).ok();
    }
}
