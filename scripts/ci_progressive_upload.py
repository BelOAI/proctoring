"""Timed synthetic fMP4 stream through an isolated Compose API and S3Mock."""

import concurrent.futures
import hashlib
import json
import math
import os
import socket
import subprocess
import tempfile
import time
import urllib.request
import uuid
from pathlib import Path

from fmp4_linux_e2e import (
    expect, get_session_snapshot, participant_deadlines, qualification,
    request, synthetic, validate_compose_storage_url,
)

DISRUPTED = os.environ.get("DISRUPTED") == "1"
API = f"http://{socket.gethostbyname('server')}:8080" if DISRUPTED else "http://127.0.0.1:8080"
SOURCES = {"camera:0": "video/mp4", "microphone:0": "audio/mp4", "display:0": "video/mp4"}
RATE = 2 * 1024 * 1024  # bytes per second, only on the interrupted upload path
WINDOWS = 10
SECONDS = 30
REPORTS = Path("/reports")


def token(entitlement):
    keys = Path("/keys")
    kid = json.loads((keys / "synthetic-jwks.json").read_text())["keys"][0]["kid"]
    return synthetic.jwt_for_session(
        keys / "synthetic-oidc-private.pem", kid, "http://oidc:8765", "proctoring-synthetic",
        entitlement["host_reference"] or "synthetic:reviewer", entitlement, int(time.time()) + 3600,
    )


def call(url, credential, payload=None):
    status, body, _ = request(url, "GET" if payload is None else "POST", credential, payload)
    return expect(status, (200, 201), body, "progressive upload")


def admit(run_id):
    entitlement = {
        "id": f"progressive-{run_id}", "kind": "participant", "host_reference": f"synthetic:{run_id}",
        "collection_id": str(uuid.uuid4()), "session_id": None, "capture_policy_version": 1,
        "scopes": ["session:create", "session:write", "evidence:write"], **participant_deadlines(int(time.time())),
    }
    session = call(f"{API}/v1/sessions/admit", token(entitlement),
                   {"entitlement_id": entitlement["id"], "idempotency_key": run_id})
    reviewer = token(dict(entitlement, id=f"review-{run_id}", kind="reviewer",
                          host_reference=None, session_id=session["session_id"], scopes=["review:read"]))
    return session["session_id"], session["credential"], reviewer


