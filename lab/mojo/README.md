# SORYN lab Mojo extension path (0.3 stage-3 D3.1/D3.2)

Mojo is the second language backend for the soryn-lab sidecar, proving the
extension seam generalizes beyond Julia: the numerical pipeline
**`TimingAnomalies`** (anomaly scoring over usage timings — per kind, the
inter-occurrence gaps between observable occurrences z-scored against their
own gap population, population statistics, zero spread yields no anomalies)
is served by exactly the same contract and supervised lifecycle, with zero
Mojo-specific machinery beyond the documented spawn contract.

## What ships in the tree (and what does not)

- **Contract (Rust host side):** the additive `TimingAnomalies` rpc on
  `soryn.lab.v1` (`soryn/proto/soryn.lab.v1.proto`), the pure-Rust reference
  implementation (`crates/soryn-lab/src/pipelines.rs::timing_anomalies`),
  the `lab.timing_anomalies` capability
  (`crates/soryn-lab/src/capability.rs`), and the in-process mock standing
  in for any real sidecar (`crates/soryn-lab/src/mock.rs`).
- **Feature-gated backend:** `crates/soryn-lab/src/mojo.rs` — `MojoLab` is a
  `SidecarLab` over a documented `SpawnContract` (binary `soryn_lab_mojo`,
  args `--port <port> --init-delay <ms>`, services `soryn.lab.v1.Lab` +
  `grpc.health.v1.Health`), compiled only under the `mojo` feature. The
  Mojo-side implementation (the `soryn_lab_mojo` binary) is **not** in the
  tree: it is owner-side work where the toolchain exists.
- **Contract tests (`--features mojo`):**
  - `crates/soryn-lab/tests/mojo_contract.rs` — the mock stands in for a
    Mojo-compiled sidecar; a `MojoLab` backend must answer the pipeline
    rpcs (timing anomalies included) with the reference semantics, and a
    parity test proves the Mojo-backed `LabBackend` object answers a
    `TimingAnomalies` request identically to the in-process `LocalLab`.
  - `crates/soryn-lab/tests/mojo_roundtrip.rs` — the spawn contract is
    exercised against the real supervised host (mock binary), matching the
    Julia round-trip's opt-in discipline.

## D3.2 — the feature flag

The `mojo` feature (declared in `crates/soryn-lab/Cargo.toml`) compiles the
Mojo-side code paths out of default builds:

- the `mojo` module is `#[cfg(feature = "mojo")]` — default builds never
  compile it;
- the contract tests are `#![cfg(feature = "mojo")]` — default CI never
  runs them;
- the default assembly (no features) is unchanged: without `SORYN_LAB_ENDPOINT`
  the lab registers the identical capability catalog on the unavailable
  stub, and with a local backend the in-process reference implementation
  answers. CI never sets the `mojo` feature.

Verify locally:

```bash
cargo test -p soryn-lab                       # default build — no Mojo, unchanged
cargo test -p soryn-lab --features mojo       # Mojo contract tests vs the mock
```

## CI stays Mojo-free (house rule)

The default CI jobs run **Mojo-free and Julia-free**: no Mojo or Julia
toolchain is installed, no workflow job compiles or runs a sidecar binary.
CI proves the contract with the in-process mock; every real-toolchain
validation is owner-run evidence, never a CI claim. The default-build
invariant (no features, unchanged and green) is pinned by the workflow's
default-feature test job.

## Owner-run validation (real Mojo sidecar) — how to record it

1. Build the `soryn_lab_mojo` sidecar where the Mojo toolchain is installed,
   serving `soryn.lab.v1` + `grpc.health.v1.Health` with
   `--port <port> --init-delay <ms>`.
2. Run the opt-in round trip against it:
   `SORYN_MOJO_LAB_ENDPOINT=127.0.0.1:<port> cargo test -p soryn-lab --features mojo --test mojo_roundtrip`
   — the self-skipping real-sidecar test exercises echo, usage analytics,
   the timing-anomalies pipeline (identical answers to the reference
   implementation: kinds in byte order, hits in gap order, zero-spread gaps
   flag nothing), health gating, and shutdown under the supervised host.
3. Record the run (toolchain version, OS, output) as owner evidence — the
   same discipline as D4.2/D4.6. Until that record exists, the Mojo sidecar
   is compile-verified-by-contract only: no real Mojo binary has been
   compiled or run, and nothing in CI or this tree claims otherwise.

## Status (recorded 2026-12-04)

- **Contract + mock parity:** GO — CI-verifiable, toolchain-free.
- **Runtime:** NO-GO in CI, unchanged from the stage-2 verdict — the Mojo
  toolchain has no Windows target (SORYN's primary platform) and no CI
  runner exists. A real Mojo sidecar run is owner-run evidence.
- **Julia note:** the Julia mirror (`lab/julia/server.jl`) does not yet
  serve the additive `TimingAnomalies` rpc; mirroring it follows the same
  additive recipe (pure function + `register_Lab_TimingAnomalies!` handler
  + regenerated `gen/` types), which the 0.3 plan tracks separately.
