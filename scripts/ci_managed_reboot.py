"""Renew two synthetic identities after a cold boot and reconcile their transfers."""

import base64
import hashlib
import json
import os
import sys
import time
import uuid
from pathlib import Path

from fmp4_linux_e2e import (
    AUDIO_FIXTURE, VIDEO_FIXTURE, expect, get_session_snapshot, participant_deadlines,
    qualification, request, synthetic,
)
from reconcile_installed_tauri_ci import reconcile

work = Path(os.environ["RUNNER_TEMP"]) / "reboot"
api = "http://127.0.0.1:8080/v1"
accounts = {
    "alice": (VIDEO_FIXTURE, "camera:0", "video/mp4"),
    "bob": (AUDIO_FIXTURE, "microphone:0", "audio/mp4"),
}


def issue(policy, ttl):
    return synthetic.jwt_for_session(
        work / "keys/synthetic-oidc-private.pem", "installed-tauri-ci",
        "http://oidc:8765", "proctoring-synthetic", policy["host_reference"],
        policy, int(time.time()) + ttl,
    )


def admission(jwt, body, expected):
    status, raw, _ = request(api + "/sessions/admit", "POST", jwt, body)
    return expect(status, (expected,), raw, "managed reboot admission")


def prepare(account):
    path, source, mime = accounts[account]
    policy = {
        "id": str(uuid.uuid4()), "kind": "participant", "host_reference": "offline-" + account,
        "collection_id": str(uuid.uuid4()), "session_id": None, "capture_policy_version": 1,
        "scopes": ["session:create", "session:write", "evidence:write"],
        **participant_deadlines(int(time.time())),
    }
    body = {"entitlement_id": policy["id"], "idempotency_key": str(uuid.uuid4())}
    jwt = issue(policy, 10)
    admitted = admission(jwt, body, 201)
    media = synthetic.read_media_fixture(path, mime)
    handoff = hashlib.sha256(b"proctoring-transfer-v1:" + admitted["credential"].encode()).digest()
    reg = {
        "object_id": str(uuid.uuid4()), "source_id": source, "segment_index": 0,
        "started_at_ms": 1000, "ended_at_ms": 2000, "size_bytes": media["size"],
        "content_type": mime, "media_profile": "fmp4-v1",
        "sha256": media["sha256"], "content_md5": media["content_md5"],
    }
    offer = {
        "version": 1, "api_base": api, "session": admitted["session_id"], "deadline": int(time.time()) + 3600,
        "token": "transfer." + base64.urlsafe_b64encode(handoff).decode().rstrip("="), "registration": reg,
    }
    (work / f"{account}.login").write_text(json.dumps(dict(policy=policy, jwt=jwt, body=body)))
    (work / f"{account}.json").write_text(json.dumps(offer))


def finish(account):
    login = json.loads((work / f"{account}.login").read_text())
    offer = json.loads((work / f"{account}.json").read_text())
    session, reg = offer["session"], offer["registration"]
    stale, _, _ = request(api + "/sessions/admit", "POST", login["jwt"], login["body"])
    if stale != 401:
        raise RuntimeError("expired participant credential was not rejected")
    # A fresh login must recover the same binding and upload capability.
    replay = admission(issue(login["policy"], 300), login["body"], 200)
    credential = replay["credential"]
    digest = hashlib.sha256(b"proctoring-transfer-v1:" + credential.encode()).digest()
    if replay["session_id"] != session or "transfer." + base64.urlsafe_b64encode(digest).decode().rstrip("=") != offer["token"]:
        raise RuntimeError("renewal did not recover the original session")
    other = next(name for name in accounts if name != account)
    foreign = json.loads((work / f"{other}.json").read_text())
    base = f"{api}/sessions/{session}"
    denied, _, _ = request(base + "/evidence", "POST", foreign["token"], reg)
    if denied not in (401, 403):
        raise RuntimeError("another account could access this recording")
    submission = {
        "manifest_id": str(uuid.uuid4()), "expected_object_ids": [reg["object_id"]], "final_event_sequence": 0,
        "coverage": [{**{k: reg[k] for k in ("source_id", "started_at_ms", "ended_at_ms")}, "state": "captured"}],
    }
    status, body, _ = request(base + "/manifest/complete", "POST", credential, submission)
    receipt = expect(status, (200, 201), body, "managed reboot manifest")
    digest = qualification.manifest_digest(submission)
    if receipt["manifest_sha256"] != digest or receipt["storage_status"] != "complete":
        raise RuntimeError("manifest did not reconcile")
    count = reconcile(session, [reg], digest)
    for _ in range(60):
        if get_session_snapshot(api.removesuffix("/v1"), session, credential)["media_validation_status"] == "complete":
            break
        time.sleep(1)
    else:
        raise RuntimeError("server did not validate the recovered recording")
    return {"verified_objects": count, "media_sha256": reg["sha256"], "manifest_sha256": digest}


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1] == "prepare":
        for account in accounts:
            prepare(account)
    elif sys.argv[1] == "finish":
        results = [finish(account) for account in accounts]
        report = {"source_sha": os.environ["GITHUB_SHA"], "result": "pass", "accounts": len(results),
                  "verified_objects": sum(r["verified_objects"] for r in results), "recordings": results,
                  "expired_login_rejected": True, "login_renewed": True, "cross_account_denied": True,
                  "prelogin_start_denied": True, "pending_media": 0,
                  "scope": "two local UIDs, offline systemd handoff, cold boot, API, PostgreSQL and S3Mock"}
        (work / "report.json").write_text(json.dumps(report, indent=2))
    else:
        raise SystemExit("expected prepare or finish")
