"""Runbook verification for the attestation-signing pipeline (D4.3).

The task requires the pipeline to be verified against docs/driver. This
module reads the runbooks as data and checks that the pipeline and the
runbooks agree — so a doc edit that invalidates the pipeline (or a pipeline
change that orphans a runbook step) fails typed in CI instead of on the
signing host.

Checked invariants (all grounded in the runbooks as they exist today):

- ``signing-ladder.md`` names the attestation rung as the distribution
  gate, requires the EV certificate + Hardware Developer Program, and
  carries the never-modify-post-signing rule.
- ``rollback-runbook.md``'s service name matches the INF's `AddService`
  and the config's driver name; its INF references name the catalog.
- The INF in tree carries the documented placeholder altitude and a
  CatalogFile matching the config.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path

from config import REPO_ROOT, SigningConfig


class RunbookError(Exception):
    """Raised when the pipeline and the runbooks disagree."""


@dataclass(frozen=True)
class RunbookCheck:
    """One verified invariant."""

    name: str
    detail: str


@dataclass(frozen=True)
class RunbookReport:
    """Aggregated result of verifying the runbooks against the pipeline."""

    checks: list[RunbookCheck] = field(default_factory=list)
    failures: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.failures

    def summary(self) -> str:
        lines = [f"[ok] {c.name}: {c.detail}" for c in self.checks]
        lines += [f"[FAIL] {failure}" for failure in self.failures]
        return "\n".join(lines)


def _read(repo_relative: str) -> str:
    path = REPO_ROOT / repo_relative
    if not path.is_file():
        raise RunbookError(f"runbook not found: {repo_relative}")
    return path.read_text(encoding="utf-8")


def _check(
    report: RunbookReport, name: str, condition: bool, detail_ok: str, detail_bad: str
) -> None:
    if condition:
        report.checks.append(RunbookCheck(name=name, detail=detail_ok))
    else:
        report.failures.append(f"{name}: {detail_bad}")


def verify_runbooks(config: SigningConfig, inf_text: str) -> RunbookReport:
    """Verify every pipeline↔runbook invariant. Returns the report; raises
    RunbookError only when a runbook file itself is missing."""
    report = RunbookReport()

    ladder = _read("docs/driver/signing-ladder.md")
    rollback = _read("docs/driver/rollback-runbook.md")

    # --- signing-ladder.md -------------------------------------------------
    _check(
        report,
        "ladder: attestation is the distribution gate",
        "attestation signing" in ladder.lower()
        and "distribution gate" in ladder.lower(),
        "signing-ladder.md names attestation signing as the distribution gate",
        "attestation/distribution-gate language missing from signing-ladder.md",
    )
    _check(
        report,
        "ladder: never-modify-post-signing rule",
        "never modified" in ladder.lower() or "do not modify" in ladder.lower(),
        "signing-ladder.md carries the binaries-never-modified-post-signing rule",
        "post-signing immutability rule missing from signing-ladder.md",
    )
    _check(
        report,
        "ladder: EV certificate + hardware program named",
        "ev" in ladder.lower() and "hardware developer program" in ladder.lower(),
        "signing-ladder.md names the EV certificate and Hardware Developer "
        "Program prerequisites",
        "EV certificate / Hardware Developer Program prerequisites missing "
        "from signing-ladder.md",
    )

    # --- rollback-runbook.md -------------------------------------------------
    _check(
        report,
        "rollback: service name matches INF AddService",
        f"AddService  = {config.driver.name}" in inf_text
        and config.driver.name in rollback,
        f"rollback runbook and INF agree on the service name '{config.driver.name}'",
        f"service name '{config.driver.name}' disagrees between rollback "
        "runbook and INF",
    )
    _check(
        report,
        "rollback: names the catalog file",
        config.driver.catalog in rollback,
        f"rollback runbook references the catalog '{config.driver.catalog}'",
        f"rollback runbook does not mention '{config.driver.catalog}'",
    )

    # --- INF ↔ config -------------------------------------------------------
    _check(
        report,
        "INF: placeholder altitude present",
        config.altitude.placeholder in inf_text,
        f"INF carries the documented placeholder altitude "
        f"{config.altitude.placeholder}",
        f"INF no longer carries the placeholder altitude "
        f"{config.altitude.placeholder} — if the production altitude has "
        "been applied, update signing.toml [altitude] placeholder to match",
    )
    _check(
        report,
        "INF: CatalogFile matches config",
        bool(re.search(
            rf"^\s*CatalogFile\s*=\s*{re.escape(config.driver.catalog)}\s*$",
            inf_text,
            re.M,
        )),
        f"INF CatalogFile = {config.driver.catalog}, matching signing.toml",
        "INF CatalogFile does not match signing.toml [driver] catalog",
    )

    return report
