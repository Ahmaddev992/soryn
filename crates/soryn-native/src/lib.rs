//! SORYN native kernel host.
//!
//! Scalar fallbacks live here in pure Rust; hand-written NASM kernels from
//! `native/kernels/` are compiled by `build.rs` behind the `simd-nasm`
//! feature and dispatched to at runtime when the CPU reports AVX2. The
//! scalar path is always built — `cargo build --workspace` never requires
//! NASM.
//!
//! Correctness contract (stage-1 spec): the scalar oracle is the baseline;
//! every NASM kernel must be bitwise-identical to it across the fuzz
//! corpus (`tests/differential.rs`, three layers) and beat it on the
//! instruction-count gate (`bench/instr_gate.sh`). A kernel that fails
//! either gate does not ship — the dispatch seam keeps the scalar path
//! first-class so flagging one off is a one-line change.

pub mod capability;
pub mod dispatch;
pub mod hash;
pub mod search;
pub mod text;

pub use capability::{
    register_kernel_capabilities, CHUNK_HASH_CAPABILITY, DOT_F32_CAPABILITY, SCAN_TOKENS_CAPABILITY,
};
pub use dispatch::{abi_call, create_dot_payload_ring, register_abi_handlers};

pub use hash::{
    chunk_hash64, chunk_hash64_mirror, chunk_hash64_scalar, fnv1a64, fnv1a64_scalar,
    KERNEL_ABI_VERSION,
};
pub use search::{dot_f32, dot_f32_scalar};
pub use text::{scan_tokens, scan_tokens_mirror, scan_tokens_scalar};

/// Raw NASM bindings, linked only when the `simd-nasm` feature compiles
/// `native/kernels/` into the binary. The differential harness calls these
/// directly: this is the "production ABI path" the scalar oracle is checked
/// against, bitwise, before a kernel may ship.
#[cfg(feature = "simd-nasm")]
pub mod raw {
    extern "C" {
        pub fn soryn_fnv1a64_avx2(data: *const u8, len: usize) -> u64;
        pub fn soryn_chunk_hash64_avx2(data: *const u8, len: usize) -> u64;
        pub fn soryn_scan_tokens_avx2(
            data: *const u8,
            len: usize,
            out: *mut u32,
            cap: usize,
        ) -> usize;
        pub fn soryn_dot_f32_avx2(a: *const f32, b: *const f32, n: usize) -> f32;
    }
}

/// True when the compiled-in NASM kernels may be called on this CPU.
///
/// `simd-nasm` objects are x86-64 only (build.rs assembles ELF64 / Win64 /
/// Mach-O64); without the feature nothing dispatches, and on any other
/// target the runtime check is never compiled.
#[cfg(feature = "simd-nasm")]
#[inline]
pub(crate) fn simd_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}
