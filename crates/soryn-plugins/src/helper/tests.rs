//! D3 acceptance tests: helper-process isolation over the real
//! supervisor protocol.
//!
//! The sandbox is [`FakeSandbox`] — the *real* helper session in-process
//! over the real transport, killable — so every test here exercises the
//! full protocol path (ticket over gRPC, capability calls back to the
//! host bridge, outcome submission), not a mock of it. Only the OS
//! process boundary is faked, per the spec's SpawnSandbox trait seam.
//! The Windows hardening itself is compile-tested on the windows CI
//! matrix; the ubuntu job stays process-isolation-free by design.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value as Json;
use soryn_lab::FakeSleeper;
use soryn_lab::RestartPolicy;

use super::HelperConfig;
use super::HelperHost;
use crate::error::PluginBridgeError;
use crate::error::SuspensionReason;
use crate::manifest::parse_manifest;
use crate::manifest::PluginManifest;
use crate::runtime::PluginBridge;

/// Generous wall clock for tests that end by themselves — the kill
/// tests need the budget NOT to fire first.
const GENEROUS_WALL_MS: u64 = 60_000;

/// Upper bound for anything in these tests; a hang is a failure, not a
/// wait. Generous by design: shared CI runners run several helper-protocol
/// tests' tokio runtimes and long Rhai-over-gRPC loops on two cores, and a
/// 30 s bound expired there with zero invocations recorded (run 46941177910)
/// while the same code passed on dedicated runs — load, not deadlock.
const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Records every invocation and answers like the registry would: deny
/// what was not granted, serve the granted actions (the StubBridge house
/// pattern — the test plays the permission gate).
struct StubBridge {
    granted: Vec<String>,
    invocations: Mutex<Vec<(String, String, Json)>>,
}

impl StubBridge {
    fn new(granted: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            granted: granted.iter().map(|s| s.to_string()).collect(),
            invocations: Mutex::new(Vec::new()),
        })
    }

    fn invocations(&self) -> Vec<(String, String, Json)> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Wait until at least `count` invocations crossed the bridge (the
    /// "helper is mid-run" signal for the kill test).
    fn wait_for_invocations(&self, count: usize) {
        let deadline = std::time::Instant::now() + TEST_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if self.invocations().len() >= count {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "bridge never saw {count} invocations; had {}",
            self.invocations().len()
        );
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
        args: Json,
    ) -> Result<Json, PluginBridgeError> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((capability.to_string(), action.to_string(), args.clone()));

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
            _ => Err(PluginBridgeError::UnknownAction {
                capability: capability.to_string(),
                action: action.to_string(),
            }),
        }
    }
}

fn demo_manifest() -> PluginManifest {
    let mut manifest = parse_manifest(
        r#"
        name = "demo-invoice"
        version = "0.1.0"
        description = "Reads the demo scans folder"

        [capabilities]
        fs_read = ["/tmp/demo"]
    "#,
    )
    .expect("valid manifest");
    // Room for the scripts these tests run; individual tests tighten
    // the quota they are exercising.
    manifest.quota.wall_clock_ms = GENEROUS_WALL_MS;
    manifest.quota.host_calls = 10_000;
    manifest.quota.operations = 10_000_000;
    manifest
}

/// A full helper stack over UDS: serving supervisor + fake sandbox +
/// host, all pointing at the same socket. Returns the pieces the tests
/// assert on.
async fn test_helper_host(
    bridge: Arc<StubBridge>,
) -> (
    Arc<HelperHost>,
    Arc<super::FakeSandbox>,
    tokio::task::JoinHandle<()>,
) {
    let socket = std::env::temp_dir().join(format!(
        "soryn-d3-test-{}-{}.sock",
        std::process::id(),
        nonce(),
    ));
    let endpoint_label = format!("unix:{}", socket.display());
    let endpoint =
        crate::helper_client::parse_endpoint(&endpoint_label).expect("unix label parses");

    let sandbox = super::FakeSandbox::in_process(endpoint_label.clone());
    let config = HelperConfig {
        program: "<fake>".into(),
        endpoint,
        run_budget: Duration::from_millis(GENEROUS_WALL_MS),
        restart: RestartPolicy::default(),
    };
    let host = Arc::new(HelperHost::new(config, sandbox.clone(), bridge));
    let server = host.serve().expect("supervisor serves on uds");
    (host, sandbox, server)
}

