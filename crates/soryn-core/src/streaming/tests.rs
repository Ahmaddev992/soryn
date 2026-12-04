//! Streaming-transport tests (0.4 D1.3): the typed contract,
//! backpressure, cancellation, one-shot compatibility, and gate parity
//! — the acceptance evidence for the blueprint's D1.3 criteria.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::capability::{CapabilityMetadata, RegisteredCapability};
use crate::permission::Scope;
use crate::policy::{EnforcedPolicy, PolicyPayload, PolicyRule};
use crate::registry::{grant_scope, install_entitlements, CapabilityRegistry};
use crate::settings::Tier;
use crate::streaming::{StreamEvent, STREAM_CHANNEL_CAPACITY};
use crate::{CoreError, Principal};

/// Counts resource frees: every clone dropped after cancellation
/// increments the counter (the drop-guard contract test below).
struct DropGuard(Arc<AtomicUsize>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counter_capability(total: usize, produced: Option<Arc<AtomicUsize>>) -> RegisteredCapability {
    let metadata = CapabilityMetadata::new("test.stream", "0.1.0", "Counts to `total`, streaming")
        .requiring(Scope::new("test.stream"));
    RegisteredCapability::new_streaming(
        metadata,
        // One-shot aggregation: the same composed result the stream's
        // Final event must carry.
        move |_input: Value| {
            let total = total;
            async move { Ok(json!({ "total": total })) }
        },
        move |_input: Value, sender: mpsc::Sender<StreamEvent>| {
            let produced = produced.clone();
            async move {
                for i in 0..total {
                    if let Some(counter) = &produced {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    sender
                        .send(StreamEvent::chunk(i))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(json!({ "total": total }))
            }
        },
    )
}

/// AC 1 — the streaming contract: typed chunks in order, exactly one
/// terminal Final carrying the composed output, then the stream closes.
/// The one-shot path still returns the same result for the same
/// capability (invoke stays total).
#[tokio::test]
async fn streaming_invocation_emits_chunks_then_final() {
    let registry = CapabilityRegistry::new();
    registry
        .register(counter_capability(3, None))
        .await
        .unwrap();
    let user = Principal::new("user");
    grant_scope(&registry, user.clone(), Scope::new("test.stream"));

    let one_shot = registry
        .invoke("test.stream", &user, json!(null))
        .await
        .unwrap();

    let mut stream = registry
        .invoke_streaming("test.stream", &user, json!(null))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.recv().await {
        events.push(event);
    }

    assert_eq!(
        events,
        vec![
            StreamEvent::chunk(0),
            StreamEvent::chunk(1),
            StreamEvent::chunk(2),
            StreamEvent::Final {
                output: json!({ "total": 3 })
            },
        ],
        "chunks in order, exactly one terminal event, then closed"
    );
    // The Final event and the one-shot result are the same composition.
    assert_eq!(one_shot, json!({ "total": 3 }));
}

/// AC 1 — stream support is visible on the catalog card, and only a
/// capability built through `new_streaming` carries it (the flag has no
/// public setter; the compiler enforces the claim-with-producer pairing).
#[tokio::test]
async fn catalog_reports_stream_support() {
    let registry = CapabilityRegistry::new();
    registry
        .register(counter_capability(1, None))
        .await
        .unwrap();
    let plain = CapabilityMetadata::new("test.plain", "0.1.0", "no streaming");
    assert!(!plain.supports_streaming());

    let card = registry
        .list()
        .await
        .into_iter()
        .find(|c| c.name == "test.stream")
        .unwrap();
    assert!(card.supports_streaming());
}

/// AC 2 — backpressure: a stalling consumer receives every chunk exactly
/// once, in order, and the producer never runs ahead of the bounded
/// channel (memory is bounded by capacity, not output length).
#[tokio::test]
async fn slow_consumer_never_drops_or_duplicates() {
    let total: usize = 1_000;
    let produced = Arc::new(AtomicUsize::new(0));
    let registry = CapabilityRegistry::new();
    registry
        .register(counter_capability(total, Some(Arc::clone(&produced))))
        .await
        .unwrap();
    let user = Principal::new("user");
    grant_scope(&registry, user.clone(), Scope::new("test.stream"));

    let mut stream = registry
        .invoke_streaming("test.stream", &user, json!(null))
        .await
        .unwrap();

    let mut next = 0usize;
    while let Some(event) = stream.recv().await {
        match event {
            StreamEvent::Chunk { data } => {
                assert_eq!(
                    data,
                    json!(next),
                    "chunk {next} out of place — drop, duplicate, or reorder"
                );
                next += 1;
                // The slow consumer: stall, then assert the producer
                // stayed behind the bounded channel.
                tokio::time::sleep(Duration::from_millis(1)).await;
                let produced_now = produced.load(Ordering::SeqCst);
                assert!(
                    produced_now <= next + STREAM_CHANNEL_CAPACITY + 1,
                    "producer ran ahead: {produced_now} produced vs {next} consumed — \
                     backpressure violated (unbounded buffering)"
                );
            }
            StreamEvent::Final { output } => {
                assert_eq!(next, total, "terminal only after every chunk");
                assert_eq!(output, json!({ "total": total }));
            }
            StreamEvent::Failed { message } => {
                panic!("unexpected stream failure: {message}")
            }
        }
    }
    assert_eq!(next, total, "every chunk delivered exactly once");
}

/// AC 2 — cancellation: dropping the stream after the first chunk drops
/// the producer future mid-await — its resources (the drop guard and
/// every sender clone it holds) free at that point, and no unbounded
/// producer is left running.
#[tokio::test]
async fn cancellation_drops_the_producer_and_frees_resources() {
    let drops = Arc::new(AtomicUsize::new(0));
    let registry = CapabilityRegistry::new();
    let guard = Arc::clone(&drops);
    let metadata =
        CapabilityMetadata::new("test.endless", "0.1.0", "Streams forever until cancelled")
            .requiring(Scope::new("test.endless"));
    registry
        .register(RegisteredCapability::new_streaming(
            metadata,
            |_input: Value| async { Err("never finishes".to_string()) },
            move |_input: Value, sender: mpsc::Sender<StreamEvent>| {
                let guard = guard.clone();
                async move {
                    // Freed exactly when this future is dropped: the
                    // cancellation contract's observable.
                    let _resource = DropGuard(guard);
                    let mut i = 0u64;
                    loop {
                        sender
                            .send(StreamEvent::chunk(i))
                            .await
                            .map_err(|e| e.to_string())?;
                        i += 1;
                    }
                }
            },
        ))
        .await
        .unwrap();
    let user = Principal::new("user");
    grant_scope(&registry, user.clone(), Scope::new("test.endless"));

    let mut stream = registry
        .invoke_streaming("test.endless", &user, json!(null))
        .await
        .unwrap();
    let first = stream.recv().await.expect("at least one chunk");
    assert_eq!(first, StreamEvent::chunk(0u64));

    // Cancel: drop the stream. The producer future — guard and sender
    // clones inside — must free its resources, not park forever.
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), async {
        while drops.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("producer resources freed after cancellation");
}

/// AC 3 — compatibility: a non-streaming capability through the
/// streaming path emits exactly one Final chunk whose output is the
/// one-shot result; a failing one emits exactly one Failed.
#[tokio::test]
async fn non_streaming_capability_yields_one_final_chunk() {
    let registry = CapabilityRegistry::new();
    let metadata = CapabilityMetadata::new("test.echo", "0.1.0", "Returns its input unchanged")
        .requiring(Scope::new("test.echo"));
    registry
        .register(RegisteredCapability::new(
            metadata,
            |input: Value| async move { Ok(json!({ "echoed": input })) },
        ))
        .await
        .unwrap();
    let user = Principal::new("user");
    grant_scope(&registry, user.clone(), Scope::new("test.echo"));

    let one_shot = registry
        .invoke("test.echo", &user, json!({ "hi": 1 }))
        .await
        .unwrap();

    let mut stream = registry
        .invoke_streaming("test.echo", &user, json!({ "hi": 1 }))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.recv().await {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![StreamEvent::Final {
            output: one_shot.clone()
        }],
        "exactly one event, and it is the one-shot result"
    );

    // The failing side of the same contract.
    let metadata = CapabilityMetadata::new("test.boom", "0.1.0", "Always fails");
    registry
        .register(RegisteredCapability::new(metadata, |_input: Value| async {
            Err("disk on fire".to_string())
        }))
        .await
        .unwrap();
    grant_scope(&registry, user.clone(), Scope::new("test.boom"));
    let mut stream = registry
        .invoke_streaming("test.boom", &user, json!(null))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.recv().await {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![StreamEvent::Failed {
            message: "disk on fire".to_string()
        }],
        "handler failure is the same message one-shot surfaces as CapabilityFailed"
    );
}

/// Gate parity — policy, scope, and tier denials on the streaming path
/// are the same typed CoreErrors as on `invoke`, returned before any
/// stream exists (a denial never becomes an event).
#[tokio::test]
async fn streaming_path_honors_the_same_gates() {
    let registry = CapabilityRegistry::new();
    registry
        .register(counter_capability(1, None))
        .await
        .unwrap();
    let user = Principal::new("user");

    // Scope: no grant yet.
    let err = registry
        .invoke_streaming("test.stream", &user, json!(null))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        CoreError::PermissionDenied {
            capability: "test.stream".into(),
            scope: Scope::new("test.stream"),
        }
    );

    // Tier: scope granted, capability Pro-locked on a free install.
    let pro = {
        let metadata = CapabilityMetadata::new("test.pro.stream", "0.1.0", "Pro-locked stream")
            .requiring(Scope::new("test.pro.stream"))
            .requiring_tier(Tier::Pro);
        RegisteredCapability::new_streaming(
            metadata,
            |_input: Value| async { Ok(json!({})) },
            |_input: Value, _sender: mpsc::Sender<StreamEvent>| async { Ok(json!({})) },
        )
    };
    registry.register(pro).await.unwrap();
    grant_scope(&registry, user.clone(), Scope::new("test.pro.stream"));
    let err = registry
        .invoke_streaming("test.pro.stream", &user, json!(null))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::TierDenied { .. }));

    // Policy: a signed deny rule binds the streaming path like any other.
    grant_scope(&registry, user.clone(), Scope::new("test.stream"));
    install_entitlements(
        &registry,
        crate::Entitlements::from_license_state(&crate::license::LicenseState::Pro {
            license_id: "lic-test".into(),
            expires_at: None,
        }),
    );
    let policy = EnforcedPolicy::from_payload(PolicyPayload {
        policy_id: "policy-d13".to_string(),
        issued_at: 1_700_000_000,
        expires_at: None,
        rules: vec![PolicyRule {
            capability: "test.stream".to_string(),
            principal: None,
        }],
    });
    crate::install_policy(&registry, Some(policy));
    let err = registry
        .invoke_streaming("test.stream", &user, json!(null))
        .await
        .unwrap_err();
    match err {
        CoreError::PolicyDenied {
            capability,
            policy_id,
            ..
        } => {
            assert_eq!(capability, "test.stream");
            assert_eq!(policy_id, "policy-d13");
        }
        other => panic!("expected PolicyDenied, got {other:?}"),
    }
}
