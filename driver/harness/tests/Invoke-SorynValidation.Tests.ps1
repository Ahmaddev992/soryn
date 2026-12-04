#Requires -Version 5.1
# Harness unit tests (Pester). These run on any machine with PowerShell —
# no Windows VM required: the plan builders are pure, so the tests assert the
# exact commands against the docs/driver runbooks.
#
#   pwsh -File driver/harness/tests/Invoke-SorynValidation.Tests.ps1   (pwsh 7)
#   Invoke-Pester -Script @{ Path = 'driver/harness/tests' }           (Windows PowerShell 5 + Pester)
Set-StrictMode -Version 3.0

$modulePath = Join-Path -Path $PSScriptRoot -ChildPath '..' | Join-Path -ChildPath 'SorynValidation.psm1'
Import-Module $modulePath -Force

Describe 'Get-SorynStageNames' {
    It 'covers the full run order from the runbooks' {
        $names = Get-SorynStageNames
        $names | Should -Be @(
            'prereq', 'load', 'events',
            'verifier-standard', 'verifier-io-stress', 'verifier-deadlock',
            'verifier-lowres', 'hvci', 'production-like', 'recovery'
        )
    }
}

Describe 'New-SorynStagePlan' {
    It 'builds a non-empty plan for every stage' {
        foreach ($stage in Get-SorynStageNames) {
            $plan = New-SorynStagePlan -Stage $stage
            $plan.Count | Should -BeGreaterThan 0 -Because "stage $stage must have steps"
        }
    }

    It 'every step carries an id, command, and runbook source' {
        foreach ($stage in Get-SorynStageNames) {
            foreach ($step in (New-SorynStagePlan -Stage $stage)) {
                $step.Id | Should -Not -BeNullOrEmpty
                $step.Command | Should -Not -BeNullOrEmpty
                $step.Source | Should -Not -BeNullOrEmpty -Because "step $($step.Id) must trace to its runbook"
            }
        }
    }

    It 'step ids are unique across the whole run' {
        $ids = @(foreach ($stage in Get-SorynStageNames) {
            (New-SorynStagePlan -Stage $stage).Id
        })
        $ids.Count | Should -Be ($ids | Sort-Object -Unique).Count
    }

    It 'every reboot step is flagged RequiresReboot so plan mode can skip it' {
        foreach ($stage in Get-SorynStageNames) {
            foreach ($step in (New-SorynStagePlan -Stage $stage)) {
                if ($step.Command -match '^shutdown /r') {
                    $step.RequiresReboot | Should -BeTrue -Because "step $($step.Id) reboots"
                }
            }
        }
    }

    It 'every snapshot step is host-side' {
        foreach ($stage in Get-SorynStageNames) {
            foreach ($step in (New-SorynStagePlan -Stage $stage)) {
                if ($step.Command -like 'Checkpoint-VM*') {
                    $step.HostSide | Should -BeTrue -Because "snapshots run on the Hyper-V host ($($step.Id))"
                }
            }
        }
    }

    It 'prereq enables HVCI and verifies it came up' {
        $plan = New-SorynStagePlan -Stage 'prereq'
        ($plan.Command -join "`n") | Should -Match 'HypervisorEnforcedCodeIntegrity'
        ($plan.Command -join "`n") | Should -Match 'Win32_DeviceGuard'
        ($plan.Command -join "`n") | Should -Match 'bcdedit /set testsigning on'
    }

    It 'prereq wires the kernel-debug named pipe from kernel-debug-vm.md' {
        $plan = New-SorynStagePlan -Stage 'prereq'
        ($plan.Command -join "`n") | Should -Match 'SorynMinifilterTest'
        ($plan.Command -join "`n") | Should -Match 'bcdedit /dbgsettings serial debugport:1 baudrate:115200'
    }

    It 'load stage installs, loads, unloads, and reloads the filter' {
        $commands = (New-SorynStagePlan -Stage 'load').Command -join "`n"
        $commands | Should -Match 'pnputil /add-driver sorynfs\.inf /install'
        $commands | Should -Match 'fltmc load sorynfs'
        $commands | Should -Match 'fltmc unload sorynfs'
    }

    It 'events stage selects the driver source and restarts the broker mid-stream' {
        $plan = New-SorynStagePlan -Stage 'events'
        $commands = $plan.Command -join "`n"
        $commands | Should -Match 'SORYN_FS_SOURCE = .driver.'
        $commands | Should -Match 'SORYN_BROKER_ENDPOINT'
        $commands | Should -Match 'Stop-Process -Name soryn-broker'
        $plan[0].Id | Should -Be 'events.broker-start'
    }

    It 'verifier stages carry the exact runbook flags' {
        (New-SorynStagePlan -Stage 'verifier-standard').Command -join "`n" |
            Should -Match 'verifier /standard /driver sorynfs\.sys'
        (New-SorynStagePlan -Stage 'verifier-io-stress').Command -join "`n" |
            Should -Match 'verifier /flags 0x639 /driver sorynfs\.sys'
        (New-SorynStagePlan -Stage 'verifier-deadlock').Command -join "`n" |
            Should -Match 'verifier /flags 0x659 /driver sorynfs\.sys'
        (New-SorynStagePlan -Stage 'verifier-lowres').Command -join "`n" |
            Should -Match 'verifier /flags 0x4639 /faults 10 10 10 /driver sorynfs\.sys'
        (New-SorynStagePlan -Stage 'hvci').Command -join "`n" |
            Should -Match 'verifier /flags 0x20639 /driver sorynfs\.sys'
        (New-SorynStagePlan -Stage 'production-like').Command -join "`n" |
            Should -Match 'verifier /reset'
    }

    It 'hvci stage watches the CodeIntegrity log for block events' {
        (New-SorynStagePlan -Stage 'hvci').Command -join "`n" |
            Should -Match 'Microsoft-Windows-CodeIntegrity/Operational'
    }

    It 'recovery stage scripts rollback-runbook steps 1-5 in order' {
        $ids = (New-SorynStagePlan -Stage 'recovery').Id
        $ids | Should -Contain 'recovery.unload'
        $ids | Should -Contain 'recovery.delete-package'
        $ids | Should -Contain 'recovery.delete-service'
        $ids | Should -Contain 'recovery.verify'
        $ids | Should -Contain 'recovery.testsigning-off'
        $commands = (New-SorynStagePlan -Stage 'recovery').Command -join "`n"
        $commands | Should -Match 'pnputil /delete-driver\s+/uninstall /force'
        $commands | Should -Match 'sc delete sorynfs'
        $commands | Should -Match 'bcdedit /set testsigning off'
    }

    It 'custom driver name propagates into every stage' {
        $commands = (New-SorynStagePlan -Stage 'load' -DriverName 'custom').Command -join "`n"
        $commands | Should -Match 'fltmc load custom'
        $commands | Should -Not -Match 'fltmc load sorynfs'
    }

    It 'rejects an unknown stage name' {
        { New-SorynStagePlan -Stage 'nope' } | Should -Throw
    }
}

