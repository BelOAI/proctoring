"""Prevent a client, transfer daemon or SDK from drifting from its release."""
import base64
import json
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def toml(path):
    return tomllib.loads((ROOT / path).read_text(encoding="utf-8"))


def read_json(path):
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


class ReleaseVersions(unittest.TestCase):
    def test_candidate_versions(self):
        workspace = toml("Cargo.toml")["workspace"]
        version = workspace["package"]["version"]
        self.assertRegex(version, r"^\d+\.\d+\.\d+$")
        self.assertEqual(workspace["dependencies"]["proctoring-contracts"]["version"], version)
        self.assertEqual(read_json("desktop/src-tauri/tauri.conf.json")["version"], version)
        for root in ("desktop/src-tauri", "desktop/native/linux", "desktop/native/windows",
                     "services/platform-entitlements", "tools/live-view-qualifier"):
            self.assertEqual(toml(f"{root}/Cargo.toml")["package"]["version"], version, root)
        for root in ("desktop", "sdks/react-review", "sdks/typescript"):
            lock = read_json(f"{root}/package-lock.json")
            self.assertEqual(read_json(f"{root}/package.json")["version"], version, root)
            self.assertEqual(lock["packages"][""]["version"], version, root)
            self.assertEqual(lock["version"], version, root)
        self.assertEqual(toml("sdks/python/pyproject.toml")["project"]["version"], version)
        chart = (ROOT / "deploy/chart/Chart.yaml").read_text().splitlines()
        for key in ("version", "appVersion"):
            self.assertIn(f"{key}: {version}", chart)

    def test_download_examples_track_the_published_release(self):
        # Before a tag exists, users must still be able to install the examples.
        published = read_json("docs/.vitepress/release/compatibility.json")["version"]
        sums = (ROOT / "docs/.vitepress/release/SHA256SUMS").read_text().splitlines()
        hashes = {name.removeprefix("./"): digest for digest, name in
                  (line.split(maxsplit=1) for line in sums)}
        release = f"https://github.com/BelOAI/proctoring/releases/download/v{published}/"
        example = ROOT / "examples/docs/integrate"
        packages = read_json(example / "package-lock.json")["packages"]
        for suffix in ("review", "sdk"):
            name = f"@beloai/proctoring-{suffix}"
            file = f"beloai-proctoring-{suffix}-{published}.tgz"
            entry = packages[f"node_modules/{name}"]
            self.assertEqual(read_json(example / "package.json")["dependencies"][name], release + file)
            self.assertEqual(entry["resolved"], release + file)
            self.assertEqual(entry["version"], published)
            digest = base64.b64encode(bytes.fromhex(hashes[file])).decode()
            self.assertEqual(entry["integrity"], "sha256-" + digest)
        wheel = f"beloai_proctoring_sdk-{published}-py3-none-any.whl"
        self.assertIn(release + wheel + "#sha256=" + hashes[wheel], (example / "smoke.sh").read_text())
