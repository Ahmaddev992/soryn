//! Kernel dispatch across the C ABI — the stage-1 integration seam.
//!
//! Every kernel capability invocation crosses the C ABI boundary
//! ([`soryn_call`]): the capability closure serializes its request, a
//! channel opened with the kernel's registry name (`native.<kernel>`)
//! carries it through the panic-contained, pair-owned ABI exports, and the
//! kernel's handler — registered here by the owning crate via
//! [`soryn_ipc::register_call_handler`] — runs the kernel and returns the
//! response. Unregistered channels keep the stage-0 echo dispatch.
//!
//! Wire format (additive, ABI v1 unchanged; mirrored in
//! `native/include/soryn/native.h`): the call input is one UTF-8 JSON
//! request object, the output one UTF-8 JSON response object. The boundary
//! rules stay byte-level (borrowed input, `soryn_free` output); JSON only
//! defines what the bytes mean, and keeps the request shape identical to
//! the registry's `serde_json::Value` world.
//!
//! Payload transport per kernel follows the D4 copy-path measurements
//! (`benches/BENCHMARKS.md`): `dot_f32` consumes its ring frame in place
//! (zero-copy, the ~32% saving), `scan_tokens` and `chunk_hash64` accept
//! inline bytes or the measured copy-out ring path.

use std::sync::Arc;

use serde_json::{json, Value};
use soryn_ipc::{register_call_handler, Channel, IpcError};

use crate::{chunk_hash64, dot_f32, scan_tokens};

/// Register every shipped kernel behind the C ABI dispatch. Called by
/// [`crate::register_kernel_capabilities`], next to the registry
/// registration — the two tables list the same kernels under the same
/// names. Idempotent for repeat startups (see the registration contract).
pub fn register_abi_handlers() -> Result<(), soryn_ipc::IpcError> {
    register_call_handler(crate::SCAN_TOKENS_CAPABILITY, scan_tokens_call)?;
    register_call_handler(crate::DOT_F32_CAPABILITY, dot_f32_call)?;
    register_call_handler(crate::CHUNK_HASH_CAPABILITY, chunk_hash64_call)?;
    Ok(())
}

/// One kernel round trip across the C ABI: JSON request in, kernel run
/// behind the boundary, JSON response out.
///
/// This is the only path the capability closures use — the registry's
/// permission gate fires before it, the kernel never runs without it.
pub fn abi_call(kernel: &str, request: &Value) -> Result<Value, String> {
    let channel = Channel::open(kernel).map_err(|e| e.to_string())?;
    let request =
        serde_json::to_vec(request).map_err(|e| format!("request not serializable: {e}"))?;
    let response = channel.call(&request).map_err(|e| e.to_string())?;
    serde_json::from_slice(&response).map_err(|e| format!("kernel response not valid JSON: {e}"))
}

/// `native.scan_tokens` over the C ABI: request `{"bytes": [u8, ...]}` or
/// `{"ring": "<mapping name>"}` (the measured copy-out path), response
/// `{"count": n, "offsets": [u32, ...]}`.
fn scan_tokens_call(input: &[u8]) -> Result<Vec<u8>, IpcError> {
    let request: Value = parse_request(input)?;
    let bytes = payload_bytes(&request)?;
    // A token starts at most every other byte; data.len() is the safe
    // upper bound the kernel caps at.
    let mut offsets = vec![0u32; bytes.len()];
    let count = scan_tokens(&bytes, &mut offsets);
    offsets.truncate(count);
    respond(json!({ "count": count, "offsets": offsets }))
}

