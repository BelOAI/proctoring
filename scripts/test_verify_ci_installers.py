import hashlib
import json
import shutil
import tempfile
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
            self.assertEqual(len(verify(root, "release", SHA, RUN)), 7)
            manifest = root / "desktop-release-windows-nsis-x64" / "build.json"
            manifest.write_text(manifest.read_text().replace("ubuntu-24.04", "windows-latest"))
            with self.assertRaisesRegex(ValueError, "mismatched runner"):
                verify(root, "release", SHA, RUN)

    def test_test_identity_includes_both_macos_architectures(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.inventory(root, "test")
            artifacts = verify(root, "test", SHA, RUN)
            self.assertEqual(len(artifacts), 7)
            self.assertEqual(
                {artifact["artifact"] for artifact in artifacts if "macos-dmg" in artifact["artifact"]},
                {"desktop-test-macos-dmg-arm64", "desktop-test-macos-dmg-x64"},
            )
