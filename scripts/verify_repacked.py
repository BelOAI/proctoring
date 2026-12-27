"""Probe the contents of the two Linux or macOS packages built in this CI job."""
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile

from repack import EXAMPLES, TARGETS, checked, configuration, digest


def check_profile(command, expected, other):
    for profile, status in ((expected, 0), (other, 78)):
        result = subprocess.run([*command, "--check-installation=" + profile], timeout=60)
        if result.returncode != status:
            raise ValueError(f"expected profile probe exit {status}, got {result.returncode}")


def verify(target, root):
    fmt = TARGETS[target]
    profiles = {label: digest(configuration(EXAMPLES / (label + ".json"))) for label in ("alpha", "beta")}
    if profiles["alpha"] == profiles["beta"]:
        raise ValueError("expected two independent profiles")
    upstream = json.loads(checked(root / "repack", f"repack-{target}.json"))
    for label, expected in profiles.items():
        other = profiles["beta" if label == "alpha" else "alpha"]
        folder = root / label
        report = json.loads(checked(folder, "repack.json"))
        if (report["configuration"] != expected or report["target"] != target
                or report["source_sha"] != os.environ["GITHUB_SHA"]
                or report["base_executable"] != upstream["base_executable"]):
            raise ValueError("wrong base executable or profile")
        for name, sha in report["artifacts"].items():
            if Path(name).name != name or digest(checked(folder, name)) != sha:
                raise ValueError("repacked artifact mismatch")
        package, = [folder / name for name in report["artifacts"] if name.lower().endswith("." + fmt)]
        with tempfile.TemporaryDirectory() as temp:
            dest = Path(temp)
            if fmt == "dmg":
                subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint",
                                dest, package], check=True)
                try:
                    app, = dest.glob("*.app")
                    meta = plistlib.loads((app / "Contents/Info.plist").read_bytes())
                    check_profile([app / "Contents/MacOS" / meta["CFBundleExecutable"]], expected, other)
                finally:
                    subprocess.run(["hdiutil", "detach", dest], check=True)
            elif fmt == "appimage":
                archive, = folder.glob("*.tar.gz")
                subprocess.run(["tar", "-xzf", archive, "-C", dest], check=True)
                if (dest / "resources/portable").read_bytes() != b"1\n":
                    raise ValueError("missing portable marker")
                if digest((dest / "beloai-proctoring.AppImage").read_bytes()) != report["artifacts"][package.name]:
                    raise ValueError("portable image differs from the standalone AppImage")
                check_profile([dest / "beloai-proctoring"], expected, other)
            else:
                if fmt == "deb":
                    subprocess.run(["dpkg-deb", "-x", package, dest], check=True)
                elif fmt == "rpm":
                    subprocess.run(["bsdtar", "-xf", package, "-C", dest], check=True)
                else:
                    raise ValueError("unsupported package")
                executable = dest / "usr/bin/proctoring-desktop"
                if digest(executable.read_bytes()) != report["provisioned_executable"]:
                    raise ValueError("package contents differ from the provisioned executable")
                check_profile([executable], expected, other)
        print(f"Verified {target} with {label} and rejected the other profile")


if __name__ == "__main__":
    verify(sys.argv[1], Path(sys.argv[2]).resolve())
