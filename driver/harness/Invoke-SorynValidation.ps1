#Requires -Version 5.1
# SORYN driver validation harness — entrypoint (stage-4 D4.1).
#
#   pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -DryRun
#       Plan mode: prints every step of every stage with its runbook source.
#       This is what CI runs — no VM, no driver, no side effects.
#
#   pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage verifier-io-stress
#       Owner VM pass: executes one stage elevated on the target VM.
#
#   pwsh driver/harness/Invoke-SorynValidation.ps1 -Stage all -ListStages
#       List the stages and exit.
[CmdletBinding()]
param(
    # 'all' plans every stage in run order; otherwise a single stage name.
    [ValidateScript({ $_ -eq 'all' -or $_ -in (Get-SorynStageNames) })]
    [string]$Stage = 'all',

    [switch]$DryRun,
    [switch]$AllowReboot,
    [switch]$IncludeHostSide,
    [switch]$ListStages,

    [string]$DriverName = 'sorynfs',
    [string]$InfName = 'sorynfs.inf',
    [string]$SysName = 'sorynfs.sys',
    [string]$CertificatePath = 'soryn-test-signing.cer',
    [string]$BrokerExe = 'soryn-broker.exe',
    [string]$BrokerEndpoint = 'http://127.0.0.1:50051',
    [string]$WatchPath = 'C:\soryn-test-volume\watch',
    [string]$VmName = 'soryn-validation',
    [string]$OemDriverInf = ''
)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'SorynValidation.psm1') -Force

if ($ListStages) {
    Get-SorynStageNames | ForEach-Object { Write-Host $_ }
    exit 0
}

$stages = if ($Stage -eq 'all') { Get-SorynStageNames } else { @($Stage) }

$planParams = @{
    DriverName      = $DriverName
    InfName         = $InfName
    SysName         = $SysName
    CertificatePath = $CertificatePath
    BrokerExe       = $BrokerExe
    BrokerEndpoint  = $BrokerEndpoint
    WatchPath       = $WatchPath
    VmName          = $VmName
    OemDriverInf    = $OemDriverInf
}

$exitCode = 0
foreach ($s in $stages) {
    Write-Host ""
    Write-Host ("=== stage: {0} ===" -f $s)
    try {
        $plan = New-SorynStagePlan -Stage $s @planParams
        Invoke-SorynStagePlan -Plan $plan -DryRun:$DryRun -AllowReboot:$AllowReboot -IncludeHostSide:$IncludeHostSide
    }
    catch {
        Write-Error $_.Exception.Message
        $exitCode = 1
        break
    }
}

exit $exitCode
