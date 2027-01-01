"""Prepare a delegated handoff, then verify bytes against the isolated API."""

import base64
import hashlib
import json
import os
import sys
import time
import uuid
from pathlib import Path

from admit_installed_tauri_ci import admit
from fmp4_linux_e2e import VIDEO_FIXTURE, expect, get_session_snapshot, qualification, request, synthetic
from reconcile_installed_tauri_ci import reconcile

work = Path(os.environ["RUNNER_TEMP"]) / "reboot"
api = "http://127.0.0.1:8080"


def prepare():
    session, credential, _ = admit()
    media = synthetic.read_media_fixture(VIDEO_FIXTURE, "video/mp4")
    handoff = hashlib.sha256(b"proctoring-transfer-v1:" + credential.encode()).digest()
    reg = {
        "object_id": str(uuid.uuid4()), "source_id": "camera:0", "segment_index": 0,
        "started_at_ms": 1000, "ended_at_ms": 2000, "size_bytes": media["size"],
        "content_type": "video/mp4", "media_profile": "fmp4-v1",
        "sha256": media["sha256"], "content_md5": media["content_md5"],
    }
    offer = {
        "version": 1, "api_base": api + "/v1", "session": session, "deadline": int(time.time()) + 3600,
        "token": "transfer." + base64.urlsafe_b64encode(handoff).decode().rstrip("="), "registration": reg,
    }
    (work / "credential").write_text(credential)
    (work / "offer.json").write_text(json.dumps(offer))


def finish():
    credential = (work / "credential").read_text()
    offer = json.loads((work / "offer.json").read_text())
    session, reg = offer["session"], offer["registration"]
    url = f"{api}/v1/sessions/{session}/manifest/complete"
    submission = {
        "manifest_id": str(uuid.uuid4()), "expected_object_ids": [reg["object_id"]], "final_event_sequence": 0,
        "coverage": [{**{k: reg[k] for k in ("source_id", "started_at_ms", "ended_at_ms")}, "state": "captured"}],
    }
    status, body, _ = request(url, "POST", credential, submission)
    receipt = expect(status, (200, 201), body, "managed reboot manifest")
    digest = qualification.manifest_digest(submission)
    if receipt["manifest_sha256"] != digest or receipt["storage_status"] != "complete":
        raise RuntimeError("manifest did not reconcile")
    count = reconcile(session, [reg], digest)
    for _ in range(60):
        if get_session_snapshot(api, session, credential)["media_validation_status"] == "complete":
            break
        time.sleep(1)
    else:
        raise RuntimeError("server did not validate the recovered recording")
    report = {"source_sha": os.environ["GITHUB_SHA"], "result": "pass", "verified_objects": count,
              "media_sha256": reg["sha256"], "manifest_sha256": digest,
              "scope": "offline systemd handoff, cold boot, API, PostgreSQL and S3Mock"}
    (work / "report.json").write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    os.umask(0o077)
    {"prepare": prepare, "finish": finish}[sys.argv[1]]()
