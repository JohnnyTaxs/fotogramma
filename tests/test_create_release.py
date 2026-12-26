import io
import json
import os
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
import urllib.request
from urllib.request import ProxyHandler, build_opener

from deployment.check_versions import verdict, versions
from deployment.create_release import REQUIRED, main as create_release


def write_assets(directory):
    for name in REQUIRED:
        Path(directory, name).write_bytes(name.encode())


class ReleaseHandler(BaseHTTPRequestHandler):
    release = None
    assets = []
    next_asset_id = 1
    drafts = []

    def log_message(self, *_args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if self.path == "/api/v3/repos/JohnnyTax/fotogramma-desktop/releases":
            if self.release is not None:
                self.send_error(422, "Already exists")
                return
            payload = json.loads(body)
            upload_url = (
                f"http://127.0.0.1:{self.server.server_address[1]}"
                "/uploads/repos/JohnnyTax/fotogramma-desktop/releases/42/assets{?name,label}"
            )
            self.__class__.release = {
                "id": 42,
                "tag_name": payload["tag_name"],
                "body": payload.get("body", ""),
                "draft": payload["draft"],
                "html_url": "https://github.com/JohnnyTaxs/fotogramma/releases/tag/v1.0.0",
                "upload_url": upload_url,
                "assets": [],
            }
            self._json(201, self.release)
            return
        if self.path.startswith("/uploads/repos/JohnnyTax/fotogramma-desktop/releases/42/assets"):
            # Files are added while nobody can see the release.
            self.__class__.drafts.append(self.release["draft"])
        if self.path.startswith("/uploads/repos/JohnnyTax/fotogramma-desktop/releases/42/assets"):
            name = parse_qs(urlsplit(self.path).query)["name"][0]
            asset = {"id": self.next_asset_id, "name": name, "size": len(body)}
            self.__class__.next_asset_id += 1
            self.__class__.assets.append(asset)
            self._json(201, asset)
            return
        self.send_error(404)

    def do_GET(self):
        if self.path.startswith("/api/v3/repos/JohnnyTax/fotogramma-desktop/releases?"):
            found = [] if self.release is None else [{**self.release, "assets": self.assets}]
            self._json(200, found)
            return
        self.send_error(404)

    def do_PATCH(self):
        length = int(self.headers.get("Content-Length", "0"))
        payload = json.loads(self.rfile.read(length))
        if self.path == "/api/v3/repos/JohnnyTax/fotogramma-desktop/releases/42":
            self.__class__.release.update(payload)
            self._json(200, {**self.release, "assets": self.assets})
            return
        self.send_error(404)

    def do_DELETE(self):
        asset_id = int(self.path.rsplit("/", 1)[-1])
        self.__class__.assets = [asset for asset in self.assets if asset["id"] != asset_id]
        self.send_response(204)
        self.end_headers()

    def _json(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class CreateReleaseTests(unittest.TestCase):
    def setUp(self):
        ReleaseHandler.release = None
        ReleaseHandler.assets = []
        ReleaseHandler.next_asset_id = 1
        ReleaseHandler.drafts = []
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), ReleaseHandler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.previous_opener = urllib.request._opener
        urllib.request._opener = build_opener(ProxyHandler({}))

    def tearDown(self):
        urllib.request._opener = self.previous_opener
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def test_create_and_update_release_assets_without_logging_token(self):
        with tempfile.TemporaryDirectory() as directory:
            write_assets(directory)
            env = {
                "GITHUB_TOKEN": "secret-token",
                "GITHUB_API_URL": f"http://127.0.0.1:{self.port}/api/v3",
                "GITHUB_REPOSITORY": "JohnnyTax/fotogramma-desktop",
                "GITHUB_REF_NAME": "v1.0.0",
                "NO_PROXY": "127.0.0.1,localhost",
                "no_proxy": "127.0.0.1,localhost",
            }
            with patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", ["create_release.py", directory]):
                output = io.StringIO()
                with redirect_stdout(output):
                    create_release()
                    # A run that stopped before the end is done again.
                    ReleaseHandler.release["draft"] = True
                    create_release()
                    with self.assertRaises(SystemExit) as error:
                        create_release()
        self.assertIn("already published", str(error.exception))
        names = sorted(asset["name"] for asset in ReleaseHandler.assets)
        self.assertEqual(names, sorted([*REQUIRED, "SHA256SUMS.txt"]))
        first = ReleaseHandler.drafts[: len(names)]
        self.assertTrue(all(first), "every file is uploaded to a draft")
        self.assertFalse(ReleaseHandler.release["draft"], "published at the end")
        self.assertNotIn("secret-token", output.getvalue())
        self.assertEqual(ReleaseHandler.release["tag_name"], "v1.0.0")

    def test_a_release_with_a_missing_file_is_not_created(self):
        env = {
            "GITHUB_TOKEN": "secret-token",
            "GITHUB_API_URL": f"http://127.0.0.1:{self.port}/api/v3",
            "GITHUB_REPOSITORY": "JohnnyTax/fotogramma-desktop",
            "GITHUB_REF_NAME": "v1.0.0",
        }
        with tempfile.TemporaryDirectory() as directory:
            write_assets(directory)
            Path(directory, "Fotogramma-Windows-amd64.zip").unlink()
            with patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", ["x", directory]):
                with self.assertRaises(SystemExit) as error:
                    create_release()
        self.assertIn("Fotogramma-Windows-amd64.zip", str(error.exception))
        self.assertIsNone(ReleaseHandler.release)

    def test_a_pinned_version_is_reported_when_it_is_left_behind(self):
        names = ["ffmpeg-9.0.2.tar.xz", "ffmpeg-9.0.10.tar.xz", "ffmpeg-9.1.tar.xz", "other"]
        found = versions(names, r"ffmpeg-(\d+\.\d+(?:\.\d+)?)\.tar\.xz")
        self.assertEqual(found, ["9.0.2", "9.0.10", "9.1"])
        self.assertIn("9.0.10", verdict("9.0.2", found))
        self.assertIsNone(verdict("9.0.10", found))
        self.assertIn("2 newer", verdict("9.0.10", [*found, "9.2"]))

    def test_release_notes_are_created_and_updated(self):
        env = {
            "GITHUB_TOKEN": "secret-token",
            "GITHUB_API_URL": f"http://127.0.0.1:{self.port}/api/v3",
            "GITHUB_REPOSITORY": "JohnnyTax/fotogramma-desktop",
            "GITHUB_REF_NAME": "v1.0.0",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        }
        with tempfile.TemporaryDirectory() as notes_dir, tempfile.TemporaryDirectory() as directory:
            notes = Path(notes_dir, "v1.0.0.md")
            notes.write_text("# Note\n\nFirst body.", encoding="utf-8")
            write_assets(directory)
            with (
                patch.dict(os.environ, env, clear=True),
                patch.object(sys, "argv", ["create_release.py", directory]),
                patch("deployment.create_release.NOTES_DIR", Path(notes_dir)),
            ):
                create_release()
                self.assertEqual(ReleaseHandler.release["body"], "# Note\n\nFirst body.")
                notes.write_text("# Note\n\nUpdated body.", encoding="utf-8")
                ReleaseHandler.release["draft"] = True
                create_release()
        self.assertEqual(ReleaseHandler.release["body"], "# Note\n\nUpdated body.")


    def test_checksums_cover_every_asset_in_sha256sum_format(self):
        import hashlib
        from deployment.create_release import write_checksums

        with tempfile.TemporaryDirectory() as directory:
            zip_file = Path(directory, "Fotogramma-Linux-x86_64.zip")
            zip_file.write_bytes(b"linux")
            sums = write_checksums([zip_file], Path(directory))
            lines = sums.read_text(encoding="utf-8").splitlines()
        self.assertEqual(lines, [f"{hashlib.sha256(b'linux').hexdigest()}  Fotogramma-Linux-x86_64.zip"])


if __name__ == "__main__":
    unittest.main()
