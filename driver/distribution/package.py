#!/usr/bin/env python3
"""Stage-4 D4.4 — signed-driver distribution packaging.

The single definition of the driver download's layout, shared by two
callers so they cannot drift:

  - CI (`build-windows.yml`, `driver-package` job): packages the
    compile-only, unsigned driver with the exact layout the signed build
    will use (`build --unsigned`).
  - The signing host, after D4.3's attestation flow completes: packages
    the Microsoft-signed build (`build --signed`) for release upload.

Certificate-free by construction, like the rest of `driver/signing/`:
this script zips, hashes, and verifies — it never signs, uploads, or
touches the network. Driver names come from `driver/signing/signing.toml`
so the package layout, the pipeline, and the INF share one source.

Layout (zip name: `soryn-driver-<version>-x86_64-windows.zip`):

    sorynfs.sys          signed build: Microsoft-attested binary
    sorynfs.inf          signed build: production altitude, byte-identical
                         to the submitted INF (never modified post-signing)
    sorynfs.cat          signed build only — Microsoft regenerates the
                         catalog at the attestation gate
    INSTALL.txt          install steps (pnputil + fltmc load)
    UNINSTALL.txt        the rollback runbook's steps, verbatim order
    STATUS.txt           honest attestation/SmartScreen status for this build
"""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
import tomllib
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SIGNING_TOML = REPO_ROOT / "driver" / "signing" / "signing.toml"

DRIVER_ZIP_TEMPLATE = "soryn-driver-{version}-x86_64-windows.zip"
# Placeholder altitude in the in-tree INF. A SIGNED package must never
# carry it — the pipeline's apply-altitude step rewrites exactly this
# string before submission, and `check --signed` enforces it here too.
ALTITUDE_PLACEHOLDER = "389999"


def load_driver_config() -> dict:
    """Driver names from the pipeline config (single source of truth)."""
    with open(SIGNING_TOML, "rb") as fh:
        cfg = tomllib.load(fh)
    driver = cfg["driver"]
    return {
        "name": driver["name"],
        "inf": driver["inf"],
        "sys": driver["sys"],
        "catalog": driver["catalog"],
    }


def zip_name(version: str) -> str:
    return DRIVER_ZIP_TEMPLATE.format(version=version)


def zip_entries(driver_name: str, signed: bool) -> dict[str, str]:
    """The exact entry set for a package: entry name -> one-line role.

    `signed=False` is the CI/development build (no catalog — Inf2Cat runs
    on the signing host); `signed=True` is the attestation-signed
    distribution build. The sets must match what the release body and
    STATUS.txt claim, so `check` compares them exactly.
    """
    entries = {
        f"{driver_name}.sys": "kernel binary",
        f"{driver_name}.inf": "driver package INF",
        "INSTALL.txt": "install instructions",
        "UNINSTALL.txt": "uninstall instructions (rollback runbook order)",
        "STATUS.txt": "attestation/SmartScreen status for this build",
    }
    if signed:
        entries[f"{driver_name}.cat"] = "Microsoft-regenerated security catalog"
    return entries


def render_install(driver_name: str, version: str) -> str:
    return f"""\
SORYN file-events minifilter ({driver_name}) — install
Version: {version}
Build status: see STATUS.txt in this folder.

Prerequisites
  - Windows 10/11 x64, elevated (Administrator) command prompt.
  - The SORYN app runs fine without this driver; installing it switches
    file-event capture from the user-mode watcher to the kernel filter.

Steps
  1. Extract this ZIP to a folder.
  2. In an elevated prompt, cd into the extracted folder.
  3. Install the driver package into the driver store:

         pnputil /add-driver {driver_name}.inf /install

  4. Start the filter service (demand-start; it does not load at boot):

         fltmc load {driver_name}

  5. Verify:

         fltmc filters        :: {driver_name} is listed

  6. Start the SORYN app. When the broker can reach the filter's
     communication port, file events flow through the driver; the app
     attaches instances as it watches folders. If the port is not
     reachable, the app reports a typed driver-absent reason and falls
     back to the user-mode watcher — nothing else degrades.

Notes
  - On a stock Windows machine this package loads only if it is
    attestation-signed (see STATUS.txt). With test signing enabled
    (bcdedit /set testsigning on), an unsigned build loads too.
  - Full runbooks live in docs/driver/ in the SORYN repository.
"""


