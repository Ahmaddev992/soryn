#!/usr/bin/env python3
"""Pipeline unit tests (stage-4 D4.3 acceptance: pipeline unit tests +
CI dry-run job). Run from the repo root:

    python3 driver/signing/tests.py

Stdlib unittest, no external deps. Mirrors how the CI job invokes the
pipeline (`python3 driver/signing/tests.py` + `driver/signing/cli.py
dry-run`).
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import altitude  # noqa: E402
import catalog as catalog_mod  # noqa: E402
import submission  # noqa: E402
from config import ConfigError, load_config  # noqa: E402
from runbook_check import verify_runbooks  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]

# A minimal valid INF exercising every directive the pipeline reads.
_SAMPLE_INF = """\
[Version]
Signature   = "$Windows NT$"
Class       = "ActivityMonitor"
CatalogFile = sorynfs.cat
DriverVer   = 12/02/2026,1.0.0.0

[DefaultInstall.NT$ARCH$.Services]
AddService  = sorynfs,,sorynfs.Service

[Strings]
sorynfs.Altitude            = "389999"
"""


def _config(tmp: Path, **altitude_request_overrides: str):
    """A SigningConfig aimed at a sample INF written into tmp."""
    inf = tmp / "sorynfs.inf"
    inf.write_text(_SAMPLE_INF, encoding="utf-8")
    cfg = load_config()  # real config; paths overridden below
    from dataclasses import replace

    driver = replace(cfg.driver, inf=inf)
    request = replace(cfg.altitude_request, **{
        "company_name": "Example Co.",
        "contact_email": "filters@example.com",
        "product_url": "https://example.com",
        "requested_altitude": "390000",
        **altitude_request_overrides,
    })
    from config import SigningConfig

    return replace(cfg, driver=driver, altitude_request=request), inf


class TestConfig(unittest.TestCase):
    def test_real_config_loads(self) -> None:
        cfg = load_config()
        self.assertEqual(cfg.driver.name, "sorynfs")
        self.assertEqual(cfg.altitude.placeholder, "389999")

    def test_missing_file_fails_typed(self) -> None:
        with self.assertRaises(ConfigError):
            load_config(Path("/nonexistent/signing.toml"))

    def test_malformed_toml_fails_typed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.toml"
            bad.write_text("[driver\n", encoding="utf-8")
            with self.assertRaises(ConfigError):
                load_config(bad)

    def test_missing_section_fails_typed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.toml"
            bad.write_text('[driver]\nname = "x"\n', encoding="utf-8")
            with self.assertRaises(ConfigError):
                load_config(bad)


class TestAltitudeRequest(unittest.TestCase):
    def test_complete_request_renders_all_fields(self) -> None:
        cfg, _inf = _config(_mktmp(self))
        body = altitude.render_altitude_request(cfg.altitude_request)
        for field in (
            "Company name: Example Co.",
            "Contact e-mail: filters@example.com",
            "Product name: SORYN",
            "Filter filename: sorynfs.sys",
            "Filter type: FileSystem",
            "Filter start-type: Demand",
            "Requested filter load order group: FSFilter Activity Monitor",
            "Requested altitude: 390000",
        ):
            self.assertIn(field, body)

    def test_incomplete_request_refused(self) -> None:
        cfg, _inf = _config(_mktmp(self), contact_email="")
        with self.assertRaises(altitude.AltitudeError) as ctx:
            altitude.render_altitude_request(cfg.altitude_request)
        self.assertIn("contact_email", str(ctx.exception))

    def test_mailto_url(self) -> None:
        cfg, _inf = _config(_mktmp(self))
        url = altitude.render_altitude_request_mailto(cfg.altitude_request)
        self.assertTrue(url.startswith("mailto:fsfcomm@microsoft.com?subject="))


class TestAltitudeRewrite(unittest.TestCase):
    def test_rewrite_changes_only_the_altitude_line(self) -> None:
        rewritten = altitude.rewrite_inf_altitude(_SAMPLE_INF, "383000")
        self.assertIn('sorynfs.Altitude            = "383000"', rewritten)
        # Everything else byte-identical.
        self.assertEqual(
            rewritten.replace('"383000"', '"389999"'), _SAMPLE_INF
        )

    def test_rewrite_reads_back(self) -> None:
        rewritten = altitude.rewrite_inf_altitude(_SAMPLE_INF, "383000")
        self.assertEqual(altitude.read_inf_altitude(rewritten), "383000")

    def test_invalid_altitude_rejected(self) -> None:
        for bad in ("38999", "3830000", "abc123", "250000", "400000"):
            with self.assertRaises(altitude.AltitudeError):
                altitude.rewrite_inf_altitude(_SAMPLE_INF, bad)

    def test_missing_directive_fails_typed(self) -> None:
        with self.assertRaises(altitude.AltitudeError):
            altitude.rewrite_inf_altitude("[Strings]\n", "383000")

    def test_duplicate_directive_fails_typed(self) -> None:
        doubled = _SAMPLE_INF + 'sorynfs.Altitude = "389999"\n'
        with self.assertRaises(altitude.AltitudeError):
            altitude.rewrite_inf_altitude(doubled, "383000")


class TestSubmission(unittest.TestCase):
    def test_cab_name_passes_rules(self) -> None:
        cfg, _inf = _config(_mktmp(self))
        self.assertEqual(submission.cab_file_name(cfg), "sorynfs-attestation.cab")

    def test_ddf_has_subfolder_and_files(self) -> None:
        ddf = submission.render_ddf(
            "sorynfs-attestation.cab", "sorynfs",
            ["sorynfs.sys", "sorynfs.cat", "sorynfs.inf"],
        )
        self.assertIn(".Set DestinationDir=sorynfs", ddf)
        self.assertIn(".Set CabinetNameTemplate=sorynfs-attestation.cab", ddf)
        self.assertIn(".Set CompressionType=MSZIP", ddf)
        self.assertIn("sorynfs.sys", ddf)

    def test_stage_refuses_placeholder_inf(self) -> None:
        tmp = _mktmp(self)
        cfg, inf = _config(tmp)
        build = tmp / "build"
        build.mkdir()
        (build / "sorynfs.sys").write_bytes(b"sys")
        (build / "sorynfs.cat").write_bytes(b"cat")
        with self.assertRaises(submission.SubmissionError) as ctx:
            submission.stage_submission(cfg, build, tmp / "staging")
        self.assertIn("placeholder", str(ctx.exception))

    def test_stage_roundtrip_and_post_signing_checks(self) -> None:
        tmp = _mktmp(self)
        cfg, inf = _config(tmp)
        rewritten = altitude.rewrite_inf_altitude(inf.read_text("utf-8"), "383000")
        prod_inf = tmp / "sorynfs-production.inf"
        prod_inf.write_text(rewritten, encoding="utf-8")

        build = tmp / "build"
        build.mkdir()
        (build / "sorynfs.sys").write_bytes(b"driver-bytes")
        (build / "sorynfs.cat").write_bytes(b"cat-bytes")

        staged = submission.stage_submission(cfg, build, tmp / "staging",
                                             inf_source=prod_inf)
        self.assertEqual(
            sorted(p.name for p in staged.submission_dir.iterdir()),
            ["sorynfs.cat", "sorynfs.inf", "sorynfs.sys"],
        )
        self.assertTrue(staged.ddf_path.is_file())
        self.assertTrue(staged.sign_command_path.is_file())

        # Manifest + clean verification.
        submission.write_pre_signing_manifest(staged)
        self.assertEqual(
            submission.verify_post_signing(cfg, staged, staged.submission_dir),
            [],
        )

        # Tampered .sys -> violation; regenerated .cat -> no violation.
        (staged.submission_dir / "sorynfs.sys").write_bytes(b"TAMPERED")
        (staged.submission_dir / "sorynfs.cat").write_bytes(b"NEW-CAT")
        violations = submission.verify_post_signing(
            cfg, staged, staged.submission_dir
        )
        self.assertEqual(len(violations), 1)
        self.assertIn("sorynfs.sys", violations[0])

        # Missing signed file -> violation.
        empty = tmp / "signed"
        empty.mkdir()
        missing = submission.verify_post_signing(cfg, staged, empty)
        self.assertTrue(any("missing" in v for v in missing))

    def test_verify_without_manifest_fails_typed(self) -> None:
        tmp = _mktmp(self)
        cfg, inf = _config(tmp)
        rewritten = altitude.rewrite_inf_altitude(inf.read_text("utf-8"), "383000")
        prod_inf = tmp / "prod.inf"
        prod_inf.write_text(rewritten, encoding="utf-8")
        build = tmp / "build"
        build.mkdir()
        (build / "sorynfs.sys").write_bytes(b"sys")
        (build / "sorynfs.cat").write_bytes(b"cat")
        staged = submission.stage_submission(cfg, build, tmp / "staging",
                                             inf_source=prod_inf)
        with self.assertRaises(submission.SubmissionError):
            submission.verify_post_signing(cfg, staged, staged.submission_dir)


class TestCatalog(unittest.TestCase):
    def test_plan_matches_inf_catalog(self) -> None:
        cfg, inf = _config(_mktmp(self))
        plan = catalog_mod.plan_catalog_production(
            cfg, inf.read_text("utf-8"), r"C:\pkg\sorynfs"
        )
        self.assertEqual(plan.catalog_name, "sorynfs.cat")
        self.assertIn('Inf2Cat /driver:"C:\\pkg\\sorynfs"', plan.inf2cat_command)
        self.assertIn("/os:10_X64", plan.inf2cat_command)
        self.assertIn("signtool sign", plan.signtool_command)

    def test_drifted_catalog_name_fails_typed(self) -> None:
        from dataclasses import replace

        cfg, inf = _config(_mktmp(self))
        drifted = replace(cfg, driver=replace(cfg.driver, catalog="renamed.cat"))
        with self.assertRaises(catalog_mod.CatalogError):
            catalog_mod.plan_catalog_production(
                drifted, inf.read_text("utf-8"), r"C:\pkg"
            )

    def test_missing_catalog_directive_fails_typed(self) -> None:
        cfg, _inf = _config(_mktmp(self))
        with self.assertRaises(catalog_mod.CatalogError):
            catalog_mod.plan_catalog_production(cfg, "[Version]\n", r"C:\pkg")


class TestRunbookCheck(unittest.TestCase):
    def test_real_runbooks_verify(self) -> None:
        cfg, inf = _config(_mktmp(self))
        report = verify_runbooks(cfg, inf.read_text("utf-8"))
        self.assertTrue(
            report.ok, f"runbook checks failed:\n{report.summary()}"
        )
        self.assertGreaterEqual(len(report.checks), 5)


def _mktmp(test: unittest.TestCase):
    """A temp dir that outlives a single assertion (per-test cleanup)."""
    tmp = tempfile.TemporaryDirectory(prefix="soryn-signing-test-")
    test.addCleanup(tmp.cleanup)
    return Path(tmp.name)


if __name__ == "__main__":
    unittest.main(verbosity=2)
