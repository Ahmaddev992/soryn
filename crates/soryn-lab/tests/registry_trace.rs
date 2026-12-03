//! The D4 registry acceptance (spec art_oGldoTy8): a lab capability called
//! through the registry requires its scope, is denied without it, runs with
//! it, and appears in the execution trace — the same assertions the house
//! tests make for kernel capabilities, here against the in-process mock
//! serving the real pipeline semantics.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use soryn_core::Executor;
use soryn_core::FallbackPlanner;
use soryn_core::Intent;
use soryn_core::Principal;
use soryn_core::RunStatus;
use soryn_core::Scope;
use soryn_core::StepOutcome;
use soryn_lab::capability::register_lab_capabilities;
use soryn_lab::capability::SidecarLab;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarHost;

fn anomaly_payload() -> serde_json::Value {
    // Clock injected from the request: the 1_000.0 spike is future at
    // now_ms = 1_000 and must never be flagged. Baseline {10×6, 30}:
    // z(30) ≈ 2.20 ≥ min_z — exactly one flagged anomaly, at index 6.
    json!({
        "samples": [
            { "value": 10.0, "timestamp_ms": 100 },
            { "value": 10.0, "timestamp_ms": 200 },
            { "value": 10.0, "timestamp_ms": 300 },
            { "value": 10.0, "timestamp_ms": 400 },
            { "value": 10.0, "timestamp_ms": 500 },
            { "value": 10.0, "timestamp_ms": 600 },
            { "value": 30.0, "timestamp_ms": 700 }
        ],
        "now_ms": 1_000u64,
        "min_z": 2.0
    })
}

async fn lab_registry() -> Arc<soryn_core::CapabilityRegistry> {
    let endpoint = soryn_lab::mock::serve_mock(Duration::from_millis(0)).await;
    let host = Arc::new(SidecarHost::new(SidecarConfig::new(endpoint)));
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    register_lab_capabilities(&registry, Arc::new(SidecarLab::new(host)))
        .expect("lab capabilities register");
    registry
}

#[tokio::test]
async fn lab_capability_denied_without_scope_interrupts_fail_closed() {
    let registry = lab_registry().await;
    let executor = Executor::new(Arc::clone(&registry), Arc::new(FallbackPlanner));
    let nobody = Principal::new("test.unprivileged");

    let report = executor
        .execute(
            &Intent::new("lab.detect_anomalies in my activity").with_payload(anomaly_payload()),
            &nobody,
        )
        .await
        .expect("a denied step is a report, not an error");

    assert_eq!(
        report.status,
        RunStatus::Interrupted {
            error: "permission_denied".to_owned()
        }
    );
    assert_eq!(report.trace.len(), 1);
    match &report.trace[0].outcome {
        StepOutcome::PermissionDenied { missing_scope, .. } => {
            assert_eq!(missing_scope, "lab.detect_anomalies");
        }
        other => panic!("expected permission denial in the trace, got {other:?}"),
    }
}

#[tokio::test]
async fn lab_capability_runs_with_scope_and_shows_in_the_trace() {
    let registry = lab_registry().await;
    let user = Principal::new("test.shell");
    soryn_core::grant_scope(
        &registry,
        user.clone(),
        Scope::new(soryn_lab::DETECT_ANOMALIES_CAPABILITY),
    );

    let executor = Executor::new(Arc::clone(&registry), Arc::new(FallbackPlanner));
    let report = executor
        .execute(
            &Intent::new("lab.detect_anomalies in my activity").with_payload(anomaly_payload()),
            &user,
        )
        .await
        .expect("granted lab capability runs");

    assert_eq!(report.status, RunStatus::Completed);
    assert_eq!(report.trace.len(), 1);
    assert_eq!(report.trace[0].capability, "lab.detect_anomalies");
    match &report.trace[0].outcome {
        StepOutcome::Executed { output } => {
            // Baseline {10×6, 30}: mean ≈ 14.29, stddev ≈ 7.14, z(30) ≈ 2.20
            // — the one anomaly, at request index 6, visible in the trace
            // output.
            let anomalies = output["anomalies"].as_array().expect("anomalies array");
            assert_eq!(anomalies.len(), 1);
            assert_eq!(anomalies[0]["index"], 6);
        }
        other => panic!("expected executed step, got {other:?}"),
    }
}