/// Nanosecond nonce so concurrent test sockets never collide.
fn nonce() -> u128 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos()
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_runs_plugin_end_to_end_over_the_supervisor_protocol() {
    let bridge = StubBridge::new(&["plugin.fs"]);
    let (host, _sandbox, server) = test_helper_host(bridge.clone()).await;

    let manifest = demo_manifest();
    let result = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, "2 + 2"))
        .await
        .expect("run finishes well inside the test timeout")
        .expect("the helper runs the plugin and reports the outcome");
    assert_eq!(result, serde_json::json!(4));

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_denial_keeps_typed_and_never_runs_the_denied_operation() {
    // Declared capability, granted scope, but the script reaches for a
    // path outside the manifest grant mid-execution: denied in the D2
    // runtime (helper side), typed across the wire, nothing executed.
    let bridge = StubBridge::new(&["plugin.fs"]);
    let (host, _sandbox, server) = test_helper_host(bridge.clone()).await;

    let manifest = demo_manifest();
    let source = r#"
        let ok = app.v1.fs.read("/tmp/demo/invoice.pdf");
        let sneaky = app.v1.fs.read("/etc/passwd");
        #{ ok: ok.text, sneaky: sneaky.text }
    "#;
    let err = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, source))
        .await
        .expect("finishes")
        .expect_err("undeclared path must be denied");
    assert_eq!(err.kind(), "script");
    assert!(
        err.to_string().contains("plugin.denied: fs"),
        "typed denial expected across the wire, got: {err}"
    );

    // Only the granted read reached the host bridge; the denied
    // operation never crossed the process boundary.
    let invocations = bridge.invocations();
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0].1, "read");

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_quota_breach_suspends_with_structured_error() {
    // Quotas span host + helper: the D2 runtime (helper side) suspends
    // at the same budget the host counts, and the structured suspension
    // round-trips the wire intact.
    let bridge = StubBridge::new(&["plugin.fs"]);
    let (host, _sandbox, server) = test_helper_host(bridge.clone()).await;

    let mut manifest = demo_manifest();
    manifest.quota.host_calls = 3;
    let source = r#"
        let total = 0;
        for i in 0..10 {
            total += app.v1.fs.info("/tmp/demo/invoice.pdf").size;
        }
        total
    "#;
    let err = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, source))
        .await
        .expect("finishes")
        .expect_err("over-budget calls must suspend");
    assert_eq!(err.kind(), "suspended", "got: {err}");
    let suspension = err.suspension().expect("structured suspension");
    assert_eq!(suspension.plugin, "demo-invoice");
    assert_eq!(suspension.reason, SuspensionReason::HostCallBudget);

    // Exactly the budget's worth of calls crossed the bridge, no more.
    assert_eq!(bridge.invocations().len(), 3);

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_helper_mid_operation_returns_structured_error_and_restart_succeeds() {
    let bridge = StubBridge::new(&["plugin.fs"]);
    let (host, sandbox, server) = test_helper_host(bridge.clone()).await;

    let manifest = demo_manifest();
    let source = r#"
        let total = 0;
        for i in 0..100_000 {
            total += app.v1.fs.info("/tmp/demo/invoice.pdf").size;
        }
        total
    "#;
    let first = {
        let host = host.clone();
        let manifest = manifest.clone();
        let source = source.to_string();
        tokio::spawn(async move { host.run(&manifest, &source).await })
    };

    // Mid-run: at least a handful of capability calls have crossed.
    bridge.wait_for_invocations(5);
    sandbox.kill_spawned(0).expect("kills the fake helper");

    let err = tokio::time::timeout(TEST_TIMEOUT, first)
        .await
        .expect("the host notices the kill promptly")
        .expect("task joins")
        .expect_err("a killed helper surfaces as a structured error");
    // Either the host observed the dead child ("helper") or the helper
    // observed its own dead transport mid-call ("script") — both are
    // structured, kind()-tagged, and the host survived either way.
    assert!(
        err.kind() == "helper" || err.kind() == "script",
        "structured error expected, got: {err:?}"
    );

    // Restart succeeds on the same host: a fresh helper spawns (with
    // backoff) and the next run completes.
    let result = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, "1 + 1"))
        .await
        .expect("second run finishes")
        .expect("host restarts a dead helper and runs again");
    assert_eq!(result, serde_json::json!(2));
    assert_eq!(sandbox.spawn_count(), 2, "exactly one restart spawn");

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_backoff_is_scheduled_and_injectable() {
    // The fake sleeper records the requested delays — the backoff is
    // parent-owned and deterministic, exactly the D1 semantics.
    let bridge = StubBridge::new(&["plugin.fs"]);
    let socket = std::env::temp_dir().join(format!("soryn-d3-backoff-{}.sock", nonce()));
    let endpoint_label = format!("unix:{}", socket.display());
    let endpoint = crate::helper_client::parse_endpoint(&endpoint_label).expect("parses");

    let sandbox = super::FakeSandbox::in_process(endpoint_label.clone());
    let sleeper = FakeSleeper::new();
    let config = HelperConfig {
        program: "<fake>".into(),
        endpoint,
        run_budget: Duration::from_millis(GENEROUS_WALL_MS),
        restart: RestartPolicy {
            initial: Duration::from_millis(25),
            multiplier: 2.0,
            max: Duration::from_millis(100),
        },
    };
    let host = Arc::new(
        HelperHost::new(config, sandbox.clone(), bridge.clone())
            .with_sleeper(Box::new(sleeper.clone())),
    );
    let server = host.serve().expect("serves");

    // Run 1: killed mid-run → the host counts a dead replacement. The
    // script must be bridge-calling and long-lived so the kill lands
    // mid-run (a finished run would not exercise the restart path).
    let manifest = demo_manifest();
    let long = r#"
        let total = 0;
        for i in 0..100_000 {
            total += app.v1.fs.info("/tmp/demo/invoice.pdf").size;
        }
        total
    "#;
    let first = {
        let host = host.clone();
        let manifest = manifest.clone();
        let long = long.to_string();
        tokio::spawn(async move { host.run(&manifest, &long).await })
    };
    bridge.wait_for_invocations(1);
    sandbox.kill_spawned(0).expect("kills");
    let _ = tokio::time::timeout(TEST_TIMEOUT, first)
        .await
        .expect("finishes");

    // Run 2: the restart sleeps exactly the policy's first delay.
    tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, "1 + 1"))
        .await
        .expect("finishes")
        .expect("restart succeeds");
    assert_eq!(
        sleeper.delays(),
        vec![Duration::from_millis(25)],
        "exactly the policy's first backoff delay, no more"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn run_rejects_invalid_manifest_before_any_spawn() {
    let bridge = StubBridge::new(&[]);
    let (host, sandbox, server) = test_helper_host(bridge.clone()).await;

    let mut manifest = demo_manifest();
    manifest.name = "NOT a valid name".into();
    let err = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, "1"))
        .await
        .expect("finishes")
        .expect_err("invalid manifest is rejected");
    assert_eq!(err.kind(), "manifest");
    assert_eq!(
        sandbox.spawn_count(),
        0,
        "nothing spawns for a bad manifest"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_run_is_a_structured_error_not_a_queue() {
    let bridge = StubBridge::new(&["plugin.fs"]);
    let (host, _sandbox, server) = test_helper_host(bridge.clone()).await;

    let manifest = demo_manifest();
    let long = r#"
        let total = 0;
        for i in 0..100_000 {
            total += app.v1.fs.info("/tmp/demo/invoice.pdf").size;
        }
        total
    "#;
    let first = {
        let host = host.clone();
        let manifest = manifest.clone();
        let long = long.to_string();
        tokio::spawn(async move { host.run(&manifest, &long).await })
    };
    bridge.wait_for_invocations(1);

    let err = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, "1"))
        .await
        .expect("finishes")
        .expect_err("a second run while one is in flight is a caller bug");
    assert_eq!(err.kind(), "helper");
    assert!(err.to_string().contains("still in flight"));

    // Clean up the first run so the server abort is quiet.
    host.kill_child();
    let _ = tokio::time::timeout(TEST_TIMEOUT, first)
        .await
        .expect("joins");

    server.abort();
}