def render_uninstall(driver_name: str) -> str:
    # Order and commands mirror docs/driver/rollback-runbook.md; the
    # distribution tests assert that agreement so the two cannot drift.
    return f"""\
SORYN file-events minifilter ({driver_name}) — uninstall
Follow this order; the SORYN app stays whole throughout (it degrades to
the user-mode watcher with a typed reason, and keeps working).

  1. Unload the filter at runtime (elevated prompt):

         fltmc unload {driver_name}

     Verify: fltmc filters no longer lists {driver_name}. Confirm file
     events still flow in the app (create/delete a watched file) before
     continuing.

  2. Delete the driver package from the driver store:

         pnputil /enum-drivers          :: find the oem#.inf whose original
                                           name is {driver_name}.inf
         pnputil /delete-driver oem<NN>.inf /uninstall /force

  3. Delete the service entry:

         sc delete {driver_name}

  4. Verify removal:

         fltmc filters                  :: no {driver_name}
         sc query {driver_name}         :: service does not exist
         pnputil /enum-drivers          :: no {driver_name}.inf package

Full runbook with the safety notes: docs/driver/rollback-runbook.md in
the SORYN repository.
"""


def render_status(signed: bool, version: str, driver_name: str) -> str:
    if signed:
        status = f"""\
SORYN file-events minifilter ({driver_name}) — package status
Version: {version}

ATTESTATION-SIGNED. {driver_name}.sys and {driver_name}.inf were signed by
Microsoft through the Hardware Dev Center (Partner Center attestation
signing — the distribution rung of docs/driver/signing-ladder.md). This
package loads under default driver-signature enforcement; test signing
is NOT required.

- {driver_name}.cat was regenerated by Microsoft at the attestation gate;
  the binaries were verified byte-identical to the submitted build
  (driver/signing verify-post-signing — binaries are never modified after
  Microsoft signs them).
- SmartScreen does not gate driver packages installed with pnputil. The
  SORYN app executable (soryn-ui.exe) is a separate download; its
  SmartScreen status is documented in the release notes.
"""
    else:
        status = f"""\
SORYN file-events minifilter ({driver_name}) — package status
Version: {version}

NOT SIGNED — development/validation build. This package was produced by
the CI compile job (SignMode=Off) and is intended for driver validation
on machines with test signing enabled (bcdedit /set testsigning on). It
will NOT load on a stock Windows machine with default driver-signature
enforcement.

The distribution build of this driver is attestation-signed by Microsoft
through the Hardware Dev Center (docs/driver/signing-pipeline.md). When
that signing completes, a package of this same layout ships with
STATUS.txt reporting attestation status, and installs with no
test-signing requirement.

SmartScreen does not gate driver packages installed with pnputil; the
SmartScreen guidance in the release notes applies to the app executable
(soryn-ui.exe), which is separate.
"""
    return status


def build(build_dir: Path, version: str, out_dir: Path, signed: bool) -> Path:
    """Package a driver build directory into the distribution ZIP + sidecar.

    Fails typed (ValueError with a one-line reason) on any input that
    would produce a package the `check` would reject — never silently.
    """
    cfg = load_driver_config()
    name = cfg["name"]
    sys_path = build_dir / cfg["sys"]
    inf_path = build_dir / Path(cfg["inf"]).name
    if not sys_path.is_file():
        raise ValueError(f"missing driver binary: {sys_path}")
    if not inf_path.is_file():
        raise ValueError(f"missing driver INF: {inf_path}")

    inf_bytes = inf_path.read_bytes()
    if signed:
        cat_path = build_dir / cfg["catalog"]
        if not cat_path.is_file():
            raise ValueError(f"signed package requires the catalog: {cat_path}")
        if ALTITUDE_PLACEHOLDER.encode() in inf_bytes:
            raise ValueError(
                "signed package refuses the placeholder altitude "
                f"{ALTITUDE_PLACEHOLDER} — run `signing/cli.py apply-altitude` first"
            )

    out_dir.mkdir(parents=True, exist_ok=True)
    zip_path = out_dir / zip_name(version)
    with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(f"{name}.sys", sys_path.read_bytes())
        zf.writestr(f"{name}.inf", inf_bytes)
        if signed:
            zf.writestr(cfg["catalog"], cat_path.read_bytes())
        zf.writestr("INSTALL.txt", render_install(name, version).encode())
        zf.writestr("UNINSTALL.txt", render_uninstall(name).encode())
        zf.writestr("STATUS.txt", render_status(signed, version, name).encode())

    sidecar = out_dir / f"{zip_path.name}.sha256"
    digest = hashlib.sha256(zip_path.read_bytes()).hexdigest()
    # "<hash>  <name>" — the format sha256sum -c expects, matching the
    # app release's sidecar.
    sidecar.write_text(f"{digest}  {zip_path.name}\n", encoding="ascii")
    return zip_path


