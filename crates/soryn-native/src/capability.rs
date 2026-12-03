//! Kernel capabilities: the shipped kernels registered as plannable work
//! in soryn-core's registry.
//!
//! Owning-crate registration (stage-1 locked decision): a kernel's
//! `RegisteredCapability` is built here, next to the kernel it wraps —
//! never in the UI bridge, whose stage-0 stub pattern this replaces.
//!
//! Every invocation crosses the C ABI ([`soryn_call`], stage-1
//! integration): the closure serializes the registry input, a channel
//! opened with the kernel's registry name carries it through the ABI, and
//! the kernel handler registered from this crate runs it — permission
//! gating is the registry's, and the kernel never runs without it. The
//! wire format and per-kernel payload transport (the D4 copy-path
//! measurements, `benches/BENCHMARKS.md`) live in [`crate::dispatch`].
//!
//! Permission gating is the registry's, not ours: each capability
//! requires its own `native.<kernel>` scope and `registry.invoke` denies
//! with typed `PermissionDenied` before the kernel ever runs.

use std::sync::Arc;

use serde_json::Value;
use soryn_core::{CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope};

use crate::dispatch;

pub const SCAN_TOKENS_CAPABILITY: &str = "native.scan_tokens";
pub const DOT_F32_CAPABILITY: &str = "native.dot_f32";
pub const CHUNK_HASH_CAPABILITY: &str = "native.chunk_hash64";

/// Register every shipped kernel capability — in the registry and behind
/// the C ABI dispatch (same names in both tables). Duplicate names are a
/// programming error, surfaced rather than shadowed (the registry's
/// fail-closed contract).
pub fn register_kernel_capabilities(registry: &Arc<CapabilityRegistry>) -> Result<(), CoreError> {
    dispatch::register_abi_handlers().map_err(|e| CoreError::CapabilityFailed {
        capability: "native.abi-dispatch".to_string(),
        message: e.to_string(),
    })?;
    pollster::block_on(async {
        registry.register(scan_tokens_capability()).await?;
        registry.register(dot_f32_capability()).await?;
        registry.register(chunk_hash_capability()).await?;
        Ok(())
    })
}

/// `native.scan_tokens` — token-start offsets for a byte payload.
///
/// Input: `{"bytes": [u8, ...]}` or `{"ring": "<mapping name>"}`. Output:
/// `{"count": n, "offsets": [u32, ...]}`.
fn scan_tokens_capability() -> RegisteredCapability {
    let metadata = CapabilityMetadata::new(
        SCAN_TOKENS_CAPABILITY,
        "0.1.0",
        "Whitespace token scan over bytes (native kernel)",
    )
    .requiring(Scope::new(SCAN_TOKENS_CAPABILITY));

    RegisteredCapability::new(metadata, |input: Value| async move {
        dispatch::abi_call(SCAN_TOKENS_CAPABILITY, &input)
    })
}

/// `native.dot_f32` — dot product of two f32 vectors.
///
/// Input: `{"ring": "<mapping name>"}` (the adopted, zero-copy transport)
/// or `{"a": [f32, ...], "b": [f32, ...]}` (inline convenience). Output:
/// `{"dot": f32, "transport": ...}`.
fn dot_f32_capability() -> RegisteredCapability {
    let metadata = CapabilityMetadata::new(
        DOT_F32_CAPABILITY,
        "0.1.0",
        "f32 dot product, zero-copy from a shm ring (native kernel)",
    )
    .requiring(Scope::new(DOT_F32_CAPABILITY));

    RegisteredCapability::new(metadata, |input: Value| async move {
        dispatch::abi_call(DOT_F32_CAPABILITY, &input)
    })
}