def capture(directory, index):
    # Pace the encoder from a synthetic clock. Each file is independently decodable.
    video = directory / f"camera-{index}.mp4"
    audio = directory / f"microphone-{index}.mp4"
    display = directory / f"display-{index}.mp4"
    flags = ["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]
    subprocess.run([
        "ffmpeg", "-nostdin", "-v", "error", "-re", "-f", "lavfi", "-i",
        f"testsrc2=size=320x180:rate=8:duration={SECONDS}",
        "-re", "-f", "lavfi", "-i", f"sine=frequency={440 + index}:sample_rate=48000:duration={SECONDS}",
        "-re", "-f", "lavfi", "-i", f"testsrc=size=640x360:rate=8:duration={SECONDS}",
        "-map", "0:v", "-c:v", "libx264", "-profile:v", "baseline", "-bf", "0",
        "-g", "240", "-threads", "1", *flags, str(video),
        "-map", "1:a", "-c:a", "aac", "-b:a", "64k", *flags, str(audio),
        "-map", "2:v", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-profile:v", "baseline",
        "-bf", "0", "-g", "240", "-threads", "1", *flags, str(display),
    ], timeout=SECONDS + 20, check=True)
    return {"camera:0": video, "microphone:0": audio, "display:0": display}


def paced(data):
    start = time.monotonic()
    for offset in range(0, len(data), 32768):
        chunk = data[offset:offset + 32768]
        time.sleep(max(0, start + (offset + len(chunk)) / RATE - time.monotonic()))
        yield chunk


def wait_for(marker, timeout):
    deadline = time.monotonic() + timeout
    while not (REPORTS / marker).exists():
        if time.monotonic() >= deadline:
            raise RuntimeError(f"missing network transition: {marker}")
        time.sleep(0.1)


def publish(base, credential, source, path, index, finalized, stamp):
    fixture = synthetic.read_media_fixture(path, SOURCES[source])
    start = 1 + index * SECONDS * 1000
    registration = {
        "object_id": str(uuid.uuid4()), "source_id": source, "segment_index": index,
        "started_at_ms": start, "ended_at_ms": start + SECONDS * 1000,
        "media_profile": "fmp4-v1", "size_bytes": fixture["size"], "content_type": SOURCES[source],
        "sha256": fixture["sha256"], "content_md5": fixture["content_md5"],
    }
    started = stamp()
    offline_failures = 0
    if DISRUPTED and index == 2 and source == "camera:0":
        # The runner removed this client's adapter. Retry the same object
        # after the next full capture interval, never generate a replacement.
        for delay in (1, 2, 4):
            try:
                request(base + "/evidence", "POST", credential, registration, timeout=2)
            except OSError:
                offline_failures += 1
                time.sleep(delay)
            else:
                raise RuntimeError("network disconnect did not interrupt registration")
        wait_for("online", 90)
    upload = call(base + "/evidence", credential, registration)
    acknowledged = stamp()
    if upload["object_id"] != registration["object_id"] or upload["state"] != "uploading":
        raise RuntimeError("unexpected upload registration")
    validate_compose_storage_url(upload["upload_url"])
    headers = {**upload["required_headers"], "Content-Length": str(fixture["size"])}
    body = paced(fixture["bytes"]) if DISRUPTED else fixture["bytes"]
    put = urllib.request.Request(upload["upload_url"], data=body, headers=headers, method="PUT")
    with synthetic.HTTP_OPENER.open(put, timeout=30) as response:
        if response.status not in (200, 201, 204):
            raise RuntimeError("storage upload failed")
    uploaded = stamp()
    receipt = call(base + "/evidence/" + registration["object_id"] + "/complete",
                   credential, {"sha256": fixture["sha256"]})
    confirmed = stamp()
    return dict(registration, finalized_at_ms=finalized, transfer_started_at_ms=started,
                acknowledged_at_ms=acknowledged, uploaded_at_ms=uploaded, offline_failures=offline_failures,
                receipt={**{k: receipt[k] for k in ("object_id", "state", "size_bytes", "sha256")},
                         "confirmed_at_ms": confirmed})


def finish(base, session_id, credential, reviewer, windows):
    coverage = [dict(source_id=w["source_id"], started_at_ms=w["started_at_ms"],
                     ended_at_ms=w["ended_at_ms"], state="captured") for w in windows]
    submission = {"manifest_id": str(uuid.uuid4()), "expected_object_ids": [w["object_id"] for w in windows],
                  "final_event_sequence": 0, "coverage": coverage}
    receipt = call(base + "/manifest/complete", credential, submission)
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        session = get_session_snapshot(API, session_id, credential)
        if session["media_validation_status"] == "complete":
            break
        if session["media_validation_status"] == "failed":
            raise RuntimeError("progressive media validation failed")
        time.sleep(1)
    playback = call(base + "/playback?limit=100", reviewer)
    items = {item["object_id"]: item for item in playback["items"]}
    if playback.get("next_object_id") or set(items) != set(submission["expected_object_ids"]):
        raise RuntimeError("playback object set and capture differ")
    for window in windows:
        item = items[window["object_id"]]
        if item["sha256"] != window["sha256"] or item["source_id"] != window["source_id"]:
            raise RuntimeError("playback digest or source differs from capture")
        validate_compose_storage_url(item["url"])
        with synthetic.HTTP_OPENER.open(item["url"], timeout=20) as response:
            media = response.read(window["size_bytes"] + 1)
        if len(media) != window["size_bytes"] or hashlib.sha256(media).hexdigest() != window["sha256"]:
            raise RuntimeError("downloaded playback bytes differ from finalized media")
        subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", "pipe:0",
                        "-f", "null", "-"], input=media, timeout=30, check=True)
        window["playback_decoded"] = True
        window["media_validation_status"] = item["media_validation_status"]
    return {**submission, "receipt": receipt, "manifest_sha256": qualification.manifest_digest(submission),
            "session_media_validation_status": session["media_validation_status"]}


