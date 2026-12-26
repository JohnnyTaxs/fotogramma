"""Create or update a GitHub release and upload every ZIP and DMG via its API.

It also publishes ``SHA256SUMS.txt``: the self-updater refuses a download whose
SHA-256 is not listed there.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import sys
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
NOTES_DIR = ROOT / "docs" / "releases"
SUMS_NAME = "SHA256SUMS.txt"
# A release without one of these is not a release.
REQUIRED = (
    "Fotogramma-Darwin-arm64.zip",
    "Fotogramma-Darwin-arm64.dmg",
    "Fotogramma-Linux-x86_64.zip",
    "Fotogramma-Windows-amd64.zip",
    "Fotogramma-media-sources.zip",
)
CONTENT_TYPES = {
    ".zip": "application/zip",
    ".dmg": "application/x-apple-diskimage",
    ".txt": "text/plain",
}


def write_checksums(assets: list[Path], directory: Path) -> Path:
    """Write a ``sha256sum``-style file covering every asset."""
    lines = []
    for asset in sorted(assets):
        digest = hashlib.sha256(asset.read_bytes()).hexdigest()
        lines.append(f"{digest}  {asset.name}")
    sums = directory / SUMS_NAME
    sums.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return sums


def release_notes(tag: str) -> str:
    """Return the notes file for this tag, empty when none is published."""
    notes = NOTES_DIR / f"{tag}.md"
    if notes.is_file():
        return notes.read_text(encoding="utf-8").strip()
    return ""


class ReleaseClient:
    def __init__(self, api_url: str, repository: str, token: str) -> None:
        self.api_url = api_url.rstrip("/")
        self.repository = repository
        self.token = token

    def request(self, method: str, path: str, payload=None, content_type="application/json"):
        url = path if path.startswith("http") else f"{self.api_url}{path}"
        data = None if payload is None else payload
        if isinstance(payload, (dict, list)):
            data = json.dumps(payload).encode("utf-8")
        request = urllib.request.Request(url, data=data, method=method)
        request.add_header("Authorization", f"token {self.token}")
        request.add_header("Accept", "application/vnd.github+json")
        if data is not None:
            request.add_header("Content-Type", content_type)
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                body = response.read()
                return json.loads(body) if body else {}
        except urllib.error.HTTPError as error:
            details = error.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"GitHub API {method} {path}: HTTP {error.code}: {details}") from error

    def find_release(self, tag: str) -> dict | None:
        """The release of this tag, also when it is still a draft."""
        releases = self.request("GET", f"/repos/{self.repository}/releases?per_page=100")
        return next((item for item in releases if item.get("tag_name") == tag), None)

    def create_release(self, tag: str, body: str = "") -> dict:
        """Open the release as a draft: nobody sees it before its files are there."""
        path = f"/repos/{self.repository}/releases"
        release = self.find_release(tag)
        if release is None:
            payload = {"tag_name": tag, "name": f"Fotogramma {tag}", "draft": True, "prerelease": False}
            if body:
                payload["body"] = body
            else:
                payload["generate_release_notes"] = True
            return self.request("POST", path, payload)
        if not release.get("draft"):
            # People may be downloading it: its files are never swapped.
            raise SystemExit(f"{tag} is already published: make a new version")
        if body and release.get("body") != body:
            release = self.request("PATCH", f"{path}/{release['id']}", {"body": body})
        return release

    def publish(self, release: dict) -> dict:
        path = f"/repos/{self.repository}/releases/{release['id']}"
        return self.request("PATCH", path, {"draft": False, "make_latest": "true"})

    def delete_asset_if_present(self, release: dict, name: str) -> None:
        for asset in release.get("assets", []):
            if asset.get("name") == name:
                self.request("DELETE", f"/repos/{self.repository}/releases/assets/{asset['id']}")

    def upload_asset(self, release: dict, path: Path) -> None:
        self.delete_asset_if_present(release, path.name)
        query = urllib.parse.urlencode({"name": path.name})
        upload_url = release.get(
            "upload_url",
            f"{self.api_url}/repos/{self.repository}/releases/{release['id']}/assets",
        ).split("{", 1)[0]
        self.request(
            "POST",
            f"{upload_url}?{query}",
            path.read_bytes(),
            content_type=CONTENT_TYPES.get(path.suffix, "application/octet-stream"),
        )


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python deployment/create_release.py <asset-directory>")
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("FORGEJO_TOKEN")
    if not token:
        raise SystemExit("GITHUB_TOKEN or FORGEJO_TOKEN is missing")
    repository = os.environ.get("GITHUB_REPOSITORY")
    api_url = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    tag = os.environ.get("GITHUB_REF_NAME")
    if not repository or not tag:
        raise SystemExit("GITHUB_REPOSITORY and GITHUB_REF_NAME are required")

    directory = Path(sys.argv[1])
    assets = sorted([*directory.glob("*.zip"), *directory.glob("*.dmg")])
    missing = sorted(set(REQUIRED) - {asset.name for asset in assets})
    if missing:
        raise SystemExit(f"Missing files, nothing is published: {', '.join(missing)}")
    assets.append(write_checksums(assets, directory))
    client = ReleaseClient(api_url, repository, token)
    release = client.create_release(tag, release_notes(tag))
    for asset in assets:
        client.upload_asset(release, asset)
        print(f"Uploaded: {asset.name}")
    release = client.publish(release)
    print(f"Release published: {release.get('html_url', release.get('url', tag))}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
