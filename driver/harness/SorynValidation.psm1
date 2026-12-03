#Requires -Version 5.1
Set-StrictMode -Version 3.0

# SORYN driver validation harness (stage-4 D4.1).
#
# Scripts every step of the docs/driver runbooks so a VM pass is one command,
# not archaeology:
#
#   pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -DryRun   # plan mode (CI)
#   pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all           # owner VM pass
#
# The plan builders are pure: they return step objects, they never execute.
# Execution lives in Invoke-SorynStagePlan, which is why the unit tests can
# assert the exact commands against the runbooks without a Windows VM.

$script:DriverDefault = 'sorynfs'

function Get-SorynStageNames {
    <#
    .SYNOPSIS
    Every stage the harness can plan, in run order.
    #>
    @(
        'prereq',
        'load',
        'events',
        'verifier-standard',
        'verifier-io-stress',
        'verifier-deadlock',
        'verifier-lowres',
        'hvci',
        'production-like',
        'recovery'
    )
}

function New-SorynStep {
    <#
    .SYNOPSIS
    One plan step. HostSide steps run on the Hyper-V host (snapshot
    discipline), everything else runs elevated on the VM.
    #>
    param(
        [Parameter(Mandatory)][string]$Id,
        [Parameter(Mandatory)][string]$Description,
        [Parameter(Mandatory)][string]$Command,
        [string]$Source,
        [switch]$RequiresReboot,
        [switch]$HostSide
    )
    [pscustomobject]@{
        Id             = $Id
        Description    = $Description
        Command        = $Command
        Source         = $Source
        RequiresReboot = [bool]$RequiresReboot
        HostSide       = [bool]$HostSide
    }
}

