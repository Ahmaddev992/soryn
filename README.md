# SORYN

A fully local, cinematic desktop AI environment for Windows — one program,
six languages, three transport tiers. All AI inference and all user data
processing happen on the device: no cloud service, no telemetry of file
content, and no feature that requires a network connection after
installation.

This repository is a self-contained Cargo workspace for the SORYN spine,
its stage-1 performance layer (native SIMD kernels and shared-memory
rings), its stage-2 intelligence layer (Rhai plugin host, soryn-lab
numerical pipelines, Whisper/vision backends), and the 0.4 build on top
of it: a multi-step local planner with plan preview and approval,
streaming chat, a durable on-disk index with watch-driven ingestion and
folder scopes, the automation studio, driving surfaces for the
multimodal backends, the knowledge layer (structured queries, semantic
grouping, notes), and the trust surfaces (per-capability policies,
tier enforcement, privacy dashboard, CI-gated egress audit). It was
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
| `soryn-fsevents`   | File events: watch rules, event query, and the delivery pump for the shell's `fs.*` capabilities    |
| `soryn-broker`     | User-mode broker: persistent supervised sidecar holding the minifilter's filter-port connection     |
| `soryn-egress`     | The egress guard (D6.5): fail-closed tripwire and guarded network-dial funnels                      |
| `soryn-scene-preset` | Shared, versioned, validated scene-preset loader (renderer + signed packs)                        |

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

## 0.4 — the intelligence core and product surfaces

Everything below runs under the same rules as before: the capability
registry is the only gate, degradation is the design, and nothing
downloads a model or touches a network.

- **Planner and plan approval** — a local-LLM planner decomposes an
  intent into an ordered plan of registry capabilities (each step
  validated against the catalog), degrading to the deterministic
  fallback on model failure. The shell previews the plan — steps,
  capabilities, permission requirements — for approval, reorder, or
  rejection before anything executes. See
  [`docs/planner.md`](docs/planner.md).
- **Streaming chat** — the capability registry carries a
  caller-driven streaming transport (backpressure-aware, structural
  cancellation); chat renders tokens as they arrive. See
  [`docs/chat.md`](docs/chat.md).
- **Durable index and folder scopes** — the search index persists to a
  versioned, atomically written snapshot and survives restart; watched
  folders feed it incrementally; indexed folders are a first-class
  scope list with per-folder status; background embedding defers to
  foreground use under a CPU budget. See [`docs/search.md`](docs/search.md).
- **Automation studio** — automations (LuaJIT script + trigger +
  declared capabilities) are validated at load, run on manual,
  scheduled, file-event, or capability-event triggers, prompt on
  first run or changed permissions, and leave a complete audit trail.
  A settings editor with a dry-run authors them; five signed
  first-party automations ship as packs. See
  [`docs/automation.md`](docs/automation.md).
- **Multimodal surfaces** — ask-about-image (vision), region-screenshot
  OCR with index/save actions, and timestamped audio/video
  transcription, all machine-local, all with typed catalog schemas the
  planner can compose. See [`docs/multimodal.md`](docs/multimodal.md).
- **Knowledge layer** — structured queries (`type:`, `folder:`,
  `date:`, `size:`, `tag:` with AND/OR/NOT), deterministic semantic
  grouping of results, knowledge notes anchored to files, searches,
  and transcripts, persistent search history, and signed saved-search
  sharing — see [`docs/search.md`](docs/search.md) and
  [`docs/knowledge-notes.md`](docs/knowledge-notes.md).
- **Trust, tiers, privacy** — per-capability allow/deny/ask policies
  enforced across palette, chat, and automations; permission prompts
  and revocable grants for automations and plugins; the free-tier
  one-folder limit enforced at the folder-scope layer; a privacy
  dashboard with a working clear for every persistence surface; and
  the egress guarantee as a CI-enforced audit suite. See
  [`docs/privacy-dashboard.md`](docs/privacy-dashboard.md).

## Documentation

| Doc | Covers |
| --- | ------ |
| [`docs/planner.md`](docs/planner.md) | The multi-step planner, plan preview and approval |
| [`docs/chat.md`](docs/chat.md) | Streaming chat and the streaming transport |
| [`docs/search.md`](docs/search.md) | Durable index, folder scopes, structured queries, grouping, history |
| [`docs/knowledge-notes.md`](docs/knowledge-notes.md) | Notes anchored to files, searches, and transcripts |
| [`docs/automation.md`](docs/automation.md) | The automation studio: editor, triggers, packs, audit |
| [`docs/multimodal.md`](docs/multimodal.md) | Vision, OCR, and transcribe surfaces |
| [`docs/privacy-dashboard.md`](docs/privacy-dashboard.md) | Privacy dashboard, policies, grants, tiers, egress |
| [`docs/settings.md`](docs/settings.md) | The settings view, env overrides, signed backup |
| [`docs/first-run.md`](docs/first-run.md) | The first-run welcome tour: steps, skips, completion flag |
| [`docs/models/models.md`](docs/models/models.md) | Model supply: recommended models and download |
| [`docs/command-palette.md`](docs/command-palette.md) | The command palette |
| [`docs/releases/0.4-delivery-report.md`](docs/releases/0.4-delivery-report.md) | The 0.4 delivery report: what shipped, how it was verified, what stays owner-gated |
| [`docs/driver/README.md`](docs/driver/README.md) | The kernel minifilter driver: signing, distribution, validation |
| [`docs/marketplace-revenue.md`](docs/marketplace-revenue.md) | Marketplace pipeline and revenue accounting |
| [`docs/deployment.md`](docs/deployment.md) | Business provisioning and silent install |
| [`docs/paddle-setup.md`](docs/paddle-setup.md) | Paddle configuration for licensing |
| [`docs/sysimage-cold-start.md`](docs/sysimage-cold-start.md) | Cold-start measurement conventions |

## Run on Windows

Download the versioned ZIP (`soryn-<version>-x86_64-windows.zip`) and its
`.sha256` checksum from the
[GitHub Releases](https://github.com/Ahmaddev992/soryn/releases) page
(prerelease builds are tagged `v<version>-alpha.<n>`). Verify the
checksum with `sha256sum -c <zip>.sha256` (or `Get-FileHash` on
Windows), extract, and run `soryn-ui.exe`.

- **Works out of the box:** local file search over the durable index
  (BM25 + structured queries), the iced shell and wgpu scene renderer,
  the planner with plan preview, the automation studio with its
  editor, triggers, and audit trail, the knowledge notes, the privacy
  dashboard and policy editor, and shared-memory rings. The renderer
  runs on your GPU through wgpu — no software fallback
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
NuGet packages (`driver/packages.config`). The egress-audit job (D6.5)
drives every registered capability under the armed guard and asserts
zero network egress, and the docs link check verifies that every
relative link in the tracked markdown resolves. The toolchain is pinned
in `rust-toolchain.toml`.
