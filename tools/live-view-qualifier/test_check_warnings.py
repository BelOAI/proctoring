"""Check that missing and cached Cargo diagnostics cannot bypass the SDK gate."""
import contextlib
import io
import json
from pathlib import Path
import unittest

from check_warnings import check


class CargoWarnings(unittest.TestCase):
    root = Path("/workspace")
    source = root / "desktop/native/vendor/realtime/livekit"
    library = dict(reason="compiler-artifact", manifest_path=str(source / "Cargo.toml"),
                   target=dict(src_path=str(source / "src/lib.rs"), kind=["lib"]),
                   package_id="path+file:///workspace/sdk#livekit@0.12.1", fresh=True)
    warning = dict(reason="compiler-message", manifest_path=library["manifest_path"],
                   message=dict(level="warning", message="deprecated compatibility field"))
    success = dict(reason="build-finished", success=True)

    def verify(self, *events):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            check(map(json.dumps, events), self.root)

    def test_cached_library_and_unrelated_warning(self):
        self.verify(dict(self.warning, manifest_path="/other/Cargo.toml"), self.library, self.success)

    def test_missing_failed_and_ambiguous_builds(self):
        for events in ([self.success], [self.library], [self.library, dict(self.success, success=False)],
                       [self.library, dict(self.library, package_id="other"), self.success]):
            with self.assertRaisesRegex(ValueError, "Missing or ambiguous"):
                self.verify(*events)

    def test_sdk_warning_rejected(self):
        with self.assertRaisesRegex(ValueError, "emitted 1 compiler"):
            self.verify(self.warning, self.library, self.success)
