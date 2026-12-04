//! The D4 lab capabilities, registered by their owning crate (spec
//! art_oGldoTy8, "same capability semantics as built-ins").
//!
//! Follows the `register_search_capability` stateful-service precedent from
//! soryn-ai: a long-lived backend behind `Arc`, moved into the handler
//! closures, each capability requiring its own scope — named after the
//! capability, exactly like the soryn-native kernel scopes (`native.scan_tokens`
//! → `lab.usage_analytics`). The registry is the only gate: scope checks,
//! planner visibility, and executor traces come from `registry.invoke`, and
//! this file adds no permission logic of its own.
//!
//! Degradation is the design: the backend trait has an unavailable stub
//! (the default when no sidecar is configured), so the capabilities are
//! always plannable and permission-gated, and a call without a sidecar
//! degrades into a typed [`LabError`] whose `kind()` survives into the
//! handler's error message — never a panic, never a silent empty result.
//!
//! No wall clock on this path: every timestamp a pipeline reasons about is
//! part of the request JSON (`now_ms`, event/sample/item timestamps), so
//! capability calls are as deterministic as the pure pipelines underneath.

use std::sync::Arc;

use serde_json::json;
use serde_json::Value;
use soryn_core::{CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope};

use crate::client::LabClient;
use crate::endpoint::SidecarEndpoint;
use crate::error::LabError;
use crate::sidecar::SidecarHost;
use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalyResponse;
use soryn_ipc::labpb::lab::AnomalySample;
use soryn_ipc::labpb::lab::RankItem;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::RankResponse;
use soryn_ipc::labpb::lab::TimingAnomaliesRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsResponse;
use soryn_ipc::labpb::lab::UsageEvent;

/// Registry names — natural tokens the fallback planner can plan
/// (`lab.<pipeline>` shape, spec art_VqnokaFa §2.3).
pub const USAGE_ANALYTICS_CAPABILITY: &str = "lab.usage_analytics";
pub const DETECT_ANOMALIES_CAPABILITY: &str = "lab.detect_anomalies";
pub const RANK_CAPABILITY: &str = "lab.rank";
pub const TIMING_ANOMALIES_CAPABILITY: &str = "lab.timing_anomalies";

/// Type-erased future, same device as [`crate::LabFuture`]: keeps the trait
/// object-safe across await points without the RPITIT Send trap.
pub(crate) type BackendFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, LabError>> + Send + 'a>>;

/// One pipeline backend: whatever answers the three D4 calls — the Julia
/// sidecar through [`SidecarLab`], the degraded stub through
/// [`UnavailableLab`], or (experimentally, `mojo` feature) the Mojo sidecar.
pub trait LabBackend: Send + Sync + 'static {
    fn usage_analytics(
        &self,
        request: UsageAnalyticsRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::UsageAnalyticsResponse>;
    fn detect_anomalies(
        &self,
        request: AnomalyRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::AnomalyResponse>;
    fn rank(&self, request: RankRequest) -> BackendFuture<'_, soryn_ipc::labpb::lab::RankResponse>;
    /// Anomaly scoring over usage timings (0.3 stage-3 D3.1) — additive
    /// fifth pipeline, same sidecar contract.
    fn timing_anomalies(
        &self,
        request: TimingAnomaliesRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::TimingAnomaliesResponse>;
}

/// The real backend: a supervised sidecar host from the D1 lifecycle.
/// Every call re-checks health through [`SidecarHost::connect`] — one extra
/// health round trip per pipeline call, in exchange for a suspended or
/// restarted sidecar surfacing as a structured error instead of a stale
/// channel.
#[derive(Clone)]
pub struct SidecarLab {
    host: Arc<SidecarHost>,
}

impl SidecarLab {
    pub fn new(host: Arc<SidecarHost>) -> Self {
        Self { host }
    }

    fn client(&self) -> BackendFuture<'_, LabClient> {
        let host = Arc::clone(&self.host);
        Box::pin(async move { host.connect().await })
    }
}

impl LabBackend for SidecarLab {
    fn usage_analytics(
        &self,
        request: UsageAnalyticsRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::UsageAnalyticsResponse> {
        Box::pin(async move { self.client().await?.usage_analytics(request).await })
    }

    fn detect_anomalies(
        &self,
        request: AnomalyRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::AnomalyResponse> {
        Box::pin(async move { self.client().await?.detect_anomalies(request).await })
    }

    fn rank(&self, request: RankRequest) -> BackendFuture<'_, soryn_ipc::labpb::lab::RankResponse> {
        Box::pin(async move { self.client().await?.rank(request).await })
    }

    fn timing_anomalies(
        &self,
        request: TimingAnomaliesRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::TimingAnomaliesResponse> {
        Box::pin(async move { self.client().await?.timing_anomalies(request).await })
    }
}

/// The degraded stub (default assembly): the capability registers, plans,
/// and gates normally, and every call fails typed with the reason — the
/// `UnavailableBackend` pattern from soryn-ai.
pub struct UnavailableLab {
    reason: String,
}

impl UnavailableLab {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl LabBackend for UnavailableLab {
    fn usage_analytics(
        &self,
        _request: UsageAnalyticsRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::UsageAnalyticsResponse> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(LabError::Unavailable { reason }) })
    }

    fn detect_anomalies(
        &self,
        _request: AnomalyRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::AnomalyResponse> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(LabError::Unavailable { reason }) })
    }

    fn rank(
        &self,
        _request: RankRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::RankResponse> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(LabError::Unavailable { reason }) })
    }

    fn timing_anomalies(
        &self,
        _request: TimingAnomaliesRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::TimingAnomaliesResponse> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(LabError::Unavailable { reason }) })
    }
}

