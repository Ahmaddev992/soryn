//! SORYN plugins — the third-party plugin host (stage 2, D2).
//!
//! A Rhai scripting host for marketplace plugins, mirroring the
//! soryn-automation shape: a bridge trait injected at construction, a
//! manifest-first capability grant flow mapped onto soryn-core's
//! approval store, per-plugin quotas with structured suspension, and a
//! versioned `app.v1` facade.
//!
//! # Trust model (spec: art_oGldoTy8, "Scripting & Plugins")
//!
//! A plugin is *untrusted* code. Rhai's interpreter limits (operations,
//! call levels, string/array/map sizes, the `on_progress` wall-clock
//! budget) are defense in depth, not a security boundary — Rhai's own
//! docs are explicit. The security model is layered:
//!
//! 1. **Manifest first.** A plugin declares every capability it wants
//!    in `plugin.toml` before execution; undeclared operations are
//!    denied at the operation, mid-execution, not just at load.
//! 2. **The bridge is the gate.** Every facade call crosses
//!    [`PluginBridge::invoke`], which the orchestrator implements over
//!    `CapabilityRegistry::invoke` — scoped permissions and the
//!    plan/execute trace apply with zero engine changes.
//! 3. **Quotas suspend, never panic.** A plugin that breaches a quota
//!    is suspended with a structured, kind()-tagged error; the host
//!    keeps running.
//! 4. **Process isolation (D3).** Unsigned-publisher plugins run in a
//!    helper process; this crate is the in-process core that host wraps.
//!    Since D7.2 the rule is *enforced*, not documented:
//!    [`signature::classify_package`] verifies a package's publisher
//!    signature before anything loads — a verified package may take the
//!    in-process path; unsigned or untrusted ones are routed to the
//!    helper, quotas always.
//!
//! # Registry integration
//!
//! [`register_plugin_capability`] registers a plugin's `run` entry
//! point as `plugin.<name>.run` — a natural token for the fallback
//! planner — requiring the `plugin.<name>.run` scope, exactly the
//! `register_kernel_capabilities` precedent from soryn-native.
mod bulk;
mod catalog;
mod error;
mod facade;
mod helper;
mod helper_client;
mod hostapi;
mod hotreload;
mod manifest;
mod package;
mod registry;
pub mod review;
mod review_store;
mod runtime;
mod sandbox;
mod signature;
mod split;

