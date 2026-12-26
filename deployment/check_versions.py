"""Report whether a newer FFmpeg or x265 than the pinned one exists.

Dependabot does not know the two sources pinned in ``ffmpeg/versions.sh``. A
scheduled workflow runs this every month and fails, so GitHub writes to the
owner, when there is something to update: a fix in the branch in use, or a
branch that has been left two behind.
"""

from __future__ import annotations

import json
import re
import urllib.request
from pathlib import Path

VERSIONS = Path(__file__).resolve().parent / "ffmpeg" / "versions.sh"


def pinned(text: str, name: str) -> str:
    match = re.search(rf'^{name}_VERSION="([0-9.]+)"$', text, re.MULTILINE)
    if not match:
        raise RuntimeError(f"{name}_VERSION not found in {VERSIONS}")
    return match.group(1)


def number(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def versions(names: list[str], pattern: str) -> list[str]:
    found = {match.group(1) for name in names if (match := re.fullmatch(pattern, name))}
    if not found:
        raise RuntimeError(f"No version matches {pattern}")
    return sorted(found, key=number)


def verdict(current: str, available: list[str]) -> str | None:
    """Why the pinned version should change, or ``None``."""
    branch = number(current)[:2]
    fixes = [version for version in available if number(version)[:2] == branch]
    if fixes and number(fixes[-1]) > number(current):
        return f"{fixes[-1]} fixes the branch in use"
    newer = {number(version)[:2] for version in available if number(version)[:2] > branch}
    return f"{len(newer)} newer branches, up to {available[-1]}" if len(newer) >= 2 else None


def read(url: str) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "version-check"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def main() -> int:
    text = VERSIONS.read_text(encoding="utf-8")
    listing = read("https://ffmpeg.org/releases/").decode("utf-8", errors="replace")
    x265 = json.loads(read("https://api.github.com/repos/Multicorewareinc/x265/releases?per_page=50"))
    available = {
        "FFMPEG": versions(
            re.findall(r'href="([^"]+)"', listing), r"ffmpeg-(\d+\.\d+(?:\.\d+)?)\.tar\.xz"
        ),
        "X265": versions([release["tag_name"] for release in x265], r"v?(\d+\.\d+(?:\.\d+)?)"),
    }
    outdated = False
    for name, found in available.items():
        current = pinned(text, name)
        reason = verdict(current, found)
        outdated |= reason is not None
        print(f"{name}: pinned {current}, newest {found[-1]}. {reason or 'Nothing to do.'}")
    return int(outdated)


if __name__ == "__main__":
    raise SystemExit(main())
