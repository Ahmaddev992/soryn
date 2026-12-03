# HVCI / Memory Integrity checklist (stage-3 D6)

HVCI compatibility has been a driver requirement since Windows 10 1607 —
the SORYN filter must load and run with Memory Integrity (Core Isolation)
enabled. CI cannot prove any of this; it is an owner-VM gate.

## Static compatibility requirements (audit before the first VM pass)

Every item maps to a line in the D5 review checklist
(`soryn/driver/REVIEW-CHECKLIST.md`); this is the runtime-facing mirror:

- [ ] **NonPagedPoolNx audit** — every kernel allocation that can be
      touched at elevated IRQL or by async work uses `NonPagedPoolNx`
      (executable pool is never an option). Grep the D5 tree for pool
      allocation calls; every hit is Nx or provably paged-safe.
- [ ] **No writable + executable sections** — check the built `.sys`:
      `dumpbin /headers sorynfs.sys` — no section with both WRITE and
      EXECUTE flags; PE sections aligned to page boundary (0x1000).
- [ ] **No self-modifying or dynamically generated kernel code** — no
      runtime code patching, no JIT, no executable-memory allocation.
- [ ] **No data files loaded as executable** — the driver never maps or
      loads a data file as an image.
- [ ] **No CRT, no exceptions** — already enforced at build time
      (`/kernel`, warnings-as-errors, no CRT linkage — the `soryn-wdk` job
      fails on violations).

## VM configuration

On the test VM (elevated PowerShell), enable Memory Integrity:

```powershell
Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity" `
    -Name "Enabled" -Value 1
shutdown /r /t 0
```

After restart, confirm it actually came up:

```powershell
Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard |
    Select-Object SecurityServicesRunning, VirtualizationBasedSecurityStatus
```

`SecurityServicesRunning` must include `2` (HVCI). Secure Boot on, per the
test matrix in `kernel-debug-vm.md`.

## Three complementary checks (all must pass)

1. **Driver Verifier Code Integrity checks** — run the verifier with the
   Code Integrity flag (`0x02000000`) added to the stage-2 set:

   ```cmd
   verifier /flags 0x20639 /driver sorynfs.sys
   shutdown /r /t 0
   ```

   `0x20639` = the I/O-stress set (`0x639`) + Code Integrity checks
   (`0x02000000`).

2. **HLK Hypervisor Code Integrity Readiness Test** — required only when
   the WHQL rung of the signing ladder is ever used; run it locally via
   HLK if available. Not a stage-3 gate.

3. **Runtime testing with VBS + Memory Integrity enabled** — the real
   acceptance: install the test-signed driver on the HVCI-enabled VM and
   confirm it loads.

## Runtime watch

While the driver runs under HVCI, watch Event Viewer for code-integrity
enforcement failures:

```powershell
Get-WinEvent -LogName "Microsoft-Windows-CodeIntegrity/Operational" -MaxEvents 50
```

- Event ID **3087** (and any CodeIntegrity driver-block events) means the
  filter was blocked or flagged — treat as a release blocker, fix, rebuild.
- Also watch the general System log for load failures after a boot with
  HVCI on.

## Test the full installed stack

HVCI enforcement applies to everything loaded: an incompatible companion
or boot driver can block the filter even when its own code is clean. On
the test VM, `driverquery /v` the full list before blaming SORYN, and
record which Windows build + driver stack the pass was earned on.

## Sources

- Microsoft Learn, "Implement Memory Integrity Compatible Code" —
  https://learn.microsoft.com/en-us/windows-hardware/drivers/driversecurity/implement-hvci-compatible-code
- Microsoft Learn, "Driver Compatibility with HVCI" —
  https://learn.microsoft.com/en-us/windows-hardware/test/hlk/testref/driver-compatibility-with-device-guard
- Microsoft Learn, "Enable memory integrity" —
  https://learn.microsoft.com/en-us/windows/security/hardware-security/enable-virtualization-based-protection-of-code-integrity

(Retrieved 2026-12-02 during stage-3 research; see the stage-3 web findings
document for the retrieval trail.)