pub use bulk::{install_bulk_set, BulkInstallReport};
#[cfg(feature = "catalog-download")]
pub use catalog::HttpsCatalogFetcher;
pub use catalog::{
    catalog_url, catalog_url_resolved, compare_versions, default_plugin_dir, fetch_entry_package,
    fetch_verified_catalog, fetcher_for_url, install_from_catalog, parse_catalog,
    parse_catalog_signature, read_installed, sign_catalog, uninstall_plugin, verify_catalog,
    verify_entry_gates, CatalogEntry, CatalogFetcher, CatalogManifest, FileCatalogFetcher,
    InstallOutcome, InstalledPlugin, CATALOG_FILE, CATALOG_FORMAT_VERSION, CATALOG_SIGNATURE_FILE,
    CATALOG_URL_ENV, INSTALLED_FILE, PLUGIN_DIR_ENV,
};
pub use error::{
    bridge_error_to_rhai_string, PluginBridgeError, PluginError, Suspension, SuspensionReason,
    DENIED_ERROR_TAG, SUSPENDED_TAG,
};
pub use facade::{
    dynamic_from_json, AppV1, FileContent, FileInfo, OpaqueId, Subscription, FACADE_VERSION,
};
pub use helper::{FakeSandbox, HelperConfig, HelperHost};
pub use helper_client::{parse_endpoint, run_session, POLL_INTERVAL};
pub use hotreload::{
    checksums_for_plugins, plugin_checksum, read_plugin_source, reload_plan, sync_plugins_dir,
    PluginChecksum, PluginChecksums, ReloadAction, PLUGIN_EXTENSIONS, SCRIPT_EXTENSION,
};
pub use manifest::{
    load_manifest, parse_manifest, path_is_under_grant, request_manifest_grants, validate_manifest,
    PluginCapabilities, PluginManifest, Quota, MANIFEST_FILE,
};
pub use package::{
    pack_plugin, pack_verified, parse_package, unpack_plugin, PackageMetadata, PluginPackage,
    PACKAGE_EXTENSION, PACKAGE_FORMAT_VERSION, PACKAGE_MAGIC,
};
pub use registry::register_plugin_capability;
pub use review_store::{
    load_signing_key, public_key_hex, trust_store_for, Approval, LedgerAction, LedgerRecord,
    SubmissionId as StoreSubmissionId, SubmissionStore,
};
pub use runtime::{InvocationLog, InvocationRecord, PluginBridge, PluginRuntime};
pub use sandbox::{
    HelperSpec, ProcessSandbox, SandboxError, SandboxLimits, SandboxProcess, SpawnSandbox,
};
pub use signature::{
    classify_package, parse_signature, sign_package, signature_sidecar_name, verify_package,
    PackageSignature, PackageTrust, PublisherTrustStore, TrustDeficiency, TrustedPublisher,
    SIGNATURE_EXTENSION,
};
pub use split::{
    attribute_split, CurrencyTotals, PurchaseRecord, SplitAttribution, SplitSummary,
    CREATOR_SHARE_BPS, PLATFORM_SHARE_BPS,
};
// The hardened Windows spawn path is part of the crate's public API: the
// desktop assembly (stage-2 D6/shell wiring) selects it there. Compile-tested
// on the windows matrix; unix builds never construct it, so without this
// re-export the whole implementation tree reads as dead code.
#[cfg(windows)]
pub use sandbox::windows::WindowsSandbox;

use soryn_core::ComponentInfo;

/// This host's identity card, for the shell status line.
pub fn info() -> ComponentInfo {
    ComponentInfo {
        name: "soryn-plugins",
        version: env!("CARGO_PKG_VERSION"),
    }
}

