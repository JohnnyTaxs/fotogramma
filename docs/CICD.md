# CI/CD with GitHub Actions

The workflow `.github/workflows/build-release.yml` runs on every push to `main`, pull request, `v*` tag, and manual dispatch.

## Platforms

| Job | Runner | Output |
| --- | --- | --- |
| Linux | `ubuntu-24.04` | `Fotogramma-Linux-x86_64.zip`, `Fotogramma-media-sources.zip` |
| Windows | `windows-2025` (MSYS2 UCRT64 for FFmpeg) | `Fotogramma-Windows-amd64.zip` |
| macOS ARM | `macos-15` | `Fotogramma-Darwin-arm64.zip`, `Fotogramma-Darwin-arm64.dmg` |

**macOS Intel is intentionally excluded.** Releases are never cross-compiled: each job builds and packages on its own operating system. The Linux runner decides the oldest glibc that works (2.39), so it is a fixed version, not `latest`.

## What is pinned

- Actions: commit SHA. Python packages (`deployment/requirements-dmg.txt`): version and hash. Crates: `Cargo.lock`. Dependabot proposes updates for all three.
- Rust: `RUST_VERSION` in the workflow, changed by hand.
- FFmpeg and x265: version and SHA-256 in `deployment/ffmpeg/versions.sh`. `.github/workflows/versions.yml` runs `deployment/check_versions.py` every month and fails when the branch in use has a fix, or is two branches behind.
- MSYS2 packages follow the distribution: only the build tools and zlib come from there.

## Steps per build job

1. Rust, the platform's build dependencies, and the caches.
2. `build_minimal.sh` or `build_minimal_windows.sh`: x265 and FFmpeg from the verified sources, into `deployment/vendor/rust/<System>-<arch>/`. Cached on the hash of `deployment/ffmpeg/**`.
3. `cargo clippy --workspace --all-targets --locked -- -D warnings` on every system; `cargo fmt --check` and the uploader's tests on Linux.
4. `cargo test --workspace --locked --no-fail-fast` with the tools just built. `FOTOGRAMMA_REQUIRE_TOOLS=1` makes a missing tool a failure.
5. `deployment/build_rust.py`: release build, package, licences, a scan with a clean `PATH`, the conversion tests again with the tools inside the package, and the 45 MB / 18 MB size budget. On macOS also the signature and the `.dmg`.
6. Upload of the packages, kept 3 days.

## Release

The tag must equal the version in `Cargo.toml`, or the build fails: the app compares the two, and a mismatch would offer the same update for ever.

On a `v*` tag the `release` job downloads every package and calls `deployment/create_release.py`. The script:

- refuses to start when a package or the sources archive is missing;
- opens the release as a draft, with the notes in `docs/releases/<tag>.md` when present;
- uploads the files and `SHA256SUMS.txt`: the in-app updater refuses a package that is not listed there;
- publishes the release only when everything is there, and refuses to touch one that is already public;
- deletes an asset with the same name before uploading, so running a tag again does not duplicate files.

Never print `GITHUB_TOKEN` or `FORGEJO_TOKEN`.

## Local equivalents

```bash
# Tests
cargo test --workspace --locked

# Minimal FFmpeg + package (macOS/Linux)
deployment/ffmpeg/build_minimal.sh
python3 deployment/build_rust.py

# Release upload
python3 deployment/create_release.py path/to/zips
```
