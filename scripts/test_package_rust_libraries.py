import hashlib
import importlib.util
import json
from pathlib import Path
import tarfile
import tempfile
import tomllib
import unittest


SCRIPT = Path(__file__).with_name("package-rust-libraries.py")
SPEC = importlib.util.spec_from_file_location("package_rust_libraries", SCRIPT)
PACKAGER = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(PACKAGER)


class RustLibrariesBundleTests(unittest.TestCase):
    def test_bundle_has_only_versioned_public_libraries_and_file_hashes(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp)
            artifact = PACKAGER.package_rust_libraries(
                "0.1.0",
                "1234567890abcdef1234567890abcdef12345678",
                output,
            )
            self.assertEqual(artifact.name, "proctoring-rust-libraries-0.1.0.tar.gz")
            with tarfile.open(artifact, "r:gz") as archive:
                archive.extractall(output / "unpacked", filter="data")
            root = output / "unpacked/proctoring-rust-libraries"
            workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertEqual(
                workspace["workspace"]["members"],
                [path for _, path in PACKAGER.LIBRARIES],
            )
            self.assertFalse((root / "services").exists())
            manifest = json.loads((root / "rust-libraries.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["source_commit"], "1234567890abcdef1234567890abcdef12345678")
            self.assertEqual(
                [package["name"] for package in manifest["packages"]],
                [name for name, _ in PACKAGER.LIBRARIES],
            )
            self.assertTrue(all(package["version"] == "0.1.0" for package in manifest["packages"]))
            for file_entry in manifest["files"]:
                path = root / file_entry["path"]
                self.assertEqual(
                    hashlib.sha256(path.read_bytes()).hexdigest(), file_entry["sha256"]
                )

    def test_bundle_is_byte_reproducible_for_the_same_release_inputs(self):
        commit = "abcdef1234567890abcdef1234567890abcdef12"
        with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
            first_artifact = PACKAGER.package_rust_libraries("0.1.0", commit, Path(first))
            second_artifact = PACKAGER.package_rust_libraries("0.1.0", commit, Path(second))
            self.assertEqual(first_artifact.read_bytes(), second_artifact.read_bytes())

    def test_release_version_is_applied_without_mutating_source_manifests(self):
        with tempfile.TemporaryDirectory() as temp:
            artifact = PACKAGER.package_rust_libraries(
                "0.1.1",
                "1234567890abcdef1234567890abcdef12345678",
                Path(temp),
            )
            with tarfile.open(artifact, "r:gz") as archive:
                archive.extractall(Path(temp) / "unpacked", filter="data")
            root = Path(temp) / "unpacked/proctoring-rust-libraries"
            manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertEqual(manifest["workspace"]["package"]["version"], "0.1.1")
            self.assertEqual(
                tomllib.loads((root / "crates/contracts/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"],
                {"workspace": True},
            )
            package_manifest = json.loads((root / "rust-libraries.json").read_text(encoding="utf-8"))
            self.assertTrue(all(package["version"] == "0.1.1" for package in package_manifest["packages"]))
            self.assertEqual(artifact.name, "proctoring-rust-libraries-0.1.1.tar.gz")

    def test_bundle_rejects_non_semantic_release_versions_or_bad_source_commits(self):
        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaisesRegex(ValueError, "semantic version"):
                PACKAGER.package_rust_libraries("latest", "1234567890abcdef1234567890abcdef12345678", Path(temp))
            with self.assertRaisesRegex(ValueError, "40-character lowercase Git SHA"):
                PACKAGER.package_rust_libraries("0.1.0", "not-a-commit", Path(temp))


if __name__ == "__main__":
    unittest.main()
