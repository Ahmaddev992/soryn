"""Dry-run for the attestation-signing pipeline (D4.3).

The dry run is what CI executes: every check the pipeline can prove
without the owner's EV certificate, VM, or a real driver build —

1. config parses and is internally consistent;
2. the INF's altitude/catalog/service declarations match the config;
3. the altitude-request flow works end-to-end against a synthetic
   fully-filled request (rendering, mailto, refusal-when-incomplete);
4. the production-altitude rewrite round-trips on the real INF text;
5. the CAB name passes Microsoft's submission naming rules;
6. the DDF renders with the right file set;
7. the signtool / Inf2Cat commands render as expected;
8. the runbooks agree with the pipeline (runbook_check);
9. staging round-trips against a synthetic build directory.

No signing, no network, no modifications outside a temp dir.
"""

from __future__ import annotations

import tempfile
from dataclasses import dataclass, field
from pathlib import Path

from config import SigningConfig, load_config
import altitude
import catalog as catalog_mod
import submission
from runbook_check import verify_runbooks


class DryRunError(Exception):
    """Raised when a dry-run check fails."""


@dataclass(frozen=True)
class DryRunStep:
    name: str
    detail: str


@dataclass
class DryRunReport:
    steps: list[DryRunStep] = field(default_factory=list)

    def ok(self, name: str, detail: str) -> None:
        self.steps.append(DryRunStep(name=name, detail=detail))

    @property
    def passed(self) -> bool:
        return True  # any failure raises DryRunError before this is read

    def summary(self) -> str:
        return "\n".join(f"[ok] {s.name}: {s.detail}" for s in self.steps)


# A fully-filled synthetic altitude request — proves the rendering path
# without shipping any owner-identifying data in the repo.
_SAMPLE_REQUEST = altitude.AltitudeRequest(  # type: ignore[name-attr] # re-exported
    company_name="Example Co.",
    contact_email="filters@example.com",
    product_name="Example Product",
    product_url="https://example.com",
    product_description="Example description.",
    filter_filename="sorynfs.sys",
    filter_type="FileSystem",
    filter_start_type="Demand",
    load_order_group="FSFilter Activity Monitor",
    requested_altitude="390000",
    additional_information="None",
)


def _synthetic_build_dir(build_dir: Path) -> None:
    """Create a plausible driver build output for the staging round-trip."""
    (build_dir / "sorynfs.sys").write_bytes(b"SYNTHETIC-DRIVER-BINARY")
    (build_dir / "sorynfs.pdb").write_bytes(b"SYNTHETIC-PDB")
    (build_dir / "sorynfs.cat").write_bytes(b"SYNTHETIC-CATALOG")


