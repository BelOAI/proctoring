"""Reject new diagnostics from the patched SDK, including Cargo's cached output."""
import json
from pathlib import Path
import sys


def check(lines, root):
    package = root / "desktop/native/vendor/realtime/livekit"
    target = str(package / "src/lib.rs")
    manifest = str(package / "Cargo.toml")
    artifacts = set()
    diagnostics = []
    successful = False
    for line in lines:
        event = json.loads(line)
        reason = event["reason"]
        if reason == "build-finished":
            successful = event["success"] is True
        elif reason == "compiler-message":
            message = event["message"]
            print(message.get("rendered") or message["message"], file=sys.stderr)
            if event["manifest_path"] == manifest and message["level"] in {"warning", "error"}:
                diagnostics.append(message["message"])
        elif reason == "compiler-artifact" and event["manifest_path"] == manifest:
            if event["target"]["src_path"] == target and "lib" in event["target"]["kind"]:
                artifacts.add(event["package_id"])
    if not successful or len(artifacts) != 1:
        raise ValueError("Missing or ambiguous LiveKit compiler evidence")
    if diagnostics:
        raise ValueError(f"LiveKit emitted {len(diagnostics)} compiler diagnostics")
    print("LiveKit compiled with zero warnings:", artifacts.pop())


if __name__ == "__main__":
    check(sys.stdin, Path(__file__).resolve().parents[2])
