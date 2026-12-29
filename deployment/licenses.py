"""Collect the licence texts that travel with every package.

The application is MIT, but a package also holds FFmpeg and x265 (GPL), two
fonts (OFL) and the Rust crates compiled into the program. Their licences ask
for the text, the notices and, for the GPL, the exact source: the sources are
published next to the packages by ``pack_sources``.
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
from pathlib import Path
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SOURCES_NAME = "Fotogramma-media-sources.zip"
NOTICE_PREFIXES = ("licen", "copying", "notice", "copyright", "unlicense")
README = """Fotogramma is released under the MIT licence (Fotogramma-LICENSE.txt).

This package also contains:

- FFmpeg, unmodified, built with --enable-gpl and libx265: GNU GPL version 2
  or later.
- x265, changed by build_x265.sh for very narrow videos (a buffer that was too
  small, and reads past the end of others): GNU GPL version 2 or later.
- The fonts Outfit and IBM Plex Mono: SIL Open Font License 1.1.
- Rust crates compiled into the programs: see Rust-crates.txt.
{extra}
Versions and build options: media-tools.txt. The exact source archives of
FFmpeg and x265 and the scripts that build them are in
{sources}, published with this version at
https://github.com/JohnnyTaxs/fotogramma/releases
"""
WINDOWS_EXTRA = """- Runtime libraries of the MinGW-w64 and GCC toolchain and zlib, from MSYS2:
  see the files named after them.
"""


def rust_notices(cargo: str = "cargo") -> str:
    """The licence of every crate linked into the programs on this system."""
    host = next(
        line.split()[1]
        for line in subprocess.run(
            ["rustc", "-vV"], check=True, capture_output=True, text=True
        ).stdout.splitlines()
        if line.startswith("host:")
    )
    metadata = json.loads(
        subprocess.run(
            [cargo, "metadata", "--format-version", "1", "--locked", "--filter-platform", host],
            cwd=ROOT,
            check=True,
            capture_output=True,
        ).stdout
    )
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    # Only what is linked: not the tools of the tests, nor of the build.
    linked: set[str] = set()
    queue = list(metadata["workspace_members"])
    while queue:
        current = queue.pop()
        if current in linked:
            continue
        linked.add(current)
        for dependency in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                queue.append(dependency["pkg"])

    texts: dict[str, list[str]] = {}
    index = []
    for identifier in sorted(linked, key=lambda item: packages[item]["name"]):
        package = packages[identifier]
        if package["source"] is None:
            continue
        name = f"{package['name']} {package['version']}"
        index.append(f"{name} · {package['license'] or 'see its text'} · {package['repository'] or ''}")
        folder = Path(package["manifest_path"]).parent
        for file in sorted(folder.iterdir()):
            if file.is_file() and file.name.lower().startswith(NOTICE_PREFIXES):
                text = file.read_text(encoding="utf-8", errors="replace").strip()
                texts.setdefault(text, []).append(name)
    if not index:
        raise RuntimeError("No Rust crate found: the notices would be empty")
    parts = ["Rust crates in this package\n", "\n".join(index)]
    for text, users in texts.items():
        parts.append(f"\n{'=' * 78}\n{', '.join(users)}\n{'=' * 78}\n\n{text}")
    return "\n".join(parts) + "\n"


def write_licenses(destination: Path, vendor: Path, windows: bool = False) -> None:
    """Write the ``licenses`` folder of a package."""
    collected = vendor / "licenses"
    required = ["FFmpeg-COPYING.GPLv2.txt", "x265-COPYING.txt"]
    if windows:
        required += ["gcc-COPYING3", "gcc-COPYING.RUNTIME", "libwinpthread-COPYING", "zlib-LICENSE"]
    for name in required:
        if not (collected / name).is_file():
            raise RuntimeError(f"Missing licence text: {collected / name}. Rebuild the media tools.")
    destination.mkdir(parents=True)
    for item in collected.iterdir():
        shutil.copyfile(item, destination / item.name)
    shutil.copyfile(ROOT / "LICENSE", destination / "Fotogramma-LICENSE.txt")
    for font in (ROOT / "static" / "fonts").glob("*-OFL.txt"):
        shutil.copyfile(font, destination / font.name)
    ffmpeg = vendor / "bin" / ("ffmpeg.exe" if windows else "ffmpeg")
    build = subprocess.run([str(ffmpeg), "-version"], check=True, capture_output=True, text=True)
    pinned = (ROOT / "deployment" / "ffmpeg" / "versions.sh").read_text(encoding="utf-8")
    x265 = re.search(r'^X265_VERSION="([^"]+)"$', pinned, re.MULTILINE).group(1)
    # Without the folder names of the machine that built it.
    options = re.sub(r"--prefix=\S+ ?", "", build.stdout)
    (destination / "media-tools.txt").write_text(f"x265 {x265}\n{options}", encoding="utf-8")
    (destination / "Rust-crates.txt").write_text(rust_notices(), encoding="utf-8")
    (destination / "README.txt").write_text(
        README.format(sources=SOURCES_NAME, extra=WINDOWS_EXTRA if windows else ""),
        encoding="utf-8",
    )


def pack_sources(vendor: Path, destination: Path) -> Path:
    """One archive with the sources of the media tools and their build scripts."""
    archives = sorted((vendor / "sources").iterdir())
    if len(archives) != 2:
        raise RuntimeError(f"Expected the FFmpeg and x265 archives in {vendor / 'sources'}")
    target = destination / SOURCES_NAME
    # The archives are compressed already.
    with zipfile.ZipFile(target, "w", zipfile.ZIP_STORED) as output:
        for archive in archives:
            output.write(archive, archive.name)
        for script in sorted((ROOT / "deployment" / "ffmpeg").iterdir()):
            if script.is_file():
                output.write(script, f"build/{script.name}")
    return target