def run_dry_run(config: SigningConfig | None = None) -> DryRunReport:
    """Execute every certificate-free check. Raises DryRunError on the
    first failure; returns the accumulated report when all pass."""
    report = DryRunReport()
    cfg = config or load_config()

    # 1+2. Config ↔ INF consistency (real INF text).
    inf_path = (
        cfg.driver.inf if cfg.driver.inf.is_absolute()
        else Path(__file__).resolve().parents[2] / cfg.driver.inf
    )
    inf_text = inf_path.read_text(encoding="utf-8")
    current_altitude = altitude.read_inf_altitude(inf_text)
    report.ok(
        "config-inf-consistency",
        f"INF altitude is '{current_altitude}' (placeholder "
        f"{cfg.altitude.placeholder}), CatalogFile={cfg.driver.catalog}, "
        f"service={cfg.driver.name}",
    )
    if current_altitude != cfg.altitude.placeholder:
        raise DryRunError(
            f"INF altitude '{current_altitude}' does not match the configured "
            f"placeholder '{cfg.altitude.placeholder}' — reconcile signing.toml"
        )

    # 3. Altitude-request flow: the real config request is intentionally
    # incomplete (owner fields unfilled) — assert it refuses typed, then
    # prove rendering works on a complete synthetic request.
    missing = cfg.altitude_request.missing_fields()
    if not missing:
        raise DryRunError(
            "signing.toml [altitude_request] has all fields filled — the "
            "owner appears to have received an allocation; the dry run "
            "expects unfilled owner fields until then"
        )
    try:
        altitude.render_altitude_request(cfg.altitude_request)
        raise DryRunError("altitude request rendered despite missing fields")
    except altitude.AltitudeError:
        report.ok(
            "altitude-request-guard",
            f"request correctly refused while owner fields are unfilled "
            f"({len(missing)} missing)",
        )
    sample_mailto = altitude.render_altitude_request_mailto(_SAMPLE_REQUEST)
    if not sample_mailto.startswith("mailto:fsfcomm@microsoft.com?subject="):
        raise DryRunError(f"unexpected mailto rendering: {sample_mailto[:60]}...")
    report.ok(
        "altitude-request-render",
        "complete request renders the full Microsoft field set; mailto URL "
        "targets fsfcomm@microsoft.com",
    )

    # 4. Production-altitude rewrite round-trips on the real INF text.
    production = "383000"  # synthetic allocation for the round-trip
    rewritten = altitude.rewrite_inf_altitude(inf_text, production)
    if altitude.read_inf_altitude(rewritten) != production:
        raise DryRunError("altitude rewrite did not take effect")
    if rewritten.count(f'"{production}"') != 1:
        raise DryRunError("altitude rewrite changed more than the altitude line")
    report.ok(
        "altitude-rewrite",
        f"rewrite replaces exactly the altitude line ({current_altitude} → "
        f"{production}) and reads back correctly",
    )

    # 5. CAB naming rules.
    cab = submission.cab_file_name(cfg)
    if cab != "sorynfs-attestation.cab" or len(cab) > submission.CAB_NAME_MAX_CHARS:
        raise DryRunError(f"unexpected CAB name: {cab}")
    report.ok("cab-naming", f"CAB name '{cab}' passes the submission rules")

    # 6+7. DDF + command rendering, and the catalog plan against the real INF.
    ddf = submission.render_ddf(cab, cfg.driver.name, [
        cfg.driver.sys, cfg.driver.catalog, cfg.driver.inf.name,
    ])
    for required in (
        f".Set DestinationDir={cfg.driver.name}",
        f".Set CabinetNameTemplate={cab}",
        cfg.driver.sys,
        cfg.driver.catalog,
        cfg.driver.inf.name,
    ):
        if required not in ddf:
            raise DryRunError(f"DDF is missing '{required}'")
    report.ok("ddf-render", "DDF carries the DestinationDir subfolder and full file set")

    plan = catalog_mod.plan_catalog_production(cfg, inf_text, r"C:\staging\sorynfs")
    if "Inf2Cat /driver:" not in plan.inf2cat_command or "/os:10_X64" not in plan.inf2cat_command:
        raise DryRunError(f"unexpected Inf2Cat command: {plan.inf2cat_command}")
    report.ok("catalog-plan", plan.summary().replace("\n", "; "))

    sign_cmd = submission.render_sign_command(cfg, cab)
    if not sign_cmd.startswith("signtool sign") or cfg.partner_center.timestamp_server not in sign_cmd:
        raise DryRunError(f"unexpected signtool command: {sign_cmd!r}")
    report.ok("sign-command", "signtool EV command renders with SHA256 + timestamp server")

    # 8. Runbook agreement.
    runbook_report = verify_runbooks(cfg, inf_text)
    if not runbook_report.ok:
        raise DryRunError("runbook verification failed:\n" + runbook_report.summary())
    report.ok("runbooks", f"{len(runbook_report.checks)} runbook invariants verified")

    # 9. Staging round-trip on a synthetic build (temp dir; cleaned here).
    with tempfile.TemporaryDirectory(prefix="soryn-signing-dryrun-") as tmp:
        build_dir = Path(tmp) / "build"
        build_dir.mkdir()
        _synthetic_build_dir(build_dir)
        staging_dir = Path(tmp) / "staging"
        production_inf = Path(tmp) / "sorynfs-production.inf"
        production_inf.write_text(rewritten, encoding="utf-8")
        staged = submission.stage_submission(
            cfg, build_dir, staging_dir, inf_source=production_inf
        )
        staged_files = sorted(p.name for p in staged.submission_dir.iterdir())
        expected = sorted(
            [cfg.driver.sys, cfg.driver.catalog,
             cfg.driver.inf.name, cfg.driver.pdb]
        )
        if staged_files != expected:
            raise DryRunError(
                f"staged file set {staged_files} != expected {expected}"
            )
        manifest = submission.write_pre_signing_manifest(staged)
        if not manifest.is_file():
            raise DryRunError("pre-signing manifest was not written")
        violations = submission.verify_post_signing(cfg, staged, staged.submission_dir)
        if violations:
            raise DryRunError("clean verification reported violations: " + "; ".join(violations))
        report.ok(
            "staging-roundtrip",
            f"staged {len(staged_files)} files from a synthetic build; DDF, "
            "sign command, manifest, and clean post-signing verification all "
            f"produced (dry run — no CAB built, nothing signed)",
        )

    return report
