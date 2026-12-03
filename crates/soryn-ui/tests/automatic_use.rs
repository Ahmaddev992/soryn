//! Stage-2 D6 e2e: the "automatic use" rule wired end to end.
//!
//! An automation composes a plugin capability and a lab capability into
//! one plan, executed through `registry.invoke` with visible traces and
//! permission outcomes (spec: art_oGldoTy8, D6):
//!
//! - plan → execute with plugin + lab steps, both traced with outputs;
//! - a denied step interrupts the run fail-closed (the executor's rule);
//! - a LuaJIT automation reaches both capabilities through the
//!   registry-backed bridge, denials typed and logged.
//!
//! The demo assembly registers the lab pipelines behind soryn-lab's
//! `LocalLab` reference backend (deterministic, no sidecar — the default
//! CI is Julia-free) and a real Rhai plugin (manifest + quotas + `app.v1`
//! facade) whose `run` entry point is a plannable `plugin.<name>.run`
//! capability. Every sensitive call crosses the registry gate — there is
//! no bypass path in this test, by construction.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use soryn_automation::{Capability, ScriptRuntime, TimeoutConfig};
use soryn_core::{FallbackPlanner, Principal, RunStatus, Scope, StepOutcome};
use soryn_ui::backend::bridges::{FsPluginBridge, RegistryAutomationBridge, ScriptGrants};
use soryn_ui::backend::core_bridge::CoreBackend;

/// The demo Rhai plugin: reads its granted invoice file through the
/// `app.v1` facade and counts the invoice lines it holds. Pure compute —
/// everything sensitive (the file read) crosses the bridge.
const INVOICE_PLUGIN_SOURCE: &str = r#"
let content = app.v1.fs.read(INVOICE_PATH);
let parts = content.text.split("Invoice");
let invoices = parts.len() - 1;
#{ invoices: invoices, read_from: content.path }
"#;

/// Assemble the demo registry: the three lab capabilities over the
/// reference backend plus one real plugin's run capability. Returns the
/// registry and the plugin file path the manifest grants.
fn demo_registry() -> (Arc<soryn_core::CapabilityRegistry>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "soryn-automatic-use-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let invoices = root.join("invoices.txt");
    std::fs::write(&invoices, "Invoice 0012\nnote\nInvoice 0013\n").unwrap();

    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    soryn_lab::register_lab_capabilities(&registry, Arc::new(soryn_lab::LocalLab))
        .expect("lab capabilities must register");

    // Manifest-first: the plugin declares its fs-read grant; the approved
    // root is what the host-side bridge enforces at every read.
    let manifest_text = format!(
        "name = \"invoicedemo\"\n\
         version = \"0.1.0\"\n\
         description = \"Counts invoice lines in the granted scans file\"\n\
         \n\
         [capabilities]\n\
         fs_read = [\"{}\"]\n",
        root.display()
    );
    let manifest = soryn_plugins::parse_manifest(&manifest_text).expect("demo manifest parses");
    soryn_plugins::validate_manifest(&manifest).expect("demo manifest validates");
    let source =
        INVOICE_PLUGIN_SOURCE.replace("INVOICE_PATH", &format!("\"{}\"", invoices.display()));
    let bridge: Arc<dyn soryn_plugins::PluginBridge> =
        Arc::new(FsPluginBridge::new(vec![root.display().to_string()]));
    let register =
        soryn_plugins::register_plugin_capability(&registry, "invoicedemo", move |_input| {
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
            Ok(json!({
                "plugin": "invoicedemo",
                "result": result,
                "invocations": invocations,
            }))
        });
    pollster::block_on(register).expect("plugin capability must register");

    (registry, invoices)
}

/// Grant one scope to `principal` in `registry`.
fn grant(registry: &soryn_core::CapabilityRegistry, principal: &Principal, scope: &str) {
    soryn_core::grant_scope(registry, principal.clone(), Scope::new(scope));
}

/// The events payload the plan carries; the lab step analyzes it, the
/// plugin step ignores it (its input is the granted file).
fn plan_payload() -> Value {
    json!({ "events": [
        { "kind": "open", "timestamp_ms": 1000 },
        { "kind": "open", "timestamp_ms": 2000 },
        { "kind": "search", "timestamp_ms": 3000 },
        { "kind": "open", "timestamp_ms": 4000 },
        { "kind": "chat", "timestamp_ms": 5000 }
    ] })
}

