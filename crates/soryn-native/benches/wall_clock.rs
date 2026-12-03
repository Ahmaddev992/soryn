//! Paired-median same-job wall-clock benchmark: each measurement is a
//! (scalar, kernel) pair on identical input, interleaved to cancel drift;
//! the reported number is the median across pairs.
//!
//! Shared-CI wall clock varies > 2.5x between runs — this bench is
//! evidence, not the gate. The stable gate is the instruction count
//! (`bench/instr_gate.sh`, valgrind/callgrind, ~0.13% run-to-run
//! variance); results from both land in `BENCHMARKS.md`.
//!
//! Run: `cargo bench --bench wall_clock` (add `--features simd-nasm` to
//! time the NASM kernels; without it the dispatch stays on the scalar
//! oracle and both columns agree).

use std::hint::black_box;
use std::time::Instant;

use soryn_native::{dot_f32, dot_f32_scalar, scan_tokens, scan_tokens_scalar};

/// Deterministic LCG fill — no runtime, no external deps.
fn fill(bytes: &mut [u8]) {
    let mut state = 0x243F_6A88_85A3_08D3_u64;
    for b in bytes.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (state >> 33) as u8;
    }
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

fn paired_median(
    pairs: usize,
    inner: usize,
    scalar: &mut dyn FnMut(),
    kernel: &mut dyn FnMut(),
) -> (f64, f64) {
    let mut scalar_us = Vec::with_capacity(pairs);
    let mut kernel_us = Vec::with_capacity(pairs);
    // Warmup both paths before timing.
    for _ in 0..3 {
        scalar();
        kernel();
    }
    for _ in 0..pairs {
        let t = Instant::now();
        for _ in 0..inner {
            scalar();
        }
        scalar_us.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        for _ in 0..inner {
            kernel();
        }
        kernel_us.push(t.elapsed().as_secs_f64() * 1e6);
    }
    (median_of(scalar_us), median_of(kernel_us))
}

fn report(name: &str, scalar_us: f64, kernel_us: f64) {
    println!(
        "{:<22} {:>12.1} {:>12.1} {:>8.2}x",
        name,
        scalar_us,
        kernel_us,
        scalar_us / kernel_us
    );
}

fn main() {
    const CORPUS_BYTES: usize = 256 * 1024;
    const DOT_FLOATS: usize = 64 * 1024;
    const PAIRS: usize = 40;
    const INNER: usize = 24;

    #[cfg(not(feature = "simd-nasm"))]
    println!("note: built without simd-nasm — dispatch stays on the scalar oracle");

    let mut bytes = vec![0u8; CORPUS_BYTES];
    fill(&mut bytes);
    let floats_a: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .map(|f| f * 0.25 + 0.5)
        .collect();
    let floats_b: Vec<f32> = floats_a.iter().map(|f| f.abs() + 0.5).collect();
    let floats_a = &floats_a[..DOT_FLOATS];
    let floats_b = &floats_b[..DOT_FLOATS];

    println!("paired-median wall clock, {PAIRS} pairs x {INNER} jobs");
    println!("corpus: {CORPUS_BYTES} bytes / {DOT_FLOATS} f32s");
    println!(
        "{:<22} {:>12} {:>12} {:>9}",
        "kernel", "scalar µs", "kernel µs", "ratio"
    );

    // Shipped kernels only. The chunk-hash NASM kernel failed both gates
    // (instruction count +0.024% over the auto-vectorized scalar, wall
    // clock 2.8x slower) and does not ship — see BENCHMARKS.md.
    let mut out_scalar = vec![0u32; CORPUS_BYTES / 2 + 1];
    let mut out_kernel = vec![0u32; CORPUS_BYTES / 2 + 1];
    let (s, k) = paired_median(
        PAIRS,
        INNER,
        &mut || {
            black_box(scan_tokens_scalar(black_box(&bytes), &mut out_scalar));
        },
        &mut || {
            black_box(scan_tokens(black_box(&bytes), &mut out_kernel));
        },
    );
    report("scan_tokens", s, k);

    let (s, k) = paired_median(
        PAIRS,
        INNER,
        &mut || {
            black_box(dot_f32_scalar(black_box(floats_a), black_box(floats_b)));
        },
        &mut || {
            black_box(dot_f32(black_box(floats_a), black_box(floats_b)));
        },
    );
    report("dot_f32", s, k);
}