function New-SorynStagePlan {
    <#
    .SYNOPSIS
    Builds the command plan for one harness stage, transcribed from the
    docs/driver runbooks. Pure: returns steps, executes nothing.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [ValidateScript({ $_ -in (Get-SorynStageNames) })]
        [string]$Stage,

        [string]$DriverName = $script:DriverDefault,
        [string]$InfName = 'sorynfs.inf',
        [string]$SysName = 'sorynfs.sys',
        [string]$CertificatePath = 'soryn-test-signing.cer',
        [string]$BrokerExe = 'soryn-broker.exe',
        [string]$BrokerEndpoint = 'http://127.0.0.1:50051',
        [string]$WatchPath = 'C:\soryn-test-volume\watch',
        [string]$VmName = 'soryn-validation',
        [string]$OemDriverInf = ''
    )

    $d = $DriverName
    switch ($Stage) {

        # kernel-debug-vm.md (debug pipe + boot config) and signing-ladder.md
        # rung 1 (test cert trust + testsigning), with HVCI enabled from the
        # start per hvci-checklist.md — the spec requires HVCI throughout.
        'prereq' {
            @(
                New-SorynStep -Id 'prereq.snapshot' -HostSide `
                    -Description "Checkpoint-VM before any driver work (snapshot 's1-clean-baseline', kernel-debug-vm.md)" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's1-clean-baseline'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline'
                New-SorynStep -Id 'prereq.bcdedit-debug' `
                    -Description 'Enable kernel debugging on the target' `
                    -Command 'bcdedit /debug on' `
                    -Source 'docs/driver/kernel-debug-vm.md'
                New-SorynStep -Id 'prereq.bcdedit-dbgsettings' `
                    -Description 'Kernel debugging over COM1 serial (host attaches a named pipe)' `
                    -Command 'bcdedit /dbgsettings serial debugport:1 baudrate:115200' `
                    -Source 'docs/driver/kernel-debug-vm.md'
                New-SorynStep -Id 'prereq.cert-root' `
                    -Description 'Trust the test certificate for kernel-mode loading (Root)' `
                    -Command "certmgr.exe -add $CertificatePath -s -r localMachine Root" `
                    -Source 'docs/driver/signing-ladder.md#rung-1'
                New-SorynStep -Id 'prereq.cert-publisher' `
                    -Description 'Trust the test certificate (TrustedPublisher)' `
                    -Command "certmgr.exe -add $CertificatePath -s -r localMachine TrustedPublisher" `
                    -Source 'docs/driver/signing-ladder.md#rung-1'
                New-SorynStep -Id 'prereq.testsigning' `
                    -Description 'Enable test-signing mode (disposable VM only — rollback turns it off)' `
                    -Command 'bcdedit /set testsigning on' `
                    -Source 'docs/driver/signing-ladder.md#rung-1'
                New-SorynStep -Id 'prereq.hvci-enable' `
                    -Description 'Enable HVCI / Memory Integrity (stays on for the whole matrix)' `
                    -Command "Set-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity' -Name 'Enabled' -Value 1" `
                    -Source 'docs/driver/hvci-checklist.md#vm-configuration'
                New-SorynStep -Id 'prereq.reboot' -RequiresReboot `
                    -Description 'Reboot for debug + testsigning + HVCI settings' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/kernel-debug-vm.md'
                New-SorynStep -Id 'prereq.hvci-verify' `
                    -Description "Confirm HVCI is running (SecurityServicesRunning must include 2)" `
                    -Command "Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard | Select-Object SecurityServicesRunning, VirtualizationBasedSecurityStatus" `
                    -Source 'docs/driver/hvci-checklist.md#vm-configuration'
                New-SorynStep -Id 'prereq.windbg' -HostSide `
                    -Description 'Start the kernel debugger on the host named pipe BEFORE the target reboots into testing' `
                    -Command 'windbg -k com:pipe,port=\\.\pipe\SorynMinifilterTest,resets=0,reconnect' `
                    -Source 'docs/driver/kernel-debug-vm.md'
            )
        }

        # rollback-runbook.md steps in reverse (install → load → verify),
        # proving load/unload is clean before any verifier stage.
        'load' {
            @(
                New-SorynStep -Id 'load.install' `
                    -Description "Install the driver package into the driver store ($InfName)" `
                    -Command "pnputil /add-driver $InfName /install" `
                    -Source 'docs/driver/rollback-runbook.md (install is the inverse of step 2)'
                New-SorynStep -Id 'load.load' `
                    -Description 'Load the filter at runtime' `
                    -Command "fltmc load $d" `
                    -Source 'docs/driver/rollback-runbook.md#step-1'
                New-SorynStep -Id 'load.verify-present' `
                    -Description "Confirm the filter is loaded (fltmc filters lists $d)" `
                    -Command 'fltmc filters' `
                    -Source 'docs/driver/rollback-runbook.md#step-1'
                New-SorynStep -Id 'load.unload' `
                    -Description 'Unload the filter at runtime (D5 contract: clean FltUnregisterFilter)' `
                    -Command "fltmc unload $d" `
                    -Source 'docs/driver/rollback-runbook.md#step-1'
                New-SorynStep -Id 'load.verify-absent' `
                    -Description "Confirm the filter is gone" `
                    -Command 'fltmc filters' `
                    -Source 'docs/driver/rollback-runbook.md#step-1'
                New-SorynStep -Id 'load.reload' `
                    -Description 'Reload the filter — later stages run with the driver present' `
                    -Command "fltmc load $d" `
                    -Source 'docs/driver/verifier-matrix.md#stage-1'
            )
        }

        # D4.1 event delivery: broker streams events from the filter while
        # file churn runs; broker restart mid-stream exercises reconnect +
        # watch-rule revalidation (stage-3 D2/D4 contract).
        'events' {
            @(
                New-SorynStep -Id 'events.broker-start' `
                    -Description 'Start the broker with the driver source selected' `
                    -Command "`$env:SORYN_FS_SOURCE = 'driver'; `$env:SORYN_BROKER_ENDPOINT = '$BrokerEndpoint'; $BrokerExe" `
                    -Source 'crates/soryn-fsevents/src/source.rs (SORYN_FS_SOURCE=driver|watcher|off)'
                New-SorynStep -Id 'events.churn' `
                    -Description 'File churn on the granted path: create/modify/rename/delete while the broker streams' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 25" `
                    -Source 'docs/driver/verifier-matrix.md#stage-2 (stress script)'
                New-SorynStep -Id 'events.broker-restart' `
                    -Description 'Kill and restart the broker mid-stream; events must resume (reconnect revalidates watch rules)' `
                    -Command "Stop-Process -Name soryn-broker -Force; `$env:SORYN_FS_SOURCE = 'driver'; `$env:SORYN_BROKER_ENDPOINT = '$BrokerEndpoint'; $BrokerExe" `
                    -Source 'docs/driver/rollback-runbook.md (broker degrades, never crashes)'
                New-SorynStep -Id 'events.churn-resume' `
                    -Description 'Churn again after reconnect and confirm events flow' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 10" `
                    -Source 'docs/driver/rollback-runbook.md#step-1 (confirm file events still flow)'
            )
        }

        # verifier-matrix.md stages 1–4 + 6, verbatim flags.
        'verifier-standard' {
            @(
                (New-SorynStep -Id 'verifier-standard.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 1 (snapshot 's2-verifier-standard')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's2-verifier-standard'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'verifier-standard.enable' `
                    -Description 'Stage 1: Driver Verifier standard settings on the driver' `
                    -Command "verifier /standard /driver $SysName" `
                    -Source 'docs/driver/verifier-matrix.md#stage-1')
                (New-SorynStep -Id 'verifier-standard.query' `
                    -Description 'Record exactly what verifier set' `
                    -Command 'verifier /querysettings' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'verifier-standard.reboot' -RequiresReboot `
                    -Description 'Reboot — /flags settings take effect after reboot' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'verifier-standard.exercise' `
                    -Description 'Exercise normal flows: watch start/stop, file churn, broker restart, driver unload/reload' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 25; fltmc unload $d; fltmc load $d" `
                    -Source 'docs/driver/verifier-matrix.md#stage-1')
            )
        }

        'verifier-io-stress' {
            @(
                (New-SorynStep -Id 'verifier-io.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 2 (snapshot 's3-verifier-io-stress')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's3-verifier-io-stress'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'verifier-io.enable' `
                    -Description 'Stage 2: Special Pool + Pool Tracking + I/O Verification + Force Pending I/O + IRP Logging (0x639)' `
                    -Command "verifier /flags 0x639 /driver $SysName" `
                    -Source 'docs/driver/verifier-matrix.md#stage-2')
                (New-SorynStep -Id 'verifier-io.reboot' -RequiresReboot `
                    -Description 'Reboot for the new flags' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'verifier-io.stress' `
                    -Description 'Parallel file churn across granted paths while the broker streams events' `
                    -Command "1..4 | ForEach-Object { Start-Job { param(`$p) Invoke-SorynFileChurn -Path `$p -Count 50 } -ArgumentList '$WatchPath' } | Wait-Job" `
                    -Source 'docs/driver/verifier-matrix.md#stage-2')
            )
        }

        'verifier-deadlock' {
            @(
                (New-SorynStep -Id 'verifier-deadlock.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 3 (snapshot 's4-deadlock')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's4-deadlock'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'verifier-deadlock.enable' `
                    -Description 'Stage 3: 0x639 + Deadlock Detection (0x659)' `
                    -Command "verifier /flags 0x659 /driver $SysName" `
                    -Source 'docs/driver/verifier-matrix.md#stage-3')
                (New-SorynStep -Id 'verifier-deadlock.reboot' -RequiresReboot `
                    -Description 'Reboot for the new flags' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'verifier-deadlock.stress' `
                    -Description 'Concurrent watch start/stop while events flow; concurrent broker kill/restart during delivery' `
                    -Command "1..2 | ForEach-Object { Start-Job { param(`$p) Invoke-SorynFileChurn -Path `$p -Count 30 } -ArgumentList '$WatchPath' }; Stop-Process -Name soryn-broker -Force" `
                    -Source 'docs/driver/verifier-matrix.md#stage-3')
            )
        }

        'verifier-lowres' {
            @(
                (New-SorynStep -Id 'verifier-lowres.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 4 (snapshot 's5-lowresources')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's5-lowresources'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'verifier-lowres.enable' `
                    -Description 'Stage 4: randomized Low-Resources Simulation (0x4639, probability 10/10/10) — separate pass, disposable VM only' `
                    -Command "verifier /flags 0x4639 /faults 10 10 10 /driver $SysName" `
                    -Source 'docs/driver/verifier-matrix.md#stage-4')
                (New-SorynStep -Id 'verifier-lowres.reboot' -RequiresReboot `
                    -Description 'Reboot for the new flags' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'verifier-lowres.stress' `
                    -Description 'Churn under allocation-failure injection: dropping events (counted) is correct; corrupting state is not' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 25" `
                    -Source 'docs/driver/verifier-matrix.md#stage-4')
            )
        }

        # hvci-checklist.md check 1 + runtime watch.
        'hvci' {
            @(
                (New-SorynStep -Id 'hvci.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 5 (snapshot 's6-hvci-on')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's6-hvci-on'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'hvci.verifier' `
                    -Description 'Verifier with Code Integrity checks added to the I/O-stress set (0x20639)' `
                    -Command "verifier /flags 0x20639 /driver $SysName" `
                    -Source 'docs/driver/hvci-checklist.md#three-complementary-checks')
                (New-SorynStep -Id 'hvci.reboot' -RequiresReboot `
                    -Description 'Reboot for the new flags' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'hvci.guard-verify' `
                    -Description 'Confirm VBS + HVCI actually came up after restart' `
                    -Command "Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard | Select-Object SecurityServicesRunning, VirtualizationBasedSecurityStatus" `
                    -Source 'docs/driver/hvci-checklist.md#vm-configuration')
                (New-SorynStep -Id 'hvci.stress' `
                    -Description 'Run the filter under HVCI with the stress set active' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 25" `
                    -Source 'docs/driver/hvci-checklist.md#three-complementary-checks')
                (New-SorynStep -Id 'hvci.watch' `
                    -Description 'Watch CodeIntegrity log: event 3087 or any driver-block event is a release blocker' `
                    -Command 'Get-WinEvent -LogName "Microsoft-Windows-CodeIntegrity/Operational" -MaxEvents 50' `
                    -Source 'docs/driver/hvci-checklist.md#runtime-watch')
            )
        }

        # verifier-matrix.md stage 6: flags off, regression sweep.
        'production-like' {
            @(
                (New-SorynStep -Id 'production-like.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 6 (snapshot 's7-production-like')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's7-production-like'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'production-like.reset' `
                    -Description 'Clear all verifier flags — production-like pass runs clean' `
                    -Command 'verifier /reset' `
                    -Source 'docs/driver/verifier-matrix.md#stage-6')
                (New-SorynStep -Id 'production-like.reboot' -RequiresReboot `
                    -Description 'Reboot with verifier off' `
                    -Command 'shutdown /r /t 0' `
                    -Source 'docs/driver/verifier-matrix.md')
                (New-SorynStep -Id 'production-like.regression' `
                    -Description 'Regression sweep of the normal product flows with no verifier flags' `
                    -Command "Invoke-SorynFileChurn -Path '$WatchPath' -Count 25; fltmc unload $d; fltmc load $d" `
                    -Source 'docs/driver/verifier-matrix.md#stage-6')
            )
        }

        # rollback-runbook.md steps 1–5, in order.
        'recovery' {
            @(
                (New-SorynStep -Id 'recovery.snapshot' -HostSide `
                    -Description "Checkpoint-VM before stage 7 (snapshot 's8-recovery')" `
                    -Command "Checkpoint-VM -Name '$VmName' -SnapshotName 's8-recovery'" `
                    -Source 'docs/driver/kernel-debug-vm.md#snapshot-per-stage-discipline')
                (New-SorynStep -Id 'recovery.unload' `
                    -Description 'Step 1: unload the filter at runtime' `
                    -Command "fltmc unload $d" `
                    -Source 'docs/driver/rollback-runbook.md#step-1')
                (New-SorynStep -Id 'recovery.enum-drivers' `
                    -Description 'Step 2: find the oem#.inf that maps to the SORYN package' `
                    -Command 'pnputil /enum-drivers' `
                    -Source 'docs/driver/rollback-runbook.md#step-2')
                (New-SorynStep -Id 'recovery.delete-package' `
                    -Description 'Step 2: delete the driver package (pass -OemDriverInf oem<NN>.inf to pin it)' `
                    -Command "pnputil /delete-driver $OemDriverInf /uninstall /force" `
                    -Source 'docs/driver/rollback-runbook.md#step-2')
                (New-SorynStep -Id 'recovery.delete-service' `
                    -Description 'Step 3: delete the service entry so it does not load at next boot' `
                    -Command "sc delete $d" `
                    -Source 'docs/driver/rollback-runbook.md#step-3')
                (New-SorynStep -Id 'recovery.verify' `
                    -Description 'Step 4: verify removal — no filter, no service, no package' `
                    -Command "fltmc filters; sc query $d; pnputil /enum-drivers" `
                    -Source 'docs/driver/rollback-runbook.md#step-4')
                (New-SorynStep -Id 'recovery.testsigning-off' -RequiresReboot `
                    -Description 'Step 5: turn test mode back off (disposable-VM setting, never shipped enabled)' `
                    -Command 'bcdedit /set testsigning off' `
                    -Source 'docs/driver/rollback-runbook.md#step-5')
            )
        }
    }
}

function Invoke-SorynFileChurn {
    <#
    .SYNOPSIS
    The stress primitive the runbooks call "file churn": create, modify,
    rename, and delete files under a granted path while the broker streams.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string]$Path,
        [int]$Count = 25
    )
    if (-not (Test-Path -LiteralPath $Path)) {
        New-Item -ItemType Directory -Path $Path -Force | Out-Null
    }
    $created = @()
    for ($i = 0; $i -lt $Count; $i++) {
        $file = Join-Path $Path "churn-$([guid]::NewGuid().ToString('N')).txt"
        Set-Content -LiteralPath $file -Value "churn $i" -Encoding UTF8
        $created += $file
    }
    foreach ($file in $created) {
        Add-Content -LiteralPath $file -Value 'modified'
    }
    $renamed = @()
    foreach ($file in $created) {
        $target = "$file.renamed"
        Move-Item -LiteralPath $file -Destination $target
        $renamed += $target
    }
    foreach ($file in $renamed) {
        Remove-Item -LiteralPath $file -Force
    }
    Write-Host "churn complete: $Count files created/modified/renamed/deleted under $Path"
}

function Invoke-SorynStagePlan {
    <#
    .SYNOPSIS
    Executes (or, with -DryRun, prints) a stage plan. Fails fast: the first
    failing command aborts the remaining plan with the step id named.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][object[]]$Plan,
        [switch]$DryRun,
        [switch]$AllowReboot,
        [switch]$IncludeHostSide
    )

    foreach ($step in $Plan) {
        Write-Host ("[{0}] {1}" -f $step.Id, $step.Description)
        if ($step.Source) {
            Write-Host ("         source: {0}" -f $step.Source)
        }

        # Dry-run prints the complete plan — host-side and reboot steps
        # included — because a plan that hides steps is not a plan. The
        # skip guards only apply when actually executing.
        if ($DryRun) {
            Write-Host ("         DRY-RUN: {0}" -f $step.Command)
            continue
        }
        if ($step.HostSide -and -not $IncludeHostSide) {
            Write-Host '         SKIPPED (host-side step; pass -IncludeHostSide on the Hyper-V host)'
            continue
        }
        if ($step.RequiresReboot -and -not $AllowReboot) {
            Write-Host '         SKIPPED (reboot step; pass -AllowReboot to let the harness reboot the VM)'
            continue
        }

        try {
            # Reset LASTEXITCODE first: under Set-StrictMode a cmdlet-only
            # command leaves it unset, and a stale value from an earlier
            # native command would misjudge this step.
            $global:LASTEXITCODE = 0
            Invoke-Expression $step.Command
            if ($LASTEXITCODE -ne 0) {
                throw "command exited $LASTEXITCODE"
            }
        }
        catch {
            throw ("harness abort at step '{0}': {1}" -f $step.Id, $_.Exception.Message)
        }
    }
}

function Write-SorynRunLedger {
    <#
    .SYNOPSIS
    Appends the per-stage ledger entry the verifier matrix requires:
    Windows build, driver version, verifier flags, HVCI state, outcome.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string]$Stage,
        [Parameter(Mandatory)][string]$Flags,
        [Parameter(Mandatory)][string]$Outcome,
        [string]$DriverVersion = 'unknown',
        [string]$Path = 'soryn-validation-ledger.jsonl'
    )
    $hvci = 'not-collected'
    $build = 'not-collected'
    if ($PSVersionTable.PSEdition -eq 'Core' -or $env:OS -eq 'Windows_NT') {
        try {
            $guard = Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard -ErrorAction Stop
            $hvci = ($guard.SecurityServicesRunning -join ',')
        } catch {
            # Not on Windows (CI dry-run) or DeviceGuard unavailable — record, don't fail.
            $hvci = 'unavailable'
        }
        try {
            $os = Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop
            $build = $os.Version
        } catch {
            $build = 'unavailable'
        }
    }
    $entry = [pscustomobject]@{
        timestamp     = (Get-Date).ToUniversalTime().ToString('o')
        stage         = $Stage
        windows_build = $build
        driver_version = $DriverVersion
        verifier_flags = $Flags
        hvci_running   = $hvci
        outcome        = $Outcome
    }
    $entry | ConvertTo-Json -Compress | Add-Content -Path $Path
    Write-Host "ledger entry appended: $Path"
}

Export-ModuleMember -Function @(
    'Get-SorynStageNames',
    'New-SorynStep',
    'New-SorynStagePlan',
    'Invoke-SorynFileChurn',
    'Invoke-SorynStagePlan',
    'Write-SorynRunLedger'
)
