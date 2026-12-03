//! Search-acceleration kernel: fixed-order f32 dot product for the soryn-ai
//! hybrid ranker's vector scoring path.
//!
//! Floating-point addition is not associative, so "the" dot product is not
//! unique — this oracle *defines* the summation contract the NASM kernel
//! must reproduce bitwise:
//!
//! 1. Sixteen elements per step feed two 8-lane accumulators: lane `j` of
//!    accumulator A takes `a[i+j] * b[i+j]`, lane `j` of accumulator B takes
//!    `a[i+8+j] * b[i+8+j]` (multiply rounds once, add rounds once — no FMA).
//! 2. Tail elements (`len % 16`) fold sequentially into lane 0 of
//!    accumulator A.
//! 3. Each accumulator folds as `(f0+f1)+(f2+f3)` and `(f4+f5)+(f6+f7)`,
//!    then the two sums; the result is `fold(A) + fold(B)`.
//!
//! A naive sequential dot product differs in final ULPs; adoption of the
//! kernel means adopting this contract (wiring is D4's job, not this PR's).
//!
//! The bitwise contract covers FINITE inputs — the ranker's domain. With
//! finite inputs every product is finite or ±Inf and every add is
//! operand-order independent, so the mirrored tree above is bit-exact.
//! NaN-bearing inputs are outside the contract: under a both-NaN add the
//! result is SRC1, and which operand LLVM picks is not stable, so the
//! scalar oracle's own NaN-payload choice can differ between builds.

/// Scalar oracle — the summation contract above, in pure scalar code.
///
/// # Panics
/// Panics if `a.len() != b.len()` (precondition the ABI does not carry).
pub fn dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(
        a.len(),
        b.len(),
        "dot product operands must have equal length"
    );
    let mut acc_a = [0f32; 8];
    let mut acc_b = [0f32; 8];
    let n16 = a.len() & !15;
    let mut i = 0;
    while i < n16 {
        for j in 0..8 {
            acc_a[j] += a[i + j] * b[i + j];
            acc_b[j] += a[i + 8 + j] * b[i + 8 + j];
        }
        i += 16;
    }
    // Tail folds sequentially into lane 0 — mirrors the asm's vaddss path.
    for k in n16..a.len() {
        acc_a[0] += a[k] * b[k];
    }
    fold8(&acc_a) + fold8(&acc_b)
}

/// Horizontal fold of 8 lanes in the exact order the asm's two
/// `vhaddps` passes plus one `vaddss` perform: the low 128-bit half
/// collapses to `v3 = (f3+f2)+(f1+f0)` and the high half to
/// `v6 = (f7+f6)+(f5+f4)`; the result is `v3 + v6`. Operand order is kept
/// identical to the asm so NaN payloads propagate the same way.
fn fold8(x: &[f32; 8]) -> f32 {
    let v1 = x[1] + x[0];
    let v2 = x[3] + x[2];
    let v3 = v2 + v1;
    let v4 = x[5] + x[4];
    let v5 = x[7] + x[6];
    let v6 = v5 + v4;
    v3 + v6
}

/// Dot product, dispatched to the NASM kernel when linked and supported.
///
/// # Panics
/// Panics if `a.len() != b.len()`.
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(
        a.len(),
        b.len(),
        "dot product operands must have equal length"
    );
    #[cfg(feature = "simd-nasm")]
    {
        if super::simd_available() {
            // SAFETY: reads exactly `a.len()` f32s from each pointer
            // (lengths asserted equal above) and writes nothing.
            return unsafe { super::raw::soryn_dot_f32_avx2(a.as_ptr(), b.as_ptr(), a.len()) };
        }
    }
    dot_f32_scalar(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_matches_naive_on_small_exact_cases() {
        // Values chosen so the sum is exact in f32 (powers of two and
        // small integers): contract and naive order must agree.
        assert_eq!(dot_f32_scalar(&[], &[]), 0.0);
        assert_eq!(dot_f32_scalar(&[2.0], &[3.0]), 6.0);
        let a = [
            1.0, 2.0, 4.0, 8.0, 0.5, 0.25, 0.125, 0.0625, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0,
        ];
        let b = [
            1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0,
        ];
        assert_eq!(dot_f32_scalar(&a, &b), 23.9375);
    }

    #[test]
    fn mismatched_lengths_panic() {
        let result = std::panic::catch_unwind(|| dot_f32_scalar(&[1.0], &[1.0, 2.0]));
        assert!(result.is_err());
    }
}
