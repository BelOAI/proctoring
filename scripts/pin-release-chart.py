#!/usr/bin/env python3
"""Pin a staged Helm chart to the image digest published for a toolkit release."""

from __future__ import annotations

import re
import sys
from pathlib import Path


def main() -> None:
    if len(sys.argv) != 4:
        raise SystemExit("usage: pin-release-chart.py <chart-dir> <github-owner> <image-digest>")

    chart_dir = Path(sys.argv[1])
    owner = sys.argv[2].lower()
    digest = sys.argv[3]
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]*[a-z0-9])?", owner):
        raise SystemExit("GitHub owner must be a valid lowercase OCI path component")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise SystemExit("Image digest must be a SHA-256 OCI digest")

    values_path = chart_dir / "values.yaml"
    source = values_path.read_text(encoding="utf-8")
    image_block = (
        "image:\n"
        f"  repository: ghcr.io/{owner}/proctoring-server\n"
        '  tag: ""\n'
        f'  digest: "{digest}"\n'
        "  requireDigest: true\n"
        "  pullPolicy: IfNotPresent\n"
    )
    updated, count = re.subn(r"(?ms)^image:\n.*?(?=^[^ \n]|\Z)", image_block, source, count=1)
    if count != 1:
        raise SystemExit("Could not replace the chart's image values")
    values_path.write_text(updated, encoding="utf-8")


if __name__ == "__main__":
    main()
