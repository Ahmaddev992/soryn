//! Hash kernels: FNV-1a 64 baseline plus the chunked xxhash-style mixer.
//!
//! The scalar implementations are the correctness baseline (spec stage 1);
//! the NASM kernels in `native/kernels/hash/` must match them bitwise,
//! verified in `tests/differential.rs`.

/// ABI contract version for the kernel skeleton. Mirrors the
/// `SORYN_NATIVE_ABI_VERSION` in `native/include/soryn/native.h`.
pub const KERNEL_ABI_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// FNV-1a 64 — byte-at-a-time baseline
// ---------------------------------------------------------------------------

/// FNV-1a 64-bit, byte-at-a-time. This is the reference every accelerated
/// variant is differentially tested against.
pub fn fnv1a64_scalar(data: &[u8]) -> u64 {
    // Offsets/basis from the FNV-1a reference parameters.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// FNV-1a 64, dispatched to the NASM kernel when linked and supported.
pub fn fnv1a64(data: &[u8]) -> u64 {
    #[cfg(feature = "simd-nasm")]
    {
        if super::simd_available() {
            // SAFETY: the kernel reads exactly `data.len()` bytes from
            // `data.as_ptr()` and writes nothing.
            return unsafe { super::raw::soryn_fnv1a64_avx2(data.as_ptr(), data.len()) };
        }
    }
    fnv1a64_scalar(data)
}

// ---------------------------------------------------------------------------
// Chunked xxhash-style mixer — `soryn_chunk_hash64`
// ---------------------------------------------------------------------------

/// Seed and small-input basis (also lane 0's constant).
pub const SEED: u64 = 0x9E37_79B9_7F4A_7C15;
const LANE1: u64 = 0xC2B2_AE3D_27D4_EB4F;
const LANE2: u64 = 0x1656_67B1_9E37_79F9;
const LANE3: u64 = 0x85EB_CA77_C2B2_AE63;
/// Lane update multiplier: `(lane ^ word).rotl(31) * PRIME_LANE`.
const PRIME_LANE: u64 = LANE1;
/// Remainder byte-fold multiplier.
const PRIME_BYTE: u64 = LANE2;
/// Avalanche multiplier.
const PRIME_MIX: u64 = LANE3;

/// Scalar oracle for the chunked mixer — the contract the NASM kernel
/// reproduces bitwise:
///
/// 1. For each 32-byte block, the four little-endian u64 words update four
///    independent lanes: `lane = (lane ^ word).rotate_left(31) * PRIME_LANE`.
/// 2. `acc` starts as the XOR of the four lanes (≥ 1 block processed) or
///    `SEED` (input shorter than one block).
/// 3. Every remaining byte folds in: `acc = (acc ^ byte) * PRIME_BYTE`.
/// 4. Avalanche: `h ^= h >> 33; h *= PRIME_MIX; h ^= h >> 29; h *=
///    PRIME_BYTE; h ^= h >> 32`.
pub fn chunk_hash64_scalar(data: &[u8]) -> u64 {
    let mut acc = if data.len() >= 32 {
        let mut lanes = [SEED, LANE1, LANE2, LANE3];
        for chunk in data.chunks_exact(32) {
            for (lane, bytes) in lanes.iter_mut().zip(chunk.chunks_exact(8)) {
                let mut word = [0u8; 8];
                word.copy_from_slice(bytes);
                let word = u64::from_le_bytes(word);
                *lane = (*lane ^ word).rotate_left(31).wrapping_mul(PRIME_LANE);
            }
        }
        lanes[0] ^ lanes[1] ^ lanes[2] ^ lanes[3]
    } else {
        SEED
    };
    for &byte in &data[data.len() & !31..] {
        acc ^= u64::from(byte);
        acc = acc.wrapping_mul(PRIME_BYTE);
    }
    avalanche(acc)
}

/// Layer-2 mirror of the NASM kernel's structure (explicit block loop and
/// lane array, like the ymm registers) in pure Rust. Bitwise-identical to
/// the oracle by construction; kept separate so the two formulations
/// independently check the contract.
pub fn chunk_hash64_mirror(data: &[u8]) -> u64 {
    let len = data.len();
    let mut lanes = [SEED, LANE1, LANE2, LANE3];
    let mut off = 0usize;
    while len - off >= 32 {
        for j in 0..4 {
            let mut word = [0u8; 8];
            word.copy_from_slice(&data[off + j * 8..off + j * 8 + 8]);
            let word = u64::from_le_bytes(word);
            lanes[j] = (lanes[j] ^ word).rotate_left(31).wrapping_mul(PRIME_LANE);
        }
        off += 32;
    }
    let mut acc = if off > 0 {
        lanes[0] ^ lanes[1] ^ lanes[2] ^ lanes[3]
    } else {
        SEED
    };
    while off < len {
        acc ^= u64::from(data[off]);
        acc = acc.wrapping_mul(PRIME_BYTE);
        off += 1;
    }
    avalanche(acc)
}

fn avalanche(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(PRIME_MIX);
    h ^= h >> 29;
    h = h.wrapping_mul(PRIME_BYTE);
    h ^= h >> 32;
    h
}

/// Chunked xxhash-style hash — production entry point.
///
/// Dispatches to the scalar path only. The AVX2 NASM kernel
/// (`soryn_chunk_hash64_avx2`, kept in-tree under `simd-nasm` as a
/// differentially-tested reference) FAILS the benchmark gate and is not
/// shipped: LLVM auto-vectorizes the scalar loop's four independent
/// lanes to ~0.5 retired Ir/byte with a true 64-bit `mul`, while AVX2
/// has no 64-bit lane multiply and the kernel must emulate it with three
/// `vpmuludq` + adds. Measured (bench/instr_gate.sh, 256 KiB x 400 reps):
/// simd 51,153,280 Ir vs scalar 51,141,007 Ir (+0.024%); paired-median
/// wall clock 922.3 vs 324.0 µs (2.8x slower). Reopening condition: an
/// AVX-512 build can use `VPMULLQ` and should be re-gated.
pub fn chunk_hash64(data: &[u8]) -> u64 {
    chunk_hash64_scalar(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference vectors computed independently for this crate's tests.
    #[test]
    fn fnv_matches_reference_vectors() {
        assert_eq!(fnv1a64_scalar(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64_scalar(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64_scalar(b"abc"), 0xe71f_a219_0541_574b);
        assert_eq!(fnv1a64_scalar(b"soryn"), 0x7f75_5e60_a672_5534);
    }

    #[test]
    fn chunk_hash_is_deterministic_and_length_sensitive() {
        let base = b"the quick brown fox jumps over the lazy dog";
        let h0 = chunk_hash64_scalar(base);
        assert_eq!(h0, chunk_hash64_mirror(base));
        assert_ne!(h0, chunk_hash64_scalar(&base[..base.len() - 1]));
        // Appending a zero byte must change the hash (no length collapse).
        let mut padded = base.to_vec();
        padded.push(0);
        assert_ne!(h0, chunk_hash64_scalar(&padded));
    }
}