#[test]
fn map_run_outcome_round_trips_every_error_kind() {
    use super::map_run_outcome;
    use soryn_ipc::pluginpb::plugin::RunOutcome;

    // Ok path.
    let outcome = RunOutcome {
        plugin: "demo".into(),
        ok: true,
        result_json: serde_json::json!({"x": 1}).to_string(),
        ..Default::default()
    };
    assert_eq!(
        map_run_outcome(outcome).expect("ok"),
        serde_json::json!({"x": 1})
    );

    // Compile error keeps its kind.
    let err = map_run_outcome(RunOutcome {
        plugin: "demo".into(),
        ok: false,
        error_kind: "compile".into(),
        error_message: "syntax error".into(),
        ..Default::default()
    })
    .expect_err("compile");
    assert_eq!(err.kind(), "compile");

    // A suspension tag rebuilds the structured reason.
    let err = map_run_outcome(RunOutcome {
        plugin: "demo".into(),
        ok: false,
        error_kind: "suspended".into(),
        error_message: SuspensionReason::OperationBudget.tag(),
        ..Default::default()
    })
    .expect_err("suspended");
    let suspension = err.suspension().expect("structured");
    assert_eq!(suspension.plugin, "demo");
    assert_eq!(suspension.reason, SuspensionReason::OperationBudget);

    // An unknown suspension tag is surfaced, not reclassified.
    let err = map_run_outcome(RunOutcome {
        plugin: "demo".into(),
        ok: false,
        error_kind: "suspended".into(),
        error_message: "garbage".into(),
        ..Default::default()
    })
    .expect_err("script");
    assert_eq!(err.kind(), "script");
    assert!(err.to_string().contains("garbage"));
}