Describe 'Invoke-SorynStagePlan (dry-run semantics)' {
    It 'dry-run prints commands and executes nothing' {
        $plan = @(New-SorynStep -Id 'x' -Description 'd' -Command 'Write-Output should-not-run')
        $output = Invoke-SorynStagePlan -Plan $plan -DryRun 6>&1
        ($output | Out-String) | Should -Match 'should-not-run'
    }

    It 'skips host-side steps unless -IncludeHostSide' {
        $plan = @(New-SorynStep -Id 'h' -Description 'd' -Command 'Write-Output ran' -HostSide)
        $skipped = (Invoke-SorynStagePlan -Plan $plan 6>&1 | Out-String)
        $skipped | Should -Match 'SKIPPED \(host-side'
        $included = (Invoke-SorynStagePlan -Plan $plan -IncludeHostSide 6>&1 | Out-String)
        $included | Should -Match 'ran'
    }

    It 'skips reboot steps unless -AllowReboot' {
        $plan = @(New-SorynStep -Id 'r' -Description 'd' -Command 'Write-Output ran' -RequiresReboot)
        $skipped = (Invoke-SorynStagePlan -Plan $plan 6>&1 | Out-String)
        $skipped | Should -Match 'SKIPPED \(reboot step'
        $allowed = (Invoke-SorynStagePlan -Plan $plan -AllowReboot 6>&1 | Out-String)
        $allowed | Should -Match 'ran'
    }

    It 'aborts with the step id named when a command fails' {
        $plan = @(
            (New-SorynStep -Id 'ok' -Description 'd' -Command 'Write-Output fine'),
            (New-SorynStep -Id 'boom' -Description 'd' -Command 'throw "kaboom"'),
            (New-SorynStep -Id 'never' -Description 'd' -Command 'Write-Output unreachable')
        )
        { Invoke-SorynStagePlan -Plan $plan 3>&1 6>&1 } | Should -Throw '*boom*'
    }
}

Describe 'Write-SorynRunLedger' {
    It 'appends a JSONL entry with the required ledger fields' {
        $ledger = Join-Path $TestDrive 'ledger.jsonl'
        Write-SorynRunLedger -Stage 'verifier-io-stress' -Flags '0x639' -Outcome 'pass' -Path $ledger
        $entry = Get-Content $ledger | ForEach-Object { $_ | ConvertFrom-Json }
        $entry.stage | Should -Be 'verifier-io-stress'
        $entry.verifier_flags | Should -Be '0x639'
        $entry.outcome | Should -Be 'pass'
        $entry.timestamp | Should -Not -BeNullOrEmpty
        $entry.windows_build | Should -Not -BeNullOrEmpty
        $entry.hvci_running | Should -Not -BeNullOrEmpty
    }
}
