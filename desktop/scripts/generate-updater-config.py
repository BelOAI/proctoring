#!/usr/bin/env python3
"""Generate ignored Tauri updater configuration from trusted build inputs."""

import json
import os
import sys
from pathlib import Path
from urllib.parse import urlparse


def main() -> None:
    if len(sys.argv) != 2 or sys.argv[1] not in {"staging", "stable"}:
        raise SystemExit("usage: generate-updater-config.py <staging|stable>")
    channel = sys.argv[1]
    template = os.environ.get("PROCTORING_UPDATE_ENDPOINT_TEMPLATE", "").strip()
    public_key = os.environ.get("PROCTORING_UPDATER_PUBLIC_KEY", "").strip()

    if "{channel}" not in template:
        raise SystemExit("PROCTORING_UPDATE_ENDPOINT_TEMPLATE must contain {channel}.")
    if not all(token in template for token in ("{{target}}", "{{arch}}", "{{current_version}}")):
        raise SystemExit("The update endpoint template must contain Tauri target, arch, and current_version placeholders.")
    if not public_key:
        raise SystemExit("PROCTORING_UPDATER_PUBLIC_KEY is required for signed update verification.")

    endpoint = template.replace("{channel}", channel)
    parsed = urlparse(endpoint)
    if parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password:
        raise SystemExit("The update endpoint must be an HTTPS URL without embedded credentials.")

    config = {
        "plugins": {
            "updater": {
                "pubkey": public_key,
                "endpoints": [endpoint],
                "windows": {"installMode": "passive"},
                "requireSignedVersion": True,
                "allowDowngrades": False,
            }
        }
    }
    Path("src-tauri/tauri.updater.generated.json").write_text(
        json.dumps(config, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
