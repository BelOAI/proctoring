import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile

from windows_portable import EXE, MARKER, package


class PortableTests(unittest.TestCase):
    def test_archive_is_reproducible_and_bound_to_build(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / EXE
            metadata = root / "build.json"
            metadata.write_text(json.dumps(dict(version="1.2.3", build_type="test",
                                                format="nsis", source_sha="abc")))
            binary.write_bytes(b"MZ" + bytes(58) + bytes([64, 0, 0, 0]) + b"PE\0\0\x64\x86")
            result = package(binary, metadata, root / "output")
            with ZipFile(result) as bundle:
                self.assertEqual(bundle.namelist(), [EXE, MARKER])
                self.assertEqual(bundle.read(EXE), binary.read_bytes())
                self.assertEqual(bundle.read(MARKER), b"1\n")
            info = json.loads((result.parent / "build.json").read_text())
            self.assertEqual(info["source_sha"], "abc")
            self.assertEqual(info["sha256"], hashlib.sha256(result.read_bytes()).hexdigest())
            self.assertEqual(result.read_bytes(), package(binary, metadata, root / "again").read_bytes())
            binary.write_bytes(b"MZ")
            with self.assertRaises(ValueError):
                package(binary, metadata, root / "bad")
