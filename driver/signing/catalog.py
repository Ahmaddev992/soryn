"""Catalog production for the attestation-signing pipeline (D4.3).

`sorynfs.cat` is produced by **Inf2Cat** on Windows from the driver
package directory (INF + binaries), then test-signed at rung 1 of the
signing ladder. At the attestation gate Microsoft **regenerates** the
catalog (the submitted one is used for company verification only), so the
pipeline's job is deterministic command emission plus structure checks —
Inf2Cat itself runs only on the Windows signing host.

Stdlib only; no command here is ever executed by the pipeline.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path

from config import SigningConfig

# Target OS list for a desktop x64-only driver (matches the INF's
# DefaultInstall.NT$ARCH$ sections and the CI build platform).
DEFAULT_OS_LIST = "10_X64"


class CatalogError(Exception):
    """Raised when catalog production cannot be scripted or verified."""


@dataclass(frozen=True)
class CatalogPlan:
    """Everything needed to produce sorynfs.cat on the Windows host."""

    inf2cat_command: str
    signtool_command: str
    package_dir: str
    catalog_name: str
    os_list: str

    def summary(self) -> str:
        return (
            f"catalog:     {self.catalog_name}\n"
            f"package dir: {self.package_dir}\n"
            f"os list:     {self.os_list}\n"
            f"Inf2Cat:     {self.inf2cat_command}\n"
            f"signtool:    {self.signtool_command}"
        )


def _inf_catalog_file(inf_text: str) -> str:
    """Read CatalogFile from the [Version] section — typed failure when
    absent or duplicated."""
    matches = re.findall(r"^\s*CatalogFile\s*=\s*(\S+)\s*$", inf_text, re.M)
    if len(matches) != 1:
        raise CatalogError(
            f"expected exactly one CatalogFile directive in the INF, "
            f"found {len(matches)}"
        )
    return matches[0]


def render_inf2cat_command(package_dir: str, os_list: str = DEFAULT_OS_LIST) -> str:
    """Render the Inf2Cat command that produces the catalog for the
    package directory. ``package_dir`` must not end in a backslash."""
    clean = package_dir.rstrip("\\").rstrip("/")
    return f'Inf2Cat /driver:"{clean}" /os:{os_list}'


def render_catalog_sign_command(catalog_path: str) -> str:
    """Render the rung-1 (test signing) signtool command for the catalog —
    the attestation flow never signs the catalog itself (Microsoft
    regenerates and signs it); this is for the test-VM passes only."""
    return f'signtool sign /v /fd SHA256 "{catalog_path}"'


def plan_catalog_production(
    config: SigningConfig, inf_text: str, package_dir: str
) -> CatalogPlan:
    """Build the catalog production plan from the INF's own declarations.

    Cross-checks the catalog name in the plan against the config so a
    drifted INF (renamed CatalogFile) fails typed here rather than at
    Inf2Cat on the signing host."""
    inf_catalog = _inf_catalog_file(inf_text)
    if inf_catalog != config.driver.catalog:
        raise CatalogError(
            f"INF CatalogFile is '{inf_catalog}' but signing.toml declares "
            f"'{config.driver.catalog}' — reconcile the two before production"
        )
    return CatalogPlan(
        inf2cat_command=render_inf2cat_command(package_dir),
        signtool_command=render_catalog_sign_command(
            str(Path(package_dir) / config.driver.catalog)
        ),
        package_dir=package_dir,
        catalog_name=config.driver.catalog,
        os_list=DEFAULT_OS_LIST,
    )
