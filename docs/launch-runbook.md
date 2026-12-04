# SORYN 0.3 launch runbook (D1.1)

The seven owner-gated launch items from the 0.3 plan, one page each, in
the order the plan sequences them. Every page carries the commands, the
environment variables, and the record format the item closes on — and
an explicit **owner-run** or **agent-run** mark. Nothing marked
owner-run may be claimed as agent work; the agent-side PRs prepare the
ground but never substitute for these records.

Item 0 (stage-4 reconciliation) is already closed: PR #30 merged
`release/stage-4` into `main` (`102940b`) with green CI, which is what
unblocks items 2–3 below. Items 4–7 are independent of each other and
of items 2–3.

| # | Item | Runs on | Closes on |
|---|------|---------|-----------|
| 0 | Stage-4 reconciliation | agent-run (done) | merge commit + green CI |
| 1 | Reference-machine benchmarks (D5.3) | **owner-run** | `STAGE5-MEASUREMENT` lines |
| 2 | D4.2 VM degradation proof | **owner-run** | JSONL run ledger |
| 3 | D4.6 Windows 11 launch | **owner-run** | boot record |
| 4 | Paddle config + final Pro price | **owner-run** | Paddle go-live checklist §6 |
| 5 | Business price | **owner-run** | one line in `docs/deployment.md` |
| 6 | Marketplace production launch | **owner-run** | signed catalog at a public URL |
| 7 | Clean-Win11 provisioning run | **owner-run** | provisioning run record |

---

## Item 1 — Reference-machine benchmarks (D5.3) — **owner-run**

Run the env-gated benches on the reference machine, after `fetch_model`
has installed the real models. The harness is ready on `main` today —
CI runs the same commands with the model legs skipping typed.

**Prerequisite — acquire the models** (SHA-256 verified, per
`docs/models/models.md`):

```sh
cargo run -p soryn-ai --features download --example fetch_model -- \
    --manifest docs/models/soryn-models.json \
    --model phi-3-mini-4k-instruct-q4 \
    --out models/chat
```

**Commands** (identical to the `measurement` job in
`.github/workflows/soryn.yml`):

```sh
cargo bench -p soryn-ai --bench embedding_latency
cargo bench -p soryn-ai --bench chat_tokens --features chat
cargo test -p soryn-ai --features embeddings --test embedding_quality
cargo test -p soryn-ai --features transcribe,vision --test model_quality
```

**Environment variables** — the real-model legs are gated on these;
unset, they skip typed (which is what CI shows):

| Env var | Feeds |
|---|---|
| `SORYN_CHAT_MODEL_DIR` | chat token-loop bench, real-model leg |
| `SORYN_EMBEDDING_MODEL_DIR` | embedding latency + quality suites |
| `SORYN_TRANSCRIBE_MODEL_DIR` | transcription spot check |
| `SORYN_VISION_MODEL_DIR` | CLIP / OCR spot checks |

Point each at the directory the matching `fetch_model --out` created
(or set the `[models]` keys in `soryn.toml`; the env vars win).

**Record format:** every summary line carries the `STAGE5-MEASUREMENT`
marker. Collect them from the run output:

```sh
<run the four commands above> 2>&1 | grep STAGE5-MEASUREMENT > stage5-measurement.txt
```

The grep'd `STAGE5-MEASUREMENT` report is the item's evidence. No
Pro copy or performance promise is authored from these numbers in 0.3
(locked decision 2) — the numbers gate copy that a later decision
authors.

---

## Item 2 — D4.2 VM degradation proof — **owner-run**

Run the stage-4 validation harness on a Windows VM: driver present and
absent, verifier stages, HVCI, and recovery. Requires item 0 (merged —
the harness is on `main`).

**Command** (elevated, on the target VM; see `driver/harness/README.md`):

```powershell
# Plan first — prints every step with its runbook source, executes nothing.
# This is what CI runs (the soryn-harness job).
pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -DryRun

# The real pass — one stage at a time, elevated on the target VM.
# -AllowReboot lets the harness reboot for verifier flag changes;
# -IncludeHostSide runs the Checkpoint-VM snapshot steps (Hyper-V host only).
pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -AllowReboot
```

Customize the target with `-DriverName sorynfs -VmName soryn-validation
-WatchPath 'C:\soryn-test-volume\watch' -BrokerEndpoint
'http://127.0.0.1:50051' -OemDriverInf 'oem12.inf'` (defaults shown).

**Record format:** `Write-SorynRunLedger` appends one JSONL entry per
stage — Windows build, driver version, verifier flags, HVCI state,
outcome — to `soryn-validation-ledger.jsonl` in the working directory.
That JSONL run ledger is the item's evidence (the D4.2 record).

---

## Item 3 — D4.6 Windows 11 launch — **owner-run**

Boot the release ZIP's `soryn-ui.exe` on a stock Windows 11 machine
under default driver-signature enforcement.

**Where the ZIP comes from:** the `build-windows` workflow produces two
versioned release ZIPs, each with a SHA-256 checksum sidecar —
`soryn-<version>-x86_64-windows.zip` (the app) and
`soryn-driver-<version>-x86_64-windows.zip` (the optional minifilter).
Every run publishes workflow artifacts; pushes to `main` also publish a
GitHub prerelease tagged `v<version>-alpha.<run_number>`. The CI-built
driver ZIP is UNSIGNED (`SignMode=Off`, stated in its `STATUS.txt`);
the signed package replaces it at the distribution gate.

