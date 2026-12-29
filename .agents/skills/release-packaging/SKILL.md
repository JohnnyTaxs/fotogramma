---
name: release-packaging
description: Fotogramma's packaging, minimal FFmpeg build, CI workflow and release rules. Load before touching deployment/, .github/workflows/, the size budget, code signing, or publishing a release.
---

# Packaging, CI and releases

The invariants in `AGENTS.md` still apply (onedir, size budget, verified updates). These are the details behind them.

## Minimal FFmpeg

Windows builds use `deployment/ffmpeg/build_minimal_windows.sh` inside MSYS2 UCRT64. Never substitute the full Homebrew/community FFmpeg archive: it breaks the size budget.

Every system builds x265 with `deployment/ffmpeg/build_x265.sh` (8-bit + 10-bit only). Versions and SHA-256 of both sources are only in `deployment/ffmpeg/versions.sh`: check the signature or digest before writing a new hash. zlib must stay on (compressed MKV subtitles). `build_x265.sh` changes x265 in two places, for videos narrower than 64 pixels on x86: `m_scratch` was too small (it crashed), and the assembly of `propagateCost` read past the end of its rows (below 8 blocks the C function does it now). Look at both again with every new x265, and raise `X265_PATCHES` in `versions.sh` with every change to them: a local build with other patches is then made again.

## Build and assets

- `deployment/ffmpeg/build_minimal.sh` and `build_minimal_windows.sh` define the only supported FFmpeg component list. Adding a codec or filter must be justified by a real app path and re-measured against the budget.
- `deployment/ffmpeg/collect_macos.py` rewrites install names to `@loader_path`, re-signs every Mach-O file, and verifies relocation.
- `deployment/ffmpeg/collect_linux.py` sets an `$ORIGIN/../lib` runpath with `patchelf`.
- macOS archives use `ditto -c -k --sequesterRsrc --keepParent`; `deployment/build_rust.py` extracts the ZIP again and runs `codesign --verify --deep --strict` before publishing.
- The macOS `Info.plist` embeds the version from `Cargo.toml`.
- Windows embeds the icon and version through `crates/app/build.rs` (`winresource`).

## CI/CD and releases

`.github/workflows/build-release.yml` runs on Linux, Windows, and macOS ARM:

- builds the minimal FFmpeg on each platform;
- runs clippy and `cargo test --workspace --locked` with those tools (`FOTOGRAMMA_REQUIRE_TOOLS=1`: no silent skip);
- packages with `deployment/build_rust.py`, which converts real clips with the packaged tools and enforces the size budget;
- on a `v*` tag, publishes through `deployment/create_release.py`: draft first, public only when every file is there.

A release always has the licences in each package (`deployment/licenses.py`) and `Fotogramma-media-sources.zip` next to them: FFmpeg and x265 are GPL. The tag must equal the version in `Cargo.toml`. `docs/CICD.md` lists what is pinned and who reports updates.

The minimal FFmpeg is cached on the hash of `deployment/ffmpeg/**`: change a script there and the next run rebuilds it. Third-party actions are pinned to a commit SHA (Dependabot updates them) and the workflow token is read-only except in the release job. A macOS job that is cancelled after 15-20 minutes without a runner name found no free machine: `gh run rerun <run> --failed` keeps the packages of the other systems. Do not add macOS Intel or Forgejo-specific runner configuration. Never print `GITHUB_TOKEN` or `FORGEJO_TOKEN`. Release tags follow SemVer (`v2.0.0`).
