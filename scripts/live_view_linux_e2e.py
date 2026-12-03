#!/usr/bin/env python3
"""Qualify LiveKit leases and recording continuity on an isolated Linux Compose stack."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
sys.path.insert(0, str(SCRIPTS))
import synthetic_control_load as synthetic  # noqa: E402


def request(url: str, method: str, token: str | None = None,
            body: dict[str, Any] | None = None) -> tuple[int, bytes]:
    data = json.dumps(body, separators=(",", ":")).encode() if body is not None else None
    headers = {"Accept": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            return response.status, response.read(1024 * 1024)
    except urllib.error.HTTPError as error:
        return error.code, error.read(1024 * 1024)


def checked(url: str, method: str, token: str | None, body: dict[str, Any] | None,
            expected: tuple[int, ...], phase: str) -> dict[str, Any]:
    status, raw = request(url, method, token, body)
    if status not in expected:
        raise RuntimeError(f"{phase} returned HTTP {status}: {raw[:300].decode('utf-8', 'replace')}")
    if not raw:
        return {}
    value = json.loads(raw)
    if not isinstance(value, dict):
        raise RuntimeError(f"{phase} returned an unexpected response")
    return value


async def exercise_livekit(api: str, session_id: str, credential: str,
                           reviewer_token: str) -> dict[str, Any]:
    active_deadline = time.monotonic() + 25
    while time.monotonic() < active_deadline:
        status, raw = request(f"{api}/v1/sessions/{session_id}", "GET", credential)
        if status == 200 and json.loads(raw).get("status") in ("recording", "uploading"):
            break
        await asyncio.sleep(0.25)
    else:
        raise RuntimeError("virtual capture did not activate the session before the live-view lease")
    # The desktop runner orchestrates Compose; its test container owns the SDK.
    import livekit.rtc as rtc

    base = f"{api}/v1/sessions/{session_id}/live-view"
    viewer_id, publisher_id = str(uuid.uuid4()), str(uuid.uuid4())
    viewer = checked(f"{base}/leases", "POST", reviewer_token,
                     {"lease_id": viewer_id}, (200,), "viewer lease")
    if viewer.get("role") != "viewer" or not viewer.get("token"):
        raise RuntimeError("viewer lease omitted its LiveKit grant")
    checked(f"{base}/consents", "POST", credential,
            {"source": "screen_share", "policy_version": 1}, (200,), "screen-share consent")
    publisher = checked(f"{base}/publisher", "POST", credential,
                        {"lease_id": publisher_id}, (200,), "publisher lease")
    if publisher.get("role") != "publisher" or not publisher.get("token"):
        raise RuntimeError("publisher lease omitted its LiveKit grant")

    viewer_room = rtc.Room()
    publisher_room = rtc.Room()
    first_frame: asyncio.Future[float] = asyncio.get_running_loop().create_future()
    publisher_left: asyncio.Future[float] = asyncio.get_running_loop().create_future()
    frame_streams: list[rtc.VideoStream] = []

    async def collect_frames(track: rtc.RemoteVideoTrack) -> None:
        stream = rtc.VideoStream(track)
        frame_streams.append(stream)
        async for event in stream:
            if not first_frame.done():
                first_frame.set_result(time.monotonic())
                break

    @viewer_room.on("track_subscribed")
    def on_track(track: rtc.Track, _publication: rtc.RemoteTrackPublication,
                 _participant: rtc.RemoteParticipant) -> None:
        if track.kind == rtc.TrackKind.KIND_VIDEO:
            asyncio.create_task(collect_frames(track))

    @viewer_room.on("participant_disconnected")
    def on_participant_disconnected(participant: rtc.RemoteParticipant) -> None:
        if participant.identity == publisher.get("participant_identity") and not publisher_left.done():
            publisher_left.set_result(time.monotonic())

    try:
        await viewer_room.connect(viewer["livekit_url"], viewer["token"])
        await publisher_room.connect(publisher["livekit_url"], publisher["token"])
        width, height = 320, 180
        source = rtc.VideoSource(width, height)
        track = rtc.LocalVideoTrack.create_video_track("synthetic-screen", source)
        options = rtc.TrackPublishOptions(source=rtc.TrackSource.SOURCE_SCREENSHARE)
        await publisher_room.local_participant.publish_track(track, options)

        async def publish_virtual_frames() -> None:
            tick = 0
            while publisher_room.isconnected():
                # Deterministic animated RGB pattern, generated in memory; no host device is opened.
                pixels = bytearray(width * height * 3)
                for y in range(height):
                    for x in range(width):
                        offset = (y * width + x) * 3
                        pixels[offset:offset + 3] = bytes(((x + tick) % 256, (y * 2) % 256, 180))
                frame = rtc.VideoFrame(width, height, rtc.VideoBufferType.RGB24, bytes(pixels))
                source.capture_frame(frame)
                tick += 5
                await asyncio.sleep(0.1)

        publishing = asyncio.create_task(publish_virtual_frames())
        try:
            before = time.monotonic()
            await asyncio.wait_for(first_frame, timeout=15)
            frame_latency_ms = int((first_frame.result() - before) * 1000)
            if frame_latency_ms < 0 or frame_latency_ms > 15_000:
                raise RuntimeError("first decoded LiveKit frame exceeded 15 seconds")

            revoke_started = time.monotonic()
            checked(f"{base}/consents/screen_share", "DELETE", credential, None,
                    (204,), "screen-share consent revocation")
            await asyncio.wait_for(publisher_left, timeout=10)
            eviction_ms = int((publisher_left.result() - revoke_started) * 1000)
            await asyncio.sleep(1)
            if any(p.identity == publisher.get("participant_identity")
                   for p in viewer_room.remote_participants.values()):
                raise RuntimeError("revoked publisher remained in the LiveKit room")
        finally:
            publishing.cancel()
            try:
                await publishing
            except asyncio.CancelledError:
                pass
        return {"viewer_lease": "passed", "publisher_lease": "passed",
                "first_decoded_frame_ms": frame_latency_ms,
                "publisher_eviction_after_consent_revoke_ms": eviction_ms,
                "publisher_identity_removed": True}
    finally:
        for stream in frame_streams:
            await stream.aclose()
        await publisher_room.disconnect()
        await viewer_room.disconnect()


def inside_compose() -> int:
    api = os.environ.get("FMP4_E2E_API_URL", "http://server:8080").rstrip("/")
    issuer = os.environ.get("FMP4_E2E_ISSUER", "http://oidc:8765")
    reports = Path("/reports")
    reports.mkdir(parents=True, exist_ok=True)
    run_id, collection_id = str(uuid.uuid4()), str(uuid.uuid4())
    try:
        key_dir = Path("/keys")
        jwks = json.loads((key_dir / "synthetic-jwks.json").read_text())
        key_path, kid = key_dir / "synthetic-oidc-private.pem", jwks["keys"][0]["kid"]
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            try:
                if request(f"{api}/readyz", "GET")[0] == 200:
                    break
            except OSError:
                pass
            time.sleep(1)
        else:
            raise RuntimeError("server was not ready")

        now = int(time.time())
        host_ref, entitlement_id = f"synthetic:live-view:{run_id}", f"live-view-{run_id}"
        entitlement = {"id": entitlement_id, "kind": "participant", "host_reference": host_ref,
                       "session_id": None, "collection_id": collection_id,
                       "scopes": ["session:create", "session:write", "evidence:write", "live:publish"],
                       "capture_policy_version": 1, "recording_deadline": now + 3600,
                       "upload_deadline": now + 3600 + 7 * 86400,
                       "retention_deadline": now + 31 * 86400}
        host_token = synthetic.jwt_for_session(key_path, kid, issuer, "proctoring-synthetic",
                                                host_ref, entitlement, now + 3600)
        admitted = checked(f"{api}/v1/sessions/admit", "POST", host_token,
                           {"entitlement_id": entitlement_id,
                            "idempotency_key": str(uuid.uuid4())}, (200, 201), "session admission")
        session_id, credential = admitted["session_id"], admitted["credential"]
        reviewer = {"id": f"live-review-{run_id}", "kind": "reviewer", "host_reference": None,
                    "session_id": session_id, "collection_id": collection_id,
                    "scopes": ["live:view"], "capture_policy_version": 1,
                    "recording_deadline": now + 3600, "upload_deadline": now + 3600 + 7 * 86400,
                    "retention_deadline": now + 31 * 86400}
        reviewer_token = synthetic.jwt_for_session(key_path, kid, issuer, "proctoring-synthetic",
                                                   f"synthetic:reviewer:{run_id}", reviewer, now + 3600)

        capture_json, capture_xml = reports / "continuity-virtual-capture.json", reports / "continuity-virtual-capture.xml"
        env = {"PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
               "PROCTORING_VIRTUAL_SESSION_CREDENTIAL": credential}
        capture = subprocess.Popen([
            "/usr/local/bin/proctoring-virtual-capture", "--source-scope", "virtualized-ci-only",
            "--source-sha", os.environ.get("GITHUB_SHA", "local-live-view-e2e"),
            "--duration-seconds", "10", "--interval-seconds", "5", "--json-report", str(capture_json),
            "--junit-report", str(capture_xml), "--test-api-upstream", api, "--session-id", session_id,
        ], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        live_report = asyncio.run(exercise_livekit(api, session_id, credential, reviewer_token))
        if capture.poll() is not None:
            raise RuntimeError("virtual capture completed before the consent revocation; continuity was not concurrent")
        stdout, stderr = capture.communicate(timeout=8 * 60)
        if capture.returncode:
            raise RuntimeError(f"virtual recording failed: {stderr[-400:]}")
        if not capture_json.is_file():
            raise RuntimeError("virtual recording omitted its report")
        capture_report = json.loads(capture_json.read_text())
        if capture_report.get("status") != "passed" or capture_report.get("manifest", {}).get("status") != "complete":
            raise RuntimeError("recording did not remain continuous and complete across LiveKit revoke")
        if len(capture_report.get("segments", [])) != 14 or len(capture_report.get("receipts", [])) != 14:
            raise RuntimeError("recording continuity evidence omitted source-derived segments or receipts")
        report = {"schema_version": 1, "status": "passed", "server_environment": "compose_postgresql_s3mock_livekit_redis",
                  "session_id": session_id, "live_view": live_report,
                  "recording_continuity": {"status": "passed", "segment_count": 14,
                                            "receipt_count": 14, "manifest_status": "complete",
                                            "capture_report": capture_json.name},
                  "physical_capture_devices_used": False}
        (reports / "live-view-linux-e2e.json").write_text(json.dumps(report, indent=2) + "\n")
        print("LiveKit Linux E2E passed")
        return 0
    except Exception as error:
        failure = {"schema_version": 1, "status": "failed", "error": str(error)[:800]}
        (reports / "live-view-linux-e2e.json").write_text(json.dumps(failure, indent=2) + "\n")
        print(f"LiveKit Linux E2E failed: {error}", file=sys.stderr)
        return 1


def run_compose(output_dir: Path, port: int) -> int:
    docker = shutil.which("docker")
    if not docker:
        print("docker is required for the Linux LiveKit E2E harness", file=sys.stderr)
        return 2
    compose = [docker, "compose", "-f", str(SCRIPTS / "live_view_linux_e2e_compose.yml")]
    with tempfile.TemporaryDirectory(prefix="live-view-linux-e2e-") as temp:
        temp_path = Path(temp)
        keys, reports = temp_path / "keys", temp_path / "reports"
        reports.mkdir()
        synthetic.create_keypair(keys, "live-view-linux-e2e")
        env = os.environ.copy()
        env.update({"FMP4_E2E_REPO": str(ROOT), "FMP4_E2E_KEY_DIR": str(keys),
                    "FMP4_E2E_REPORT_DIR": str(reports), "FMP4_E2E_API_PORT": str(port)})
        status = 1
        try:
            started = subprocess.run(compose + ["up", "-d", "--build", "server"], env=env, timeout=40 * 60)
            if started.returncode:
                subprocess.run(compose + ["logs", "--no-color"], env=env, check=False, timeout=60)
            else:
                status = subprocess.run(compose + ["--profile", "runner", "run", "--build", "--rm", "runner"],
                                        env=env, timeout=25 * 60).returncode
                subprocess.run(compose + ["logs", "--no-color", "server", "livekit"], env=env,
                               check=False, timeout=60)
        finally:
            down = subprocess.run(compose + ["down", "--volumes", "--remove-orphans"], env=env,
                                  check=False, timeout=120)
        output_dir.mkdir(parents=True, exist_ok=True)
        for item in reports.iterdir():
            shutil.copy2(item, output_dir / item.name)
        if down.returncode:
            print("warning: Compose cleanup returned nonzero", file=sys.stderr)
        return status


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inside-compose", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--output-dir", type=Path, default=Path("artifacts/live-view-linux-e2e"))
    parser.add_argument("--port", type=int, default=18081)
    args = parser.parse_args()
    return inside_compose() if args.inside_compose else run_compose(args.output_dir, args.port)


if __name__ == "__main__":
    raise SystemExit(main())
