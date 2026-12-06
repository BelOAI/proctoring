#!/usr/bin/env python3
"""Verify that a workflow produced exactly the expected installer packages."""

import argparse
import hashlib
import json
from pathlib import Path


MATRIX = {
    "linux-deb-ubuntu-22.04": ("ubuntu-22.04", "deb", ".deb"),
    "linux-deb-ubuntu-24.04": ("ubuntu-24.04", "deb", ".deb"),
    "linux-rpm": ("ubuntu-22.04", "rpm", ".rpm"),
    "linux-appimage": ("ubuntu-22.04", "appimage", ".appimage"),
    "windows-nsis-x64": ("windows-latest", "nsis", ".exe"),
    "macos-dmg-arm64": ("macos-15", "dmg", ".dmg"),
    "macos-dmg-x64": ("macos-15-intel", "dmg", ".dmg"),
}


def verify(root, identity, source_sha, run_url):
    expected = {f"desktop-{identity}-{target}": spec for target, spec in MATRIX.items()}
    observed = {path.name for path in root.iterdir()}
    if observed != expected.keys():
        raise ValueError(
            f"missing installer artifacts {sorted(expected.keys() - observed)}, "
            f"unexpected artifacts {sorted(observed - expected.keys())}"
        )
    installers = []
    for name, (runner, bundle_format, extension) in sorted(expected.items()):
        directory = root / name
        metadata = json.loads((directory / "build.json").read_text())
        filename = metadata["file"]
        if Path(filename).name != filename or Path(filename).suffix.lower() != extension:
            raise ValueError(f"{name}: invalid installer filename")
        if {file.name for file in directory.iterdir()} != {filename, "build.json", "SHA256SUMS"}:
            raise ValueError(f"{name}: expected exactly one installer with metadata and checksums")
        with (directory / filename).open("rb") as package:
            digest = hashlib.file_digest(package, "sha256").hexdigest()
        required = {
            "schema_version": 1,
            "build_type": identity,
            "source_sha": source_sha,
            "workflow_run_url": run_url,
            "runner": runner,
            "architecture": "arm64" if runner == "macos-15" else "x64",
            "format": bundle_format,
            "application_identifier": (
                "com.beloai.proctoring.ci" if identity == "test" else "by.beloai.proctoring"
            ),
            "signed": False,
            "updater_artifacts": False,
            "sha256": digest,
        }
        for key, value in required.items():
            if metadata.get(key) != value:
                raise ValueError(f"{name}: mismatched {key}")
        if (directory / "SHA256SUMS").read_text() != f"{digest}  {filename}\n":
            raise ValueError(f"{name}: invalid SHA256SUMS")
        installers.append({"artifact": name, "file": filename, "sha256": digest, "runner": runner})
    return installers


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--identity", required=True, choices=("test", "release"))
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--run-url", required=True)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    installers = verify(args.root, args.identity, args.source_sha, args.run_url)
    args.output.write_text(json.dumps({
        "source_sha": args.source_sha,
        "workflow_run_url": args.run_url,
        "installers": installers,
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
