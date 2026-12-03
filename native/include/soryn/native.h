/*
 * soryn/native.h — SORYN native-kernel C ABI, single source of truth.
 *
 * Included by the C++ probe objects; NASM kernels mirror
 * SORYN_NATIVE_ABI_VERSION directly (see native/kernels/hash/
 * abi_probe_win64.asm), and the Rust mirror is kept honest by
 * crates/soryn-native/tests/abi_version.rs. ABI v1 is frozen: new
 * capabilities arrive as new exports, never as signature changes.
 */

#ifndef SORYN_NATIVE_H
#define SORYN_NATIVE_H

#define SORYN_NATIVE_ABI_VERSION 1u

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* FNV-1a 64-bit over a byte buffer. */
uint64_t soryn_fnv1a64_avx2(const uint8_t *data, size_t len);

/* D2 kernels — each pairs with a scalar oracle in crates/soryn-native/src.
 * Every export is additive: ABI v1 signatures are frozen. */

/* Chunked xxhash-style 64-bit mixer (hash.rs oracle). */
uint64_t soryn_chunk_hash64_avx2(const uint8_t *data, size_t len);

/* Whitespace-delimited token-start scan (text.rs oracle): writes at most
 * `cap` token-start offsets to `out`, returns the number written. */
size_t soryn_scan_tokens_avx2(const uint8_t *data, size_t len,
                              uint32_t *out, size_t cap);

/* Fixed-order f32 dot product (search.rs oracle defines the summation
 * contract); returns in xmm0 for both ABIs. */
float soryn_dot_f32_avx2(const float *a, const float *b, size_t n);

/* ABI-version probe embedded in every kernel object. */
unsigned soryn_abi_version_probe(void);

/* Stage-1 kernel channel calls (soryn_call dispatch).
 *
 * A channel opened with a kernel's registry name (`native.scan_tokens`,
 * `native.dot_f32`, `native.chunk_hash64`) dispatches through
 * `soryn_call` to the kernel's handler, registered by the owning crate
 * at startup. The call input is one UTF-8 JSON request object and the
 * output one UTF-8 JSON response object; the boundary rules stay
 * byte-level (borrowed input, output released through `soryn_free`).
 * Channels with no registered handler keep the v1 echo dispatch.
 * Error reporting is by status code only — v1 `soryn_call` carries no
 * error text.
 *
 *   scan_tokens   request  {"bytes": [u8,...]} | {"ring": "<name>"}
 *                 response {"count": n, "offsets": [u32,...]}
 *   dot_f32       request  {"ring": "<name>"} | {"a": [f32,...], "b": [f32,...]}
 *                 response {"dot": f, "transport": "shm-ring"|"inline"}
 *   chunk_hash64  request  {"bytes": [u8,...]} | {"ring": "<name>"}
 *                 response {"hash": u64}
 *
 * The `ring` transport consumes the next record of the named
 * shared-memory ring (stage-1 SPSC ring, FlatBuffers-framed); dot_f32
 * consumes the frame in place (zero-copy, the profiler-adopted path).
 * Additive surface: ABI v1 signatures above are frozen. */

#ifdef __cplusplus
}
#endif

#endif /* SORYN_NATIVE_H */