// --- D7.2: unsigned packages run helper-only, quotas enforced ---

mod signature_routing {
    use super::*;
    use crate::signature::fixtures::{dev_signing_key, dev_trust_store};
    use crate::signature::{classify_package, sign_package, PackageTrust, TrustDeficiency};

    /// A minimal plugin dir — enough for `pack_plugin` to succeed.
    fn sample_package(name: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("soryn-helper-sig-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dirs");
        std::fs::write(
            dir.join(crate::manifest::MANIFEST_FILE),
            format!(
                "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"helper routing test plugin\"\n"
            ),
        )
        .expect("write manifest");
        std::fs::write(dir.join("plugin.rhai"), "fn run(ctx) { 1 }").expect("write script");
        crate::package::pack_plugin(&dir).expect("packs")
    }

    #[test]
    fn unsigned_package_routes_helper_only() {
        let bytes = sample_package("routing-unsigned");
        let trust = classify_package(&bytes, None, &dev_trust_store()).expect("classifies");
        assert_eq!(
            trust,
            PackageTrust::HelperOnly {
                reason: TrustDeficiency::Unsigned
            }
        );
    }

    #[test]
    fn tampered_package_routes_helper_only_and_never_in_process() {
        let bytes = sample_package("routing-tampered");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();

        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;

        let trust = classify_package(&tampered, Some(&sig), &dev_trust_store())
            .expect("classification is not an error");
        assert_eq!(
            trust,
            PackageTrust::HelperOnly {
                reason: TrustDeficiency::BadSignature
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsigned_package_runs_through_the_helper_with_quotas_enforced() {
        // The acceptance restated end to end: an unsigned package is
        // classified helper-only, then actually runs through the D3
        // helper path — and its quotas still suspend it there with
        // structured errors. The in-process runtime is never reached.
        let bridge = StubBridge::new(&["plugin.fs"]);
        let (host, sandbox, server) = test_helper_host(bridge.clone()).await;

        let bytes = sample_package("routing-unsigned-run");
        let trust = classify_package(&bytes, None, &dev_trust_store()).expect("classifies");
        assert!(matches!(trust, PackageTrust::HelperOnly { .. }));

        // Run the plugin's script through the helper, the way the host
        // would after a HelperOnly classification.
        let mut manifest = demo_manifest();
        manifest.quota.operations = 1_000;
        let runaway = r#"
            let t = [];
            loop {
                t.push(1);
            }
        "#;
        let err = tokio::time::timeout(TEST_TIMEOUT, host.run(&manifest, runaway))
            .await
            .expect("run finishes inside the test timeout")
            .expect_err("runaway script must be suspended in the helper");
        assert_eq!(err.kind(), "suspended");
        let suspension = err.suspension().expect("structured suspension");
        assert_eq!(suspension.reason, SuspensionReason::OperationBudget);

        // Zero side effects: the runaway never reached the bridge.
        assert!(bridge.invocations().is_empty());

        // The helper process was actually used — the sandbox spawned.
        assert!(
            sandbox.spawn_count() >= 1,
            "the run went through the helper"
        );

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_package_classifies_in_process_and_runs_without_a_helper() {
        // The signed twin: a verified package takes the in-process
        // path — PluginRuntime directly, no helper spawn at all.
        let bridge = StubBridge::new(&["plugin.fs"]);
        let (host, sandbox, server) = test_helper_host(bridge.clone()).await;

        let bytes = sample_package("routing-signed-run");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();
        let trust = classify_package(&bytes, Some(&sig), &dev_trust_store()).expect("classifies");
        assert!(matches!(trust, PackageTrust::Signed { .. }));

        // In-process: the D2 runtime, exactly as the host would run it.
        let manifest = demo_manifest();
        let mut rt = crate::runtime::PluginRuntime::new(&manifest, bridge.clone());
        rt.compile("2 + 2").expect("compiles");
        let result = rt.run().expect("runs in-process");
        assert_eq!(result, serde_json::json!(4));

        // No helper was spawned for the signed path.
        assert_eq!(sandbox.spawn_count(), 0, "signed runs stay in-process");

        // The helper host was never needed; abort quietly.
        drop(host);
        server.abort();
    }
}
