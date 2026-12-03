//! Instruction-count probe: runs exactly one kernel path (scalar oracle or
//! NASM dispatch) over a fixed workload so valgrind/callgrind can attribute
//! a deterministic retired-instruction count to that path alone. The delta
//! between the `scalar` and `simd` runs of the same binary is the kernel's
//! instruction cost — the stable benchmark gate (see `bench/instr_gate.sh`).
//!
//! Usage: instr_probe <scalar|simd> <hash|tokens|dot>

use std::hint::black_box;

use soryn_native::{
    chunk_hash64, chunk_hash64_scalar, dot_f32, dot_f32_scalar, scan_tokens, scan_tokens_scalar,
};

fn fill(bytes: &mut [u8]) {
    let mut state = 0xDEAD_BEEF_CAFE_F00D_u64;
    for b in bytes.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (state >> 33) as u8;
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: instr_probe <scalar|simd> <hash|tokens|dot>");
        std::process::exit(2);
    }
    let mode = args[1].as_str();
    let kernel = args[2].as_str();
    let use_simd = match mode {
        "scalar" => false,
        "simd" => true,
        _ => {
            eprintln!("unknown mode {mode}");
            std::process::exit(2);
        }
    };

    const BYTES: usize = 256 * 1024;
    const REPS: usize = 400;

    let mut bytes = vec![0u8; BYTES];
    fill(&mut bytes);
    let floats: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .map(|f| f * 0.25 + 0.5)
        .collect();
    let floats_b: Vec<f32> = floats.iter().map(|f| f.abs() + 0.5).collect();
    let mut out = vec![0u32; BYTES / 2 + 1];

    match (kernel, use_simd) {
        ("hash", false) => {
            for _ in 0..REPS {
                black_box(chunk_hash64_scalar(black_box(&bytes)));
            }
        }
        ("hash", true) => {
            for _ in 0..REPS {
                black_box(chunk_hash64(black_box(&bytes)));
            }
        }
        ("tokens", false) => {
            for _ in 0..REPS {
                black_box(scan_tokens_scalar(black_box(&bytes), &mut out));
            }
        }
        ("tokens", true) => {
            for _ in 0..REPS {
                black_box(scan_tokens(black_box(&bytes), &mut out));
            }
        }
        ("dot", false) => {
            for _ in 0..REPS {
                black_box(dot_f32_scalar(black_box(&floats), black_box(&floats_b)));
            }
        }
        ("dot", true) => {
            for _ in 0..REPS {
                black_box(dot_f32(black_box(&floats), black_box(&floats_b)));
            }
        }
        _ => {
            eprintln!("unknown kernel {kernel}");
            std::process::exit(2);
        }
    }
    println!("ok {mode} {kernel}");
}
