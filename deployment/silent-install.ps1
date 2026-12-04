# SORYN silent install — D8.4 unattended deployment for Business fleets.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File silent-install.ps1 `
#       -ZipPath soryn-v0.2.0.zip -InstallDir 'C:\Program Files\SORYN' `
#       -StagingDir \\fileserver\soryn-provision -SetMachineEnv
#
# Unattended by design: no prompts, no UI, exit codes instead of dialogs.
# It unpacks the release ZIP (bare-exe shape: the exe plus artifacts beside
# it), stages the operator-prepared provisioning artifacts (signed license,
# admin-signed policy, keys, seat), preflights the result with
# `soryn-provision`, and optionally records the deploy-time public keys and
# seat as machine environment variables.
#
# There is no device management here and no SORYN-hosted service anywhere
# in this flow: the script touches the local machine only, reads the
# operator's staging share, and runs no network call of its own — the
# privacy invariant, kept in tooling form.
#
# Owner-gated: the acceptance record for this script is a run on a clean
# Windows 11 machine, not CI (CI proves the same provisioning logic on
# Linux through provision-install.sh).

param(
    [Parameter(Mandatory = $true)][string]$ZipPath,
    [Parameter(Mandatory = $true)][string]$InstallDir,
    # Operator-staged provisioning artifacts (see docs/deployment.md).
    [string]$StagingDir,
    # Record SORYN_LICENSE_PUBKEY / SORYN_POLICY_PUBKEY / SORYN_LICENSE_SEAT
    # as machine environment variables (HKLM). Omit to keep a portable,
    # exe-adjacent-only install.
    [switch]$SetMachineEnv
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path $ZipPath)) { Write-Error "release ZIP not found: $ZipPath" }
if (Test-Path $InstallDir) { Write-Error "install dir already exists (remove it first): $InstallDir" }

Write-Host "== unpack release ZIP =="
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
Expand-Archive -Path $ZipPath -DestinationPath $InstallDir -Force
$exe = Join-Path $InstallDir 'soryn-ui.exe'
if (-not (Test-Path $exe)) { Write-Error "release ZIP did not contain soryn-ui.exe — not a SORYN release ZIP?" }
Write-Host "installed $exe"

if ($StagingDir) {
    Write-Host "== provisioning from $StagingDir =="

    foreach ($required in @('license-payload.json', 'license-signing-key.hex', 'license-pubkey.hex')) {
        if (-not (Test-Path (Join-Path $StagingDir $required))) {
            Write-Error "staging dir must contain $required"
        }
    }

    # soryn-provision is in-tree tooling, not in the release ZIP: locate it
    # beside the ZIP (an operator build tree) or on PATH.
    $provision = Get-Command soryn-provision -ErrorAction SilentlyContinue
    $provisionBin = if ($provision) { $provision.Source } else { Join-Path (Split-Path $ZipPath) 'soryn-provision.exe' }
    if (-not (Test-Path $provisionBin)) {
        Write-Error "soryn-provision not found on PATH or beside the ZIP — build it with: cargo build -p soryn-core --bin soryn-provision"
    }

    & $provisionBin sign-license `
        (Join-Path $StagingDir 'license-payload.json') `
        (Join-Path $StagingDir 'license-signing-key.hex') `
        (Join-Path $InstallDir 'license.json')
    if ($LASTEXITCODE -ne 0) { Write-Error "license signing failed ($LASTEXITCODE)" }

    $policyPayload = Join-Path $StagingDir 'policy-payload.json'
    if (Test-Path $policyPayload) {
        & $provisionBin sign-policy `
            $policyPayload `
            (Join-Path $StagingDir 'policy-admin-key.hex') `
            (Join-Path $InstallDir 'policy.json')
        if ($LASTEXITCODE -ne 0) { Write-Error "policy signing failed ($LASTEXITCODE)" }
    }

    Write-Host "== preflight =="
    $seatArg = $null
    $seatFile = Join-Path $StagingDir 'seat'
    if (Test-Path $seatFile) { $seatArg = (Get-Content $seatFile -Raw).Trim() }
    & $provisionBin preflight $InstallDir `
        (Join-Path $StagingDir 'license-pubkey.hex') `
        (Join-Path $StagingDir 'policy-pubkey.hex') `
        @($seatArg | Where-Object { $_ })
    if ($LASTEXITCODE -ne 0) { Write-Error "preflight failed ($LASTEXITCODE) — install is NOT complete" }

    if ($SetMachineEnv) {
        Write-Host "== machine environment =="
        $pubkey = (Get-Content (Join-Path $StagingDir 'license-pubkey.hex') -Raw).Trim()
        [Environment]::SetEnvironmentVariable('SORYN_LICENSE_PUBKEY', $pubkey, 'Machine')
        Write-Host "SORYN_LICENSE_PUBKEY recorded"
        $policyPubkey = Join-Path $StagingDir 'policy-pubkey.hex'
        if (Test-Path $policyPubkey) {
            [Environment]::SetEnvironmentVariable('SORYN_POLICY_PUBKEY', (Get-Content $policyPubkey -Raw).Trim(), 'Machine')
            Write-Host "SORYN_POLICY_PUBKEY recorded"
        }
        if ($seatArg) {
            [Environment]::SetEnvironmentVariable('SORYN_LICENSE_SEAT', $seatArg, 'Machine')
            Write-Host "SORYN_LICENSE_SEAT=$seatArg recorded"
        }
    }
}
else {
    Write-Host "no staging dir given: unmanaged (free-tier-capable) install — no license or policy provisioned"
}

Write-Host "silent-install: $InstallDir complete"
exit 0
