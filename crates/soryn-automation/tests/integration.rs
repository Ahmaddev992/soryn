//! Integration tests: the five acceptance scenarios plus hot-reload.
//!
//! The stub bridge plays the host: it records invocations so tests can
//! assert what a script actually called, in what order, with what args.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use soryn_automation::{
    script_checksum, BridgeError, Capability, CapabilityBridge, ReloadAction, ScriptRuntime,
    TimeoutConfig,
};

/// Records every invocation and answers according to the test's script.
#[derive(Default)]
struct StubBridge {
    granted: Vec<Capability>,
    invocations: Mutex<Vec<(Capability, String, serde_json::Value)>>,
}

impl StubBridge {
    fn new(granted: &[Capability]) -> Arc<Self> {
        Arc::new(Self {
            granted: granted.to_vec(),
            invocations: Mutex::new(Vec::new()),
        })
    }

    fn invocations(&self) -> Vec<(Capability, String, serde_json::Value)> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl CapabilityBridge for StubBridge {
    fn granted(&self, _script: &str) -> Vec<Capability> {
        self.granted.clone()
    }

    fn invoke(
        &self,
        _script: &str,
        capability: Capability,
        action: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((capability, action.to_string(), args.clone()));

        // The permission gate lives host-side: deny anything the script
        // was not granted, exactly as soryn-core's registry would.
        if !self.granted.contains(&capability) {
            return Err(BridgeError::Denied(capability));
        }

        match (capability, action) {
            (Capability::Timers, "schedule") => Ok(json!({"scheduled": true})),
            (Capability::Files, "watch") => Ok(json!({"watching": true})),
            (Capability::Files, "fail") => Err(BridgeError::Failed {
                capability: Capability::Files,
                action: "fail".to_string(),
                message: "host-side failure".to_string(),
            }),
            _ => Err(BridgeError::UnknownAction {
                capability,
                action: action.to_string(),
            }),
        }
    }
}

fn short_timeout() -> TimeoutConfig {
    TimeoutConfig {
        budget: Duration::from_millis(150),
        instruction_granularity: 64,
    }
}

/// Build a runtime from a concrete stub bridge, coercing to the trait
/// object at one seam.
fn runtime(name: &str, bridge: &Arc<StubBridge>) -> ScriptRuntime {
    let bridge: Arc<dyn CapabilityBridge> = Arc::clone(bridge) as _;
    ScriptRuntime::new(name, bridge, short_timeout()).expect("runtime builds")
}

#[test]
fn happy_path_script_invokes_stub_capability() {
    let bridge = StubBridge::new(&[Capability::Timers, Capability::Files]);
    let rt = runtime("monthly", &bridge);

    let result = rt
        .run(
            r#"
            local caps = automation.capabilities()
            local out = {}
            for _, name in ipairs(caps) do out[name] = true end
            assert(out.timers and out.files, "expected timers+files grants")
            local res = automation.call("timers", "schedule", { every = "month" })
            return { res = res, watching = automation.call("files", "watch", { path = "scans" }).watching }
        "#,
        )
        .expect("script runs");

    assert_eq!(result["res"]["scheduled"], json!(true));
    assert_eq!(result["watching"], json!(true));

    let invocations = bridge.invocations();
    assert_eq!(invocations.len(), 2);
    assert_eq!(
        invocations[0],
        (
            Capability::Timers,
            "schedule".into(),
            json!({"every": "month"})
        )
    );
    assert_eq!(
        invocations[1],
        (Capability::Files, "watch".into(), json!({"path": "scans"}))
    );

    // The plan/execute/result strip sees the same, in order.
    let records = rt.invocations();
    assert_eq!(records[0].capability, "timers");
    assert_eq!(records[0].outcome, "ok");
    assert_eq!(records[1].capability, "files");
}

#[test]
fn permission_denied_surfaces_typed_error_to_script() {
    let bridge = StubBridge::new(&[Capability::Timers]); // no Ai grant
    let rt = runtime("greedy", &bridge);

    let result = rt.run(
        r#"
        local ok, err = pcall(automation.call, "ai", "summarize", {})
        assert(not ok, "call must fail without the grant")
        local msg = tostring(err)
        return { denied = string.find(msg, "automation.denied: ai", 1, true) ~= nil }
    "#,
    );

    let value = result.expect("script handles the denial with pcall");
    assert_eq!(value["denied"], json!(true));
    let (cap, action, _) = &bridge.invocations()[0];
    assert_eq!((*cap, action.as_str()), (Capability::Ai, "summarize"));
}

#[test]
fn io_and_os_libraries_are_blocked() {
    let bridge = StubBridge::new(&[]);
    let rt = runtime("sandboxed", &bridge);

    for name in [
        "io", "os", "debug", "package", "require", "loadfile", "dofile", "jit",
    ] {
        assert!(rt.global_is_nil(name), "{name} must be stripped");
    }

    let result = rt
        .run(
            r#"
            return { io = io, os = os, file = io ~= nil and io.open ~= nil }
        "#,
        )
        .expect("reads of stripped globals return nil, not errors");

    assert_eq!(result["io"], serde_json::Value::Null);
    assert_eq!(result["os"], serde_json::Value::Null);
}

#[test]
fn malformed_script_produces_clean_error() {
    let bridge = StubBridge::new(&[]);
    let rt = runtime("broken", &bridge);

    let err = rt.run("return { broken").expect_err("syntax error");
    assert_eq!(err.kind(), "compile", "syntax errors map to Compile: {err}");

    let err = rt.run("error('boom')").expect_err("runtime error");
    assert_eq!(err.kind(), "script");
    assert!(err.to_string().contains("boom"));

    // The host survives and can run another script afterwards.
    let ok = rt.run("return 1 + 1").expect("runtime recovers");
    assert_eq!(ok, json!(2));
}

#[test]
fn runaway_script_is_killed_by_timeout() {
    let bridge = StubBridge::new(&[]);
    let rt = runtime("spinner", &bridge);

    let err = rt
        .run("local t = {} while true do t[1] = t end return 1")
        .expect_err("infinite loop must be aborted");

    assert_eq!(err.kind(), "timeout", "expected timeout, got: {err}");
    assert!(bridge.invocations().is_empty());
}

#[test]
fn script_cannot_escape_through_denied_capability_name() {
    let bridge = StubBridge::new(&[]);
    let rt = runtime("typos", &bridge);

    let err = rt
        .run("return automation.call('filesystems', 'watch', {})")
        .expect_err("unknown capability name");
    assert!(err.to_string().contains("unknown capability"));
}

#[test]
fn hot_reload_plan_tracks_add_update_keep_remove() {
    let v1 = script_checksum("weekly", b"return 'v1'");
    let v2 = script_checksum("weekly", b"return 'v2'");
    let other = script_checksum("daily", b"return 'd'");

    let mut previous = BTreeMap::new();
    previous.insert("weekly".to_string(), v1.clone());
    previous.insert("daily".to_string(), other.clone());

    let mut current = BTreeMap::new();
    current.insert("weekly".to_string(), v2);
    current.insert("daily".to_string(), other.clone());
    current.insert(
        "hourly".to_string(),
        script_checksum("hourly", b"return 'h'"),
    );

    let plan = soryn_automation::reload_plan(&previous, &current);
    assert_eq!(plan["weekly"], ReloadAction::Update);
    assert_eq!(plan["daily"], ReloadAction::Keep);
    assert_eq!(plan["hourly"], ReloadAction::Add);
    assert!(!plan.contains_key("removed"));
}

#[test]
fn hot_reload_survives_missing_directory() {
    // A scripts dir that vanished entirely is a clean sync error, not a
    // panic — the host must keep running its existing runtimes.
    let err = soryn_automation::sync_scripts_dir(
        std::path::Path::new("/nonexistent-soryn-scripts"),
        &BTreeMap::new(),
    )
    .expect_err("missing dir is an error");
    assert!(
        err.to_string()
            .starts_with("failed to read scripts directory"),
        "unexpected error text: {err}"
    );
}

#[test]
fn removed_script_files_plan_as_remove() {
    let mut previous = BTreeMap::new();
    previous.insert("gone".to_string(), script_checksum("gone", b"old"));

    let plan = soryn_automation::reload_plan(&previous, &BTreeMap::new());
    assert_eq!(plan["gone"], ReloadAction::Remove);
}

#[test]
fn reloaded_runtime_is_fresh() {
    // Simulate the hot-reload contract: a new runtime replaces the old
    // one, and the old instance's invocation log does not leak into the
    // replacement's.
    let bridge = StubBridge::new(&[Capability::Timers]);
    let old = runtime("monthly", &bridge);
    old.run(r#"automation.call("timers", "schedule", {})"#)
        .expect("old run");
    assert_eq!(old.invocations().len(), 1);

    let fresh = runtime("monthly", &bridge);
    assert!(
        fresh.invocations().is_empty(),
        "no log leakage across reloads"
    );
    fresh.run("return 42").expect("fresh run");
}
