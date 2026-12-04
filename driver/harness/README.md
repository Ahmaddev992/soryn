# SORYN driver validation harness (stage-4 D4.1)

Scripted VM validation for the `sorynfs` minifilter: every step of the
`docs/driver/` runbooks, so a re-run of the owner's VM pass is one command,
not archaeology.

## What's here

| File | Role |
|---|---|
| `Invoke-SorynValidation.ps1` | Entrypoint — plans and runs one stage or the whole matrix |
| `SorynValidation.psm1` | Pure plan builders (one per runbook stage) + the executor + the ledger writer |
| `tests/Invoke-SorynValidation.Tests.ps1` | Pester unit tests — assert the exact commands against the runbooks, no VM needed |

## Stages

`-Stage` takes one of (or `all`, in this order):

| Stage | Runbook | What it does |
|---|---|---|
| `prereq` | `kernel-debug-vm.md`, `signing-ladder.md` rung 1, `hvci-checklist.md` | Snapshot, kernel-debug pipe, test-cert trust, test signing, **HVCI on** |
| `load` | `rollback-runbook.md` (inverse) | `pnputil` install, `fltmc` load/unload/reload |
| `events` | D4.1 event delivery | Broker with `SORYN_FS_SOURCE=driver`, file churn, broker kill/restart mid-stream |
| `verifier-standard` | `verifier-matrix.md` stage 1 | `verifier /standard /driver sorynfs.sys` |
| `verifier-io-stress` | `verifier-matrix.md` stage 2 | `verifier /flags 0x639` + parallel churn |
| `verifier-deadlock` | `verifier-matrix.md` stage 3 | `verifier /flags 0x659` + concurrent churn/broker restart |
| `verifier-lowres` | `verifier-matrix.md` stage 4 | `verifier /flags 0x4639 /faults 10 10 10` (separate pass) |
| `hvci` | `hvci-checklist.md` | `verifier /flags 0x20639`, DeviceGuard verify, CodeIntegrity log watch |
| `production-like` | `verifier-matrix.md` stage 6 | `verifier /reset`, regression sweep |
| `recovery` | `rollback-runbook.md` steps 1–5 | Unload → package removal → service deletion → verify → test mode off |

## Running

```powershell
# Plan mode — prints every step with its runbook source, executes nothing.
# This is what CI runs (no VM in CI; the real pass is owner-executed).
pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -DryRun

# Owner VM pass — one stage at a time, elevated on the target VM.
# -AllowReboot lets the harness reboot for verifier flag changes;
# -IncludeHostSide runs the Checkpoint-VM snapshot steps (Hyper-V host only).
pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage verifier-io-stress -AllowReboot

# Customize the target (defaults match the runbooks):
pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -DryRun `
    -DriverName sorynfs -VmName soryn-validation -WatchPath 'C:\soryn-test-volume\watch' `
    -BrokerEndpoint 'http://127.0.0.1:50051' -OemDriverInf 'oem12.inf'
```

Every step carries the runbook section it came from (`source:` in plan
output). Reboot steps are skipped unless `-AllowReboot`; host-side snapshot
steps are skipped unless `-IncludeHostSide` — plan mode is always safe.

## Ledger

`Write-SorynRunLedger` appends one JSONL entry per stage — Windows build,
driver version, verifier flags, HVCI state, outcome — the per-stage ledger
`verifier-matrix.md` requires. Default path: `soryn-validation-ledger.jsonl`
in the working directory.

## Tests

```powershell
Invoke-Pester -Script @{ Path = 'driver/harness/tests' }
```

The tests run anywhere PowerShell runs (Linux CI included): the plan
builders are pure functions, so the exact commands are asserted against the
runbooks without a VM.

## CI

`.github/workflows/soryn.yml` gains a `soryn-harness` job that runs the
Pester suite and the full `-DryRun` plan on every PR — the dry-run/plan-mode
gate for this harness. The real VM pass remains owner-executed (stage-4
acceptance is recorded in the stage report, not in CI).