def main():
    run_id = str(uuid.uuid4())
    session_id, credential, reviewer = admit(run_id)
    base = f"{API}/v1/sessions/{session_id}"
    pending = []
    initial = get_session_snapshot(API, session_id, credential)
    empty = not pending and initial["revision"] == 1 and initial["status"] == "admitted"
    with tempfile.TemporaryDirectory() as root, concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        epoch = time.time_ns() // 1_000_000
        start = time.monotonic_ns()

        def stamp():
            return epoch + (time.monotonic_ns() - start) // 1_000_000

        for index in range(WINDOWS):
            if DISRUPTED and index == 2:
                for task in pending:
                    task.result(timeout=20)
                (REPORTS / "disconnect-request").touch()
                wait_for("offline", 30)
                disconnected = stamp()
            files = capture(Path(root), index)
            # FFmpeg can return one frame early. Publish only closed windows.
            deadline = epoch + 1 + (index + 1) * SECONDS * 1000
            while stamp() < deadline:
                time.sleep(max(0, deadline - stamp()) / 1000)
            finalized = stamp()
            for source, path in files.items():
                pending.append(pool.submit(publish, base, credential, source, path, index, finalized, stamp))
            for task in pending:
                if task.done():
                    task.result()
            if DISRUPTED and index == 3:
                queued = sum(not task.done() for task in pending)
                if queued != 2 * len(SOURCES):
                    raise RuntimeError("capture did not queue both offline windows")
                (REPORTS / "reconnect-request").touch()
                wait_for("online", 30)
                reconnected = stamp()
            print(f"Finalized window {index + 1}/{WINDOWS}", flush=True)
        stop = stamp()
        windows = [task.result(timeout=60) for task in pending]
        drained = stamp()
    manifest = finish(base, session_id, credential, reviewer, windows)
    # Serial registration-through-receipt time understates PUT capacity. Use
    # encoded media duration, excluding encoder overhead, for the required rate.
    bits = 8 * sum(w["size_bytes"] for w in windows)
    active_ms = sum(max(1, w["receipt"]["confirmed_at_ms"] - w["transfer_started_at_ms"]) for w in windows)
    run = {
        "schema_version": 1, "run_id": run_id, "artifact_version": os.environ["GITHUB_SHA"],
        "environment": "Real-time FFmpeg synthetic sources, disposable API, PostgreSQL and S3Mock",
        "capture_started_at_ms": epoch, "capture_stopped_at_ms": stop, "queue_initially_empty": empty,
        "aggregate_media_bits_per_sec": math.ceil(bits / (SECONDS * WINDOWS)),
        "available_upload_bits_per_sec": bits * 1000 // active_ms,
        "sources": [{"source_id": s, "windows": [w for w in windows if w["source_id"] == s]} for s in SOURCES],
        "manifest": manifest,
    }
    name = "disrupted" if DISRUPTED else "progressive"
    (REPORTS / f"{name}-run.json").write_text(json.dumps(run, indent=2))
    report = qualification.qualify(run)
    report["playback_decoded"] = sum(w["playback_decoded"] for w in windows)
    report["remaining_uploads"] = sum(not task.done() for task in pending)
    report["final_drain_ms"] = drained - stop
    if DISRUPTED:
        offline = [w for w in windows if w["segment_index"] in (2, 3)]
        failures = sum(w["offline_failures"] for w in windows)
        if (failures != 3 or len(offline) != queued or reconnected - disconnected < 60_000 - 1000
                or any(w["receipt"]["confirmed_at_ms"] >= stop for w in offline)
                or any(w["uploaded_at_ms"] - w["acknowledged_at_ms"] + 1 < 1000 * w["size_bytes"] / RATE
                       for w in windows)):
            raise RuntimeError("interruption, rate limit or backlog recovery did not reconcile")
        report["disruption"] = {"disconnected_ms": reconnected - disconnected,
                                "failed_registrations": failures, "queued_offline": queued,
                                "recovered_before_stop": len(offline), "limit_bytes_per_second": RATE}
    report["limitations"].append("Synthetic encoder and serial test uploader on a local container network. "
                                  "Physical capture, desktop performance and provider capacity remain unverified.")
    (REPORTS / f"{name}-report.json").write_text(json.dumps(report, indent=2))
    if report["result"] != "pass" or report["object_count"] != WINDOWS * len(SOURCES):
        raise RuntimeError(f"progressive reconciliation failed: {report['failures']}")
    print(f"PASS {len(windows)} verified windows in {stop - epoch} ms")


if __name__ == "__main__":
    main()
