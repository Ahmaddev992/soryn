# Test VM + kernel debugging setup (stage-3 D6)

The disposable Hyper-V VM where every driver runtime gate runs: Verifier
matrix, HVCI pass, rollback drill. Nothing in this doc can be covered by
CI — this is the owner-VM gate.

## VM requirements

- Hyper-V-capable host; **HVCI-capable CPU** (check `msinfo32` →
  "Virtualization-based security services" or the Device Guard CIM query
  in `hvci-checklist.md`).
- Windows 11 (or Windows 10 21H2+) guest, Secure Boot toggle available
  (Generation 2 VM).
- **Separate test data volume** — file-churn stress runs against a volume
  that carries nothing precious.
- **Controlled networking** — internal/private switch; the VM never sees
  untrusted network state.

## Snapshot-per-stage discipline

Take a checkpoint **before** each stage transition and name it with the
stage and config:

| Snapshot | Taken before |
|---|---|
| `s1-clean-baseline` | First driver install |
| `s2-verifier-standard` | Stage 1 of the verifier matrix |
| `s3-verifier-io-stress` | Stage 2 |
| `s4-deadlock` | Stage 3 |
| `s5-lowresources` | Stage 4 |
| `s6-hvci-on` | Stage 5 |
| `s7-production-like` | Stage 6 |
| `s8-recovery` | Stage 7 |

A bugcheck at stage N costs one restore, never a rebuild. Record per
checkpoint: Windows build, driver version, verifier flags, HVCI state.

## Kernel debugging over a named pipe (Hyper-V COM port)

The simple, reliable local setup — the VM's COM1 attaches to a host named
pipe and WinDbg connects to it.

**In the target VM** (elevated):

```cmd
bcdedit /debug on
bcdedit /dbgsettings serial debugport:1 baudrate:115200
shutdown /r /t 0
```

**On the host** (Hyper-V Manager → VM Settings → add a COM port, pointing
at `\\.\pipe\com_1` — or the pipe name you choose, e.g.
`\\.\pipe\SorynMinifilterTest`), then start the debugger **before the VM
reboots**, elevated:

```text
windbg -k com:pipe,port=\\.\pipe\SorynMinifilterTest,resets=0,reconnect
```

**Generation-2 VM notes:** the virtual COM port must be added explicitly
in the VM settings; Secure Boot may need to be temporarily disabled to
complete COM-through-named-pipe setup, followed by a **cold restart** (not
a save/restore). Re-enable Secure Boot once debugging is confirmed.

**KDNET** is preferred when the VM's networking supports it — faster, and
it frees the COM port. The named-pipe COM path above is the fallback that
always works.

## Symbols and sources on the host

Point the debugger at the driver's build artifacts so stacks resolve:

```text
.sympath srv*C:\symbols*https://msdl.microsoft.com/download/symbols
.srcpath+ C:\path\to\soryn\driver
```

## Useful WinDbg commands (minifilter-specific)

```text
!fltkd.filters      :: registered filters
!fltkd.instances    :: instances per volume
!fltkd.volume <v>   :: volume details
!verifier 3         :: verifier state
!iovirp <address>   :: IRPs tracked by I/O Verification
!analyze -v         :: bugcheck triage
kv                  :: stack with IRQL
lm                  :: module list
```

## Per-run checklist

1. Host: WinDbg attached, symbols resolving, snapshot named.
2. VM: `verifier /querysettings` shows exactly the intended flags.
3. HVCI state recorded (`Get-CimInstance Win32_DeviceGuard ...`).
4. Broker running, watch granted, events flowing before stress starts.
5. Results recorded in the stage-3 delivery report (stage, flags, HVCI,
   build, outcome).

## Sources

- Microsoft Learn, "Setting Up Kernel-Mode Debugging of a Virtual Machine
  Manually using a Virtual COM Port" —
  https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/attaching-to-a-virtual-machine--kernel-mode-

(Retrieved 2026-12-02 during stage-3 research; see the stage-3 web findings
document for the retrieval trail.)
