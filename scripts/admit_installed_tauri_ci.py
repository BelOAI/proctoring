#!/usr/bin/env python3
"""Admit the installed Linux fixture client without exposing its credential in IPC."""

import os
import time
import urllib.request
import uuid
from pathlib import Path

from fmp4_linux_e2e import expect, participant_deadlines, request, synthetic


def admit():
    api = "http://127.0.0.1:8080"
    deadline = time.monotonic() + 120
    while True:
        try:
            with urllib.request.urlopen(f"{api}/readyz", timeout=2) as response:
                if response.status == 200:
                    break
        except (OSError, urllib.error.URLError):
            pass
        if time.monotonic() >= deadline:
            raise SystemExit("installed client's Compose API did not become ready")
        time.sleep(1)
    now = int(time.time())
    synthetic_id = f"installed-tauri-{uuid.uuid4()}"
    entitlement = {
        "id": synthetic_id,
        "kind": "participant",
        "host_reference": synthetic_id,
        "session_id": None,
        "collection_id": str(uuid.uuid4()),
        "scopes": ["session:create", "session:write", "evidence:write"],
        "capture_policy_version": 1,
        **participant_deadlines(now, recording_seconds=900),
    }
    token = synthetic.jwt_for_session(
        Path(os.environ["FMP4_E2E_KEY_DIR"]) / "synthetic-oidc-private.pem",
        "installed-tauri-ci", "http://oidc:8765", "proctoring-synthetic",
        synthetic_id, entitlement, now + 900,
    )
    status, body, _ = request(
        f"{api}/v1/sessions/admit", "POST", token,
        {"entitlement_id": synthetic_id, "idempotency_key": str(uuid.uuid4())},
    )
    session = expect(status, (200, 201), body, "installed client session admission")
    session_id = uuid.UUID(session["session_id"])
    credential = session["credential"]
    if not isinstance(credential, str) or not credential or any(c.isspace() for c in credential):
        raise SystemExit("installed client admission returned an invalid credential")
    return str(session_id), credential, entitlement["collection_id"]


def main():
    session_id, credential, _ = admit()
    print(f"::add-mask::{credential}")
    with Path(os.environ["GITHUB_ENV"]).open("a", encoding="utf-8") as env:
        env.write(f"PROCTORING_VIRTUAL_SESSION_ID={session_id}\n")
        env.write(f"PROCTORING_VIRTUAL_SESSION_CREDENTIAL={credential}\n")


if __name__ == "__main__":
    main()