/// Crate version, reported by the shell status line.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;

    /// Records every invocation and answers according to the test's
    /// script — the StubBridge house pattern: the test plays the
    /// permission gate exactly as soryn-core's registry would.
    struct StubBridge {
        granted: Vec<String>,
        invocations: StdMutex<Vec<(String, String, serde_json::Value)>>,
    }

    impl StubBridge {
        fn new(granted: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                granted: granted.iter().map(|s| s.to_string()).collect(),
                invocations: StdMutex::new(Vec::new()),
            })
        }

        fn invocations(&self) -> Vec<(String, String, serde_json::Value)> {
            self.invocations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl PluginBridge for StubBridge {
        fn granted(&self, _plugin: &str) -> Vec<String> {
            self.granted.clone()
        }

        fn invoke(
            &self,
            _plugin: &str,
            capability: &str,
            action: &str,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, PluginBridgeError> {
            self.invocations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((capability.to_string(), action.to_string(), args.clone()));

            // The permission gate lives host-side: deny anything the
            // plugin was not granted, exactly as the registry would.
            let scope = format!("plugin.{capability}");
            if !self.granted.contains(&scope) {
                return Err(PluginBridgeError::Denied {
                    capability: capability.to_string(),
                });
            }

            match (capability, action) {
                ("fs", "read") => Ok(serde_json::json!({
                    "text": format!("contents of {}", args["path"].as_str().unwrap_or(""))
                })),
                ("fs", "info") => Ok(serde_json::json!({ "size": 1024, "readable": true })),
                ("events", "subscribe") => Ok(serde_json::json!({ "id": "evt-1" })),
                ("timers", "schedule") => Ok(serde_json::json!({ "id": "tmr-1" })),
                (_, "fail") => Err(PluginBridgeError::Failed {
                    capability: capability.to_string(),
                    action: action.to_string(),
                    message: "host-side failure".to_string(),
                }),
                _ => Err(PluginBridgeError::UnknownAction {
                    capability: capability.to_string(),
                    action: action.to_string(),
                }),
            }
        }
    }

    fn demo_manifest() -> PluginManifest {
        parse_manifest(
            r#"
            name = "demo-invoice"
            version = "0.1.0"
            description = "Reads the demo scans folder"

            [capabilities]
            fs_read = ["/tmp/demo"]
            events = ["file.created"]
            timers = true
        "#,
        )
        .expect("valid manifest")
    }

    fn runtime_with(manifest: &PluginManifest, bridge: &Arc<StubBridge>) -> PluginRuntime {
        let bridge: Arc<dyn PluginBridge> = Arc::clone(bridge) as _;
        let mut rt = PluginRuntime::new(manifest, bridge);
        rt.compile(
            r#"
            let content = app.v1.fs.read("/tmp/demo/invoice.pdf");
            let info = app.v1.fs.info("/tmp/demo/invoice.pdf");
            let sub = app.v1.events.subscribe("file.created");
            let timer = app.v1.timers.schedule("monthly", 30);
            #{
                text_len: content.text.len(),
                size: info.size,
                sub: sub.id,
                timer: timer.id,
            }
        "#,
        )
        .expect("compiles");
        rt
    }

    #[test]
    fn happy_path_plugin_invokes_granted_capabilities() {
        let bridge = StubBridge::new(&["plugin.fs", "plugin.events", "plugin.timers"]);
        let manifest = demo_manifest();
        let mut rt = runtime_with(&manifest, &bridge);

        let result = rt.run().expect("plugin runs");
        assert_eq!(result["size"], serde_json::json!(1024));
        assert_eq!(result["sub"], serde_json::json!("evt-1"));
        assert_eq!(result["timer"], serde_json::json!("tmr-1"));
        assert!(result["text_len"].is_i64());

        let invocations = bridge.invocations();
        assert_eq!(invocations.len(), 4);
        assert_eq!(
            invocations[0],
            (
                "fs".into(),
                "read".into(),
                serde_json::json!({"path": "/tmp/demo/invoice.pdf"})
            )
        );
        assert_eq!(
            invocations[2],
            (
                "events".into(),
                "subscribe".into(),
                serde_json::json!({"event": "file.created"})
            )
        );

        // The plan strip sees the same, in order, all ok.
        let records = rt.invocations();
        assert_eq!(records.len(), 4);
        assert!(records.iter().all(|r| r.outcome == "ok"));
        assert_eq!(records[0].capability, "fs");
        assert_eq!(records[3].capability, "timers");
    }

    #[test]
    fn permission_denied_at_the_operation_for_undeclared_fs_path() {
        // The manifest grants /tmp/demo only; the script reaches for
        // /etc mid-execution. The operation is denied before the bridge
        // is asked — nothing runs, and the denial is in the log.
        let bridge = StubBridge::new(&["plugin.fs"]);
        let manifest = demo_manifest();
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(
            r#"
            let ok = app.v1.fs.read("/tmp/demo/invoice.pdf");
            let sneaky = app.v1.fs.read("/etc/passwd");
            #{ ok: ok.text, sneaky: sneaky.text }
        "#,
        )
        .expect("compiles");

        let err = rt.run().expect_err("undeclared path must be denied");
        assert_eq!(err.kind(), "script");
        assert!(
            err.to_string().contains("plugin.denied: fs"),
            "typed denial expected, got: {err}"
        );

        // The first read ran; the denied one never reached the bridge.
        let invocations = bridge.invocations();
        assert_eq!(invocations.len(), 1, "only the granted read runs");
        assert_eq!(invocations[0].1, "read");

        // The denial is recorded for the plan strip.
        let records = rt.invocations();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].outcome, "ok");
        assert_eq!(records[1].outcome, "denied");
        assert_eq!(records[1].action, "read");
    }

    #[test]
    fn permission_denied_for_undeclared_event_subscription() {
        // The manifest declares file.created only; the script tries a
        // different event mid-execution.
        let bridge = StubBridge::new(&["plugin.events"]);
        let manifest = demo_manifest();
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(r#" let s = app.v1.events.subscribe("keystroke.logged"); s.id "#)
            .expect("compiles");

        let err = rt.run().expect_err("undeclared event must be denied");
        assert!(err.to_string().contains("plugin.denied: events"));
        assert!(bridge.invocations().is_empty(), "the bridge is never asked");
        assert_eq!(rt.invocations()[0].outcome, "denied");
    }

    #[test]
    fn permission_denied_when_scope_not_approved() {
        // Declared in the manifest but never approved by the user: the
        // bridge's grant list is the approval surface, and it is empty.
        let bridge = StubBridge::new(&[]);
        let manifest = demo_manifest();
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(r#" app.v1.fs.read("/tmp/demo/invoice.pdf") "#)
            .expect("compiles");

        let err = rt.run().expect_err("unapproved scope must be denied");
        assert!(err.to_string().contains("plugin.denied: fs"));
        assert!(bridge.invocations().is_empty());
        assert_eq!(rt.invocations()[0].outcome, "denied");
    }

    #[test]
    fn runaway_script_is_suspended_by_operation_budget() {
        let bridge = StubBridge::new(&[]);
        let mut manifest = demo_manifest();
        manifest.quota.operations = 1_000;
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(
            r#"
            let t = [];
            loop {
                t.push(1);
            }
        "#,
        )
        .expect("compiles");

        let err = rt.run().expect_err("runaway loop must be suspended");
        assert_eq!(err.kind(), "suspended", "expected suspension, got: {err}");
        let suspension = err.suspension().expect("structured suspension");
        assert_eq!(suspension.plugin, "demo-invoice");
        assert_eq!(suspension.reason, SuspensionReason::OperationBudget);

        // Zero side effects: the runaway never reached the bridge.
        assert!(bridge.invocations().is_empty());
    }

    #[test]
    fn runaway_recursion_is_suspended_by_call_levels() {
        let bridge = StubBridge::new(&[]);
        let mut manifest = demo_manifest();
        manifest.quota.call_levels = 32;
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(
            r#"
            fn dive(n) {
                if n <= 0 { 0 } else { dive(n - 1) + 1 }
            }
            dive(10_000)
        "#,
        )
        .expect("compiles");

        let err = rt.run().expect_err("deep recursion must be suspended");
        assert_eq!(err.kind(), "suspended", "got: {err}");
        assert_eq!(
            err.suspension().expect("structured").reason,
            SuspensionReason::CallLevels
        );
    }

    #[test]
    fn host_call_budget_suspends_the_plugin_not_the_host() {
        let bridge = StubBridge::new(&["plugin.fs"]);
        let mut manifest = demo_manifest();
        manifest.quota.host_calls = 3;
        manifest.quota.queue_limit = 100;
        let mut rt = PluginRuntime::new(&manifest, bridge.clone());
        rt.compile(
            r#"
            let total = 0;
            for i in 0..10 {
                total += app.v1.fs.info("/tmp/demo/invoice.pdf").size;
            }
            total
        "#,
        )
        .expect("compiles");

        let err = rt.run().expect_err("over-budget calls must suspend");
        assert_eq!(err.kind(), "suspended");
        assert_eq!(
            err.suspension().expect("structured").reason,
            SuspensionReason::HostCallBudget
        );

        // Exactly the budget's worth of calls went through, no more.
        assert_eq!(bridge.invocations().len(), 3);

        // The host survives and can run another plugin afterwards.
        let bridge2 = StubBridge::new(&["plugin.fs"]);
        let mut rt2 = PluginRuntime::new(&manifest, bridge2.clone());
        rt2.compile(r#" app.v1.fs.info("/tmp/demo/a").size "#)
            .expect("compiles");
        rt2.run().expect("host keeps running after a suspension");
    }

    #[test]
    fn malformed_script_produces_clean_error() {
        let bridge = StubBridge::new(&[]);
        let manifest = demo_manifest();
        let mut rt = PluginRuntime::new(&manifest, bridge);
        let err = rt.compile("return { broken").expect_err("syntax error");
        assert_eq!(err.kind(), "compile", "syntax errors map to Compile: {err}");

        // The host survives and can compile another script afterwards.
        rt.compile("42").expect("runtime recovers");
    }

    #[test]
    fn facade_hides_the_standard_library() {
        // The raw engine ships nothing beyond the language-core
        // packages: no print, no time, no IO, no debug.
        let bridge = StubBridge::new(&[]);
        let manifest = demo_manifest();

        // Unknown facade paths fail. Rhai resolves method calls at
        // runtime, so these are runtime errors rather than compile
        // errors — the gate is that they *fail* and never touch the
        // bridge, which is what the security model needs.
        for script in [
            r#" app.v1.fs.write("/tmp/demo/x", "data") "#,
            r#" app.v2.nothing "#,
            r#" std.some_function() "#,
        ] {
            let mut rt = PluginRuntime::new(&manifest, bridge.clone());
            rt.compile(script).expect("parses");
            let err = rt.run().expect_err("unknown facade path must fail");
            assert_eq!(err.kind(), "script", "script: {script}");
        }
    }

    #[test]
    fn reloaded_runtime_is_fresh() {
        // Hot-reload contract: a new runtime replaces the old one, and
        // the old instance's invocation log does not leak into the
        // replacement's.
        let bridge = StubBridge::new(&["plugin.fs"]);
        let manifest = demo_manifest();

        let mut old = PluginRuntime::new(&manifest, bridge.clone());
        old.compile(r#" app.v1.fs.read("/tmp/demo/a").text "#)
            .expect("old compiles");
        old.run().expect("old runs");
        assert_eq!(old.invocations().len(), 1);

        let fresh = PluginRuntime::new(&manifest, bridge);
        assert!(
            fresh.invocations().is_empty(),
            "no log leakage across reloads"
        );
    }

    #[test]
    fn hot_reload_plan_tracks_add_update_keep_remove() {
        let v1 = plugin_checksum("demo", b"v1");
        let v2 = plugin_checksum("demo", b"v2");
        let other = plugin_checksum("other", b"o");

        let mut previous = std::collections::BTreeMap::new();
        previous.insert("demo".to_string(), v1);
        previous.insert("other".to_string(), other);

        let mut current = std::collections::BTreeMap::new();
        current.insert("demo".to_string(), v2);
        current.insert("newest".to_string(), plugin_checksum("newest", b"n"));

        let plan = reload_plan(&previous, &current);
        assert_eq!(plan["demo"], ReloadAction::Update);
        assert_eq!(plan["other"], ReloadAction::Remove);
        assert_eq!(plan["newest"], ReloadAction::Add);
    }

    #[test]
    fn plugin_capability_denied_then_granted_then_runs_through_registry() {
        // The registry integration: a plugin's run capability is
        // planned and executed through registry.invoke — scoped denial
        // first, then the grant, then the run.
        let registry = std::sync::Arc::new(soryn_core::CapabilityRegistry::new());
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(register_plugin_capability(
                &registry,
                "demo-invoice",
                |input| {
                    let _ = input;
                    Ok(serde_json::json!({ "ran": true }))
                },
            ))
            .expect("registers");

        let user = soryn_core::Principal::new("test.user");

        // Denied without the scope.
        let err = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(registry.invoke("plugin.demo-invoice.run", &user, serde_json::json!(null)))
            .expect_err("denied without scope");
        assert!(
            matches!(err, soryn_core::CoreError::PermissionDenied { .. }),
            "expected PermissionDenied, got: {err:?}"
        );

        // Grant, then run.
        soryn_core::grant_scope(
            &registry,
            user.clone(),
            soryn_core::Scope::new("plugin.demo-invoice.run"),
        );
        let out = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(registry.invoke("plugin.demo-invoice.run", &user, serde_json::json!(null)))
            .expect("runs with the grant");
        assert_eq!(out["ran"], serde_json::json!(true));
    }

    #[test]
    fn version_and_info_are_reported() {
        assert_eq!(info().name, "soryn-plugins");
        assert!(!version().is_empty());
    }
}