/// `native.dot_f32` over the C ABI. Adopted zero-copy transport
/// (per measurement): request `{"ring": "<mapping name>"}` whose next
/// record packs two equal f32 halves little-endian — the kernel reads
/// borrowed mapping bytes and the frame is committed after the
/// computation. Inline convenience: `{"a": [f32, ...], "b": [f32, ...]}`.
/// Response: `{"dot": f32, "transport": "shm-ring" | "inline"}`. NaN/Inf
/// inputs are outside the bitwise contract (see `search.rs`); serde_json
/// serializes a non-finite result as `null`.
fn dot_f32_call(input: &[u8]) -> Result<Vec<u8>, IpcError> {
    let request: Value = parse_request(input)?;
    if let Some(name) = request["ring"].as_str() {
        let dot = dot_from_ring(name)?;
        return respond(json!({ "dot": dot, "transport": "shm-ring" }));
    }

    let a = inline_floats(&request, "a")?;
    let b = inline_floats(&request, "b")?;
    if a.len() != b.len() {
        return Err(IpcError::CallFailed(format!(
            "dot_f32 vectors differ in length: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    respond(json!({ "dot": dot_f32(&a, &b), "transport": "inline" }))
}

/// `native.chunk_hash64` over the C ABI: request `{"bytes": [u8, ...]}` or
/// `{"ring": "<mapping name>"}`, response `{"hash": u64}`. Production
/// dispatch is the scalar path by measurement (D2, BENCHMARKS.md) — the
/// handler wraps the shipped dispatch, not the unshipped AVX2 reference.
fn chunk_hash64_call(input: &[u8]) -> Result<Vec<u8>, IpcError> {
    let request: Value = parse_request(input)?;
    let bytes = payload_bytes(&request)?;
    respond(json!({ "hash": chunk_hash64(&bytes) }))
}

// --- wire plumbing --------------------------------------------------------

/// Parse the call input as one UTF-8 JSON request object.
fn parse_request(input: &[u8]) -> Result<Value, IpcError> {
    let text = std::str::from_utf8(input)
        .map_err(|_| IpcError::InvalidArgument("kernel request is not UTF-8"))?;
    serde_json::from_slice(text.as_bytes())
        .map_err(|e| IpcError::CallFailed(format!("kernel request not valid JSON: {e}")))
}

/// Serialize a response value; the only allocation the caller frees, under
/// the paired `soryn_free` contract.
fn respond(response: Value) -> Result<Vec<u8>, IpcError> {
    serde_json::to_vec(&response)
        .map_err(|e| IpcError::CallFailed(format!("kernel response not serializable: {e}")))
}

// --- payload plumbing -----------------------------------------------------
// Shared with the inline (no-ring) registry inputs; identical semantics
// before and after the C ABI move.

/// Produce one packed f32 pair record into a fresh ring — the payload
/// producer side of the adopted `dot_f32` transport. The mapping name is
/// what a plan step hands the capability (`{"ring": name}`). Returns the
/// created ring so a caller can hold the mapping open or attach a
/// consumer for the drained check.
pub fn create_dot_payload_ring(
    ring_name: &str,
    a: &[f32],
    b: &[f32],
) -> Result<Arc<soryn_ipc::RingCore>, String> {
    if a.len() != b.len() || a.is_empty() {
        return Err(format!(
            "dot payload vectors must be equal and non-empty ({} vs {})",
            a.len(),
            b.len()
        ));
    }
    let ring = soryn_ipc::RingCore::create(
        ring_name,
        &soryn_ipc::shm::RingOptions {
            capacity: 16 * 1024,
            slot_size: 16 * 1024,
            policy: soryn_ipc::shm::RingPolicy::RejectNewest,
            generation: soryn_ipc::shm::next_generation(),
        },
    )
    .map_err(|e| e.to_string())?;

    let mut payload = Vec::with_capacity(a.len() * 8);
    for v in a.iter().chain(b.iter()) {
        payload.extend_from_slice(&v.to_le_bytes());
    }
    ring.create_producer()
        .push(soryn_ipc::shm::schema_id::SEARCH, &payload)
        .map_err(|e| e.to_string())?;
    Ok(ring)
}

/// Payload bytes for the plain-FFI kernels: inline `bytes` array, or the
/// next record off a ring by mapping name. The ring path here is the
/// measured copy-out (`RingConsumer::read`): for these workloads the copy
/// is not the bottleneck, so the simpler owned-buffer call wins.
fn payload_bytes(input: &Value) -> Result<Vec<u8>, IpcError> {
    if let Some(name) = input["ring"].as_str() {
        let record = ring_record(name)?;
        return Ok(record.1);
    }
    if let Some(bytes) = input["bytes"].as_array() {
        let parsed: Option<Vec<u8>> = bytes.iter().map(|v| v.as_u64().map(|n| n as u8)).collect();
        return parsed.ok_or_else(|| {
            IpcError::CallFailed("bytes array holds non-integer values".to_string())
        });
    }
    Err(IpcError::CallFailed(
        "missing payload: expected 'bytes' array or 'ring' name".to_string(),
    ))
}

/// The next record off a ring: `(schema_id, payload)`.
fn ring_record(name: &str) -> Result<(u32, Vec<u8>), IpcError> {
    let ring = soryn_ipc::RingCore::open(name)?;
    let consumer = ring.create_consumer();
    let record = consumer
        .read()?
        .ok_or_else(|| IpcError::CallFailed(format!("ring '{name}' holds no record")))?;
    Ok((record.schema_id, record.payload))
}

/// The dot product of the packed f32 halves in the next record of a ring,
/// read zero-copy: the kernel consumes borrowed mapping bytes and the
/// frame is committed after the computation.
fn dot_from_ring(name: &str) -> Result<f32, IpcError> {
    let ring = soryn_ipc::RingCore::open(name)?;
    let consumer = ring.create_consumer();
    let frame = consumer
        .read_in_place()?
        .ok_or_else(|| IpcError::CallFailed(format!("ring '{name}' holds no record")))?;

    let payload = frame.payload();
    // Two equal halves of little-endian f32.
    if payload.len() % 8 != 0 || payload.is_empty() {
        return Err(IpcError::CallFailed(format!(
            "ring payload of {} bytes is not two equal f32 halves",
            payload.len()
        )));
    }
    let floats = host_f32s(payload)?;
    let (a, b) = floats.split_at(floats.len() / 2);

    let dot = dot_f32(a, b);
    frame.commit();
    Ok(dot)
}

/// The payload as an `f32` view — zero-copy on little-endian hosts (every
/// stage-1 target). The frame's payload offset is 4-aligned by the ring
/// layout (page base + 128-byte header + 8-byte-aligned frames), so the
/// cast always succeeds on a live frame; a big-endian host is refused
/// rather than silently paying the copy the adoption measured away.
fn host_f32s(payload: &[u8]) -> Result<&[f32], IpcError> {
    #[cfg(target_endian = "little")]
    {
        bytemuck::try_cast_slice(payload)
            .map_err(|e| IpcError::CallFailed(format!("payload not f32-castable: {e}")))
    }
    #[cfg(not(target_endian = "little"))]
    {
        let _ = payload;
        Err(IpcError::CallFailed(
            "shm ring f32 transport requires a little-endian host".to_string(),
        ))
    }
}

/// Inline f32 array from `input[key]`.
fn inline_floats(input: &Value, key: &str) -> Result<Vec<f32>, IpcError> {
    let values = input[key]
        .as_array()
        .ok_or_else(|| IpcError::CallFailed(format!("missing '{key}' float array")))?;
    values
        .iter()
        .map(|v| {
            v.as_f64()
                .map(|f| f as f32)
                .ok_or_else(|| IpcError::CallFailed(format!("'{key}' holds a non-numeric value")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_ipc::shm::{next_generation, schema_id, RingOptions, RingPolicy};

    /// The wire round trip for every kernel over the real C ABI: request
    /// JSON in through `Channel::call`, kernel runs, response JSON out.
    #[test]
    fn abi_round_trips_match_direct_kernel_calls() {
        register_abi_handlers().expect("handlers register");

        // scan_tokens, inline bytes.
        let out = abi_call(
            crate::SCAN_TOKENS_CAPABILITY,
            &json!({ "bytes": b"hello world".to_vec() }),
        )
        .expect("scan_tokens round trip");
        assert_eq!(out["count"], json!(2));
        assert_eq!(out["offsets"], json!([0, 6]));

        // chunk_hash64, inline bytes — matches the direct kernel call.
        let bytes = b"dispatch wire payload".to_vec();
        let out = abi_call(crate::CHUNK_HASH_CAPABILITY, &json!({ "bytes": bytes }))
            .expect("chunk_hash64 round trip");
        assert_eq!(out["hash"], json!(chunk_hash64(b"dispatch wire payload")));

        // Malformed requests surface as ABI error codes, never panics —
        // and only the code crosses the boundary (v1 carries no error
        // text over `soryn_call`), so the caller sees CallFailed (-5).
        let err = abi_call(crate::SCAN_TOKENS_CAPABILITY, &json!({ "nope": 1 }))
            .expect_err("missing payload is an error");
        assert!(err.contains("code -5"), "got: {err}");
    }

    /// dot_f32 over the C ABI with the ring payload: the frame is consumed
    /// in place behind the boundary and committed after the kernel ran.
    #[test]
    fn dot_f32_round_trip_consumes_a_shm_ring() {
        register_abi_handlers().expect("handlers register");

        let n = 256usize;
        let a: Vec<f32> = (0..n).map(|i| i as f32 * 0.5).collect();
        let b: Vec<f32> = (0..n).map(|i| 2.0 - i as f32 * 0.25).collect();
        let mut payload = Vec::with_capacity(n * 8);
        for v in a.iter().chain(b.iter()) {
            payload.extend_from_slice(&v.to_le_bytes());
        }

        let name = format!("soryn::test::dot-dispatch:{}", std::process::id());
        let ring = soryn_ipc::RingCore::create(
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

        let out = abi_call(crate::DOT_F32_CAPABILITY, &json!({ "ring": name }))
            .expect("dot_f32 ring round trip");
        assert_eq!(out["transport"], json!("shm-ring"));
        assert_eq!(out["dot"], json!(dot_f32(&a, &b)));

        // Committed after the kernel ran: the ring drains.
        let consumer = ring.create_consumer();
        assert!(consumer.read().expect("drained").is_none());
    }
}
