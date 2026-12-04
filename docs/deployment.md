# SORYN deployment — silent install, license and policy pre-provisioning (D8.4)

Stage-8 D8.4: the scripts and documentation an IT operator uses to put
SORYN on a fleet of machines unattended. There is no SORYN-hosted device
management anywhere in this flow — no management plane, no enrollment, no
telemetry, no network call from the tooling itself. Every artifact is
verified offline before first boot, and the privacy invariant holds by
construction: the deployment tooling never reads user data, because there
is nothing here that could.

## What ships where

| Piece | Location | Runs on |
| --- | --- | --- |
| `soryn-provision` — sign/evaluate/verify/preflight tool | `cargo build -p soryn-core --bin soryn-provision` | operator's machine, CI |
| Unattended provisioning script | `deployment/provision-install.sh` | CI, Linux/macOS staging |
| Silent install for Windows fleets | `deployment/silent-install.ps1` | clean Windows 11 machines (owner-gated run) |
| CI smoke fixtures | `deployment/smoke-staging/` | CI |

`soryn-provision` is in-tree tooling in the `soryn-plugin-pack` mold. It
is **not** distributed in the release ZIP — the shipped app never signs
anything (the D6.3/D8.2 rule); verification is the app's job, signing is
the operator's.

## The artifacts an install consumes

The app discovers every artifact exe-adjacent first (`soryn.toml`,
`license.json`, `policy.json` beside `soryn-ui.exe`), then the working
directory; explicit env overrides win. A silent install keeps everything
exe-adjacent, so a machine needs no environment variables at all — the
public keys and seat are the one exception, and only when an operator
prefers machine-wide env records over the exe-adjacent files.

| Artifact | Path | Override | What it is |
| --- | --- | --- | --- |
| License | `license.json` | `SORYN_LICENSE` | signed Business/Pro license (D6.3/D8.1) |
| License public key | — | `SORYN_LICENSE_PUBKEY` | hex Ed25519, deploy-time config — never embedded |
| Seat activation | — | `SORYN_LICENSE_SEAT` | 1-based seat of an N-seat Business license (D8.1) |
| Policy | `policy.json` | `SORYN_POLICY` | admin-signed deny rules (D8.2) |
| Admin public key | — | `SORYN_POLICY_PUBKEY` | hex Ed25519, deploy-time config |
| Bulk packs | plugin dir | — | `soryn-plugin-pack bulk-install <set-dir> <plugin-dir> <key-file>` (D8.3) |

Bounds-check semantics are the D8.1 contract: a seat outside `1..=seats`
evaluates typed to free tier (`SeatOutOfRange`), a Business license
without an activation evaluates `SeatNotActivated` — an unactivated pool
is not a license to use one. A stray or unparsable `SORYN_LICENSE_SEAT`
is ignored with a warning; the install stays at the tier its license
file supports. Lost license, expired license, tampered policy — every
failure degrades typed. User data is never locked out.

## Provisioning run

### 1. Prepare the staging set

A directory the operator controls (a share, removable media, a
config-management checkout):

```
staging/
  license-payload.json      # {"license_id","tier":"business","issued_at","seats":N}
  license-signing-key.hex   # Ed25519 seed — production key, owner territory
  license-pubkey.hex        # matching public key
  seat                      # "3" — this machine's seat
  policy-payload.json       # {"policy_id","issued_at","rules":[{"capability":"fs.watch"}]}
  policy-admin-key.hex      # admin's Ed25519 seed — separate key from the license key
  policy-pubkey.hex         # matching public key
  app-binary                # optional: the soryn-ui.exe to install
```

Payload shapes are exactly `soryn_core::license::LicensePayload` and
`soryn_core::policy::PolicyPayload` (schemas in `crates/soryn-core/src/`).
Rules deny only — anything the policy does not name stays governed by the
permission model and tier check (the D8.2 deny-allowlist rule).

### 2. Provision and preflight (Linux/macOS, CI-verified)

```sh
deployment/provision-install.sh /opt/soryn-new ./staging
```

The script wipes and recreates the install dir, signs the license and
policy into it, copies the app binary, runs
`soryn-provision preflight`, and prints the deploy-time env values for
the install runbook. Exit 1 with a typed error names the artifact and
reason — an over-seat staging set, a wrong key, a malformed payload
fails before first boot, never silently.

### 3. Silent install (Windows, owner-gated run)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File deployment/silent-install.ps1 `
    -ZipPath soryn-v0.2.0.zip `
    -InstallDir 'C:\Program Files\SORYN' `
    -StagingDir \\fileserver\soryn\provision `
    -SetMachineEnv
```

Unpacks the release ZIP, signs and stages the provisioning artifacts,
preflights with `soryn-provision`, and with `-SetMachineEnv` records
`SORYN_LICENSE_PUBKEY`, `SORYN_POLICY_PUBKEY`, `SORYN_LICENSE_SEAT` as
machine environment variables. No prompts, no UI, exit codes.

**The acceptance record for this script is a run on a clean Windows 11
machine — an owner/VM run, never claimed by CI.** CI proves the same
provisioning logic (signing, evaluation, seat bounds, policy
verification, layout preflight) on Linux; a real launcher boot on
Windows is the owner's record to make.

### 4. Bulk automation packs (D8.3)

Provision the fleet's plugin set with the merged bulk path — every
member is verified before anything is written (verify-all-then-commit):

```sh
soryn-plugin-pack bulk-install <set-dir> <plugin-dir> <trusted-publisher-key.hex> [publisher-id]
```

A set with one bad member is rejected typed with the plugin directory
untouched — no partial installs.

## Verification, removal, recovery

- **Verify an installed machine:** `soryn-provision preflight <install-dir> <license-pubkey.hex> <policy-pubkey.hex> [seat]` — the same gate the install ran, re-runnable any time.
- **Evaluate a license file alone:** `soryn-provision evaluate <license.json> <pubkey.hex> [seat]` — prints the typed state.
- **Uninstall:** stop the app, delete the install directory. Exe-adjacent artifacts leave with it; `-SetMachineEnv` variables are removed with `[Environment]::SetEnvironmentVariable($name, $null, 'Machine')` for the three names above. No registry entries, no services, no scheduled tasks are created by the tooling.
- **Recovery is a re-run:** the provisioning script wipes and recreates the install dir, so a botched machine is fixed by re-running step 2/3 with corrected staging inputs.

## Keys

Production signing keys never enter this repo (the `dev-keys/README.md`
rules, unchanged for stage 8): the license key is owner territory, the
admin key belongs to whoever signs policy. The repo carries the CI dev
keypair and the smoke fixtures under `deployment/smoke-staging/` —
fixtures, never production.

The settings surface (env overrides, the indexed in-app settings view,
and the machine-local signed settings backup) is documented in
[`settings.md`](settings.md).

## Business pricing

Price point is an owner decision and deliberately not recorded here.
Recommended default carried from the architecture spec: per-seat annual,
priced at stage-8 entry against comparable local-first tooling.