/// Plan → execute with a plugin step and a lab step in one plan: both run
/// through the registry, both outcomes visible in the trace with outputs.
#[tokio::test]
async fn automatic_use_plan_executes_plugin_and_lab_steps() {
    let (registry, _invoices) = demo_registry();
    let backend = CoreBackend::new(
        Arc::clone(&registry),
        Arc::new(FallbackPlanner),
        Principal::new("soryn.shell"),
    );
    let principal = backend.principal().clone();
    grant(&registry, &principal, soryn_lab::USAGE_ANALYTICS_CAPABILITY);
    grant(&registry, &principal, "plugin.invoicedemo.run");

    // One intent naming both capabilities: the fallback planner turns
    // each capability-name token into a step (catalog order — lab first).
    let report = backend
        .submit_intent_with_payload(
            "run lab.usage_analytics then plugin.invoicedemo.run".to_string(),
            plan_payload(),
            principal,
        )
        .await
        .unwrap();

    assert_eq!(
        report.status,
        RunStatus::Completed,
        "trace: {:?}",
        report.trace
    );
    assert_eq!(report.trace.len(), 2);

    // Step 0 — the lab capability ran through the registry: real pipeline
    // output (3 opens), visibly executed.
    let lab = &report.trace[0];
    assert_eq!(lab.capability, soryn_lab::USAGE_ANALYTICS_CAPABILITY);
    assert_eq!(lab.outcome.kind(), "executed");
    let lab_output = match &lab.outcome {
        StepOutcome::Executed { output } => output.clone(),
        other => panic!("lab step executed, got {other:?}"),
    };
    assert_eq!(lab_output["total"], 5);
    assert_eq!(lab_output["counts"][1]["kind"], "open");
    assert_eq!(lab_output["counts"][1]["count"], 3);

    // Step 1 — the plugin capability ran through the registry: the Rhai
    // script crossed the facade → bridge → fs.read path under its grant,
    // and its invocation log is part of the visible output.
    let plugin = &report.trace[1];
    assert_eq!(plugin.capability, "plugin.invoicedemo.run");
    assert_eq!(plugin.outcome.kind(), "executed");
    let plugin_output = match &plugin.outcome {
        StepOutcome::Executed { output } => output.clone(),
        other => panic!("plugin step executed, got {other:?}"),
    };
    assert_eq!(plugin_output["result"]["invoices"], 2);
    assert!(
        plugin_output["result"]["read_from"].as_str().is_some(),
        "read_from should be present in the plugin result"
    );
    assert_eq!(plugin_output["invocations"][0]["capability"], "fs");
    assert_eq!(plugin_output["invocations"][0]["action"], "read");
    assert_eq!(plugin_output["invocations"][0]["outcome"], "ok");
}

/// The fail-closed rule: a plan whose lab step is denied (scope not
/// granted) interrupts before the plugin step ever runs — the trace shows
/// the typed denial with the missing scope, and nothing after it.
#[tokio::test]
async fn denied_step_interrupts_fail_closed_and_shows_in_the_trace() {
    let (registry, _invoices) = demo_registry();
    let backend = CoreBackend::new(
        Arc::clone(&registry),
        Arc::new(FallbackPlanner),
        Principal::new("soryn.shell"),
    );
    // Only the plugin scope is granted — the lab scope is deliberately
    // withheld.
    let principal = backend.principal().clone();
    grant(&registry, &principal, "plugin.invoicedemo.run");

    let report = backend
        .submit_intent_with_payload(
            "run lab.usage_analytics then plugin.invoicedemo.run".to_string(),
            plan_payload(),
            principal,
        )
        .await
        .unwrap();

    match &report.status {
        RunStatus::Interrupted { error } => {
            assert_eq!(error, "permission_denied", "typed interruption kind");
        }
        other => panic!("expected an interrupted run, got {other:?}"),
    }
    // Fail-closed: exactly one trace record — the denial — and the plugin
    // step never executed.
    assert_eq!(report.trace.len(), 1);
    assert_eq!(
        report.trace[0].capability,
        soryn_lab::USAGE_ANALYTICS_CAPABILITY
    );
    match &report.trace[0].outcome {
        StepOutcome::PermissionDenied { missing_scope } => {
            assert_eq!(missing_scope, soryn_lab::USAGE_ANALYTICS_CAPABILITY);
        }
        other => panic!("expected a permission denial, got {other:?}"),
    }
}

