import subprocess
import tempfile
import unittest
from pathlib import Path

from release_source import verify_source_checkout


class SourceCheckoutTests(unittest.TestCase):
    def test_requires_matching_head_and_clean_bundle_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "src").mkdir()
            source = root / "src/input.txt"
            source.write_text("release source\n", encoding="utf-8")
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            subprocess.run(
                ["git", "-C", str(root), "config", "user.email", "test@example.invalid"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(root), "config", "user.name", "Test"], check=True
            )
            subprocess.run(["git", "-C", str(root), "add", "src/input.txt"], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-qm", "source"], check=True
            )
            commit = subprocess.run(
                ["git", "-C", str(root), "rev-parse", "HEAD"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()

            verify_source_checkout(root, commit, ["src"])
            with self.assertRaisesRegex(ValueError, "source commit mismatch"):
                verify_source_checkout(root, "0" * 40, ["src"])

            source.write_text("modified source\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "tracked or untracked changes"):
                verify_source_checkout(root, commit, ["src"])
            source.write_text("release source\n", encoding="utf-8")
            (root / "src/untracked.txt").write_text("new source\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "tracked or untracked changes"):
                verify_source_checkout(root, commit, ["src"])
            (root / "src/untracked.txt").unlink()

            (root / ".gitignore").write_text("src/ignored.txt\n", encoding="utf-8")
            (root / "src/ignored.txt").write_text("ignored source\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "ignored files"):
                verify_source_checkout(root, commit, ["src"])

            (root / "src/ignored.txt").unlink()
            (root / ".gitignore").write_text(
                "src/node_modules/\n", encoding="utf-8"
            )
            ignored_build = root / "src/node_modules/package/generated.js"
            ignored_build.parent.mkdir(parents=True)
            ignored_build.write_text("build output\n", encoding="utf-8")
            verify_source_checkout(root, commit, ["src"], ("node_modules",))


if __name__ == "__main__":
    unittest.main()
