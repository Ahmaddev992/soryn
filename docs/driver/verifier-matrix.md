# Driver Verifier staged matrix (stage-3 D6)

Run on the disposable test VM (see `kernel-debug-vm.md`), one stage per
snapshot. All commands are elevated on the target. The flag values below are
the documented Driver Verifier `/flags` bits
(https://learn.microsoft.com/en-us/windows-hardware/drivers/devtest/verifier-command-line,
retrieved 2026-12-02).

| Option | Flag |
|---|---|
| Special Pool | `0x00000001` |
| Pool Tracking | `0x00000008` |
| I/O Verification (Enhanced auto-included, `0x40`) | `0x00000010` |
| Deadlock Detection | `0x00000020` |
| Force Pending I/O Requests | `0x00000200` |
| IRP Logging | `0x00000400` |
| Code Integrity checks (HVCI doc) | `0x02000000` |
| Systematic Low Resources Simulation | `0x00040000` |

`/flags` settings take effect after reboot. Inspect what is actually set
with `verifier /querysettings`; clear everything with `verifier /reset`.

## The stages

Record per stage: Windows build, driver version, verifier flags, HVCI
state, and the outcome — the snapshot message and the stage-3 delivery
report are the ledger.

### Stage 1 — baseline (standard settings)

```cmd
verifier /standard /driver sorynfs.sys
shutdown /r /t 0
```

`/standard` is the documented set (equivalent to `0x209BB`) — the safe
default first pass. Exercise normal flows: watch start/stop, file churn on
granted paths, broker restart, driver unload/reload. Nothing else
introduced until this is clean.

### Stage 2 — I/O stress (the minifilter-relevant set)

Special Pool + Pool Tracking + I/O Verification + Force Pending I/O +
IRP Logging:

```cmd
verifier /flags 0x639 /driver sorynfs.sys
shutdown /r /t 0
```

- **Special Pool** catches pool overruns/underruns immediately (each
  allocation gets its own pages — memory-hungry by design).
- **Force Pending I/O** exposes code that assumes synchronous completion
  of lower-filter/file-system operations — the classic minifilter bug.
- **IRP Logging** is diagnostic and adds overhead; it stays in this stage,
  not the baseline.

Stress script: parallel file churn (create/modify/rename/delete) across
granted paths while the broker streams events; watch `!fltkd.filters` and
the event log.

### Stage 3 — concurrency (Deadlock Detection added)

```cmd
verifier /flags 0x659 /driver sorynfs.sys
shutdown /r /t 0
```

`0x659` = `0x639` + Deadlock Detection (`0x20`). Concurrent watch start /
stop while events flow; concurrent broker kill/restart during event
delivery.

### Stage 4 — Low-Resources Simulation (separate pass, disposable VM only)

Run as its own pass, never mixed with the stress stages — allocation
failures here are deliberate and will surface as crashes in any code that
cannot tolerate them:

```cmd
:: Randomized low-resources simulation (probability-based)
verifier /flags 0x4639 /faults 10 10 10 /driver sorynfs.sys
shutdown /r /t 0
```

The filter must survive allocation failures in contexts, name queries,
port allocations, and work items — dropping events (counted, per the D4
port contract) is correct; corrupting state is not.

### Stage 5 — HVCI readiness

Covered by `hvci-checklist.md` (Code Integrity checks flag `0x02000000`
plus Memory Integrity on).

### Stage 6 — production-like

HVCI on, final signing rung applied, no verifier flags
(`verifier /reset`). Regression sweep of the normal product flows.

### Stage 7 — recovery

Clean unload → reload → uninstall → rollback-runbook steps, then confirm
the fallback source served events throughout. Ends with a snapshot restore
to the pre-test state.

## When the machine bugchecks

The kernel debugger stays attached the whole time (`kernel-debug-vm.md`).
Analyze on the host:

```text
!analyze -v
!verifier 3            :: verifier state, what it caught
!iovirp <address>      :: IRPs tracked by I/O Verification
!fltkd.filters         :: filter list
!fltkd.instances
kv                     :: stack with IRQL
lm                     :: module list
```

Every bugcheck with a verifier flag set is a driver bug (or a test-harness
bug) — file it against the stage that produced it, with the flags from
`verifier /querysettings`.