/// The deterministic reference backend: the pure-Rust pipelines from
/// [`crate::pipelines`] run in-process, no sidecar. It backs the default-CI
/// automatic-use e2e (the ubuntu job stays Julia-free) and any assembly
/// that wants lab semantics without a sidecar; production assembly prefers
/// [`SidecarLab`] via [`lab_backend_from_env`]. The D1 mock server serves
/// these same reference implementations over real gRPC, so this backend
/// and the Julia service answer the same contract.
pub struct LocalLab;

impl LabBackend for LocalLab {
    fn usage_analytics(
        &self,
        request: UsageAnalyticsRequest,
    ) -> BackendFuture<'_, UsageAnalyticsResponse> {
        Box::pin(async move { Ok(crate::pipelines::usage_analytics(request)) })
    }

    fn detect_anomalies(&self, request: AnomalyRequest) -> BackendFuture<'_, AnomalyResponse> {
        Box::pin(async move { Ok(crate::pipelines::detect_anomalies(request)) })
    }

    fn rank(&self, request: RankRequest) -> BackendFuture<'_, RankResponse> {
        Box::pin(async move { Ok(crate::pipelines::rank(request)) })
    }

    fn timing_anomalies(
        &self,
        request: TimingAnomaliesRequest,
    ) -> BackendFuture<'_, soryn_ipc::labpb::lab::TimingAnomaliesResponse> {
        Box::pin(async move { Ok(crate::pipelines::timing_anomalies(request)) })
    }
}

/// Assembly env var naming the lab sidecar endpoint — a `unix:` socket path
/// or `host:port`. Unset means the unavailable stub: identical catalog with
/// or without a sidecar configured (the soryn-ai model-dir env pattern).
pub const LAB_ENDPOINT_ENV: &str = "SORYN_LAB_ENDPOINT";

/// Backend for assembly: a sidecar backend when `SORYN_LAB_ENDPOINT` names
/// one, the unavailable stub otherwise (degradation is the design).
pub fn lab_backend_from_env() -> Arc<dyn LabBackend> {
    match std::env::var(LAB_ENDPOINT_ENV) {
        Ok(addr) => match addr.parse::<SidecarEndpoint>() {
            Ok(endpoint) => {
                let config = crate::sidecar::SidecarConfig::new(endpoint);
                Arc::new(SidecarLab::new(Arc::new(SidecarHost::new(config))))
            }
            Err(message) => Arc::new(UnavailableLab::new(format!(
                "invalid {LAB_ENDPOINT_ENV} '{addr}': {message}"
            ))),
        },
        Err(_) => Arc::new(UnavailableLab::new(format!(
            "no lab sidecar configured: set {LAB_ENDPOINT_ENV} (unix socket path or host:port)"
        ))),
    }
}

/// Render a [`LabError`] as the handler's error string. The stable `kind()`
/// tag leads, so the executor trace and the shell see a structured tag, not
/// a bare message (house error discipline).
fn lab_error_string(error: &LabError) -> String {
    format!("lab.{}: {error}", error.kind())
}

fn require_u64(input: &Value, key: &str) -> Result<u64, String> {
    input
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing or non-integer field '{key}'"))
}

/// Register the three D4 lab capabilities, each requiring `scope`-shaped
/// scopes named after themselves. Registration order is stable; duplicates
/// are a programming error the registry surfaces.
pub fn register_lab_capabilities(
    registry: &Arc<CapabilityRegistry>,
    backend: Arc<dyn LabBackend>,
) -> Result<(), CoreError> {
    register_usage_analytics(registry, Arc::clone(&backend))?;
    register_detect_anomalies(registry, Arc::clone(&backend))?;
    register_rank(registry, Arc::clone(&backend))?;
    register_timing_anomalies(registry, backend)
}