def check(zip_path: Path, signed: bool) -> None:
    """Verify a package against the layout contract. Raises ValueError."""
    cfg = load_driver_config()
    name = cfg["name"]

    m = re.fullmatch(DRIVER_ZIP_TEMPLATE.format(version=r"(.+)"), zip_path.name)
    if not m:
        raise ValueError(f"zip name does not match {DRIVER_ZIP_TEMPLATE}: {zip_path.name}")
    version = m.group(1)

    with zipfile.ZipFile(zip_path) as zf:
        entries = set(zf.namelist())
        expected = set(zip_entries(name, signed))
        if entries != expected:
            raise ValueError(
                f"layout mismatch: missing={sorted(expected - entries)} "
                f"unexpected={sorted(entries - expected)}"
            )
        status = zf.read("STATUS.txt").decode()
        install = zf.read("INSTALL.txt").decode()
        uninstall = zf.read("UNINSTALL.txt").decode()
        inf = zf.read(f"{name}.inf").decode(errors="replace")

    if status != render_status(signed, version, name):
        raise ValueError("STATUS.txt does not match the declared build status")
    if ALTITUDE_PLACEHOLDER in inf:
        if signed:
            raise ValueError("signed package carries the placeholder altitude")
        if f'"{ALTITUDE_PLACEHOLDER}"' not in inf:
            raise ValueError("unsigned INF does not carry the expected placeholder altitude")
    if f"pnputil /add-driver {name}.inf /install" not in install:
        raise ValueError("INSTALL.txt is missing the pnputil install step")
    if f"fltmc load {name}" not in install:
        raise ValueError("INSTALL.txt is missing the fltmc load step")
    # Uninstall must mirror the rollback runbook's step order and commands.
    for required in (
        f"fltmc unload {name}",
        "pnputil /delete-driver",
        f"sc delete {name}",
    ):
        if required not in uninstall:
            raise ValueError(f"UNINSTALL.txt is missing the runbook command: {required}")

    sidecar = zip_path.with_name(f"{zip_path.name}.sha256")
    if not sidecar.is_file():
        raise ValueError(f"missing checksum sidecar: {sidecar.name}")
    digest = hashlib.sha256(zip_path.read_bytes()).hexdigest()
    expected_sidecar = f"{digest}  {zip_path.name}\n"
    if sidecar.read_text(encoding="ascii") != expected_sidecar:
        raise ValueError("checksum sidecar does not match the zip")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    p_build = sub.add_parser("build", help="package a driver build directory")
    p_build.add_argument("--build-dir", required=True, type=Path)
    p_build.add_argument("--version", required=True)
    p_build.add_argument("--out", required=True, type=Path)
    signed_group = p_build.add_mutually_exclusive_group(required=True)
    signed_group.add_argument("--signed", action="store_true", dest="signed")
    signed_group.add_argument("--unsigned", action="store_false", dest="signed")

    p_check = sub.add_parser("check", help="verify a package against the layout contract")
    p_check.add_argument("--zip", required=True, type=Path)
    signed_group2 = p_check.add_mutually_exclusive_group(required=True)
    signed_group2.add_argument("--signed", action="store_true", dest="signed")
    signed_group2.add_argument("--unsigned", action="store_false", dest="signed")

    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            zip_path = build(args.build_dir, args.version, args.out, args.signed)
            print(f"packaged {zip_path}")
            check(zip_path, args.signed)
            print(f"layout check passed: {zip_path.name}")
        else:
            check(args.zip, args.signed)
            print(f"layout check passed: {args.zip.name}")
        return 0
    except (ValueError, FileNotFoundError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
