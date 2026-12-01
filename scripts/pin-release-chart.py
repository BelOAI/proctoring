#!/usr/bin/env python3
"""Pin a staged Helm chart to the image digest published for a toolkit release."""

from __future__ import annotations

import re
import sys
from pathlib import Path


def main() -> None:
    if len(sys.argv) != 6:
        raise SystemExit(
            "usage: pin-release-chart.py <chart-dir> <github-owner> "
            "<server-digest> <analysis-worker-digest> <platform-entitlements-digest>"
        )

    chart_dir = Path(sys.argv[1])
    owner = sys.argv[2].lower()
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]*[a-z0-9])?", owner):
        raise SystemExit("GitHub owner must be a valid lowercase OCI path component")
    digests = {
        "server": sys.argv[3],
        "analysisWorker": sys.argv[4],
        "platformEntitlements": sys.argv[5],
    }
    for component, digest in digests.items():
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise SystemExit(f"{component} digest must be a SHA-256 OCI digest")

    values_path = chart_dir / "values.yaml"
    source = values_path.read_text(encoding="utf-8")

    def image_values(repository: str, digest: str, indent: str) -> str:
        return (
            f"{indent}repository: {repository}\n"
            f'{indent}tag: ""\n'
            f'{indent}digest: "{digest}"\n'
            f"{indent}requireDigest: true\n"
            f"{indent}pullPolicy: IfNotPresent\n"
        )

    server_block = (
        "image:\n"
        + image_values(f"ghcr.io/{owner}/proctoring-server", digests["server"], "  ")
    )
    updated, count = re.subn(
        r"(?ms)^image:\n.*?(?=^[^ \n]|\Z)", server_block, source, count=1
    )
    if count != 1:
        raise SystemExit("Could not replace the chart's image values")

    component_blocks = {
        "analysisWorker": ("proctoring-analysis-worker", digests["analysisWorker"]),
        "platformEntitlements": (
            "proctoring-platform-entitlements",
            digests["platformEntitlements"],
        ),
    }
    for component, (image_name, digest) in component_blocks.items():
        pattern = rf"(?ms)^  {component}:\n.*?(?=^  [^ \n]|^\S|\Z)"
        replacement = (
            f"  {component}:\n"
            + image_values(f"ghcr.io/{owner}/{image_name}", digest, "    ")
        )
        updated, count = re.subn(pattern, replacement, updated, count=1)
        if count != 1:
            raise SystemExit(f"Could not replace the chart's {component} image values")

    values_path.write_text(updated, encoding="utf-8")


if __name__ == "__main__":
    main()
