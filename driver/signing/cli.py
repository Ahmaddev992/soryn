#!/usr/bin/env python3
"""SORYN attestation-signing pipeline CLI (stage-4 D4.3).

Certificate-free by construction: every subcommand either renders
artifacts (request email, DDF, signtool/Inf2Cat commands), stages a
submission from a driver build, or verifies invariants. Nothing here
signs, uploads, or reaches the network — the EV-certificate steps are
owner actions on the signing host, per docs/driver/signing-ladder.md.

Usage (from repo root):
    python3 driver/signing/cli.py dry-run
    python3 driver/signing/cli.py altitude-request
    python3 driver/signing/cli.py apply-altitude --altitude 383000 \\
        --out /tmp/sorynfs.inf
    python3 driver/signing/cli.py stage --build-dir <dir> --staging-dir <dir> \\
        [--inf <production-altitude inf>]
    python3 driver/signing/cli.py catalog --package-dir <dir>
    python3 driver/signing/cli.py verify-post-signing \\
        --staging-dir <dir> --signed-dir <dir>
    python3 driver/signing/cli.py verify-runbook
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import altitude  # noqa: E402
import catalog as catalog_mod  # noqa: E402
import submission  # noqa: E402
from config import REPO_ROOT, SigningConfig, load_config  # noqa: E402
from dry_run import run_dry_run  # noqa: E402
from runbook_check import verify_runbooks  # noqa: E402


def _inf_text(cfg: SigningConfig, inf: str | None) -> tuple[Path, str]:
    """Resolve the INF path (explicit override, else config) and read it."""
    path = Path(inf) if inf else REPO_ROOT / cfg.driver.inf
    return path, path.read_text(encoding="utf-8")


def cmd_dry_run(_args: argparse.Namespace) -> int:
    report = run_dry_run()
    print(report.summary())
    print(f"\ndry run PASSED ({len(report.steps)} checks)")
    return 0


def cmd_altitude_request(_args: argparse.Namespace) -> int:
    """Render the altitude-request email. Fails typed (exit 2) while
    owner fields in signing.toml are unfilled."""
    cfg = load_config()
    mailto = altitude.render_altitude_request_mailto(cfg.altitude_request)
    print(altitude.render_altitude_request(cfg.altitude_request))
    print("\n---\n")
    print("Send to:", altitude.ALTITUDE_REQUEST_MAILTO)
    print("Prefilled mailto URL:\n")
    print(mailto)
    return 0


def cmd_apply_altitude(args: argparse.Namespace) -> int:
    """Write the production-altitude INF to --out. The repo INF is left
    untouched until the owner reviews the diff (test builds keep the
    placeholder; only the distribution package gets the real altitude)."""
    cfg = load_config()
    _path, text = _inf_text(cfg, args.inf)
    rewritten = altitude.rewrite_inf_altitude(text, args.altitude)
    out = Path(args.out)
    out.write_text(rewritten, encoding="utf-8")
    old = altitude.read_inf_altitude(text)
    print(f"INF altitude {old} -> {args.altitude}, written to {out}")
    print("Next: review the diff, then stage the submission with --inf "
          f"{out} (binaries are never modified after Microsoft signs — "
          "any further change means a new submission).")
    return 0


def cmd_stage(args: argparse.Namespace) -> int:
    cfg = load_config()
    staged = submission.stage_submission(
        cfg,
        build_dir=Path(args.build_dir),
        staging_dir=Path(args.staging_dir),
        inf_source=Path(args.inf) if args.inf else None,
    )
    print(staged.summary())
    manifest = submission.write_pre_signing_manifest(staged)
    print(f"pre-signing manifest: {manifest}")
    print("\nNext on the Windows signing host:")
    print(f"  1. MakeCab /f {staged.ddf_path}")
    print(f"  2. {staged.sign_command_path} (EV certificate required — owner action)")
    print("  3. Upload the signed CAB in Partner Center: Submit new hardware →")
    print(f"     product name '{cfg.partner_center.product_name}', leave both")
    print("     test-signing options unchecked, requested signatures: "
          f"{cfg.partner_center.requested_signatures}")
    return 0


def cmd_catalog(args: argparse.Namespace) -> int:
    cfg = load_config()
    _path, text = _inf_text(cfg, args.inf)
    plan = catalog_mod.plan_catalog_production(cfg, text, args.package_dir)
    print(plan.summary())
    print("\nNote: at the attestation gate Microsoft regenerates the catalog —")
    print("the submitted .cat is for company verification only. Sign it with")
    print("the test certificate only for the rung-1 test-VM passes.")
    return 0


def cmd_verify_post_signing(args: argparse.Namespace) -> int:
    cfg = load_config()
    staging_dir = Path(args.staging_dir)
    ddf = staging_dir / "sorynfs.ddf"
    if not ddf.is_file():
        print(f"error: {ddf} not found — run `stage` first", file=sys.stderr)
        return 2
    # Mirror the `stage` output layout (sys, pdb, cat, inf — pdb only when
    # the build produced one); verify_post_signing skips the catalog.
    driver = cfg.driver
    file_names = [driver.sys, driver.catalog, driver.inf.name]
    if (staging_dir / driver.name / driver.pdb).is_file():
        file_names.insert(1, driver.pdb)
    staged = submission.StagedSubmission(
        staging_dir=staging_dir,
        submission_dir=staging_dir / driver.name,
        ddf_path=ddf,
        cab_path=staging_dir / submission.cab_file_name(cfg),
        sign_command_path=staging_dir / "sign-submission.cmd",
        files=tuple(f"{driver.name}/{name}" for name in file_names),
    )
    violations = submission.verify_post_signing(cfg, staged, Path(args.signed_dir))
    if violations:
        print("POST-SIGNING INTEGRITY: FAILED")
        for v in violations:
            print(f"  - {v}")
        return 1
    print("POST-SIGNING INTEGRITY: OK — no binary modified after signing")
    return 0


def cmd_verify_runbook(_args: argparse.Namespace) -> int:
    cfg = load_config()
    _path, text = _inf_text(cfg, None)
    report = verify_runbooks(cfg, text)
    print(report.summary())
    if not report.ok:
        print(f"\nrunbook verification FAILED ({len(report.failures)})")
        return 1
    print(f"\nrunbook verification PASSED ({len(report.checks)} invariants)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="soryn-signing", description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("dry-run", help="run every certificate-free check (CI gate)")\
        .set_defaults(func=cmd_dry_run)
    sub.add_parser("altitude-request",
                   help="render the Microsoft altitude-request email")\
        .set_defaults(func=cmd_altitude_request)

    p = sub.add_parser("apply-altitude",
                       help="rewrite the INF altitude to the production value")
    p.add_argument("--altitude", required=True,
                   help="production altitude from Microsoft's allocation reply")
    p.add_argument("--inf", help="source INF (default: the repo INF)")
    p.add_argument("--out", required=True, help="output path for the rewritten INF")
    p.set_defaults(func=cmd_apply_altitude)

    p = sub.add_parser("stage", help="stage a submission from a driver build")
    p.add_argument("--build-dir", required=True,
                   help="directory holding sorynfs.sys/.pdb/.cat")
    p.add_argument("--staging-dir", required=True,
                   help="directory to create the submission in (must not exist)")
    p.add_argument("--inf", help="INF to submit (default: repo INF; pass the "
                   "apply-altitude output for the production submission)")
    p.set_defaults(func=cmd_stage)

    p = sub.add_parser("catalog", help="render the Inf2Cat catalog-production plan")
    p.add_argument("--package-dir", required=True,
                   help="driver package directory (holds INF + binaries)")
    p.add_argument("--inf", help="INF to read CatalogFile from (default: repo INF)")
    p.set_defaults(func=cmd_catalog)

    p = sub.add_parser("verify-post-signing",
                       help="check the signed package against pre-signing digests")
    p.add_argument("--staging-dir", required=True, help="the `stage` output dir")
    p.add_argument("--signed-dir", required=True,
                   help="directory with the Microsoft-signed files")
    p.set_defaults(func=cmd_verify_post_signing)

    sub.add_parser("verify-runbook",
                   help="verify docs/driver runbooks against the pipeline")\
        .set_defaults(func=cmd_verify_runbook)

    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except Exception as exc:  # typed pipeline errors get a clean message;
        # anything unexpected still exits non-zero with its type on record.
        label = type(exc).__name__
        print(f"error ({label}): {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
