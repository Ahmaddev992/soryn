#!/usr/bin/env bash
# Instruction-count benchmark gate for the soryn-native NASM kernels.
#
# Wall clock on shared CI runners varies > 2.5x run-to-run; retired
# instruction counts measured by valgrind/callgrind are deterministic
# (~0.1% variance) and machine-independent for a given binary, so the
# per-kernel gate is: kernel-path Ir < scalar-oracle-path Ir on the same
# binary and workload. A kernel that fails this gate must not ship — the
# PR records the decision (spec: "a kernel failing bitwise-identity OR
# the benchmark gate does not ship").
#
# Requires: nasm, valgrind (Linux x86-64 runner with AVX2).
#
# Shipped kernels only: the chunk-hash kernel was measured and does NOT
# ship (dispatch stays scalar) — see benches/BENCHMARKS.md for its
# recorded failing numbers and the reopening condition.
set -euo pipefail

cd "$(dirname "$0")/../../.."   # → soryn/ (workspace root)

export PATH="$HOME/.cargo/bin:$PATH"
cargo build -p soryn-native --release --features simd-nasm --bin instr_probe
BIN=target/release/instr_probe

fail=0
printf '%-10s %14s %14s %8s\n' kernel scalar_Ir simd_Ir ratio
for kernel in tokens dot; do
    s_ir=$(valgrind --tool=callgrind --callgrind-out-file=/dev/null \
        "$BIN" scalar "$kernel" 2>&1 | awk '/Collected :/ {print $4}')
    k_ir=$(valgrind --tool=callgrind --callgrind-out-file=/dev/null \
        "$BIN" simd "$kernel" 2>&1 | awk '/Collected :/ {print $4}')
    if [ -z "$s_ir" ] || [ -z "$k_ir" ]; then
        echo "GATE ERROR: could not parse callgrind Ir for $kernel" >&2
        fail=1
        continue
    fi
    ratio=$(awk "BEGIN { printf \"%.3f\", $k_ir / $s_ir }")
    printf '%-10s %14s %14s %8s\n' "$kernel" "$s_ir" "$k_ir" "$ratio"
    if [ "$k_ir" -ge "$s_ir" ]; then
        echo "GATE FAIL: $kernel SIMD path used $k_ir Ir (>= scalar $s_ir)" >&2
        fail=1
    fi
done

if [ "$fail" -ne 0 ]; then
    echo "instruction-count gate FAILED" >&2
    exit 1
fi
echo "instruction-count gate PASSED (kernel path strictly below scalar path)"