**Steps:**

1. Download the release ZIP from the latest `main` prerelease (or a run
   artifact) and verify its SHA-256 against the checksum sidecar.
2. On a stock Windows 11 machine (default driver-signature enforcement,
   no test mode), unpack and boot `soryn-ui.exe`.
3. Record the outcome.

**Record format:** an owner record — the ZIP version/tag, the verified
checksum, the Windows 11 build, and the boot outcome. A CI run never
substitutes for this record.

---

## Item 4 — Paddle config + final Pro price — **owner-run**

The full checklist lives in `docs/paddle-setup.md` §6 (go-live
checklist). In short:

1. Paddle **production** account approved (merchant of record).
2. The real Pro price point — the owner's decision, replacing the §2
   test placeholder. **The agent never invents this number** (locked
   decision 3's discipline; the docs carry a placeholder only, see
   `docs/paddle-setup.md` §2).
3. Production Ed25519 license keypair generated and stored
   offline/hardware-protected (it never enters this repo).
4. `SORYN_LICENSE_PUBKEY` (hex) set on production installs.
5. The production checkout URL set in the shipped `soryn.toml`
   (`checkout_url`) — or left blank until launch; the upgrade button
   degrades honestly when it is absent.
6. End-to-end fulfillment test in sandbox: checkout → license issued →
   imported in-app → tier flips to Pro → restart keeps Pro.

**Record format:** the `docs/paddle-setup.md` §6 checklist all checked,
plus one docs line each in `paddle-setup.md` §2 and `deployment.md`
carrying the final price once decided (the placeholders staged in this
PR are where those lines land).

---

## Item 5 — Business price — **owner-run**

The Business tier's price point is an owner decision. The recommended
default carried from the architecture spec is per-seat annual; the
number itself is never invented by the agent.

**Record format:** a one-line addition to `docs/deployment.md`
("Business pricing" section) stating the decided price. The placeholder
staged in this PR marks the spot.

---

## Item 6 — Marketplace production launch — **owner-run** (agent dry-run done)

Take the signed catalog live with the production publisher keypair.
The agent-side dry-run in this PR (D1.2) proved the path is a key-swap,
not a code change: `assemble-catalog.sh` re-run with the CI dev keypair
reproduced the committed draft byte-for-byte, and
`first_party_catalog.rs` (fetch + verify + install, end to end) is
green.

**Steps (owner):**

1. Generate the **production** publisher keypair; keep the private key
   offline/hardware-protected. The dev keypair
   (`crates/soryn-plugins/dev-keys/`) is a CI fixture and must never
   sign a shipped listing (`dev-keys/README.md` rule 1).
2. Re-run the assembly script with the production key — same command,
   different key file:

   ```sh
   marketplace/assemble-catalog.sh <production-key.hex> soryn-first-party <out-dir>
   ```

   Output: `catalog.json`, `catalog.sig`, and per pack
   `<name>.sorynplug` + `<name>.sorynplug.sig` (currently three packs:
   `briefing`, `invoice-tally`, `usage-pulse`).
3. Host the artifact files on any static HTTPS host (the fetch is HTTPS
   or `file://`; the serving location is the owner's open decision).
4. Point installs at it: `catalog_url` in `soryn.toml`, or
   `SORYN_CATALOG_URL` per run.

**Record format:** the signed `catalog.json` + `catalog.sig` served at
the public URL, with `SORYN_CATALOG_URL`/`catalog_url` set to it.

---

## Item 7 — Clean-Win11 provisioning run — **owner-run**

Run the silent install + license + policy flow end-to-end on a clean
Windows 11 machine, including a real `soryn-ui.exe` boot with the
provisioned artifacts.

**Command** (see `docs/deployment.md` §3):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File deployment/silent-install.ps1 `
    -ZipPath soryn-<version>-x86_64-windows.zip `
    -InstallDir 'C:\Program Files\SORYN' `
    -StagingDir \\fileserver\soryn\provision `
    -SetMachineEnv
```

The staging set it consumes is documented in `docs/deployment.md` §1
(license payload + signing key, seat, policy payload + admin key, the
optional app binary).

**The agent-verified half:** CI proves the same provisioning logic
(signing, evaluation, seat bounds, policy verification, layout
preflight) on Linux — the `Deployment provisioning smoke (D8.4)` job in
`.github/workflows/soryn.yml`:

```sh
cargo build -q -p soryn-core --bin soryn-provision
SORYN_APP_BINARY=target/debug/soryn-ui ./deployment/provision-install.sh \
  /tmp/soryn-provision-smoke deployment/smoke-staging
```

That smoke stays green on every CI run; it is the agent-verified half
only. **The clean-Windows-machine run itself is the owner's record,
never claimed by CI.**

**Record format:** an owner run record — the machine, the ZIP version,
the staging set used, the installer exit code, and the boot outcome of
the real `soryn-ui.exe` with the provisioned artifacts.
