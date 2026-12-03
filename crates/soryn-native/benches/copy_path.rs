//! Copy-path measurement (D4): for each kernel workload, does eliminating
//! the consumer-side payload copy justify shipping that kernel's payloads
//! through the shm ring zero-copy — or is plain FFI on a copied buffer
//! the better path?
//!
//! Same kernel, same payload, transports compared head to head:
//!
//! - `kernel` — compute alone on a reused owned buffer: the floor the
//!   copy must pay for.
//! - `copy` — the plain-FFI path: `RingConsumer::read` materializes the
//!   record into a fresh `Vec` (the copy), then the kernel runs on it.
//! - `ring-inplace` — the shm path: the kernel consumes bytes borrowed
//!   from the mapping (`read_in_place`), frame committed after.
//!
//! Adoption rule, applied in `BENCHMARKS.md` ("Copy-path adoption"): a
//! workload ships the ring transport when the paired median of
//! `ring-inplace` beats `copy` by 10% or more of the `copy` total;
//! otherwise the simpler plain-FFI call wins. The producer push is
//! re-done per repetition outside the timed window, so every timed rep
//! sees a full record and no rep measures the push.
//!
//! Run: `cargo bench -p soryn-native --bench copy_path`.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use soryn_ipc::shm::{next_generation, schema_id, RingCore, RingOptions, RingPolicy};
use soryn_native::{chunk_hash64, dot_f32, scan_tokens};

/// Byte workloads (scan_tokens, chunk_hash) and the f32 workload
/// (dot_f32) all move 256 KiB, matching the D2 corpus.
const CORPUS_BYTES: usize = 256 * 1024;
/// dot_f32: two halves of 32 Ki f32 = 64 Ki f32 = 256 KiB of payload.
const DOT_FLOATS: usize = 32 * 1024;
const PAIRS: usize = 2000;

/// Deterministic LCG fill — no runtime, no external deps (as D2's bench).
fn fill(bytes: &mut [u8]) {
    let mut state = 0x243F_6A88_85A3_08D3_u64;
    for b in bytes.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (state >> 33) as u8;
    }
}

/// Finite f32s (differential-harness discipline: NaN/Inf are outside the
/// dot contract), laid out as the ring capability packs them: a then b.
/// Returned as f32 so the byte view below stays f32-aligned.
fn dot_floats() -> Vec<f32> {
    let mut floats = Vec::with_capacity(2 * DOT_FLOATS);
    for i in 0..DOT_FLOATS {
        let v = ((i % 251) as f32 - 125.5) / 8.0;
        floats.push(v);
    }
    for i in 0..DOT_FLOATS {
        let v = 3.0 - ((i % 199) as f32) / 16.0;
        floats.push(v);
    }
    floats
}

/// One ring per workload; capacity fits exactly one frame plus slack.
fn make_ring(name: &str, payload_len: usize) -> Arc<RingCore> {
    let capacity = (payload_len as u64 + 64).next_multiple_of(8);
    RingCore::create(
        name,
        &RingOptions {
            capacity,
            slot_size: capacity,
            policy: RingPolicy::RejectNewest,
            generation: next_generation(),
        },
    )
    .expect("create ring")
}

fn median_of(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN durations"));
    let mid = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        (samples[mid - 1] + samples[mid]) / 2.0
    } else {
        samples[mid]
    }
}

/// Paired copy-vs-inplace samples: each pair pushes the same payload
/// twice (pushes untimed) and times one transport each.
fn paired_samples(
    payload: &[u8],
    ring: &Arc<RingCore>,
    kernel: &mut dyn FnMut(&[u8]) -> u64,
    pairs: usize,
) -> (Vec<f64>, Vec<f64>) {
    let producer = ring.create_producer();
    let consumer = ring.create_consumer();

    // Warmup both transports.
    for _ in 0..3 {
        producer.push(schema_id::ENVELOPE, payload).unwrap();
        let record = consumer.read().expect("copy read").expect("a record");
        black_box(kernel(&record.payload));
        producer.push(schema_id::ENVELOPE, payload).unwrap();
        let frame = consumer.read_in_place().expect("zc read").expect("a frame");
        black_box(kernel(frame.payload()));
        frame.commit();
    }

    let mut copy_us = Vec::with_capacity(pairs);
    let mut inplace_us = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        producer.push(schema_id::ENVELOPE, payload).unwrap();
        let t = Instant::now();
        let record = consumer.read().expect("copy read").expect("a record");
        let out = kernel(&record.payload);
        copy_us.push(t.elapsed().as_secs_f64() * 1e6);
        black_box(out);

        producer.push(schema_id::ENVELOPE, payload).unwrap();
        let t = Instant::now();
        let frame = consumer.read_in_place().expect("zc read").expect("a frame");
        let out = kernel(frame.payload());
        frame.commit();
        inplace_us.push(t.elapsed().as_secs_f64() * 1e6);
        black_box(out);
    }
    drop(producer);
    (copy_us, inplace_us)
}

