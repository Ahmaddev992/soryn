#!/usr/bin/env python3
"""Docs link check (D7.1): every relative link in a tracked markdown file
must resolve to a tracked file, and a fragment must resolve to a heading
in its target document. Absolute URLs (http/https/mailto) are skipped —
the point is catching drifted paths between docs, not the availability
of external pages. Run from the repo root; exits non-zero listing every
broken link."""

import re
import subprocess
import sys
from pathlib import Path

INLINE_LINK = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
REFERENCE_LINK = re.compile(r"^\s*\[[^\]]+\]:\s*(\S+)\s*$", re.MULTILINE)
HEADING = re.compile(r"#{1,6}\s+(.*)")


def github_slug(text: str) -> str:
    slug = text.strip().lower()
    slug = re.sub(r"[^\w\- ]", "", slug)
    return slug.replace(" ", "-")


def tracked_markdown() -> list[Path]:
    out = subprocess.run(
        ["git", "ls-files", "*.md"],
        capture_output=True, text=True, check=True,
    )
    return [Path(line) for line in out.stdout.splitlines()]


def headings(text: str) -> set[str]:
    return {github_slug(m.group(1)) for m in HEADING.finditer(text)}


def main() -> int:
    files = tracked_markdown()
    heading_cache: dict[Path, set[str]] = {}

    def headings_of(path: Path) -> set[str]:
        if path not in heading_cache:
            heading_cache[path] = headings(path.read_text(encoding="utf-8"))
        return heading_cache[path]

    broken: list[str] = []
    for md in files:
        text = md.read_text(encoding="utf-8")
        targets = INLINE_LINK.findall(text) + REFERENCE_LINK.findall(text)
        for raw in targets:
            # Strip an optional fragment; keep it for the anchor check.
            path_part, _, fragment = raw.partition("#")
            if "://" in path_part or path_part.startswith("mailto:"):
                continue
            if raw.startswith("#"):
                # Same-document anchor.
                if fragment not in headings_of(md):
                    broken.append(f"{md}: unresolvable anchor {raw}")
                continue
            target = md.parent / path_part
            if not target.exists():
                broken.append(f"{md}: broken link {raw} (no such file)")
                continue
            if fragment and target.suffix == ".md":
                if fragment not in headings_of(target):
                    broken.append(f"{md}: unresolvable anchor {raw}")

    if broken:
        for line in sorted(broken):
            print(line)
        print(f"docs link check: {len(broken)} broken link(s)", file=sys.stderr)
        return 1
    print(f"docs link check: ok ({len(files)} markdown files)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
