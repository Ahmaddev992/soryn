# SORYN

A fully local, cinematic desktop AI environment for Windows — one program,
six languages, three transport tiers. All AI inference and all user data
processing happen on the device: no cloud service, no telemetry of file
content, and no feature that requires a network connection after
installation.

This repository is a self-contained Cargo workspace for the SORYN spine
(stage 0), its stage-1 performance layer (native SIMD kernels and
shared-memory rings), and its stage-2 intelligence layer (Rhai plugin
host, soryn-lab numerical pipelines, Whisper/vision backends). It was
migrated from the `soryn/` subtree of `fluffy-enigma` at tree state
`55c7209` (stage-3 complete); earlier development history remains there.

## Crates and trees

| Crate              | Responsibility                                                                                     |
| ------------------ | -------------------------------------------------------------------------------------------------- |
| `soryn-core`       | Orchestrator: intent parsing, planner, capability registry, permission model, scheduling            |
| `soryn-ipc`        | The interop layer: C ABI v1 definitions, tonic control plane, shared-memory ring library            |
| `soryn-ai`         | Local inference: ort/ONNX encoders (embeddings, Whisper, vision) and Candle chat generation         |
| `soryn-automation` | Trusted user automation: LuaJIT watch rules, hotkeys, schedules, hot-reload                         |
| `soryn-plugins`    | Third-party plugin host (stage 2): Rhai runtime, TOML manifests, `app.v1` facade, per-plugin quotas |
| `soryn-lab`        | Numerical pipelines (stage 2): usage analytics, anomaly detection, ranking over gRPC or in-process  |
| `soryn-ui`         | iced shell + cinematic wgpu scene renderer; plan/execute/result visualization                        |
| `soryn-native`     | Native kernels (stage 1): scalar oracles, NASM/AVX2 dispatch, benchmark gates, kernel capabilities  |

Workspace siblings: `native/include/` (the C ABI kernel header, single
source of truth), `native/kernels/` (C++/NASM sources, compiled by
`build.rs` behind the `simd-nasm` feature with a pure-Rust scalar
fallback so `cargo build --workspace` never requires NASM), `proto/`
(the control-plane `.proto`), and `schemas/` (FlatBuffers ring payload
schemas).

## Transport tiers (one job per channel)

1. **C ABI** — in-process calls between core, native kernels, and the
   automation host. No cross-process calls, nothing that can block.
   Stage 1: kernel channels (`native.<kernel>`) dispatch through
   `soryn_call` to handlers the owning crate registers at startup —
   every kernel capability invocation crosses this boundary, panic
   contained, output released through the paired `soryn_free`.
2. **gRPC (tonic)** — the control plane: lifecycle, capability
   negotiation, permissions, config, health, and the shm handshake.
3. **Shared memory** — bulk data behind the gRPC `OpenChannel`
   handshake, profiler-gated. Stage 1: hand-rolled cross-process SPSC
   rings with epoch/generation stamps, a producer heartbeat, and
   per-stream backpressure; payloads are FlatBuffers-framed records.

## Stage 1 kernels — shipped under a gate

Three kernel families each pair a scalar oracle (pure Rust, in-tree)
with a NASM/AVX2 implementation. A kernel ships only if a differential
harness proves it bitwise-identical to its oracle across a proptest
fuzz corpus *and* it wins the instruction-count gate (retired Ir via
callgrind — shared-runner wall clock varies more than 2.5× run to run):

- `scan_tokens` — ships (16.7× fewer Ir than scalar).
- `dot_f32` — ships (6.5× fewer Ir).
- `chunk_hash64` — **not shipped as SIMD**: AVX2 cannot beat the
  auto-vectorized scalar loop on 64-bit lane multiplies; production
  dispatch stays scalar (decision + reopening conditions in
  `crates/soryn-native/benches/BENCHMARKS.md`).

Payload transport per kernel follows the copy-path measurements: the
~6 µs copy is noise for `scan_tokens` (plain FFI), but a third of
end-to-end latency for `dot_f32`, which consumes its ring frame in
place (zero-copy) via the `{"ring": name}` input.

## Stage 2 — the intelligence layer

Three new surfaces join the spine, all behind the same rules as before:
the capability registry is the only gate, degradation is the design,
and nothing downloads a model or touches a network.

- **Rhai plugin host (`soryn-plugins`)** — third-party plugins ship a
  TOML manifest declaring the capabilities they need; grants map to the
  permission store's approval flow, and every sensitive operation is
  re-checked against the manifest through the `app.v1.*` facade (never
  internal Rust types). Per-plugin quotas (operations, wall clock, host
  calls, timers, subscriptions, queue depth) suspend a runaway plugin
  with a structured, `kind()`-tagged error — never a panic. Untrusted
  plugins run in a supervised helper process (`soryn-ipc` sidecar
  lifecycle + Windows restricted-token/job-object isolation).
