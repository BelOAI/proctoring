#!/usr/bin/env python3
"""Guard the local transcription runtime contract in the model manifest."""

import json
import unittest
from pathlib import Path


MANIFEST = Path(__file__).resolve().parents[1] / "docs" / "model-manifest.json"


class ModelManifestTests(unittest.TestCase):
    def test_transcription_uses_the_pinned_in_process_api(self) -> None:
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        transcription = next(
            model for model in manifest["models"]
            if model["id"] == "beloai-proctoring-whisper-base"
        )
        runtime = transcription["runtime"]

        self.assertIn("C API", runtime["name"])
        self.assertIn("whisper-rs 0.14.3", runtime["version"])
        self.assertIn("in-process", runtime["execution"])
        self.assertIn("no whisper-cli subprocess", runtime["execution"])
        self.assertIn("not yet qualified", runtime["execution"])


if __name__ == "__main__":
    unittest.main()