/// `native.chunk_hash64` — chunked 64-bit hash of a byte payload.
///
/// Input: `{"bytes": [u8, ...]}` or `{"ring": "<mapping name>"}`. Output:
/// `{"hash": u64}`. Production dispatch is the scalar path by measurement
/// (D2, BENCHMARKS.md) — the capability wraps the shipped dispatch, not
/// the unshipped AVX2 reference.
fn chunk_hash_capability() -> RegisteredCapability {
    let metadata = CapabilityMetadata::new(
        CHUNK_HASH_CAPABILITY,
        "0.1.0",
        "Chunked 64-bit hash of bytes (native kernel, scalar dispatch)",
    )
    .requiring(Scope::new(CHUNK_HASH_CAPABILITY));

    RegisteredCapability::new(metadata, |input: Value| async move {
        dispatch::abi_call(CHUNK_HASH_CAPABILITY, &input)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chunk_hash64, dot_f32};
    use serde_json::json;
    use soryn_core::{CoreError, Principal};
    use soryn_ipc::shm::{next_generation, schema_id, RingOptions, RingPolicy};
    use soryn_ipc::RingCore;

    fn registry_with_kernels() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_kernel_capabilities(&registry).expect("kernel capabilities register");
        registry
    }

    fn grant(registry: &CapabilityRegistry, scope: &str) -> Principal {
        let principal = Principal::new("test.user");
        soryn_core::grant_scope(registry, principal.clone(), Scope::new(scope));
        principal
    }

    /// Without the scope the typed denial fires and the kernel never
    /// runs: the input is deliberately malformed, so a run would surface
    /// `CapabilityFailed`, not the permission denial.
    #[tokio::test]
    async fn kernel_denied_without_scope_never_runs() {
        let registry = registry_with_kernels();
        let nobody = Principal::new("test.unprivileged");

        for name in [
            SCAN_TOKENS_CAPABILITY,
            DOT_F32_CAPABILITY,
            CHUNK_HASH_CAPABILITY,
        ] {
            let err = registry
                .invoke(name, &nobody, json!({ "deliberately": "malformed" }))
                .await
                .unwrap_err();
            assert_eq!(
                err,
                CoreError::PermissionDenied {
                    capability: name.to_string(),
                    scope: Scope::new(name),
                },
                "{name} must be denied before its handler runs"
            );
        }
    }

    #[tokio::test]
    async fn scan_tokens_capability_round_trip() {
        let registry = registry_with_kernels();
        let user = grant(&registry, SCAN_TOKENS_CAPABILITY);

        let out = registry
            .invoke(
                SCAN_TOKENS_CAPABILITY,
                &user,
                json!({ "bytes": b"hello world".to_vec() }),
            )
            .await
            .unwrap();
        assert_eq!(out["count"], json!(2));
        assert_eq!(out["offsets"], json!([0, 6]));
    }

    #[tokio::test]
    async fn chunk_hash_capability_matches_the_kernel() {
        let registry = registry_with_kernels();
        let user = grant(&registry, CHUNK_HASH_CAPABILITY);

        let bytes = b"chunk-hash capability payload".to_vec();
        let out = registry
            .invoke(
                CHUNK_HASH_CAPABILITY,
                &user,
                json!({ "bytes": bytes.clone() }),
            )
            .await
            .unwrap();
        assert_eq!(out["hash"], json!(chunk_hash64(&bytes)));
    }

    #[tokio::test]
    async fn dot_f32_consumes_a_shm_ring_zero_copy() {
        let registry = registry_with_kernels();
        let user = grant(&registry, DOT_F32_CAPABILITY);

        // Pack two equal f32 vectors back to back and ship them through a
        // real shm ring — the capability must find them in the mapping.
        let n = 1024usize;
        let a: Vec<f32> = (0..n).map(|i| i as f32 * 0.25).collect();
        let b: Vec<f32> = (0..n).map(|i| 1.5 - i as f32 * 0.5).collect();
        let mut payload = Vec::with_capacity(n * 8);
        for v in a.iter().chain(b.iter()) {
            payload.extend_from_slice(&v.to_le_bytes());
        }

        let name = format!("soryn::test::dot-cap:{}", std::process::id());
        let ring = RingCore::create(
            &name,
            &RingOptions {
                capacity: 16 * 1024,
                slot_size: 16 * 1024,
                policy: RingPolicy::RejectNewest,
                generation: next_generation(),
            },
        )
        .expect("create ring");
        ring.create_producer()
            .push(schema_id::SEARCH, &payload)
            .unwrap();

        let out = registry
            .invoke(DOT_F32_CAPABILITY, &user, json!({ "ring": name }))
            .await
            .unwrap();
        assert_eq!(out["transport"], json!("shm-ring"));
        assert_eq!(out["dot"], json!(dot_f32(&a, &b)));

        // Committed after the kernel ran: the ring drains.
        let consumer = ring.create_consumer();
        assert!(consumer.read().expect("drained").is_none());
    }

    #[tokio::test]
    async fn dot_f32_inline_round_trip() {
        let registry = registry_with_kernels();
        let user = grant(&registry, DOT_F32_CAPABILITY);

        let out = registry
            .invoke(
                DOT_F32_CAPABILITY,
                &user,
                json!({ "a": [1.0, 2.0, 3.0], "b": [4.0, 5.0, 6.0] }),
            )
            .await
            .unwrap();
        assert_eq!(out["dot"], json!(32.0));
    }

    #[tokio::test]
    async fn scan_tokens_consumes_a_ring_payload_via_the_copy_path() {
        let registry = registry_with_kernels();
        let user = grant(&registry, SCAN_TOKENS_CAPABILITY);

        let name = format!("soryn::test::scan-cap:{}", std::process::id());
        let ring = RingCore::create(
            &name,
            &RingOptions {
                capacity: 256,
                slot_size: 256,
                policy: RingPolicy::RejectNewest,
                generation: next_generation(),
            },
        )
        .expect("create ring");
        ring.create_producer()
            .push(schema_id::ENVELOPE, b"ring fed scan")
            .unwrap();

        let out = registry
            .invoke(SCAN_TOKENS_CAPABILITY, &user, json!({ "ring": name }))
            .await
            .unwrap();
        assert_eq!(out["count"], json!(3));
        assert_eq!(out["offsets"], json!([0, 5, 9]));
    }

    #[tokio::test]
    async fn duplicate_kernel_registration_is_an_error() {
        let registry = registry_with_kernels();
        assert!(register_kernel_capabilities(&registry).is_err());
    }
}
