# Signing ladder (stage-3 D6)

Stage 3 ships **test-signed only**. The distribution gate is **attestation
signing**, which requires the owner's EV certificate and Windows Hardware
Developer Program enrollment. WHQL/HLK is only ever needed if SORYN ships a
filter driver to Windows Server or publishes through Windows Update. Binaries
are **never modified after Microsoft signs them** — any change means a new
submission.

The ladder, rung by rung:

| Rung | Who | Signature | Purpose |
|---|---|---|---|
| 1. Test signing | Owner / CI artifact | House test certificate | Stage-3 development, Verifier/HVCI passes on the test VM |
| 2. Preproduction signing | Owner | Microsoft preproduction signature | Testing under Secure Boot + HVCI with trust restricted to provisioned devices |
| 3. Attestation signing | Owner, via Partner Center | Microsoft signature on the submitted package | **Distribution gate** for Windows 10/11 desktop |
| 4. WHQL/HLK | Owner, via Partner Center | Microsoft signature + "Windows Certified" | Only if Windows Server support or Windows Update publication is ever required |

## Rung 1 — test signing (stage 3)

Create one test certificate, use it for the whole stage, and keep it out of
any distribution channel. On a build host (elevated PowerShell):

```powershell
# One-time: create the SORYN test certificate (store: Cert:\CurrentUser\My)
$cert = New-SelfSignedCertificate -Type CodeSigningCert `
    -Subject "CN=SORYN Test Signing" `
    -TextExtension @("2.5.29.19={"text":{"critical":true,"ca":false}}") `
    -CertStoreLocation "Cert:\CurrentUser\My"
$pwd = ConvertTo-SecureString -String "<export-password>" -Force -AsPlainText
Export-PfxCertificate -Cert $cert -FilePath .\soryn-test-signing.pfx -Password $pwd
```

CI builds the driver with `SignMode=Off` (the `soryn-wdk` job compiles; it
does not sign). Signing the produced `.sys` and package catalog happens on
the signing host:

```powershell
signtool sign /v /fd SHA256 /f .\soryn-test-signing.pfx /p "<export-password>" .\x64\sorynfs.sys
signtool sign /v /fd SHA256 /f .\soryn-test-signing.pfx /p "<export-password>" .\sorynfs.cat
```

On each test machine (elevated, disposable VM only):

```cmd
:: Trust the test certificate for kernel-mode loading
certmgr.exe -add .\soryn-test-signing.cer -s -r localMachine Root
certmgr.exe -add .\soryn-test-signing.cer -s -r localMachine TrustedPublisher

:: Enable test-signing mode (changes the security posture — never ship it enabled)
bcdedit /set testsigning on
```

Restart, then confirm the test-mode watermark appears and `fltmc filters`
lists the driver after install. **Test mode is a disposable-VM setting** —
it is turned off again in `rollback-runbook.md`.

If Secure Boot must stay on during testing, use **preproduction signing**
(Microsoft signs for testing with trust restricted to provisioned devices)
rather than fighting test mode: that is rung 2, and it happens through the
same Partner Center hardware account as rung 3.

## Rung 3 — attestation signing (distribution gate)

The executable pipeline for this rung lives in `driver/signing/` and is
documented in [`signing-pipeline.md`](signing-pipeline.md): altitude-request
rendering, INF altitude rewrite, submission staging + DDF, catalog
production plan, and post-signing integrity verification. It dry-runs in
CI (`soryn-signing-dryrun` job) without the EV certificate.

Requires, before anything else:

1. Organization enrolled in the **Windows Hardware Developer Program**
   (Partner Center).
2. An **EV code-signing certificate** registered to the hardware account.
   It authenticates the submitter — Microsoft applies its own signature to
   the returned package.

Workflow (documented Microsoft path, "Attestation sign Windows drivers"):

```powershell
# 1. Build the driver package: sys + INF + catalog (D5 outputs).
# 2. Package as a CAB (submission directory rules: no special characters,
#    < 40 chars, no UNC paths).
MakeCab /D CompressionType=LZX .\sorynfs-package\* .\sorynfs.cab

# 3. Sign the CAB with the EV certificate (token-based EV store).
signtool sign /v /fd SHA256 /a /tr http://timestamp.digicert.com /td SHA256 .\sorynfs.cab
```

Then in Partner Center: **Submit new hardware** → upload the signed CAB →
select the requested signatures (Windows 10/11 desktop) → download the
Microsoft-signed package. From that point the package is immutable:
**do not modify the binaries, INF, or catalog after Microsoft signing** — a
changed package invalidates the signature and must be resubmitted.

## Rung 4 — WHQL/HLK (conditional)

Only if SORYN ever needs **Windows Server support** (attestation does not
cover filter drivers there) or **Windows Update publication**. HLK tests are
required and the applicable results are submitted with the package. Not
planned for any current stage.

## Sources

- Microsoft Learn, "Driver Signing Options" —
  https://learn.microsoft.com/windows-hardware/drivers/dashboard/driver-signing-offerings
- Microsoft Learn, "Attestation sign Windows drivers" —
  https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-attestation
- Microsoft Learn, "Driver Signing Policy" —
  https://learn.microsoft.com/en-us/windows-hardware/drivers/install/kernel-mode-code-signing-policy--windows-vista-and-later-
- Microsoft Learn, "Partner Center for Windows Hardware" —
  https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/

(All retrieved 2026-12-02 during stage-3 research; see the stage-3 web
findings document for the retrieval trail.)
