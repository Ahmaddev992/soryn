#!/usr/bin/env python3
"""Unit tests for the D4.4 distribution packaging (stdlib unittest).

Run: python3 driver/distribution/tests.py
CI: the `soryn-signing-dryrun` job in .github/workflows/soryn.yml.
"""

from __future__ import annotations

import hashlib
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import package  # noqa: E402

VERSION = "0.1.0"


def make_build_dir(tmp: Path, signed: bool) -> Path:
    build_dir = tmp / "build"
    build_dir.mkdir(exist_ok=True)
    (build_dir / "sorynfs.sys").write_bytes(b"MZ-fake-sys")
    if signed:
        # Production-altitude INF (what apply-altitude produces) + the
        # Microsoft-regenerated catalog.
        (build_dir / "sorynfs.inf").write_bytes(b"altitude = \"420000.42\"\n")
        (build_dir / "sorynfs.cat").write_bytes(b"fake-signed-catalog")
    else:
        # The in-tree INF, carried verbatim into the CI package.
        inf = package.REPO_ROOT / "driver" / "sorynfs" / "sorynfs.inf"
        (build_dir / "sorynfs.inf").write_bytes(inf.read_bytes())
    return build_dir


class BuildTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.out = Path(self.tmp.name) / "dist"

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_unsigned_round_trip(self) -> None:
        zip_path = package.build(make_build_dir(Path(self.tmp.name), signed=False),
                                 VERSION, self.out, signed=False)
        self.assertEqual(zip_path.name, package.zip_name(VERSION))
        package.check(zip_path, signed=False)
        with zipfile.ZipFile(zip_path) as zf:
            self.assertEqual(
                set(zf.namelist()),
                {"sorynfs.sys", "sorynfs.inf", "INSTALL.txt", "UNINSTALL.txt", "STATUS.txt"},
            )

    def test_signed_round_trip(self) -> None:
        zip_path = package.build(make_build_dir(Path(self.tmp.name), signed=True),
                                 VERSION, self.out, signed=True)
        package.check(zip_path, signed=True)
        with zipfile.ZipFile(zip_path) as zf:
            self.assertEqual(
                set(zf.namelist()),
                {"sorynfs.sys", "sorynfs.inf", "sorynfs.cat",
                 "INSTALL.txt", "UNINSTALL.txt", "STATUS.txt"},
            )

    def test_signed_requires_catalog(self) -> None:
        build_dir = make_build_dir(Path(self.tmp.name), signed=False)
        with self.assertRaises(ValueError):
            package.build(build_dir, VERSION, self.out, signed=True)

    def test_signed_refuses_placeholder_altitude(self) -> None:
        build_dir = make_build_dir(Path(self.tmp.name), signed=True)
        (build_dir / "sorynfs.cat").write_bytes(b"catalog")
        (build_dir / "sorynfs.inf").write_bytes(b"sorynfs.Altitude = \"389999\"")
        with self.assertRaises(ValueError):
            package.build(build_dir, VERSION, self.out, signed=True)

    def test_missing_sys_fails_typed(self) -> None:
        build_dir = make_build_dir(Path(self.tmp.name), signed=False)
        (build_dir / "sorynfs.sys").unlink()
        with self.assertRaises(ValueError):
            package.build(build_dir, VERSION, self.out, signed=False)

    def test_checksum_sidecar_format(self) -> None:
        zip_path = package.build(make_build_dir(Path(self.tmp.name), signed=False),
                                 VERSION, self.out, signed=False)
        sidecar = zip_path.with_name(f"{zip_path.name}.sha256")
        expected = f"{hashlib.sha256(zip_path.read_bytes()).hexdigest()}  {zip_path.name}\n"
        self.assertEqual(sidecar.read_text(encoding="ascii"), expected)


class CheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.out = Path(self.tmp.name) / "dist"

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _build(self, signed: bool) -> Path:
        return package.build(make_build_dir(Path(self.tmp.name), signed=signed),
                             VERSION, self.out, signed=signed)

    def test_extra_entry_rejected(self) -> None:
        zip_path = self._build(signed=False)
        with zipfile.ZipFile(zip_path, "a") as zf:
            zf.writestr("sneaky.sys", b"x")
        with self.assertRaises(ValueError):
            package.check(zip_path, signed=False)

    def test_missing_catalog_rejected_for_signed(self) -> None:
        zip_path = self._build(signed=True)
        with zipfile.ZipFile(zip_path) as zf:
            entries = {n: zf.read(n) for n in zf.namelist()}
        entries.pop("sorynfs.cat")
        with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as zf:
            for n, data in entries.items():
                zf.writestr(n, data)
        with self.assertRaises(ValueError):
            package.check(zip_path, signed=True)

    def test_wrong_mode_rejected(self) -> None:
        zip_path = self._build(signed=False)
        # An unsigned package checked as signed must fail (no catalog).
        with self.assertRaises(ValueError):
            package.check(zip_path, signed=True)

    def test_checksum_mismatch_rejected(self) -> None:
        zip_path = self._build(signed=False)
        sidecar = zip_path.with_name(f"{zip_path.name}.sha256")
        sidecar.write_text("0" * 64 + f"  {zip_path.name}\n", encoding="ascii")
        with self.assertRaises(ValueError):
            package.check(zip_path, signed=False)

    def test_instructions_carry_the_runbook_commands(self) -> None:
        zip_path = self._build(signed=False)
        with zipfile.ZipFile(zip_path) as zf:
            install = zf.read("INSTALL.txt").decode()
            uninstall = zf.read("UNINSTALL.txt").decode()
        self.assertIn("pnputil /add-driver sorynfs.inf /install", install)
        self.assertIn("fltmc load sorynfs", install)
        # The rollback runbook's step order: unload, delete package, delete service.
        self.assertLess(uninstall.index("fltmc unload sorynfs"),
                        uninstall.index("pnputil /delete-driver"))
        self.assertLess(uninstall.index("pnputil /delete-driver"),
                        uninstall.index("sc delete sorynfs"))

    def test_status_wording_is_honest(self) -> None:
        with zipfile.ZipFile(self._build(signed=False)) as zf:
            unsigned_status = zf.read("STATUS.txt").decode()
        self.assertIn("NOT SIGNED", unsigned_status)
        self.assertIn("attestation", unsigned_status.lower())
        with zipfile.ZipFile(self._build(signed=True)) as zf:
            signed_status = zf.read("STATUS.txt").decode()
        self.assertIn("ATTESTATION-SIGNED", signed_status)


if __name__ == "__main__":
    unittest.main(verbosity=2)
