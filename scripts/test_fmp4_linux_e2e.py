import hashlib
import importlib.util
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("fmp4_linux_e2e.py")
SPEC = importlib.util.spec_from_file_location("fmp4_linux_e2e", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MODULE)


class Fmp4LinuxE2eTests(unittest.TestCase):
    def test_only_compose_internal_minio_signed_urls_are_accepted(self):
        accepted = MODULE.validate_compose_storage_url(
            "http://minio:9000/proctoring-e2e/object?X-Amz-Signature=synthetic"
        )
        self.assertEqual(accepted.hostname, "minio")
        for url in (
            "http://127.0.0.1:9000/object?signature=x",
            "https://minio:9000/object?signature=x",
            "http://example.test:9000/object?signature=x",
            "http://user:secret@minio:9000/object?signature=x",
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


if __name__ == "__main__":
    unittest.main()
