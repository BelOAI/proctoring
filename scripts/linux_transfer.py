"""Build or reconcile the optional systemd archive from the Ubuntu 22.04 job."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import re
import tarfile


ROOT = Path(__file__).resolve().parents[1]
VERSION = json.loads((ROOT / "desktop/src-tauri/tauri.conf.json").read_text())["version"]
ARCHIVE = f"proctoring-transfer-{VERSION}-linux-x64.tar.gz"
DAEMON = "proctoring-transferd"
MANIFEST = "transfer-build.json"
STATIC = ("proctoring-transfer.service", "transfer.env.example", "README.md",
          "proctoringctl.py", "proctoring-control.socket", "proctoring-control@.service",
          "proctoring-recorder.service", "proctoring-preflight.service", "machine.example.json")


def metadata(files, sha):
    if not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("missing transfer source revision")
    binary = files[DAEMON]
    if binary[:6] != b"\x7fELF\x02\x01" or binary[18:20] != b"\x3e\x00":
        raise ValueError("expected a Linux x86-64 transfer service")
    result = {
        "schema_version": 1, "version": VERSION, "source_sha": sha,
        "platform": "linux-x64", "service_manager": "systemd",
        "sha256": {name: hashlib.sha256(data).hexdigest() for name, data in files.items()},
    }
    return (json.dumps(result, indent=2, sort_keys=True) + "\n").encode()


def build(directory, sha, executable):
    directory.mkdir(parents=True, exist_ok=True)
    files = {name: (ROOT / "deploy/linux" / name).read_bytes() for name in STATIC}
    files[DAEMON] = executable.read_bytes()
    files[MANIFEST] = metadata(files, sha)
    with tarfile.open(directory / ARCHIVE, "x:gz") as output:
        for name, data in files.items():
            entry = tarfile.TarInfo(name)
            entry.mode = 0o755 if name in (DAEMON, "proctoringctl.py") else 0o644
            entry.size = len(data)
            output.addfile(entry, io.BytesIO(data))


def verify(directory, sha):
    with tarfile.open(directory / ARCHIVE, "r:gz") as archive:
        if sorted(archive.getnames()) != sorted([*STATIC, DAEMON, MANIFEST]):
            raise ValueError("unexpected managed service archive contents")
        files = {}
        for entry in archive:
            mode = 0o755 if entry.name in (DAEMON, "proctoringctl.py") else 0o644
            if not entry.isfile() or entry.mode != mode or entry.size > 128 * 1024 * 1024:
                raise ValueError("unexpected managed service file")
            with archive.extractfile(entry) as stream:
                files[entry.name] = stream.read()
        for name in STATIC:
            if files[name] != (ROOT / "deploy/linux" / name).read_bytes():
                raise ValueError("service files differ from the source revision")
        manifest = files.pop(MANIFEST)
        if manifest != metadata(files, sha):
            raise ValueError("transfer binary or build metadata mismatch")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("sha")
    parser.add_argument("--build", type=Path)
    args = parser.parse_args()
    if args.build:
        build(args.directory, args.sha, args.build)
    verify(args.directory, args.sha)