fn register_usage_analytics(
    registry: &Arc<CapabilityRegistry>,
    backend: Arc<dyn LabBackend>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        USAGE_ANALYTICS_CAPABILITY,
        "0.1.0",
        "Usage analytics over a supplied event list: per-kind counts and optional time histogram (lab sidecar; unavailable without one)",
    )
    .requiring(Scope::new(USAGE_ANALYTICS_CAPABILITY));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let events = input["events"]
                .as_array()
                .ok_or_else(|| "missing array field 'events'".to_owned())?
                .iter()
                .map(|event| {
                    Ok(UsageEvent {
                        kind: event["kind"]
                            .as_str()
                            .ok_or_else(|| "event missing string field 'kind'".to_owned())?
                            .to_string(),
                        timestamp_ms: event["timestamp_ms"].as_u64().unwrap_or(0),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let request = UsageAnalyticsRequest {
                events,
                bucket_ms: input["bucket_ms"].as_u64().unwrap_or(0),
            };
            let response = backend
                .usage_analytics(request)
                .await
                .map_err(|ref e| lab_error_string(e))?;
            Ok(json!({
                "total": response.total,
                "counts": response.counts.iter()
                    .map(|c| json!({"kind": c.kind, "count": c.count}))
                    .collect::<Vec<_>>(),
                "buckets": response.buckets.iter()
                    .map(|b| json!({"start_ms": b.start_ms, "count": b.count}))
                    .collect::<Vec<_>>(),
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

fn register_detect_anomalies(
    registry: &Arc<CapabilityRegistry>,
    backend: Arc<dyn LabBackend>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        DETECT_ANOMALIES_CAPABILITY,
        "0.1.0",
        "Rolling z-score anomaly detection over supplied samples, clock injected from the request (lab sidecar; unavailable without one)",
    )
    .requiring(Scope::new(DETECT_ANOMALIES_CAPABILITY));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let now_ms = require_u64(&input, "now_ms")?;
            let samples = input["samples"]
                .as_array()
                .ok_or_else(|| "missing array field 'samples'".to_owned())?
                .iter()
                .map(|sample| {
                    Ok(AnomalySample {
                        value: sample["value"]
                            .as_f64()
                            .ok_or_else(|| "sample missing numeric field 'value'".to_owned())?,
                        timestamp_ms: sample["timestamp_ms"].as_u64().unwrap_or(0),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let request = AnomalyRequest {
                samples,
                now_ms,
                window_ms: input["window_ms"].as_u64().unwrap_or(0),
                min_z: input["min_z"].as_f64().unwrap_or(3.0),
            };
            let response = backend
                .detect_anomalies(request)
                .await
                .map_err(|ref e| lab_error_string(e))?;
            Ok(json!({
                "mean": response.mean,
                "stddev": response.stddev,
                "anomalies": response.anomalies.iter()
                    .map(|hit| json!({"index": hit.index, "value": hit.value, "z": hit.z}))
                    .collect::<Vec<_>>(),
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

fn register_rank(
    registry: &Arc<CapabilityRegistry>,
    backend: Arc<dyn LabBackend>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        RANK_CAPABILITY,
        "0.1.0",
        "Recency-weighted ranking (exponential decay, clock injected from the request) over supplied items (lab sidecar; unavailable without one)",
    )
    .requiring(Scope::new(RANK_CAPABILITY));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let now_ms = require_u64(&input, "now_ms")?;
            let items = input["items"]
                .as_array()
                .ok_or_else(|| "missing array field 'items'".to_owned())?
                .iter()
                .map(|item| {
                    Ok(RankItem {
                        id: item["id"]
                            .as_str()
                            .ok_or_else(|| "item missing string field 'id'".to_owned())?
                            .to_string(),
                        relevance: item["relevance"]
                            .as_f64()
                            .ok_or_else(|| "item missing numeric field 'relevance'".to_owned())?,
                        updated_ms: item["updated_ms"].as_u64().unwrap_or(0),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let request = RankRequest {
                items,
                now_ms,
                half_life_ms: input["half_life_ms"].as_u64().unwrap_or(0),
                limit: input["limit"].as_u64().unwrap_or(0) as u32,
            };
            let response = backend
                .rank(request)
                .await
                .map_err(|ref e| lab_error_string(e))?;
            Ok(json!({
                "hits": response.hits.iter()
                    .map(|hit| json!({"rank": hit.rank, "id": hit.id, "score": hit.score}))
                    .collect::<Vec<_>>(),
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

fn register_timing_anomalies(
    registry: &Arc<CapabilityRegistry>,
    backend: Arc<dyn LabBackend>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        TIMING_ANOMALIES_CAPABILITY,
        "0.1.0",
        "Anomaly scoring over usage timings: per-kind inter-occurrence gaps z-scored against their own gap population, clock injected from the request (lab sidecar; unavailable without one)",
    )
    .requiring(Scope::new(TIMING_ANOMALIES_CAPABILITY));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let now_ms = require_u64(&input, "now_ms")?;
            let events = input["events"]
                .as_array()
                .ok_or_else(|| "missing array field 'events'".to_owned())?
                .iter()
                .map(|event| {
                    Ok(UsageEvent {
                        kind: event["kind"]
                            .as_str()
                            .ok_or_else(|| "event missing string field 'kind'".to_owned())?
                            .to_string(),
                        timestamp_ms: event["timestamp_ms"].as_u64().unwrap_or(0),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let request = TimingAnomaliesRequest {
                events,
                now_ms,
                min_z: input["min_z"].as_f64().unwrap_or(3.0),
            };
            let response = backend
                .timing_anomalies(request)
                .await
                .map_err(|ref e| lab_error_string(e))?;
            Ok(json!({
                "kinds": response.kinds.iter()
                    .map(|k| json!({
                        "kind": k.kind,
                        "gap_count": k.gap_count,
                        "gap_mean_ms": k.gap_mean_ms,
                        "gap_stddev_ms": k.gap_stddev_ms,
                        "hits": k.hits.iter()
                            .map(|hit| json!({
                                "event_index": hit.event_index,
                                "gap_ms": hit.gap_ms,
                                "z": hit.z,
                            }))
                            .collect::<Vec<_>>(),
                    }))
                    .collect::<Vec<_>>(),
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::Principal;

    fn unavailable_registry() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_lab_capabilities(
            &registry,
            Arc::new(UnavailableLab::new("test stub: no sidecar configured")),
        )
        .expect("lab capabilities register");
        registry
    }

    #[tokio::test]
    async fn lab_capabilities_denied_without_their_scopes() {
        let registry = unavailable_registry();
        let nobody = Principal::new("test.unprivileged");
        for capability in [
            USAGE_ANALYTICS_CAPABILITY,
            DETECT_ANOMALIES_CAPABILITY,
            RANK_CAPABILITY,
            TIMING_ANOMALIES_CAPABILITY,
        ] {
            let err = registry
                .invoke(capability, &nobody, json!({}))
                .await
                .expect_err("denied without the scope");
            assert!(
                matches!(err, CoreError::PermissionDenied { .. }),
                "typed denial for {capability}, got {err:?}"
            );
        }
    }

    /// Granted but no sidecar: the call degrades into a typed failure whose
    /// message carries the stable `kind()` tag — the trace shows a failed
    /// step, never a panic (house error discipline). Each capability gets a
    /// schema-valid minimal payload so the failure comes from the backend,
    /// not from input validation.
    #[tokio::test]
    async fn granted_capabilities_fail_with_the_unavailable_reason_and_kind() {
        let registry = unavailable_registry();
        let user = Principal::new("test.shell");
        let valid_inputs = [
            (
                USAGE_ANALYTICS_CAPABILITY,
                json!({"events": [], "bucket_ms": 1_000}),
            ),
            (
                DETECT_ANOMALIES_CAPABILITY,
                json!({"samples": [], "now_ms": 1}),
            ),
            (
                RANK_CAPABILITY,
                json!({"items": [], "now_ms": 1, "half_life_ms": 0, "limit": 0}),
            ),
            (
                TIMING_ANOMALIES_CAPABILITY,
                json!({"events": [], "now_ms": 1}),
            ),
        ];
        for (capability, input) in valid_inputs {
            soryn_core::grant_scope(&registry, user.clone(), Scope::new(capability));
            let err = registry
                .invoke(capability, &user, input)
                .await
                .expect_err("unavailable backend must fail");
            match err {
                CoreError::CapabilityFailed { message, .. } => {
                    assert!(
                        message.contains("lab.unavailable:"),
                        "failure carries the kind tag: {message}"
                    );
                    assert!(
                        message.contains("no sidecar configured"),
                        "failure names the reason: {message}"
                    );
                }
                other => panic!("expected CapabilityFailed for {capability}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn invalid_input_is_a_typed_failure_not_a_panic() {
        let registry = unavailable_registry();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(
            &registry,
            user.clone(),
            Scope::new(DETECT_ANOMALIES_CAPABILITY),
        );
        // Missing now_ms: the clock is part of the request — a request
        // without one is invalid input, answered with a typed failure.
        let err = registry
            .invoke(
                DETECT_ANOMALIES_CAPABILITY,
                &user,
                json!({ "samples": [{ "value": 1.0 }] }),
            )
            .await
            .expect_err("missing clock is invalid input");
        assert!(matches!(err, CoreError::CapabilityFailed { .. }),);
    }
}