/// Isolating samples: kernel compute alone on the reused owned buffer,
/// and the copy alone (record materialized, kernel never called).
fn isolated_samples(
    owned: &[u8],
    ring: &Arc<RingCore>,
    kernel: &mut dyn FnMut(&[u8]) -> u64,
    pairs: usize,
) -> (Vec<f64>, Vec<f64>) {
    let mut kernel_us = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        let t = Instant::now();
        let out = kernel(owned);
        kernel_us.push(t.elapsed().as_secs_f64() * 1e6);
        black_box(out);
    }

    let producer = ring.create_producer();
    let consumer = ring.create_consumer();
    let mut copy_us = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        producer.push(schema_id::ENVELOPE, owned).unwrap();
        let t = Instant::now();
        let record = consumer.read().expect("copy read").expect("a record");
        black_box(record.payload.as_ptr());
        copy_us.push(t.elapsed().as_secs_f64() * 1e6);
    }
    drop(producer);
    (kernel_us, copy_us)
}

struct Row {
    name: &'static str,
    kernel_us: f64,
    copy_only_us: f64,
    copy_ffi_us: f64,
    inplace_us: f64,
}

impl Row {
    /// The adoption rule: the ring transport ships when it beats the
    /// copy+FFI path by 10% or more of the copy+FFI total.
    fn saving(&self) -> f64 {
        (self.copy_ffi_us - self.inplace_us) / self.copy_ffi_us
    }

    fn verdict(&self) -> &'static str {
        if self.saving() >= 0.10 {
            "ADOPT shm ring"
        } else {
            "keep plain FFI"
        }
    }
}

fn print_row(row: &Row) {
    println!(
        "{:<12} {:>9.2} {:>10.2} {:>10.2} {:>10.2} {:>8.1}  {}",
        row.name,
        row.kernel_us,
        row.copy_only_us,
        row.copy_ffi_us,
        row.inplace_us,
        row.saving() * 100.0,
        row.verdict()
    );
}

fn main() {
    println!(
        "copy-path measurement, {} pairs, payload {} KiB, simd-nasm: {}",
        PAIRS,
        CORPUS_BYTES / 1024,
        cfg!(feature = "simd-nasm")
    );
    println!(
        "{:<12} {:>9} {:>10} {:>10} {:>10} {:>7}  verdict",
        "workload", "kernel µs", "copy µs", "copy+ffi", "inplace", "saving"
    );

    // --- scan_tokens: byte corpus, offsets into a reused scratch buffer.
    let mut bytes = vec![0u8; CORPUS_BYTES];
    fill(&mut bytes);
    let mut offsets = vec![0u32; CORPUS_BYTES];
    let mut scan_kernel = |data: &[u8]| -> u64 {
        let n = scan_tokens(data, &mut offsets);
        n as u64
    };
    let scan_ring = make_ring("soryn::bench::copy-path-scan", CORPUS_BYTES);
    let (copy, inplace) = paired_samples(&bytes, &scan_ring, &mut scan_kernel, PAIRS);
    let (kernel, copy_only) = isolated_samples(&bytes, &scan_ring, &mut scan_kernel, PAIRS);
    print_row(&Row {
        name: "scan_tokens",
        kernel_us: median_of(kernel),
        copy_only_us: median_of(copy_only),
        copy_ffi_us: median_of(copy),
        inplace_us: median_of(inplace),
    });

    // --- chunk_hash64: same byte corpus.
    let mut hash_kernel = |data: &[u8]| -> u64 { chunk_hash64(data) };
    let hash_ring = make_ring("soryn::bench::copy-path-hash", CORPUS_BYTES);
    let (copy, inplace) = paired_samples(&bytes, &hash_ring, &mut hash_kernel, PAIRS);
    let (kernel, copy_only) = isolated_samples(&bytes, &hash_ring, &mut hash_kernel, PAIRS);
    print_row(&Row {
        name: "chunk_hash",
        kernel_us: median_of(kernel),
        copy_only_us: median_of(copy_only),
        copy_ffi_us: median_of(copy),
        inplace_us: median_of(inplace),
    });

    // --- dot_f32: packed a||b f32 corpus. The owned buffer is the f32
    // allocation itself viewed as bytes, so the kernel's zero-copy cast
    // succeeds on the owned path too (the ring path is 4-aligned by the
    // ring layout).
    let floats = dot_floats();
    let dot_bytes: &[u8] = bytemuck::cast_slice(&floats);
    let mut dot_kernel = |data: &[u8]| -> u64 {
        let pairs: &[f32] = bytemuck::cast_slice(data);
        let (a, b) = pairs.split_at(pairs.len() / 2);
        dot_f32(a, b).to_bits() as u64
    };
    let dot_ring = make_ring("soryn::bench::copy-path-dot", dot_bytes.len());
    let (copy, inplace) = paired_samples(dot_bytes, &dot_ring, &mut dot_kernel, PAIRS);
    let (kernel, copy_only) = isolated_samples(dot_bytes, &dot_ring, &mut dot_kernel, PAIRS);
    print_row(&Row {
        name: "dot_f32",
        kernel_us: median_of(kernel),
        copy_only_us: median_of(copy_only),
        copy_ffi_us: median_of(copy),
        inplace_us: median_of(inplace),
    });
}