/// An automation composes both capabilities through the registry-backed
/// bridge: one LuaJIT script, two gated calls, results composed in the
/// script's own return value. No bypass — each call crosses
/// `registry.invoke` (scope check + trace) exactly like a shell intent.
#[test]
fn automation_script_composes_plugin_and_lab_capabilities() {
    let (registry, _invoices) = demo_registry();
    let principal = Principal::new("soryn.shell");
    grant(&registry, &principal, soryn_lab::USAGE_ANALYTICS_CAPABILITY);
    grant(&registry, &principal, "plugin.invoicedemo.run");

    let mut grants: ScriptGrants = BTreeMap::new();
    grants.insert("invoice-summary".to_string(), vec![Capability::Ai]);
    let bridge = Arc::new(RegistryAutomationBridge::new(
        Arc::clone(&registry),
        principal,
        grants,
    ));
    let runtime = ScriptRuntime::new("invoice-summary", bridge, TimeoutConfig::default())
        .expect("automation runtime builds");

    // The composition lives in the script: plugin result + lab result in
    // one run, executed the way a script host runs — synchronously.
    let script = r#"
local plugin_out = automation.call("ai", "capability", {
    capability = "plugin.invoicedemo.run",
    input = {}
})
local lab_out = automation.call("ai", "capability", {
    capability = "lab.usage_analytics",
    input = {
        events = {
            { kind = "open", timestamp_ms = 1000 },
            { kind = "open", timestamp_ms = 2000 },
            { kind = "search", timestamp_ms = 3000 },
            { kind = "open", timestamp_ms = 4000 },
            { kind = "chat", timestamp_ms = 5000 }
        }
    }
})
return { plugin = plugin_out, lab = lab_out }
"#;
    let result = runtime
        .run(script)
        .expect("script composes both capabilities");
    let invocations = runtime.invocations();

    // The plugin's count and the lab's analytics, composed by the script.
    assert_eq!(result["plugin"]["result"]["invoices"], 2);
    assert_eq!(result["lab"]["total"], 5);
    assert_eq!(result["lab"]["counts"][1]["count"], 3);

    // Both bridge calls recorded with ok outcomes — the plan strip's raw
    // material.
    assert_eq!(invocations.len(), 2);
    assert!(invocations.iter().all(|record| record.outcome == "ok"));
}

/// A denial inside the automation is typed and visible: the script
/// pcall-matches `automation.denied`, and the invocation log records the
/// denial — never a panic, never a silent failure.
#[test]
fn automation_denial_is_typed_and_visible_in_the_log() {
    let (registry, _invoices) = demo_registry();
    let principal = Principal::new("soryn.shell");
    // Plugin scope granted; the lab scope withheld.
    grant(&registry, &principal, "plugin.invoicedemo.run");

    let mut grants: ScriptGrants = BTreeMap::new();
    grants.insert("invoice-summary".to_string(), vec![Capability::Ai]);
    let bridge = Arc::new(RegistryAutomationBridge::new(
        Arc::clone(&registry),
        principal,
        grants,
    ));
    let runtime = ScriptRuntime::new("invoice-summary", bridge, TimeoutConfig::default())
        .expect("automation runtime builds");

    let script = r#"
local ok, err = pcall(function()
    return automation.call("ai", "capability", {
        capability = "lab.usage_analytics",
        input = { events = {} }
    })
end)
return { ok = ok, err = tostring(err) }
"#;
    let result = runtime.run(script).expect("pcall keeps the script alive");
    let invocations = runtime.invocations();

    assert_eq!(result["ok"], false);
    let message = result["err"].as_str().expect("error is a string");
    assert!(
        message.contains("automation.denied"),
        "typed denial reaches the script: {message}"
    );
    // The log shows the denial — the visible permission outcome.
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0].outcome, "denied");
    assert_eq!(invocations[0].capability, "ai");
}
