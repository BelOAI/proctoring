import importlib.util
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("pin-release-chart.py")
SPEC = importlib.util.spec_from_file_location("pin_release_chart", SCRIPT)
PINNER = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(PINNER)


class ReleaseChartPinTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.chart = Path(self.temp.name)
        self.values = self.chart / "values.yaml"
        self.values.write_text(
            "replicaCount: 2\n"
            "image:\n"
            "  repository: ghcr.io/example/proctoring-server\n"
            '  tag: "local"\n'
            '  digest: ""\n'
            "  pullPolicy: IfNotPresent\n"
            "images:\n"
            "  analysisWorker:\n"
            "    repository: ghcr.io/example/proctoring-analysis-worker\n"
            '    tag: "local"\n'
            '    digest: ""\n'
            "    pullPolicy: IfNotPresent\n"
            "  platformEntitlements:\n"
            "    repository: ghcr.io/example/proctoring-platform-entitlements\n"
            '    tag: "local"\n'
            '    digest: ""\n'
            "    pullPolicy: IfNotPresent\n"
            "server:\n"
            "  apiMaxInFlight: 512\n",
            encoding="utf-8",
        )

    def tearDown(self):
        self.temp.cleanup()

    def invoke(
        self,
        owner="BelOAI",
        server_digest="sha256:" + "a" * 64,
        worker_digest="sha256:" + "b" * 64,
        entitlements_digest="sha256:" + "c" * 64,
    ):
        with patch.object(
            sys,
            "argv",
            [
                str(SCRIPT),
                str(self.chart),
                owner,
                server_digest,
                worker_digest,
                entitlements_digest,
            ],
        ):
            PINNER.main()

    def test_release_chart_is_pinned_to_lowercase_owner_and_image_digest(self):
        self.invoke()
        source = self.values.read_text(encoding="utf-8")
        self.assertIn("repository: ghcr.io/beloai/proctoring-server", source)
        self.assertIn(f'digest: "sha256:{"a" * 64}"', source)
        self.assertIn("requireDigest: true", source)
        self.assertIn('tag: ""', source)
        self.assertIn("repository: ghcr.io/beloai/proctoring-analysis-worker", source)
        self.assertIn(f'digest: "sha256:{"b" * 64}"', source)
        self.assertIn("repository: ghcr.io/beloai/proctoring-platform-entitlements", source)
        self.assertIn(f'digest: "sha256:{"c" * 64}"', source)
        self.assertIn("replicaCount: 2", source)
        self.assertIn("apiMaxInFlight: 512", source)

    def test_invalid_owner_or_non_sha256_digest_is_rejected_without_writing(self):
        original = self.values.read_text(encoding="utf-8")
        invalid = [
            ("owner/path", "sha256:" + "a" * 64, "sha256:" + "b" * 64, "sha256:" + "c" * 64),
            ("beloai", "sha256:" + "A" * 64, "sha256:" + "b" * 64, "sha256:" + "c" * 64),
            ("beloai", "sha256:" + "a" * 64, "sha256:short", "sha256:" + "c" * 64),
            ("beloai", "sha256:" + "a" * 64, "sha256:" + "b" * 64, "sha256:invalid"),
        ]
        for owner, server_digest, worker_digest, entitlements_digest in invalid:
            with self.subTest(owner=owner, digest=server_digest):
                with self.assertRaises(SystemExit):
                    self.invoke(owner, server_digest, worker_digest, entitlements_digest)
                self.assertEqual(self.values.read_text(encoding="utf-8"), original)

    def test_missing_image_values_are_rejected(self):
        self.values.write_text("replicaCount: 2\n", encoding="utf-8")
        with self.assertRaises(SystemExit):
            self.invoke()
        self.assertEqual(self.values.read_text(encoding="utf-8"), "replicaCount: 2\n")


if __name__ == "__main__":
    unittest.main()
