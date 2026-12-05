# Changelog

All notable changes to SORYN are documented here. Versions follow the
workspace version in the root `Cargo.toml` (`[workspace.package]`); the
Windows release workflow (`build-windows.yml`) reads that version for the
ZIP names, checksums, and the `v<version>-alpha.<run_number>` prerelease
tag — no manual edits.

## [0.4.0] — 2026-12-05

The 0.4 release: depth on the core loop (plan → act → observe) and the
half-built seams wired. Seven stages, 35 deliverables, delivered on the
transitive `release/0.4-stage1 … stage7` branch chain.

### Intelligence core
- Multi-step planner over the capability registry: a local-LLM planner
  decomposes an intent into an ordered plan of registry capabilities,
  validates each step against the catalog, and degrades typed to the
  rule-based fallback on model failure — fully local, no network egress
  in the planner path (D1.1).
- Plan preview and stepwise approval in the shell: approve, reorder, or
  reject a plan before it runs; keyboard-only flow verified (D1.2).
- Streaming invocation transport in the capability registry: typed chunk
  events, backpressure-aware, cancellation-safe; non-streaming
  capabilities produce one final chunk through the same path (D1.3).
- Token-level streaming chat end to end; mid-stream cancel leaves the
  transcript consistent and history identical to the pre-streaming path
  (D1.4).
- `chat.respond` registers under its own scope with a typed migration for
  pre-existing saved policies, so chat can be denied per-capability
  (D1.5).

### Persistent index & ingestion
- On-disk index persistence (BM25 + vector) under the data directory with
  atomic writes and a versioned format; corrupt or truncated files
  rebuild typed with the user notified (D2.1).
- Watch→index runtime wiring: file create/modify/delete events update the
  index incrementally, debounced, with the Windows driver/broker path
  honored when present (D2.2).
- First-class indexed-folder scope management in settings with per-folder
  status, persisted across restarts (D2.3).
- Index health surface (document count, last update, pending queue,
  errors) and one-command full reindex with progress and safe cancel
  (D2.4).
- Incremental embedding budget: machine-local CPU budget with idle-first
  scheduling so background indexing never degrades foreground use; both
  embedding backends honor it (D2.5).

### Automation studio
- Automation data model and runtime hooks: named script + trigger
  (manual, schedule, file-event, capability-event) + scope/permission
  declaration, versioned machine-local, run through the LuaJIT sandbox
  and recorded in the approval/audit trail (D3.1).
- Automation editor with syntax highlighting, trigger picker,
  permission checkboxes mapped to the real policy model, and dry-run
  (D3.2).
- Five first-party automations shipped as signed packs, each with a
  passing dry-run acceptance test (D3.3).
- Local schedule triggers with missed-run detection (never silently run
  late) and file-event triggers scoped by declared folders (D3.4).
- Automation audit log: trigger, steps, capabilities, duration, outcome —
  machine-local, viewable in settings, exportable with the signed
  settings export (D3.5).

### Multimodal surfaces
- Ask-about-image vision surface: drop/paste an image, ask, get a
  grounded answer; image bytes never leave the process (D4.1).
- Region-screenshot → OCR → editable text with index-result and
  save-as-note actions wired to ingestion (D4.2).
- Machine-local transcription of audio/video files with timestamped
  transcripts, progress events, and clean cancel (D4.3).
- Quick actions became data: derived from lab outputs plus user-pinned
  actions, persisted in settings (D4.4).
- Vision/OCR/transcribe catalog entries gained typed parameter schemas so
  the planner can compose them into plans (D4.5).

### Search & knowledge depth
- Structured query layer: `type:`, `folder:`, `date:`, `size:`, `tag:`
  combinators with AND/OR/NOT, executed against the durable index
  (D5.1).
- Semantic grouping of results into named, deterministic clusters with
  group previews (D5.2).
- Knowledge notes anchored to files, search results, and transcripts —
  indexed, searchable, exportable (D5.3).
- Persistent search history feeding the Julia analytics sidecar's
  usage-timing pipeline, with a recent-searches affordance (D5.4).
- Saved-search folders, ordering, and signed export/import snippets
  (D5.5).

### Trust, tiers & policy
- The free-tier one-indexed-folder promise is enforced at the folder-scope
  layer with a typed upsell; pre-0.4 multi-folder users keep working
  (D6.1).
- Policy editor for per-capability allow/deny/ask policies with signed
  import/export (D6.2).
- Automations and Rhai plugins prompt through the approval bridge on
  first run or on a changed permission set; grants are visible and
  revocable (D6.3).
- Privacy dashboard: one panel answering "what does SORYN know and
  where", each row with a clear action that verifiably deletes the
  underlying data (D6.4).
