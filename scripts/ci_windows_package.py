"""Run the exact Windows test packages under a fresh non-administrator account."""
import ctypes
import json
from pathlib import Path
import subprocess
import sys
import time
import traceback
from zipfile import ZipFile

import repack
from windows_portable import EXE, MARKER

ARTIFACTS = repack.ROOT / "artifacts"


def package(suffix, fmt, sha):
    folder = ARTIFACTS / f"desktop-test-windows-{suffix}-x64"
    metadata = json.loads((folder / "build.json").read_bytes())
    expected = {"format": fmt, "build_type": "test", "source_sha": sha, "version": repack.VERSION,
                "application_identifier": "com.beloai.proctoring.ci", "architecture": "x86_64"}
    if any(metadata.get(key) != value for key, value in expected.items()):
        raise ValueError(f"Unexpected provenance for {suffix}")
    name = metadata["file"]
    if Path(name).name != name or repack.digest(repack.checked(folder, name)) != metadata["sha256"]:
        raise ValueError(f"Invalid package checksum for {suffix}")
    return folder / name, metadata


def check(exe, expected, configurations):
    for key in ["unconfigured", *configurations]:
        result = subprocess.run([exe, "--check-installation=" + key], timeout=30)
        if result.returncode != (0 if key == expected else 78):
            raise RuntimeError(f"{exe} profile {key} returned {result.returncode}")
    print(f"{exe} accepted only {expected}")


def smoke(sha, sid):
    who = subprocess.check_output(["whoami", "/user", "/fo", "csv", "/nh"], text=True)
    if f'"{sid}"' not in who or ctypes.windll.shell32.IsUserAnAdmin():
        raise RuntimeError("A fresh standard user is required")
    print("Running without administrator privileges as", who.strip())
    installer, _ = package("nsis", "nsis", sha)
    portable, metadata = package("portable", "zip", sha)
    base, report = repack.verified_input("windows-nsis-x64", ARTIFACTS / "repack", sha)
    configs = {}
    for label in ("alpha", "beta"):
        data = repack.configuration(repack.EXAMPLES / f"{label}.json")
        configs[repack.digest(data)] = data
    if len(configs) != 2 or list(configs) != [item["configuration"] for item in report["variants"]]:
        raise ValueError("Unexpected alpha/beta configuration fingerprints")

    # Exercise the public archive after relocation to a path containing spaces.
    with ZipFile(portable) as archive:
        if sorted(archive.namelist()) != sorted([EXE, MARKER]):
            raise ValueError("Unexpected portable ZIP contents")
        archive.extractall("extracted")
    moved = Path("extracted").rename(Path.cwd() / "Moved portable client")
    exe = moved / EXE
    if (moved / MARKER).read_bytes() != b"1\n" or exe.read_bytes() != base:
        raise ValueError("Portable marker or executable mismatch")
    if metadata["executable_sha256"] != repack.digest(base):
        raise ValueError("Portable executable checksum mismatch")
    check(exe, "unconfigured", configs)

    directory = Path.cwd() / "installed"
    subprocess.run([installer, "/S", f"/D={directory}"], check=True, timeout=120)
    try:
        # Tauri stamps the installer bundle type and restores the raw binary after bundling.
        nsis = base.replace(b"__TAURI_BUNDLE_TYPE_VAR_UNK", b"__TAURI_BUNDLE_TYPE_VAR_NSS", 1)
        if nsis == base or (directory / EXE).read_bytes() != nsis or (directory / MARKER).exists():
            raise ValueError("NSIS binary or installed mode mismatch")
        check(directory / EXE, "unconfigured", configs)
    finally:
        subprocess.run([directory / "uninstall.exe", "/S"], check=True, timeout=90)
    # NSIS can relaunch its uninstaller from the temporary directory.
    deadline = time.monotonic() + 30
    while (directory / EXE).exists():
        if time.monotonic() > deadline:
            raise RuntimeError("Uninstall left the client behind")
        time.sleep(0.25)

    # Use the existing offline provisioner and independently staged fingerprints.
    for item in report["variants"]:
        key = item["configuration"]
        repack.prepare(exe, base, configs[key])
        if repack.digest(exe.read_bytes()) != item["executable"]:
            raise ValueError("Provisioned client differs from the staged variant")
        check(exe, key, configs)


if __name__ == "__main__":
    with open("smoke.log", "w", encoding="utf-8", buffering=1) as log:
        sys.stdout = sys.stderr = log
        try:
            smoke(*sys.argv[1:])
        except Exception:
            traceback.print_exc()
            sys.exit(1)
