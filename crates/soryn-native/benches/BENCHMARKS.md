# soryn-native — kernel benchmark evidence

Deliverable D2 acceptance evidence (stage-1 spec). Two instruments, one rule:
a kernel ships only if the production dispatch path beats the scalar oracle.

- **Instruction count is the gate.** Retired Ir measured by
  valgrind/callgrind is deterministic and machine-independent for a given
  binary, while shared-runner wall clock varies run-to-run (measured +11.6%
  on the scalar token-scan column between two back-to-back runs here).
  Gate: `bash crates/soryn-native/bench/instr_gate.sh` — requires the
  NASM path strictly below the scalar path on the same binary and workload.
- **Wall clock is context.** Paired-median same-job benchmark
  (`cargo bench -p soryn-native --features simd-nasm --bench wall_clock`,
  40 pairs x 24 jobs, 256 KiB / 65,536 f32 corpus).

Workload for both: `instr_probe`-style fixed corpus (256 KiB bytes, LCG
fill), 400 reps per measurement.

## Instruction-count gate (callgrind, 256 KiB x 400 reps)

| kernel      | scalar Ir     | NASM Ir     | ratio | verdict |
|-------------|---------------|-------------|-------|---------|
| scan_tokens | 1,589,184,623 | 94,930,927  | 0.060 | ships (16.7x fewer Ir) |
| dot_f32     | 141,260,603   | 21,656,890  | 0.153 | ships (6.5x fewer Ir) |
| chunk_hash  | 51,141,007    | 51,153,280  | 1.000 | **does not ship** |

A second run reproduced the shipped rows within 13 Ir of 1.59e9
(< 0.00001%): scalar Ir 1,589,184,610 / 94,930,914 (tokens) and
141,260,590 / 21,656,877 (dot).

## Paired-median wall clock (same corpus)

| kernel      | scalar µs (run 1 / run 2) | NASM µs (run 1 / run 2) | speedup        |
|-------------|---------------------------|-------------------------|----------------|
| scan_tokens | 7531.0 / 8409.3           | 1626.1 / 1799.0         | 4.63x / 4.67x  |
| dot_f32     | 603.6 / 677.6             | 214.1 / 261.0           | 2.82x / 2.60x  |

Scalar-column drift between runs (+11.6%) illustrates why wall clock is
not the gate; the kernel/scalar ratio stays stable.

## chunk_hash decision: not shipped

The AVX2 NASM chunk-hash kernel fails both instruments:

- Ir: 51,153,280 vs 51,141,007 scalar (+0.024%) — not strictly below, so
  the gate fails.
- Wall clock: 922.3 vs 324.0 µs (2.8x slower).

Root cause is structural: the scalar loop's four independent lanes
auto-vectorize in LLVM to ~0.5 Ir/byte using a true 64-bit `mul` (one
instruction per lane), while AVX2 has no 64-bit lane multiply — the NASM
kernel must emulate `lane * PRIME_LANE mod 2^64` with three `vpmuludq`
plus shift/add (six instructions per 4-lane block). On retired
instructions the kernel cannot win on AVX2.

Decision: `chunk_hash64()` production dispatch stays on the scalar path
(`chunk_hash64_scalar`). The NASM kernel remains in-tree under
`simd-nasm` as a differentially-tested reference (its ABI export stays
additive). Reopening condition: an AVX-512 build can use `VPMULLQ`
(64x64 lane multiply) and should be re-gated before shipping.

## D4: copy-path measurement — which kernels consume payloads via shm rings

Deliverable D4 acceptance evidence (stage-1 spec): adoption is
profiler-driven. The instrument compares, per kernel workload, the same
kernel run on (a) an owned byte buffer copied out of a ring frame through
the FFI boundary and (b) the same frame consumed in place via
`RingConsumer::read_in_place` (zero-copy). Copy cost is the difference;
adopt the ring only where the copy is a real fraction of the kernel.

Instrument: `cargo bench -p soryn-native --bench copy_path` (release
profile; 400 samples per cell, medians reported; 256 KiB payload for the
byte workloads, 64 KiB f32 corpus for dot_f32; ring frame header
excluded from the measured kernel slice). Two back-to-back runs on the
same job:

| workload    | kernel µs (run1 / run2) | copy-only µs | copy+FFI µs    | in-place µs    | saving | verdict |
|-------------|-------------------------|--------------|----------------|----------------|--------|---------|
| scan_tokens | 305.95 / 319.69         | 5.90         | 313.35 / 326.39 | 306.73 / 319.80 | 2.1%   | keep plain FFI |
| chunk_hash  | 12.99 / 12.98          | 6.07 / 5.91  | 18.89 / 18.86  | 13.03 / 13.02  | 31.0%  | adopt shm ring |
| dot_f32     | 12.20 / 12.20          | 5.90 / 5.89  | 18.05 / 18.04  | 12.22 / 12.23  | 32.3%  | adopt shm ring |

The copy is a fixed ~6 µs per handoff. Against a 306 µs kernel it is
noise (2%, within wall-clock drift — the same instability that makes
wall clock context rather than gate in the D2 record); against the ~13 µs
kernels it is a third of the end-to-end latency.

Decision (binding for payload producers):

- `native.scan_tokens` — payloads may stay on plain FFI (owned buffers);
  ring transport is allowed but buys ~2%.
- `native.chunk_hash64` and `native.dot_f32` — deliver payloads through
  the shm ring (`{"ring": name}` input) and consume in place; the copy
  path costs ~31-32% more end to end.

Re-run before changing payload sizes: the copy is size-dependent while
the kernel cost is workload-dependent, so the crossover moves with both.

## Bitwise-identity fixes found while building the harness

Recorded for future kernel authors (each is invisible until a specific
input shape reaches it):

1. **VEX-128 upper-lane zeroing** — any VEX-encoded 128-bit op with an
   XMM destination (e.g. `vaddss xmm4, ...`) zeroes the upper 128 bits of
   the corresponding YMM register. Accumulating scalar tail products
   directly into lane 0 of a YMM accumulator wipes lanes 4-7 after the
   block loop. Fix: accumulate in a scratch XMM seeded from the
   accumulator's low 128 bits, then splice back with `vinsertf128`.
2. **`vhaddps` NaN propagation** — `HADDPS`-style horizontal adds do not
   follow the standard add NaN rule on all implementations. The dot
   kernel's fold uses `vpermilps` shuffles + `vaddps`, which follow
   exactly the scalar `vaddss` NaN rules the oracle mirrors.
3. **NaN inputs are outside the bitwise contract** — under a both-NaN
   add the result is SRC1, and which operand LLVM picks for the scalar
   oracle is not stable (it treats `fadd`/`fmul` as commutative). Two
   identical Rust accumulation loops on the same input produced
   different NaN payloads. The differential harness therefore fuzzes
   dot-product inputs as finite values (any sign/mantissa, denormals
   included, exponent masked to finite); NaN/Inf payload selection is
   documented as out of contract in `search.rs`.
