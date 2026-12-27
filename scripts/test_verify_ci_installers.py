import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

from verify_ci_installers import MATRIX, verify

SHA = "a" * 40
RUN = "https://github.com/BelOAI/proctoring/actions/runs/42"


class VerifyInstallerInventory(unittest.TestCase):
    def inventory(self, root: Path, identity: str, *, omit: str = "") -> None:
        for target, (runner, package_format, extension) in MATRIX.items():
            if target == omit:
                continue
            package = root / f"desktop-{identity}-{target}"
            package.mkdir()
            filename = f"proctoring{extension}"
            data = target.encode()
            digest = hashlib.sha256(data).hexdigest()
            (package / filename).write_bytes(data)
            (package / "SHA256SUMS").write_text(f"{digest}  {filename}\n")
            (package / "build.json").write_text(json.dumps({
                "schema_version": 1,
                "build_type": identity,
                "source_sha": SHA,
                "workflow_run_url": RUN,
                "format": package_format,
                "application_identifier": (
                    "com.beloai.proctoring.ci" if identity == "test" else "by.beloai.proctoring"
                ),
                "signed": False,
                "updater_artifacts": False,
                "runner": runner,
                "file": filename,
                "sha256": digest,
            }))

    def test_release_requires_both_macos_architectures(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.inventory(root, "release", omit="macos-dmg-arm64")
            with self.assertRaisesRegex(ValueError, "missing installer.*macos-dmg-arm64"):
                verify(root, "release", SHA, RUN)
            for path in root.iterdir():
                shutil.rmtree(path)
            self.inventory(root, "release", omit="macos-dmg-x64")
            with self.assertRaisesRegex(ValueError, "missing installer.*macos-dmg-x64"):
                verify(root, "release", SHA, RUN)

    def test_checks_release_build_provenance(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.inventory(root, "release")
            self.assertEqual(len(verify(root, "release", SHA, RUN)), 8)
            manifest = root / "desktop-release-windows-nsis-x64" / "build.json"
            manifest.write_text(manifest.read_text().replace("ubuntu-24.04", "windows-latest"))
            with self.assertRaisesRegex(ValueError, "mismatched runner"):
                verify(root, "release", SHA, RUN)

    def test_inconsistent_version_architecture_or_signing_metadata_is_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.inventory(root, "test")
            for path in root.glob("*/build.json"):
                data = json.loads(path.read_text())
                path.write_text(json.dumps(dict(data, version="0.1.7")))
            verify(root, "test", SHA, RUN, "0.1.7")
            mac = root / "desktop-test-macos-dmg-x64/build.json"
            data = json.loads(mac.read_text())
            for key, value in (("architecture", "arm64"), ("version", "0.1.6"), ("signed", 0)):
                mac.write_text(json.dumps({**data, key: value}))
                with self.subTest(key=key), self.assertRaisesRegex(ValueError, "mismatched " + key):
                    verify(root, "test", SHA, RUN, "0.1.7")

    def test_test_identity_includes_both_macos_architectures(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.inventory(root, "test")
            artifacts = verify(root, "test", SHA, RUN)
            self.assertEqual(len(artifacts), 8)
            self.assertEqual(
                {artifact["artifact"] for artifact in artifacts if "macos-dmg" in artifact["artifact"]},
                {"desktop-test-macos-dmg-arm64", "desktop-test-macos-dmg-x64"},
            )

    def test_publisher_accepts_original_metadata_without_architecture(self) -> None:
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text()
        step = workflow.split("      - name: Attach desktop installers to the release bundle\n", 1)[1]
        assembly = textwrap.dedent(step.split("          python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            installers = root / "installers"
            installers.mkdir()
            self.inventory(installers, "release")
            for path in installers.glob("*/build.json"):
                metadata = json.loads(path.read_text())
                metadata["version"] = "0.1.5"
                self.assertNotIn("architecture", metadata)
                path.write_text(json.dumps(metadata))
            runner = root / "runner"
            runner.mkdir()
            (runner / "release-installers.json").write_text(json.dumps({
                "installers": verify(installers, "release", SHA, RUN),
            }))
            (root / "dist").mkdir()
            subprocess.run([sys.executable, "-c", assembly], cwd=root, check=True,
                           env={**os.environ, "INSTALLERS_DIR": str(installers),
                                "RUNNER_TEMP": str(runner), "VERSION": "0.1.5"})
            packages = json.loads((root / "dist/desktop-installers.json").read_text())
            self.assertEqual(len(packages), 8)
            for package in packages:
                expected = "arm64" if package["runner"] == "macos-15" else "x86_64"
                self.assertEqual(package["architecture"], expected)
                self.assertEqual(package["source_sha"], SHA)
                self.assertEqual(package["version"], "0.1.5")
                self.assertEqual(hashlib.sha256((root / "dist" / package["file"]).read_bytes()).hexdigest(),
                                 package["sha256"])
                original = installers / package["artifact"] / "build.json"
                attached = root / "dist" / f"build-{package['artifact']}.json"
                self.assertEqual(original.read_bytes(), attached.read_bytes())
