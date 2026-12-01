import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("generate-updater-config.py")
SPEC = importlib.util.spec_from_file_location("generate_updater_config", SCRIPT)
GENERATOR = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(GENERATOR)


class UpdaterConfigTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.original_cwd = Path.cwd()
        self.root = Path(self.temp.name)
        (self.root / "src-tauri").mkdir()
        os.chdir(self.root)
        self.env = patch.dict(
            os.environ,
            {
                "PROCTORING_UPDATE_ENDPOINT_TEMPLATE": (
                    "https://updates.example/{channel}/{{target}}/{{arch}}/"
                    "{{current_version}}"
                ),
                "PROCTORING_UPDATER_PUBLIC_KEY": "test-public-key",
            },
            clear=False,
        )
        self.env.start()

    def tearDown(self):
        self.env.stop()
        os.chdir(self.original_cwd)
        self.temp.cleanup()

    def invoke(self, channel):
        with patch.object(sys, "argv", [str(SCRIPT), channel]):
            GENERATOR.main()

    def test_staging_and_stable_channels_are_bound_to_distinct_signed_endpoints(self):
        for channel in ("staging", "stable"):
            with self.subTest(channel=channel):
                self.invoke(channel)
                config = json.loads(
                    (self.root / "src-tauri/tauri.updater.generated.json").read_text()
                )
                updater = config["plugins"]["updater"]
                self.assertEqual(
                    updater["endpoints"],
                    [
                        "https://updates.example/"
                        f"{channel}/{{{{target}}}}/{{{{arch}}}}/{{{{current_version}}}}"
                    ],
                )
                self.assertEqual(updater["pubkey"], "test-public-key")
                self.assertTrue(updater["requireSignedVersion"])
                self.assertFalse(updater["allowDowngrades"])

    def test_rejects_missing_channel_key_and_endpoint_placeholders(self):
        invalid = [
            ("preview", None, None),
            ("stable", "", None),
            ("stable", None, "http://updates.example/{channel}/{{target}}/{{arch}}/{{current_version}}"),
            ("stable", None, "https://user:pass@updates.example/{channel}/{{target}}/{{arch}}/{{current_version}}"),
            ("stable", None, "https://updates.example/stable/{{target}}/{{arch}}/{{current_version}}"),
            ("stable", None, "https://updates.example/{channel}/{{target}}/{{arch}}"),
        ]
        for channel, key, endpoint in invalid:
            with self.subTest(channel=channel, key=key, endpoint=endpoint):
                env = {}
                if key is not None:
                    env["PROCTORING_UPDATER_PUBLIC_KEY"] = key
                if endpoint is not None:
                    env["PROCTORING_UPDATE_ENDPOINT_TEMPLATE"] = endpoint
                with patch.dict(os.environ, env, clear=False):
                    with self.assertRaises(SystemExit):
                        self.invoke(channel)

    def test_rejects_non_https_and_embedded_endpoint_credentials(self):
        invalid_endpoints = [
            "http://updates.example/{channel}/{{target}}/{{arch}}/{{current_version}}",
            "https://user:secret@updates.example/{channel}/{{target}}/{{arch}}/{{current_version}}",
        ]
        for endpoint in invalid_endpoints:
            with self.subTest(endpoint=endpoint):
                with patch.dict(
                    os.environ,
                    {"PROCTORING_UPDATE_ENDPOINT_TEMPLATE": endpoint},
                    clear=False,
                ):
                    with self.assertRaises(SystemExit):
                        self.invoke("stable")


if __name__ == "__main__":
    unittest.main()
