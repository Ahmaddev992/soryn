"""INF altitude flow for the SORYN attestation-signing pipeline (D4.3).

Microsoft allocates production minifilter altitudes by request (email to
fsfcomm@microsoft.com, all fields required, ~30 business days). The INF in
tree carries the development/test placeholder ``389999``; the pipeline
carries the request email template, validates it against Microsoft's
required-field list, and rewrites the INF altitude when the owner receives
the allocation.

All pure functions — the CLI and CI dry-run exercise them without touching
a real INF outside the caller-provided paths.
"""

from __future__ import annotations

import re
from dataclasses import dataclass

from config import (
    ALTITUDE_REQUEST_MAILTO,
    AltitudeRequest,
)

# The altitude directive in sorynfs.inf: a quoted value on the
# sorynfs.Altitude string.
_ALTITUDE_LINE = re.compile(
    r'^(?P<prefix>\s*sorynfs\.Altitude\s*=\s*)"(?P<value>[^"]*)"', re.M
)


class AltitudeError(Exception):
    """Raised for altitude-flow failures: unfilled request fields, a
    malformed INF, or an invalid production altitude."""


def render_altitude_request(
    request: AltitudeRequest, mailto: str = ALTITUDE_REQUEST_MAILTO
) -> str:
    """Render the altitude-request email body in Microsoft's documented
    format (their example uses this exact field set and order).

    Raises AltitudeError if any required field is empty — the request is
    refused rather than sent incomplete (Microsoft: missing information
    delays the assignment).
    """
    missing = request.missing_fields()
    if missing:
        raise AltitudeError(
            "altitude request is incomplete — Microsoft requires every field; "
            f"fill these in signing.toml [altitude_request] first: {', '.join(missing)}"
        )
    lines = [
        "Hi,",
        "",
        f"Below is the request information to assign an altitude for our "
        f"{request.product_name} file system minifilter.",
        "",
        f"Company name: {request.company_name}",
        f"Contact e-mail: {request.contact_email}",
        f"Product name: {request.product_name}",
        f"Product URL: {request.product_url}",
        f"Product/Filter Description: {request.product_description}",
        f"Filter filename: {request.filter_filename}",
        f"Filter type: {request.filter_type}",
        f"Filter start-type: {request.filter_start_type}",
        f"Requested filter load order group: {request.load_order_group}",
        f"Requested altitude: {request.requested_altitude}",
        f"Additional information: {request.additional_information}",
        "",
        "Thanks,",
        "SORYN",
    ]
    return "\n".join(lines)


def render_altitude_request_mailto(
    request: AltitudeRequest, mailto: str = ALTITUDE_REQUEST_MAILTO
) -> str:
    """Render the request as a mailto: URL with subject and body prefilled
    (the owner copies it into their mail client)."""
    from urllib.parse import quote

    body = render_altitude_request(request, mailto)
    return (
        f"mailto:{mailto}?subject="
        + quote("Filter altitude request")
        + "&body="
        + quote(body)
    )


@dataclass(frozen=True)
class AltitudeRewrite:
    """Result of a production-altitude INF rewrite."""

    old_altitude: str
    new_altitude: str
    updated_lines: int


def validate_production_altitude(altitude: str) -> None:
    """Reject altitudes Microsoft would not assign.

    Minifilter altitudes are numeric strings; production allocations land
    in the 260000–399999 range for FSFilter groups. The placeholder lives
    in that range too — the caller distinguishes by source, not format.
    """
    if not re.fullmatch(r"\d{6}", altitude):
        raise AltitudeError(
            f"production altitude '{altitude}' must be a 6-digit number"
        )
    value = int(altitude)
    if not (260000 <= value <= 399999):
        raise AltitudeError(
            f"production altitude '{altitude}' is outside the FSFilter range "
            "260000–399999"
        )


def rewrite_inf_altitude(inf_text: str, production_altitude: str) -> str:
    """Replace the placeholder altitude in INF text with the production one.

    Pure function on INF text: only the ``sorynfs.Altitude`` line changes;
    comments and every other directive are preserved byte-for-byte so the
    diff the owner reviews is exactly one line. Raises AltitudeError when
    the altitude directive is absent or appears more than once (a malformed
    INF must fail typed, not silently no-op).
    """
    validate_production_altitude(production_altitude)
    matches = list(_ALTITUDE_LINE.finditer(inf_text))
    if not matches:
        raise AltitudeError(
            "INF has no sorynfs.Altitude directive — refusing to edit"
        )
    if len(matches) > 1:
        raise AltitudeError(
            f"INF has {len(matches)} sorynfs.Altitude directives — refusing to edit"
        )
    return _ALTITUDE_LINE.sub(
        lambda m: f'{m.group(1)}"{production_altitude}"', inf_text, count=1
    )


def read_inf_altitude(inf_text: str) -> str:
    """Return the altitude currently in the INF text. Typed failure when
    the directive is missing or duplicated."""
    matches = _ALTITUDE_LINE.findall(inf_text)
    if len(matches) != 1:
        raise AltitudeError(
            f"expected exactly one sorynfs.Altitude directive, found {len(matches)}"
        )
    return matches[0][1]
