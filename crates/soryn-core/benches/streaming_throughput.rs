//! Stage-7 D7.3 performance harness: streaming throughput of the
//! capability registry's invocation transport (0.4 D1.3) — the path
//! chat's token streaming rides. Two benches:
//!
//! - `stream/chunks_N` — a streaming capability emits N chunks; the
//!   bench measures a full invoke → drain cycle (invoke_streaming +
//!   every `recv` through the terminal event), elements = chunks
//!   delivered. Backpressure from the bounded channel is part of the
//!   measured path, as it should be.
//! - `stream/oneshot_compat` — a non-streaming capability through the
//!   same transport (the single-terminal-event compat path, D1.3).
//!
//! The `block_on` that drives the caller-driven transport is constant
//! overhead per iteration and included in both numbers alike.
//!
//! Run: `cargo bench -p soryn-core --bench streaming_throughput`

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use serde_json::{json, Value};
use soryn_core::streaming::StreamEvent;
use soryn_core::{
    grant_scope, CapabilityMetadata, CapabilityRegistry, Principal, RegisteredCapability, Scope,
};

const CHUNKS: usize = 256;

/// A chat-shaped token chunk.
fn token_chunk(i: usize) -> StreamEvent {
    StreamEvent::chunk(format!("token-{i} of the streamed answer "))
}

/// A streaming capability that emits [`CHUNKS`] chunks, then composes
/// its final output — the shape of `chat.respond`'s handler.
fn streaming_capability() -> RegisteredCapability {
    let metadata = CapabilityMetadata::new("bench.stream", "0.1.0", "emits 256 chunks")
        .requiring(Scope::new("bench.stream"));
    RegisteredCapability::new_streaming(
        metadata,
        |input: Value| async move { Ok(json!({ "echoed": input })) },
        |_input, sender| async move {
            for i in 0..CHUNKS {
                if sender.send(token_chunk(i)).await.is_err() {
                    return Err("consumer gone".into());
                }
            }
            Ok(json!({ "chunks": CHUNKS }))
        },
    )
}

/// A non-streaming capability — the compat path's producer.
fn oneshot_capability() -> RegisteredCapability {
    let metadata = CapabilityMetadata::new("bench.oneshot", "0.1.0", "one-shot compat")
        .requiring(Scope::new("bench.oneshot"));
    RegisteredCapability::new(metadata, |input: Value| async move {
        Ok(json!({ "echoed": input }))
    })
}

fn streaming_leg(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("bench runtime");

    let registry = CapabilityRegistry::new();
    rt.block_on(async {
        registry.register(streaming_capability()).await.unwrap();
        registry.register(oneshot_capability()).await.unwrap();
    });
    let user = Principal::new("user");
    grant_scope(&registry, user.clone(), Scope::new("bench.stream"));
    grant_scope(&registry, user.clone(), Scope::new("bench.oneshot"));

    let mut group = c.benchmark_group("stream");
    group.throughput(Throughput::Elements(CHUNKS as u64));

    // Full invoke → drain cycle over the bounded channel: the exact
    // caller-side loop the chat surface runs per streamed answer.
    group.bench_function("chunks_256/invoke_and_drain", |b| {
        b.iter(|| {
            let mut stream = rt
                .block_on(registry.invoke_streaming(
                    "bench.stream",
                    black_box(&user),
                    black_box(json!(null)),
                ))
                .expect("bench capability is granted");
            let mut received = 0usize;
            while let Some(event) = rt.block_on(stream.recv()) {
                if !event.is_terminal() {
                    received += 1;
                }
            }
            assert_eq!(received, CHUNKS, "drain must deliver every chunk");
        })
    });

    // Compat path: a non-streaming capability through the same
    // transport — one terminal event, no chunks.
    group.bench_function("oneshot_compat/invoke_and_drain", |b| {
        b.iter(|| {
            let mut stream = rt
                .block_on(registry.invoke_streaming(
                    "bench.oneshot",
                    black_box(&user),
                    black_box(json!(null)),
                ))
                .expect("bench capability is granted");
            let mut terminal = false;
            while let Some(event) = rt.block_on(stream.recv()) {
                terminal = event.is_terminal();
            }
            assert!(
                terminal,
                "compat path must carry exactly one terminal event"
            );
        })
    });

    group.finish();
}

criterion_group!(benches, streaming_leg);
criterion_main!(benches);
