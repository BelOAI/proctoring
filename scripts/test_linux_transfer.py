import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import linux_transfer as service


class LinuxTransferTests(unittest.TestCase):
    def test_archive_binds_binary_unit_and_revision(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / service.DAEMON
            binary.write_bytes(b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00")
            service.build(root, "a" * 40, binary)
            service.verify(root, "a" * 40)
            with self.assertRaisesRegex(ValueError, "metadata mismatch"):
                service.verify(root, "b" * 40)
            folder = root / "deploy/linux"
            folder.mkdir(parents=True)
            for name in service.STATIC:
                (folder / name).write_bytes((service.ROOT / "deploy/linux" / name).read_bytes())
            (folder / "proctoring-transfer.service").write_bytes(b"changed")
            with patch.object(service, "ROOT", root), self.assertRaisesRegex(ValueError, "differ"):
                service.verify(root, "a" * 40)

    def test_rejects_wrong_architecture(self):
        with self.assertRaisesRegex(ValueError, "x86-64"):
            service.metadata({service.DAEMON: b"\x7fELF\x02\x01" + bytes(12) + b"\xb7\x00"}, "a" * 40)
