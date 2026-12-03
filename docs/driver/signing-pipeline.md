# Attestation-signing pipeline (stage-4 D4.3)

The executable half of [`signing-ladder.md`](signing-ladder.md): the tooling
in `driver/signing/` turns a compiled driver build into a Partner Center
attestation submission, and verifies the result — everything except the two
things CI can never do (touch the EV certificate, upload the CAB). Those
stay owner actions, marked **OWNER** below.

The pipeline is certificate-free by construction: every command renders
artifacts, stages files, or verifies invariants. Nothing signs, uploads, or
touches the network. The CI gate is the `soryn-signing-dryrun` job
(`python3 driver/signing/cli.py dry-run`).

## Layout

| File | Role |
|---|---|
| `driver/signing/signing.toml` | Single source of pipeline config: driver names, altitude placeholder, altitude-request fields, Partner Center naming |
| `driver/signing/config.py` | Typed config loading (`tomllib`, dataclasses) |
| `driver/signing/altitude.py` | Altitude-request rendering, production-altitude INF rewrite (pure functions) |
| `driver/signing/catalog.py` | Inf2Cat catalog-production plan, cross-checked against the INF's `CatalogFile` |
| `driver/signing/submission.py` | Submission staging (DDF, signtool command, pre-signing digest manifest, post-signing verification) |
| `driver/signing/runbook_check.py` | Verifies the runbooks (this directory) agree with the pipeline |
| `driver/signing/dry_run.py` | The certificate-free check suite CI executes |
| `driver/signing/cli.py` | The command surface (below) |
| `driver/signing/tests.py` | Unit tests (stdlib `unittest`) |

## The flow, end to end

### 0. Request a production altitude (OWNER, once, ~30 business days)

Microsoft allocates minifilter altitudes by email request — every field is
required, and the pipeline refuses to render the email while any is empty.
Fill `[altitude_request]` in `driver/signing/signing.toml`, then:

```sh
python3 driver/signing/cli.py altitude-request   # renders the email + mailto URL
```

Send to `fsfcomm@microsoft.com`, subject "Filter altitude request". The INF
keeps the test placeholder `389999` until the allocation arrives.

### 1. Build the driver

The `soryn-wdk` CI job (or msbuild on the signing host) produces
`sorynfs.sys` with `SignMode=Off`. Collect `sorynfs.sys`, `sorynfs.pdb`,
and an `Inf2Cat`-produced `sorynfs.cat` in one build directory.

### 2. Apply the production altitude

```sh
python3 driver/signing/cli.py apply-altitude --altitude <allocated> \
    --out /tmp/sorynfs-prod.inf
```

Rewrites exactly one line (the `sorynfs.Altitude` string); every other byte
of the INF is preserved so the diff is reviewable. The repo INF is never
edited in place — test builds keep the placeholder.

### 3. Stage the submission

```sh
python3 driver/signing/cli.py stage --build-dir <build-dir> \
    --staging-dir <staging-dir> --inf /tmp/sorynfs-prod.inf
```

Produces the submission subfolder (`sorynfs/` — sys, pdb, cat, prod-INF),
the MakeCab DDF, the signtool EV command, and `pre-signing-manifest.json`
(SHA-256 of every file). **Refuses to stage while the placeholder altitude
is still in the INF** — a submission must never go out with the test
altitude.

### 4. Catalog production (signing host, Windows only)

```cmd
Inf2Cat /driver:"<package-dir>" /os:10_X64
signtool sign /v /fd SHA256 "<package-dir>\sorynfs.cat"   :: test cert, rung 1 only
```

The exact command for the current INF: `python3 driver/signing/cli.py
catalog --package-dir <dir>`. At the attestation gate **Microsoft
regenerates the catalog** — the submitted `.cat` is for company
verification only; never hand-edit it afterward.

### 5. CAB + EV signature (OWNER)

```cmd
MakeCab /f <staging-dir>\sorynfs.ddf
signtool sign /v /fd SHA256 /a /tr http://timestamp.digicert.com /td SHA256 "<staging-dir>\sorynfs-attestation.cab"
```

EV certificate on its hardware token; the pipeline emits this command but
never executes it.

### 6. Partner Center submission (OWNER)

Hardware dashboard → **Submit new hardware** → upload the signed CAB →
leave both test-signing options unchecked → requested signatures: Windows
10 and 11 desktop → submit. Download the Microsoft-signed package when
signing completes.

### 7. Post-signing integrity (never skip)

```sh
python3 driver/signing/cli.py verify-post-signing \
    --staging-dir <staging-dir> --signed-dir <signed-dir>
```

Compares digests against the pre-signing manifest. The `.sys` and `.inf`
must be byte-identical; the `.cat` is expected to differ (Microsoft
regenerated it). **Binaries are never modified after Microsoft signs them**
— any change means a new submission. A violation exits 1.

### 8. Rollback readiness

The signed package installs and uninstalls through
[`rollback-runbook.md`](rollback-runbook.md) — unload filter, delete the
driver-store package, delete the service; the product stays whole on the
fallback watcher throughout. The pipeline keeps that runbook verified
against itself (`python3 driver/signing/cli.py verify-runbook`): service
name, catalog name, and altitude placeholder in the INF must all match the
runbooks, or CI fails before any signing host sees the package.

## Verification

```sh
python3 driver/signing/tests.py               # 21 unit tests
python3 driver/signing/cli.py dry-run         # 10 certificate-free checks
python3 driver/signing/cli.py verify-runbook  # 7 runbook invariants
```

All three run in the `soryn-signing-dryrun` CI job on every PR.
