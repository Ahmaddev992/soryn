"""Configuration for the SORYN attestation-signing pipeline (stage-4 D4.3).

Reads ``driver/signing/signing.toml`` and resolves the paths in it against
the repository root. Stdlib only: tomllib (3.11+), pathlib, dataclasses.
"""

from __future__ import annotations

import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

# Repo root = two levels above this file (driver/signing/config.py).
REPO_ROOT = Path(__file__).resolve().parents[2]

CONFIG_PATH = REPO_ROOT / "driver" / "signing" / "signing.toml"

# Send the rendered altitude-request email here (Microsoft's documented
# alias; the request process and required fields are in the runbook).
ALTITUDE_REQUEST_MAILTO = "fsfcomm@microsoft.com"


class ConfigError(Exception):
    """Raised when the signing config is missing or malformed."""


@dataclass(frozen=True)
class DriverPaths:
    """Driver identities. ``inf`` is a repo-root-relative path; the
    .sys/.pdb/.cat are bare file names (build outputs, compared by name)."""

    name: str
    inf: Path
    sys: str
    pdb: str
    catalog: str


@dataclass(frozen=True)
class AltitudeConfig:
    placeholder: str


@dataclass(frozen=True)
class AltitudeRequest:
    """Fields Microsoft's altitude-request email requires. All must be
    non-empty before the request can be rendered (they are validated in
    altitude.py, not here — an unfilled owner field is a state, not an
    error)."""

    company_name: str
    contact_email: str
    product_name: str
    product_url: str
    product_description: str
    filter_filename: str
    filter_type: str
    filter_start_type: str
    load_order_group: str
    requested_altitude: str
    additional_information: str

    def missing_fields(self) -> list[str]:
        """Names of fields Microsoft requires that are still empty."""
        required = (
            "company_name",
            "contact_email",
            "product_name",
            "product_url",
            "product_description",
            "filter_filename",
            "filter_type",
            "filter_start_type",
            "load_order_group",
            "requested_altitude",
            "additional_information",
        )
        return [
            field
            for field in required
            if not getattr(self, field).strip()
        ]


@dataclass(frozen=True)
class PartnerCenterConfig:
    product_name: str
    requested_signatures: str
    timestamp_server: str


@dataclass(frozen=True)
class SigningConfig:
    driver: DriverPaths
    altitude: AltitudeConfig
    altitude_request: AltitudeRequest
    partner_center: PartnerCenterConfig


def _section(data: dict[str, Any], name: str) -> dict[str, Any]:
    try:
        section = data[name]
    except KeyError as exc:
        raise ConfigError(f"signing.toml: missing section [{name}]") from exc
    if not isinstance(section, dict):
        raise ConfigError(f"signing.toml: section [{name}] is not a table")
    return section


def _required(section: dict[str, Any], name: str, where: str) -> Any:
    try:
        return section[name]
    except KeyError as exc:
        raise ConfigError(f"signing.toml: [{where}] is missing '{name}'") from exc


def load_config(path: Path | None = None) -> SigningConfig:
    """Parse and validate signing.toml into typed sections."""
    config_path = path or CONFIG_PATH
    try:
        data = tomllib.loads(config_path.read_text(encoding="utf-8"))
    except FileNotFoundError as exc:
        raise ConfigError(f"signing config not found: {config_path}") from exc
    except tomllib.TOMLDecodeError as exc:
        raise ConfigError(f"signing.toml is not valid TOML: {exc}") from exc

    driver_sec = _section(data, "driver")
    altitude_sec = _section(data, "altitude")
    request_sec = _section(data, "altitude_request")
    pc_sec = _section(data, "partner_center")

    driver = DriverPaths(
        name=str(_required(driver_sec, "name", "driver")),
        inf=Path(str(_required(driver_sec, "inf", "driver"))),
        sys=str(_required(driver_sec, "sys", "driver")),
        pdb=str(_required(driver_sec, "pdb", "driver")),
        catalog=str(_required(driver_sec, "catalog", "driver")),
    )
    altitude = AltitudeConfig(
        placeholder=str(_required(altitude_sec, "placeholder", "altitude")),
    )
    request = AltitudeRequest(
        company_name=str(_required(request_sec, "company_name", "altitude_request")),
        contact_email=str(_required(request_sec, "contact_email", "altitude_request")),
        product_name=str(_required(request_sec, "product_name", "altitude_request")),
        product_url=str(_required(request_sec, "product_url", "altitude_request")),
        product_description=str(
            _required(request_sec, "product_description", "altitude_request")
        ),
        filter_filename=str(
            _required(request_sec, "filter_filename", "altitude_request")
        ),
        filter_type=str(_required(request_sec, "filter_type", "altitude_request")),
        filter_start_type=str(
            _required(request_sec, "filter_start_type", "altitude_request")
        ),
        load_order_group=str(
            _required(request_sec, "load_order_group", "altitude_request")
        ),
        requested_altitude=str(
            _required(request_sec, "requested_altitude", "altitude_request")
        ),
        additional_information=str(
            _required(request_sec, "additional_information", "altitude_request")
        ),
    )
    partner_center = PartnerCenterConfig(
        product_name=str(_required(pc_sec, "product_name", "partner_center")),
        requested_signatures=str(
            _required(pc_sec, "requested_signatures", "partner_center")
        ),
        timestamp_server=str(_required(pc_sec, "timestamp_server", "partner_center")),
    )
    return SigningConfig(
        driver=driver,
        altitude=altitude,
        altitude_request=request,
        partner_center=partner_center,
    )
