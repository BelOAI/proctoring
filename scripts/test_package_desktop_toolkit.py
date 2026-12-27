import hashlib
import importlib.util
import json
import subprocess
import tarfile
import tempfile
import tomllib
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("package-desktop-toolkit.py")
SPEC = importlib.util.spec_from_file_location("package_desktop_toolkit", SCRIPT)
PACKAGER = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(PACKAGER)
package_desktop_toolkit = PACKAGER.package_desktop_toolkit


COMMIT = "0123456789abcdef0123456789abcdef01234567"


class DesktopToolkitPackageTests(unittest.TestCase):
    def package(self, directory: Path, version: str = "0.1.1") -> Path:
        return package_desktop_toolkit(version, COMMIT, directory)

    def test_bundle_is_deterministic_and_contains_all_build_sources(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            first = self.package(root / "first")
            second = self.package(root / "second")
            self.assertEqual(first.read_bytes(), second.read_bytes())
            with tarfile.open(first, "r:gz") as archive:
                names = set(archive.getnames())
                self.assertTrue(
                    {
                        "proctoring-desktop-toolkit/desktop/src-tauri/src/lib.rs",
                        "proctoring-desktop-toolkit/scripts/repack.py",
                        "proctoring-desktop-toolkit/deploy/linux/proctoring-transfer.service",
                        "proctoring-desktop-toolkit/deploy/linux/transfer.env.example",
                        "proctoring-desktop-toolkit/deploy/linux/README.md",
                        "proctoring-desktop-toolkit/desktop/src-tauri/installation/installation.schema.json",
                        "proctoring-desktop-toolkit/docs/record/repack.md",
                        "proctoring-desktop-toolkit/desktop/native/macos/Sources/ProctoringMacCapture/CaptureFFI.swift",
                        "proctoring-desktop-toolkit/desktop/native/windows/src/lib.rs",
                        "proctoring-desktop-toolkit/desktop/native/linux/src/lib.rs",
                        "proctoring-desktop-toolkit/desktop/src/engine.ts",
                        "proctoring-desktop-toolkit/crates/client-core/src/lib.rs",
                        "proctoring-desktop-toolkit/crates/contracts/src/lib.rs",
                        "proctoring-desktop-toolkit/crates/analysis-runtime/src/lib.rs",
                        "proctoring-desktop-toolkit/desktop-toolkit.json",
                    }
                    <= names
                )
                self.assertFalse(any("/target/" in name for name in names))
                self.assertFalse(any("/node_modules/" in name for name in names))
                manifest = json.load(archive.extractfile("proctoring-desktop-toolkit/desktop-toolkit.json"))
                self.assertEqual(manifest["toolkit_version"], "0.1.1")
                self.assertEqual(manifest["source_commit"], COMMIT)
                self.assertEqual(manifest["desktop"]["tauri_version"], "0.1.1")
                self.assertEqual(manifest["desktop"]["frontend_version"], "0.1.1")
                self.assertEqual(manifest["desktop"]["artifact_kind"], "source-only")
                self.assertEqual(manifest["analysis_assets"]["status"], "not-bundled")
                self.assertEqual(manifest["analysis_assets"]["runtime_files"], [])
                self.assertEqual(manifest["analysis_assets"]["model_files"], [])
                self.assertIn("unavailable", manifest["analysis_assets"]["capability"])
                self.assertTrue(all(item["version"] == "0.1.1" for item in manifest["included_crates"]))
                for item in manifest["files"]:
                    content = archive.extractfile(f"proctoring-desktop-toolkit/{item['path']}").read()
                    self.assertEqual(hashlib.sha256(content).hexdigest(), item["sha256"], item["path"])

    def test_extracted_cargo_package_resolves_relative_toolkit_sources(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            artifact = self.package(Path(temporary) / "output")
            extract = Path(temporary) / "extract"
            extract.mkdir()
            with tarfile.open(artifact, "r:gz") as archive:
                archive.extractall(extract, filter="data")
            bundle = extract / "proctoring-desktop-toolkit"
            subprocess.run(
                ["python3", str(bundle / "scripts/verify_desktop_toolkit.py"), str(bundle)],
                check=True,
                capture_output=True,
                text=True,
            )
            result = subprocess.run(
                [
                    "cargo",
                    "metadata",
                    "--locked",
                    "--no-deps",
                    "--format-version",
                    "1",
                    "--manifest-path",
                    str(bundle / "desktop/src-tauri/Cargo.toml"),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            metadata = json.loads(result.stdout)
            package = next(item for item in metadata["packages"] if item["name"] == "proctoring-desktop")
            self.assertEqual(package["version"], "0.1.1")
            dependencies = {item["name"]: item for item in package["dependencies"]}
            for name in (
                "proctoring-client-core",
                "proctoring-contracts",
                "proctoring-analysis-runtime",
            ):
                self.assertTrue(Path(dependencies[name]["path"]).is_dir(), name)
            config = json.loads((bundle / "desktop/src-tauri/tauri.conf.json").read_text())
            self.assertEqual(config["version"], "0.1.1")
            package_json = json.loads((bundle / "desktop/package.json").read_text())
            package_lock = json.loads((bundle / "desktop/package-lock.json").read_text())
            self.assertEqual(package_json["version"], "0.1.1")
            self.assertEqual(package_lock["version"], "0.1.1")
            self.assertEqual(package_lock["packages"][""]["version"], "0.1.1")
            root_manifest = tomllib.loads((bundle / "Cargo.toml").read_text())
            self.assertEqual(root_manifest["workspace"]["package"]["version"], "0.1.1")
            for crate_path, expected_name in (
                ("crates/contracts/Cargo.toml", "proctoring-contracts"),
                ("crates/client-core/Cargo.toml", "proctoring-client-core"),
                ("crates/analysis-runtime/Cargo.toml", "proctoring-analysis-runtime"),
                ("desktop/native/linux/Cargo.toml", "proctoring-linux-capture"),
                ("desktop/native/windows/Cargo.toml", "proctoring-windows-capture"),
            ):
                crate = tomllib.loads((bundle / crate_path).read_text())
                self.assertEqual(crate["package"]["name"], expected_name)
                version = crate["package"].get("version", root_manifest["workspace"]["package"]["version"])
                if version is True or version == {"workspace": True}:
                    version = root_manifest["workspace"]["package"]["version"]
                self.assertEqual(version, "0.1.1")
            (bundle / "desktop/src/engine.ts").write_text("tampered", encoding="utf-8")
            verification = subprocess.run(
                ["python3", str(bundle / "scripts/verify_desktop_toolkit.py"), str(bundle)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(verification.returncode, 0)
            self.assertIn("SHA-256 mismatch", verification.stderr)

    def test_verifier_rejects_undeclared_or_overstated_analysis_assets(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            artifact = self.package(Path(temporary) / "output")
            extract = Path(temporary) / "extract"
            extract.mkdir()
            with tarfile.open(artifact, "r:gz") as archive:
                archive.extractall(extract, filter="data")
            bundle = extract / "proctoring-desktop-toolkit"
            manifest_path = bundle / "desktop-toolkit.json"
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

            del manifest["analysis_assets"]
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            result = subprocess.run(
                ["python3", str(bundle / "scripts/verify_desktop_toolkit.py"), str(bundle)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("must declare analysis_assets", result.stderr)

            manifest["analysis_assets"] = {
                "status": "bundled",
                "runtime_files": [{"path": "README.md", "kind": "runtime-binary"}],
                "model_files": [{"path": "README.md", "kind": "model"}],
                "capability": "model-backed analysis available",
            }
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            result = subprocess.run(
                ["python3", str(bundle / "scripts/verify_desktop_toolkit.py"), str(bundle)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("must be under analysis-assets/runtime/", result.stderr)

    def test_verifier_accepts_bundled_native_runtime_and_model_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            artifact = self.package(Path(temporary) / "output")
            extract = Path(temporary) / "extract"
            extract.mkdir()
            with tarfile.open(artifact, "r:gz") as archive:
                archive.extractall(extract, filter="data")
            bundle = extract / "proctoring-desktop-toolkit"
            runtime_path = "analysis-assets/runtime/libanalysis.so"
            model_path = "analysis-assets/models/detector.onnx"
            runtime_content = b"\x7fELF synthetic native library fixture"
            model_content = b"synthetic ONNX model fixture"
            for relative, content in ((runtime_path, runtime_content), (model_path, model_content)):
                path = bundle / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)

            manifest_path = bundle / "desktop-toolkit.json"
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            manifest["files"].extend(
                [
                    {"path": runtime_path, "sha256": hashlib.sha256(runtime_content).hexdigest()},
                    {"path": model_path, "sha256": hashlib.sha256(model_content).hexdigest()},
                ]
            )
            manifest["analysis_assets"] = {
                "status": "bundled",
                "runtime_files": [{"path": runtime_path, "kind": "runtime-binary"}],
                "model_files": [{"path": model_path, "kind": "model"}],
                "capability": "The declared detector runtime and model assets are bundled.",
            }
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")

            result = subprocess.run(
                ["python3", str(bundle / "scripts/verify_desktop_toolkit.py"), str(bundle)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_invalid_version_and_commit(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(ValueError):
                package_desktop_toolkit("latest", COMMIT, Path(temporary))
            with self.assertRaises(ValueError):
                package_desktop_toolkit("0.1.1", "not-a-commit", Path(temporary))


if __name__ == "__main__":
    unittest.main()
