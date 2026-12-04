# SORYN driver — external gates (stage-3 D6)

Owner-action documentation for everything CI cannot prove. Stage 3 ships
**test-signed only**; nothing here claims runtime coverage that CI does not
deliver. The scripts and checklists below are the staged gate before any
distribution.

| Doc | What it gates |
|---|---|
| [`signing-ladder.md`](signing-ladder.md) | Test-signing now; attestation signing = distribution gate; WHQL/HLK only if ever needed |
| [`signing-pipeline.md`](signing-pipeline.md) | Stage-4 D4.3: the executable attestation pipeline (altitude flow, CAB staging, catalog production, post-signing integrity) — dry-runnable without the EV certificate |
| [`distribution.md`](distribution.md) | Stage-4 D4.4: the optional driver download's package layout — one definition shared by the CI build and the attestation-signed build |
| [`rollback-runbook.md`](rollback-runbook.md) | Clean unload → driver-package removal → service deletion, with the automatic fallback keeping the product whole |
| [`verifier-matrix.md`](verifier-matrix.md) | Driver Verifier staged matrix (Special Pool … Deadlock Detection; Low-Resources as a separate pass) |
| [`hvci-checklist.md`](hvci-checklist.md) | HVCI/Memory-Integrity compatibility (Nx pool, no WX sections, Code Integrity watch) |
| [`kernel-debug-vm.md`](kernel-debug-vm.md) | Disposable Hyper-V test VM, snapshot-per-stage discipline, WinDbg named-pipe kernel debugging |
| [`driver/harness/`](../../driver/harness/README.md) | Stage-4 D4.1 validation harness — every runbook step scripted; re-run the VM pass as one command, dry-run/plan mode runs in CI |
| [`sysimage-cold-start.md`](../sysimage-cold-start.md) | Julia sysimage cold-start measurement (stage-2 deferral), measured against the lab sidecar |

## Naming (reconciled with D5)

The runbooks use `sorynfs` as the filter/service name and `sorynfs.inf` as
the package name — confirmed against the D5 INF
(`soryn/driver/sorynfs/sorynfs.inf`: service `sorynfs`, catalog
`sorynfs.cat`, development/test altitude placeholder `389999`, replaced at
the distribution gate). The CI contract is the `soryn-wdk` job
(windows-2022, WDK 10.0.26100.2454, `SignMode=Off`). If D5 shifts these
identifiers before merge, reconcile here in a follow-up commit — a rollback
runbook that names the wrong service is worse than none.

## Contract points already pinned (D4)

The driver↔broker wire format is pinned by
[`soryn/driver/include/soryn_port_protocol.h`](../../driver/include/soryn_port_protocol.h)
(protocol v1.0, bounded messages, additive-only versioning). The unload and
fallback behavior in the rollback runbook assumes the D5 unload discipline:
`FltUnregisterFilter` clean, outstanding port requests drained before
unload.

## Owner action items (none block implementation)

1. **EV certificate + Windows Hardware Developer Program enrollment** —
   needed only at the distribution gate (attestation signing). Stage 3 ends
   test-signed.
2. **Windows test VM** — Hyper-V-capable, HVCI-capable CPU, Secure Boot
   toggle; required for the Verifier/HVCI matrix and driver runtime
   verification.
3. **Filter altitude** — a development/test altitude suffices for stage 3;
   a production altitude is allocated during the distribution process.
