#!/usr/bin/env python3
"""D7.2: workspace version check.

Asserts the release metadata stays coherent:

1. The root Cargo.toml [workspace.package] version is the release version
   (0.4.0 for this release) and is the first `version = "..."` line in the
   file — build-windows.yml reads the version with a first-match regex over
   Cargo.toml, so anything above [workspace.package] carrying a version key
   would silently ship the wrong number in the ZIP names and prerelease tag.
2. Every workspace member inherits the version (`version.workspace = true`)
   or matches it exactly, so per-crate alignment cannot drift.
3. CHANGELOG.md has a `## [x.y.z]` section for the release version.

Run: python3 ci/version_check.py [--version 0.4.0]
Exits non-zero with a typed message on the first incoherence found.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CARGO_TOML = ROOT / "Cargo.toml"
CHANGELOG = ROOT / "CHANGELOG.md"

# build-windows.yml reads the version with this same first-match shape
# (Select-String / grep -oP over Cargo.toml); keep them in lockstep.
VERSION_LINE = re.compile(r'^\s*version\s*=\s*"([^"]+)"', re.MULTILINE)
SECTION = re.compile(r"^##\s*\[?(\d+\.\d+\.\d+)\]?(?:\s*[—–-].*)?$", re.MULTILINE)


def fail(message: str) -> "tuple[bool, str]":
    return False, message


def check(release_version: str) -> "tuple[bool, str]":
    # 1. Root manifest: parseable, workspace version == release version,
    #    and the first version line in the raw file IS the workspace one
    #    (what build-windows.yml's first-match read picks up).
    raw = CARGO_TOML.read_text(encoding="utf-8")
    first_match = VERSION_LINE.search(raw)
    if first_match is None:
        return fail("Cargo.toml has no version line at all")
    first_version = first_match.group(1)
    if first_version != release_version:
        return fail(
            f"build-windows.yml reads the FIRST version line in Cargo.toml; "
            f"it picks up {first_version!r}, expected {release_version!r}. "
            f"Keep [workspace.package] the first version-bearing table."
        )

    manifest = tomllib.loads(raw)
    workspace_version = manifest.get("package", {}).get("version") or manifest.get(
        "workspace", {}
    ).get("package", {}).get("version")
    if workspace_version != release_version:
        return fail(
            f"workspace version is {workspace_version!r}, expected {release_version!r}"
        )

    # 2. Per-crate alignment: inherit or match.
    members = manifest.get("workspace", {}).get("members", [])
    misaligned = []
    for member in members:
        crate_toml = ROOT / member / "Cargo.toml"
        if not crate_toml.exists():
            return fail(f"workspace member {member!r} has no Cargo.toml")
        crate_raw = crate_toml.read_text(encoding="utf-8")
        crate_manifest = tomllib.loads(crate_raw)
        crate_version = crate_manifest.get("package", {}).get("version")
        # `version.workspace = true` parses as package.version = {workspace
        # = true} — a dict, not a literal version string.
        inherits = isinstance(crate_version, dict) and (
            crate_version.get("workspace") is True
        )
        if inherits:
            continue
        if crate_version != release_version:
            misaligned.append(f"{member}: {crate_version!r}")
    if misaligned:
        return fail(
            "crates not aligned with the workspace version "
            f"{release_version!r} (and not inheriting it): " + ", ".join(misaligned)
        )

    # 3. CHANGELOG section for the release version.
    if not CHANGELOG.exists():
        return fail("CHANGELOG.md is missing")
    changelog = CHANGELOG.read_text(encoding="utf-8")
    sections = set(SECTION.findall(changelog))
    if release_version not in sections:
        return fail(
            f"CHANGELOG.md has no '## [{release_version}]' section "
            f"(found: {sorted(sections) or 'none'})"
        )

    return True, (
        f"version {release_version}: workspace aligned, "
        f"{len(members)} members checked, CHANGELOG section present"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--version",
        default="0.4.0",
        help="expected release version (default: 0.4.0)",
    )
    args = parser.parse_args()

    ok, message = check(args.version)
    tag = "ok" if ok else "FAIL"
    print(f"version-check: {tag}: {message}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