- **soryn-lab** — usage analytics, anomaly detection, and ranking as
  registry capabilities (`lab.*` scopes) with the same grant/deny
  semantics as built-ins. The Rust reference pipelines run in-process
  (`LocalLab`, deterministic, injected clock); the Julia sidecar speaks
  `soryn.lab.v1` over gRPC (pinned via juliaup, see `lab/julia/`),
  with bulk tensors on the shm rings (FlatBuffers schema id 3).
- **Whisper + vision (`soryn-ai`)** — transcription and CLIP/OCR
  backends behind the new `transcribe` and `vision` features, riding
  `ort` with `load-dynamic` exactly like `embeddings`. The default
  build (`default = []`) has zero new dependencies.

### Model supply (no automatic downloads)

Model files are always user-supplied; SORYN never downloads one on its
own. A backend whose model file is missing reports
`BackendStatus::Unavailable` with the reason and callers degrade — search
and the rest of the shell keep working. To enable a model-dependent
backend, build with its feature and place the ONNX export where the
backend probes for it (see `crates/soryn-ai/README.md`); real-model
round-trip tests are feature- and env-gated and skip with a clear
message when the files are absent, so default CI stays offline-safe.

The recommended chat model — owner-confirmed Phi-3-mini-4k-instruct
(3.8B), 4-bit (~2.2 GiB GGUF), with a loadable-today Qwen2-class
alternative — and a one-command, SHA-256-verified download are documented
in [`docs/models/models.md`](docs/models/models.md), together with the
`soryn.toml` wiring and the alternatives.

### Automatic use

Plugins and lab pipelines register in the same capability registry as
built-ins, so a plan can compose them with zero engine changes: the
`crates/soryn-ui/tests/automatic_use.rs` end-to-end drives an automation
script that calls a plugin capability and a lab capability through the
registry-backed bridge, with every grant, denial, and step outcome
visible in the execution trace — and a denied step interrupts the run
fail-closed.

## Run on Windows

Download the versioned ZIP (`soryn-<version>-x86_64-windows.zip`) and its
`.sha256` checksum from the
[GitHub Releases](https://github.com/Ahmaddev992/soryn/releases) page
(prerelease builds are tagged `v<version>-alpha.<n>`). Verify the
checksum with `sha256sum -c <zip>.sha256` (or `Get-FileHash` on
Windows), extract, and run `soryn-ui.exe`.

- **Works out of the box:** local file search (BM25), the iced shell and
  wgpu scene renderer, automation and plugin hosts, shared-memory rings.
  The renderer runs on your GPU through wgpu — no software fallback
  (lavapipe/WARP) is shipped, so a machine without a usable GPU/Vulkan
  or D3D12 driver cannot render the scene. No WebView2 or VC++
  redistributable is needed.
- **Needs a local model (user-supplied; never downloaded unless you ask):**
  embeddings, chat (Candle), transcription (Whisper), and vision
  (CLIP/PaddleOCR). Build with the matching `soryn-ai` feature and
  place the model files where the backend probes
  (`crates/soryn-ai/README.md`). For chat, the recommended default is
  Phi-3-mini-4k-instruct 3.8B 4-bit (~2.2 GiB GGUF;
  [`docs/models/models.md`](docs/models/models.md) documents the
  loadable-today Qwen2-class alternative and the SHA-256-verified
  download command). Point the backends at their models with a
  `soryn.toml` file next to the executable (the `[models]` table); the
  `SORYN_*_MODEL_DIR` env vars override it per model kind. Without a
  model the affected backends report `Unavailable` and everything else
  keeps working.
- **Optional driver:** the kernel minifilter for file-event capture is a
  separate download and is not required for the app to run; the
  user-mode fallback watcher covers file events without it.

**SmartScreen notice:** the executable is currently unsigned, so Windows
may show "Windows protected your PC" on first run. That means Windows
cannot yet verify a recognized publisher — not that the app is
malicious. Download the ZIP only from the official Releases page, verify
its SHA-256 checksum, then select **More info → Run anyway**. On
org-managed machines, unsigned apps may be blocked by policy; contact
your administrator.

## Build & test

```sh
cargo build
cargo test
cargo fmt --check
cargo clippy --workspace -- -D warnings
```

CI (`.github/workflows/soryn.yml`) runs fmt, clippy, build, and tests on
every PR and push: a Linux job guards the pure-Rust spine, and Windows
jobs (`msvc` + `mingw`) build both ABI families with NASM/MSYS2 and
verify that a mixed-object link fails the build as designed. A
path-gated WDK job compiles the C minifilter with the WDK pinned via
NuGet packages (`driver/packages.config`). The toolchain is pinned in
`rust-toolchain.toml`.
