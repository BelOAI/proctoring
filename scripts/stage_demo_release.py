#!/usr/bin/env python3
"""Stage the six already qualified desktop packages for the v0.1.0 release."""

import hashlib
import json
import os
import re
import shutil
from pathlib import Path

from verify_ci_installers import verify


def main():
    root = Path(os.environ["RUNNER_TEMP"])
    source_sha = os.environ["SOURCE_SHA"]
    run_url = (
        f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}"
        f"/actions/runs/{os.environ['SOURCE_RUN_ID']}"
    )
    source = root / "demo-installers"
    installers = verify(source, "test", source_sha, run_url)
    output = root / "demo-release"
    output.mkdir()
    checksums = []
    for installer in installers:
        artifact = installer["artifact"]
        package = source / artifact / installer["file"]
        target = artifact.removeprefix("desktop-test-") + package.suffix
        if not re.fullmatch(r"[-a-zA-Z0-9.]+", target):
            raise ValueError(f"Invalid release asset name: {target}")
        shutil.copyfile(package, output / target)
        installer["file"] = target
        checksums.append(f"{installer['sha256']}  {target}\n")

    (output / "build-manifest.json").write_text(json.dumps({
        "version": "v0.1.0",
        "source_sha": source_sha,
        "workflow_run_url": run_url,
        "qualification_scope": "virtualized-ci-only",
        "application_identifier": "com.beloai.proctoring.ci",
        "signed": False,
        "installers": installers,
    }, indent=2) + "\n", encoding="utf-8")
    (output / "README.md").write_text(
        "# Proctoring v0.1.0\n\n"
        "Unsigned evaluation installers built and checked on virtual sources in GitHub Actions. "
        "These installers ship without host connection settings. Use SHA256SUMS to verify "
        "the package and build-manifest.json to identify its source commit and CI run.\n",
        encoding="utf-8",
    )
    for name in ("build-manifest.json", "README.md"):
        digest = hashlib.sha256((output / name).read_bytes()).hexdigest()
        checksums.append(f"{digest}  {name}\n")
    (output / "SHA256SUMS").write_text("".join(checksums), encoding="utf-8")


if __name__ == "__main__":
    main()
