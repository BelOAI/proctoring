import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("fmp4_linux_e2e.py")
SPEC = importlib.util.spec_from_file_location("fmp4_linux_e2e", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MODULE)


class Fmp4LinuxE2eTests(unittest.TestCase):
    def test_concurrent_validation_revision_must_be_monotone_and_bounded(self):
        for revision in [6, 7, 8]:
            self.assertEqual(MODULE.assert_upload_revision({"revision":revision},6,2,5,"receipt"),revision)
        for invalid in [None, True, 4, 5, 9, "7"]:
            with self.assertRaises(RuntimeError):
                MODULE.assert_upload_revision({"revision":invalid},6,2,5,"receipt")
        with self.assertRaises(RuntimeError):
            MODULE.assert_upload_revision({"revision":7},6,2,7,"receipt")
        with self.assertRaises(RuntimeError):
            MODULE.assert_session_revision({"revision":7},8,"terminal")


    def test_session_revision_must_advance_after_each_outbox_event(self):
        self.assertEqual(MODULE.assert_session_revision({"revision": 1}, 1, "admission"), 1)
        self.assertEqual(MODULE.assert_session_revision({"revision": 2}, 2, "evidence registration"), 2)
        with self.assertRaisesRegex(RuntimeError, "revision/outbox invariant failed"):
            MODULE.assert_session_revision({"revision": 1}, 2, "first post-admission event")
        with self.assertRaisesRegex(RuntimeError, "revision/outbox invariant failed"):
            MODULE.assert_session_revision({"revision": "2"}, 2, "evidence verification")

    def test_duplicate_outbox_revision_does_not_satisfy_next_session_revision(self):
        revisions = [1, 2, 3, 4]
        observed = 0
        for expected in revisions:
            observed = MODULE.assert_session_revision({"revision": expected}, expected, "outbox event")
        self.assertEqual(observed, 4)
        with self.assertRaisesRegex(RuntimeError, "expected 4, observed 3"):
            MODULE.assert_session_revision({"revision": 3}, 4, "duplicate outbox revision")

    def test_only_compose_internal_minio_signed_urls_are_accepted(self):
        accepted = MODULE.validate_compose_storage_url(
            "http://s3:9090/proctoring-e2e/object?X-Amz-Signature=synthetic"
        )
        self.assertEqual(accepted.hostname, "s3")
        for url in (
            "http://127.0.0.1:9090/object?signature=x",
            "https://s3:9090/object?signature=x",
            "http://example.test:9090/object?signature=x",
            "http://user:secret@s3:9090/object?signature=x",
        ):
            with self.subTest(url=url), self.assertRaises(RuntimeError):
                MODULE.validate_compose_storage_url(url)

    def test_runner_uses_real_fmp4_format_fixtures(self):
        for path, content_type in (
            (MODULE.VIDEO_FIXTURE, "video/mp4"),
            (MODULE.AUDIO_FIXTURE, "audio/mp4"),
        ):
            with self.subTest(path=path.name):
                fixture = MODULE.synthetic.read_media_fixture(path, content_type)
                self.assertEqual(fixture["bytes"][4:8], b"ftyp")
                self.assertEqual(fixture["size"], len(fixture["bytes"]))
                self.assertEqual(fixture["sha256"], hashlib.sha256(fixture["bytes"]).hexdigest())
                self.assertEqual(fixture["content_type"], content_type)

    @unittest.skipUnless(shutil.which("docker"), "Docker Compose is unavailable")
    def test_compose_runner_receives_source_sha(self):
        compose_file = SCRIPT.with_name("fmp4_linux_e2e_compose.yml")
        with tempfile.TemporaryDirectory(prefix="fmp4-compose-config-") as temp_dir:
            env = os.environ.copy()
            env.update(
                {
                    "FMP4_E2E_REPO": str(SCRIPT.parent.parent),
                    "FMP4_E2E_KEY_DIR": temp_dir,
                    "FMP4_E2E_REPORT_DIR": temp_dir,
                    "GITHUB_SHA": "sha-config-test",
                }
            )
            result = subprocess.run(
                [
                    "docker",
                    "compose",
                    "-f",
                    str(compose_file),
                    "--profile",
                    "runner",
                    "config",
                    "--format",
                    "json",
                ],
                check=True,
                capture_output=True,
                text=True,
                env=env,
            )
        config = json.loads(result.stdout)
        self.assertEqual(
            config["services"]["runner"]["environment"]["GITHUB_SHA"],
            "sha-config-test",
        )


if __name__ == "__main__":
    unittest.main()
