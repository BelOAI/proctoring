"""Package an already built Windows client without invoking an installer."""
import argparse
import hashlib
import json
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

EXE = "proctoring-desktop.exe"
MARKER = "resources/portable"


def package(executable: Path, metadata: Path, destination: Path) -> Path:
    build = json.loads(metadata.read_text(encoding="utf-8"))
    if build["format"] != "nsis" or build["build_type"] not in ("release", "test"):
        raise ValueError("Expected installer provenance from the same Windows build")
    version = build["version"]
    if not version or not all(c in "0123456789.-abcdefghijklmnopqrstuvwxyz" for c in version):
        raise ValueError("Invalid version")
    binary = executable.read_bytes()
    pe = int.from_bytes(binary[60:64], "little")
    if binary[:2] != b"MZ" or pe < 64 or binary[pe:pe + 6] != b"PE\0\0\x64\x86":
        raise ValueError("Expected x64 Windows executable")
    destination.mkdir(parents=True, exist_ok=True)
    archive = destination / f"beloai-proctoring-{version}-windows-x64.zip"
    with ZipFile(archive, "w") as bundle:
        for name, data in [(EXE, binary), (MARKER, b"1\n")]:
            item = ZipInfo(name)
            item.create_system = 3
            item.external_attr = (0o100755 if name == EXE else 0o100644) << 16
            bundle.writestr(item, data, compress_type=ZIP_DEFLATED)
    with ZipFile(archive) as bundle:
        if bundle.read(EXE) != binary or bundle.read(MARKER) != b"1\n":
            raise ValueError("Portable package round trip failed")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    build.update(format="zip", file=archive.name, sha256=digest, architecture="x86_64",
                 executable_sha256=hashlib.sha256(binary).hexdigest())
    (destination / "build.json").write_text(json.dumps(build, indent=2) + "\n", encoding="utf-8")
    (destination / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
    return archive


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for argument in ("executable", "metadata", "destination"):
        parser.add_argument(argument, type=Path)
    args = parser.parse_args()
    package(args.executable, args.metadata, args.destination)