- The no-egress checks became a first-class CI-gated audit suite covering
  every registered capability (D6.5).

### Polish, docs & release
- Documentation truth pass: the README describes the product as 0.4 ships
  it, and every 0.4 surface has a docs page linked from the README index;
  the docs link check runs as its own CI gate (D7.1).
- Workspace version 0.1.0 → 0.4.0 with per-crate alignment, this
  changelog, and a CI version check (`ci/version_check.py`) so the
  Windows build workflow keeps reading the version without manual edits
  (D7.2).

## [0.3.0] — 2026-12-04

Ten stages: the deferred tech landed, and the product grew daily-driver
depth. Delivered across 12 merged PRs (#30–#42), closed by cumulative
release PR #42 (`main` at `6a2e1cb`), 730 tests passing.

- **Gating spine + driver harness landing** — stage-4 driver harness,
  signing pipeline, and poll updates brought to the 0.3 line before any
  product code (PR #30).
- **Launch stage (owner-gated inputs)** — formal launch runbook,
  marketplace catalog dry-run proof, staged price placeholders; the seven
  owner-gated inputs marked owner-run (PR #31).
- **Julia analytics sidecar** — usage-timing aggregation on the
  supervised gRPC sidecar contract, running as a LabBackend behind the
  versioned protocol, fully local (PR #32).
- **Mojo seam proof** — timing-anomalies pipeline proving the
  feature-gated Mojo extension seam end to end; gated, optional, no
  default-path dependency (PR #34).
- **Scene preset surface** — versioned scene presets and the
  `scene.preset.apply` capability, closing the 0.2 scene-pack deferral
  (PR #35).
- **Scene pack through the marketplace pipeline** — the seeded
  `scene-dusk` pack flowing through the stage-4 preset surface and the
  signed-pack pipeline (PR #36).
- **Keyboard-first command palette** — Ctrl+K, fuzzy-filtered commands
  over the capability registry, every registered capability invocable
  through the permission bridge with typed denials (PR #38).
- **Search experience depth** — content-type grouping, preview
  affordances, reason lines from real scoring inputs, directory/type/date
  filters, saved searches persisted in the settings store (PR #39).
- **Scene theming from first-party presets** — calm, high-contrast, and
  reduced-motion themes authored as TOML with zero shader source, live
  re-apply, boot restore, and a status line reporting the active preset
  (PR #40).
- **Settings & surfaces polish** — one indexed settings view (six
  sections, inline env overrides, deep links) and Ed25519-signed settings
  export/import with verify-before-apply (PR #41).

## [0.2.0] — 2026-12-04

Stages 4–8: the monetization ladder — Pro with offline
privacy-preserving licensing, a marketplace with signature-verified
plugins and auditable revenue, and Business with per-seat licensing,
admin-signed local policy, and unattended provisioning. Delivered across
19 merged PRs (#10–#28), closed by PR #29 (`release/stage-8` → `main`).

- **Driver runtime validation + signing pipeline** — signing, integrity
  verification, and VM validation support; the physical evidence runs
  stay owner-gated.
- **Real-model quality measurement** — real embeddings and real chat
  where the codebase had stubs, plus the measurement harness; the
  reference-machine benchmark numbers remain owner-gated.
- **SORYN Pro** — settings store (PR #15), offline Ed25519 license
  validation (PR #14), runtime entitlement check at
  `CapabilityRegistry::invoke` (PR #16), tier panel UI (PR #17), external
  Paddle checkout that never touches payment data (PR #18).
- **Plugin marketplace** — deterministic `.sorynplug` v1 package format
  with manifest digests (PR #19), detached Ed25519 signature verification
  at load (PR #20), review pipeline with append-only ledger and
  first-publisher confirmation (PR #21), in-app catalog with
  verify-before-expose (PR #22), integer-exact 70/30 revenue accounting
  (PR #23), three first-party packs seeded on their real hosts (PR #25).
- **SORYN Business** — signed N-seat entitlement files (PR #24),
  admin-signed machine-local `policy.json` controls (PR #26),
  verify-all-then-commit bulk packs (PR #27), `soryn-provision` CLI with
  unattended install tooling and a CI provisioning smoke (PR #28).

## [0.1.0] — 2026-12-02

Stages 0–3 and the 0.1 spine: capability registry and permission model
with the plan/execute engine, C ABI v1 boundary and gRPC control plane,
LuaJIT automation runtime with capability bridge and sandbox, hybrid
local search (BM25 + embedding backends), the iced shell with wgpu scene
renderer and headless session, native SIMD kernels with shared-memory
rings, the Windows minifilter driver with user-mode broker, and the
first downloadable Windows release (`v0.1.0-alpha.2`).
