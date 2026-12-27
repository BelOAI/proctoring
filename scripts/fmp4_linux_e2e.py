#!/usr/bin/env python3
"""Run a disposable Linux API/storage/media-validation fMP4 integration check.

The Compose wrapper starts PostgreSQL, S3Mock, a synthetic OIDC JWKS endpoint,
and the repository server. The runner submits repository fMP4 fixtures and
invokes the Rust virtual client against a separately admitted Compose session.
It does not launch the desktop app or claim live capture qualification.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
VIDEO_FIXTURE = ROOT / "crates/contracts/tests/fixtures/fmp4-video.mp4"
AUDIO_FIXTURE = ROOT / "crates/contracts/tests/fixtures/fmp4-audio.mp4"


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(module)
    return module


synthetic = load_module("synthetic_control_load", SCRIPTS / "synthetic_control_load.py")
qualification = load_module("fmp4_qualification_report", SCRIPTS / "fmp4_qualification_report.py")


def request(url: str, method: str, token: str | None = None,
            body: dict[str, Any] | None = None, raw: bytes | None = None,
            headers: dict[str, str] | None = None, timeout: float = 30) -> tuple[int, bytes, dict[str, str]]:
    data = raw if raw is not None else (
        json.dumps(body, separators=(",", ":")).encode() if body is not None else None
    )
    outgoing = {"Accept": "application/json"}
    if body is not None:
        outgoing["Content-Type"] = "application/json"
    if token:
        outgoing["Authorization"] = f"Bearer {token}"
    if headers:
        outgoing.update(headers)
    req = urllib.request.Request(url, data=data, headers=outgoing, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as response:
            return response.status, response.read(2 * 1024 * 1024), dict(response.headers.items())
    except urllib.error.HTTPError as error:
        return error.code, error.read(2 * 1024 * 1024), dict(error.headers.items())


def expect(status: int, expected: tuple[int, ...], body: bytes, phase: str) -> dict[str, Any]:
    if status not in expected:
        raise RuntimeError(f"{phase} returned HTTP {status}: {body[:400].decode('utf-8', 'replace')}")
    if not body:
        return {}
    try:
        value = json.loads(body)
    except json.JSONDecodeError as error:
        raise RuntimeError(f"{phase} returned invalid JSON") from error
    if not isinstance(value, dict):
        raise RuntimeError(f"{phase} returned an unexpected response")
    return value


def check_analysis_rotation(api: str, session_id: str, job_id: str, worker_id: str,
                            secret: str, original: str, expected: dict[str, str]) -> str:
    internal = f"{api}/internal/v1/analysis"
    audio = f"{internal}/sessions/{session_id}/audio"

    def verify(token: str) -> None:
        status, body, _ = request(audio, "GET", token)
        page = expect(status, (200,), body, "task-scoped audio read")
        items = page.get("items", [])
        if (page.get("next_object_id") or len(items) != len(expected)
                or {i["object_id"]: i["sha256"] for i in items} != expected
                or any(i["content_type"] != "audio/mp4" or not i.get("url")
                       or i["media_validation_status"] != "valid" for i in items)):
            raise RuntimeError("analysis grant did not return exactly the expected verified audio")
        for url in (f"{api}/v1/sessions/{session_id}/playback",
                    f"{api}/v1/sessions/{session_id}/annotations",
                    f"{internal}/sessions/{uuid.uuid4()}/audio"):
            if request(url, "GET", token)[0] not in (401, 403):
                raise RuntimeError("analysis grant allowed out-of-scope access")

    verify(original)
    status, body, _ = request(f"{internal}/jobs/{job_id}/heartbeat", "POST",
                              body={"worker_id": worker_id}, headers={"Authorization": f"Bearer {secret}"})
    rotated = expect(status, (200,), body, "heartbeat analysis job").get("task_credential")
    if not rotated or rotated == original:
        raise RuntimeError("heartbeat did not rotate the task-scoped credential")
    if request(audio, "GET", original)[0] not in (401, 403):
        raise RuntimeError("heartbeat left the old task credential usable")
    verify(rotated)
    return rotated


def assert_session_revision(snapshot: dict[str, Any], expected: int, phase: str) -> int:
    observed = snapshot.get("revision")
    if type(observed) is not int or observed != expected:
        raise RuntimeError(
            f"{phase} session revision/outbox invariant failed: expected {expected}, observed {observed!r}"
        )
    return observed


def assert_upload_revision(snapshot: dict[str, Any], minimum: int, validated_limit: int,
                           previous: int, phase: str) -> int:
    # Every verification can now cause a concurrent media-validation revision.
    # The final count still has to reconcile exactly after all workers finish.
    observed = snapshot.get("revision")
    if type(observed) is not int or observed <= previous or not minimum <= observed <= minimum + validated_limit:
        raise RuntimeError(f"{phase} revision/outbox invariant failed at {observed!r}")
    return observed


def get_session_snapshot(api: str, session_id: str, credential: str) -> dict[str, Any]:
    status, body, _ = request(f"{api}/v1/sessions/{session_id}", "GET", credential)
    return expect(status, (200,), body, "session status read")


def participant_deadlines(now: int, recording_seconds: int = 3600) -> dict[str, int]:
    recording_deadline = now + recording_seconds
    return {
        "recording_deadline": recording_deadline,
        "upload_deadline": recording_deadline + 7 * 86400,
        "retention_deadline": now + 31 * 86400,
    }


def run_virtual_client_against_compose(
    api: str,
    issuer: str,
    key_path: Path,
    kid: str,
    run_id: str,
    collection_id: str,
    now_s: int,
    report_dir: Path,
) -> dict[str, Any]:
    entitlement_id = f"fmp4-virtual-client-{run_id}"
    host_reference = f"synthetic:virtual-client:{run_id}"
    entitlement = {
        "id": entitlement_id,
        "kind": "participant",
        "host_reference": host_reference,
        "session_id": None,
        "collection_id": collection_id,
        "scopes": ["session:create", "session:write", "evidence:write"],
        "capture_policy_version": 1,
        **participant_deadlines(now_s),
    }
    host_token = synthetic.jwt_for_session(
        key_path,
        kid,
        issuer,
        "proctoring-synthetic",
        host_reference,
        entitlement,
        now_s + 3600,
    )
    status, body, _ = request(
        f"{api}/v1/sessions/admit",
        "POST",
        host_token,
        {"entitlement_id": entitlement_id, "idempotency_key": str(uuid.uuid4())},
    )
    admitted = expect(status, (200, 201), body, "virtual-client session admission")
    session_id = admitted.get("session_id")
    credential = admitted.get("credential")
    if not isinstance(session_id, str) or not isinstance(credential, str) or not credential:
        raise RuntimeError("virtual-client admission omitted its session credential")

    json_path = report_dir / "fmp4-virtual-client-report.json"
    junit_path = report_dir / "fmp4-virtual-client-report.xml"
    client_env = {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "PROCTORING_VIRTUAL_SESSION_CREDENTIAL": credential,
    }
    result = subprocess.run(
        [
            "/usr/local/bin/proctoring-virtual-capture",
            "--source-scope",
            "virtualized-ci-only",
            "--source-sha",
            os.environ.get("GITHUB_SHA", "local-compose-e2e"),
            "--duration-seconds",
            "10",
            "--interval-seconds",
            "5",
            "--json-report",
            str(json_path),
            "--junit-report",
            str(junit_path),
            "--test-api-upstream",
            api,
            "--session-id",
            session_id,
        ],
        env=client_env,
        capture_output=True,
        text=True,
        timeout=10 * 60,
        check=False,
    )
    if result.returncode:
        diagnostic = result.stderr[-500:].strip()
        raise RuntimeError(
            f"Rust virtual client failed against Compose API (exit {result.returncode}): {diagnostic}"
        )
    if not json_path.is_file():
        raise RuntimeError("Rust virtual client did not write its JSON report")
    report = json.loads(json_path.read_text(encoding="utf-8"))
    report_bytes = json_path.read_text(encoding="utf-8")
    if credential in report_bytes:
        raise RuntimeError("Rust virtual-client report leaked the admitted credential")
    if report.get("status") != "passed" or report.get("server_environment") != "compose_postgresql_s3mock":
        raise RuntimeError("Rust virtual client report did not confirm the Compose server path")
    if report.get("session_id") != session_id or report.get("manifest", {}).get("status") != "complete":
        raise RuntimeError("Rust virtual client did not complete its admitted server session")
    if len(report.get("segments", [])) != 14 or len(report.get("receipts", [])) != 14:
        raise RuntimeError("Rust virtual client report omitted source-derived segments or receipts")
    confirmations = report.get("first_storage_confirmation_seconds_by_source", {})
    if len(confirmations) != 7 or any(value > 60 for value in confirmations.values()):
        raise RuntimeError("Rust virtual client did not confirm each source within 60 seconds")
    scenarios = report.get("failure_scenarios", [])
    required_scenarios = {
        "permission_denial",
        "source_disappearing",
        "sleep_resume",
        "disk_pressure",
        "crash_before_finalize",
        "crash_after_finalize",
        "interrupted_put_multipart",
        "lost_server_response",
        "corrupt_segment",
    }
    observed_ids = [item.get("scenario") for item in scenarios]
    if (set(observed_ids) != required_scenarios or len(observed_ids) != len(required_scenarios)
            or any(item.get("status") != "executed" or not item.get("evidence") for item in scenarios)):
        raise RuntimeError("Rust virtual client did not execute and evidence every required failure scenario")
    return report


def validate_compose_storage_url(url: str) -> urllib.parse.ParseResult:
    parsed = urllib.parse.urlparse(url)
    if (parsed.scheme != "http" or parsed.hostname != "s3" or parsed.port != 9090
            or parsed.username or parsed.password):
        raise RuntimeError("signed storage URL did not target the isolated Compose S3Mock service")
    return parsed


def inside_compose(args: argparse.Namespace) -> int:
    api = os.environ.get("FMP4_E2E_API_URL", "http://server:8080").rstrip("/")
    issuer = os.environ.get("FMP4_E2E_ISSUER", "http://oidc:8765")
    report_dir = Path("/reports")
    report_dir.mkdir(parents=True, exist_ok=True)
    run_id, collection_id = str(uuid.uuid4()), str(uuid.uuid4())
    started_wall_ms = int(time.time() * 1000)
    started_mono = time.monotonic()
    try:
        key_dir = Path("/keys")
        jwks = json.loads((key_dir / "synthetic-jwks.json").read_text(encoding="utf-8"))
        key_path = key_dir / "synthetic-oidc-private.pem"
        if not key_path.is_file() or not jwks.get("keys"):
            raise RuntimeError("synthetic OIDC key material is missing")
        kid = jwks["keys"][0]["kid"]
        readiness_deadline = time.monotonic() + 120
        while True:
            try:
                health_status, health_body, _ = request(f"{api}/readyz", "GET", timeout=3)
                if health_status == 200:
                    break
            except (OSError, TimeoutError):
                pass
            if time.monotonic() >= readiness_deadline:
                raise RuntimeError("server did not become ready within 120 seconds")
            time.sleep(1)

        now_s = int(time.time())
        entitlement_id = f"fmp4-e2e-{run_id}"
        entitlement = {
            "id": entitlement_id, "kind": "participant", "host_reference": f"synthetic:{run_id}",
            "session_id": None, "collection_id": collection_id,
            "scopes": ["session:create", "session:write", "evidence:write"],
            "capture_policy_version": 1, "recording_deadline": now_s + 3600,
            "upload_deadline": now_s + 3600 + 7 * 86400,
            "retention_deadline": now_s + 31 * 86400,
        }
        host_token = synthetic.jwt_for_session(
            key_path, kid, issuer, "proctoring-synthetic", f"synthetic:{run_id}", entitlement, now_s + 3600
        )
        status, body, _ = request(
            f"{api}/v1/sessions/admit", "POST", host_token,
            {"entitlement_id": entitlement_id, "idempotency_key": str(uuid.uuid4())},
        )
        admitted = expect(status, (200, 201), body, "session admission")
        session_id, credential = admitted["session_id"], admitted["credential"]
        revision_checks = [{
            "stage": "admission",
            "revision": assert_session_revision(
                get_session_snapshot(api, session_id, credential), 1, "admission"
            ),
        }]
        reviewer_entitlement = {
            "id": f"fmp4-review-{run_id}", "kind": "reviewer", "host_reference": None,
            "session_id": session_id, "collection_id": collection_id,
            "scopes": ["review:read", "review:annotate"], "capture_policy_version": 1,
            "recording_deadline": now_s + 3600, "upload_deadline": now_s + 3600 + 7 * 86400,
            "retention_deadline": now_s + 31 * 86400,
        }
        reviewer_token = synthetic.jwt_for_session(
            key_path, kid, issuer, "proctoring-synthetic", f"synthetic:reviewer:{run_id}",
            reviewer_entitlement, now_s + 3600,
        )
        expected_session_revision = 1
        # Include an authoritative coverage gap so the browser review surface
        # exercises a real non-playable interval from the Compose API.
        gap_event = {
            "sequence": 1,
            "kind": "capture.coverage_gap",
            "occurred_at_ms": int(time.time() * 1000),
            "payload": {"sourceId": "camera:0", "startedAtMs": 2_000, "endedAtMs": 3_000},
        }
        status, body, _ = request(
            f"{api}/v1/sessions/{session_id}/events", "POST", credential, {"events": [gap_event]}
        )
        gap_ack = expect(status, (200,), body, "coverage gap event submission")
        if gap_ack.get("acknowledged_sequence") != 1:
            raise RuntimeError("coverage gap event was not durably acknowledged")
        expected_session_revision += 1
        revision_checks.append({"stage": "coverage gap event", "revision": assert_session_revision(
            get_session_snapshot(api, session_id, credential), expected_session_revision,
            "coverage gap event",
        )})
        started_wall_ms = int(time.time() * 1000)

        fixtures = [
            ("camera:0", VIDEO_FIXTURE, "video/mp4"),
            ("microphone:0", AUDIO_FIXTURE, "audio/mp4"),
        ]
        sources: list[dict[str, Any]] = []
        e2e_objects: list[dict[str, Any]] = []
        finalization_baseline = int(time.time() * 1000)
        for source_index, (source_id, fixture_path, content_type) in enumerate(fixtures):
            fixture = synthetic.read_media_fixture(fixture_path, content_type)
            windows: list[dict[str, Any]] = []
            for segment_index in range(2):
                object_id = str(uuid.uuid4())
                # Session-relative intervals are the exact values sent to the
                # server. They describe the fixture contract, not captured frames.
                started_at_ms = 1_000 + segment_index * (2_000 if source_id == "camera:0" else 1_000)
                ended_at_ms = started_at_ms + 1_000
                finalized_at_ms = int(time.time() * 1000)
                transfer_started_at_ms = int(time.time() * 1000)
                registration = {
                    "object_id": object_id, "source_id": source_id,
                    "segment_index": segment_index, "started_at_ms": started_at_ms,
                    "ended_at_ms": ended_at_ms, "size_bytes": fixture["size"],
                    "content_type": content_type, "media_profile": "fmp4-v1",
                    "sha256": fixture["sha256"], "content_md5": fixture["content_md5"],
                }
                status, body, _ = request(
                    f"{api}/v1/sessions/{session_id}/evidence", "POST", credential, registration
                )
                upload = expect(status, (200, 201), body, "evidence registration")
                if upload.get("object_id") != object_id or upload.get("state") != "uploading":
                    raise RuntimeError("evidence registration did not return the expected upload")
                expected_session_revision += 1
                observed_revision = assert_upload_revision(
                    get_session_snapshot(api, session_id, credential), expected_session_revision,
                    len(e2e_objects), revision_checks[-1]["revision"], "evidence registration",
                )
                revision_checks.append({"stage": "evidence registration", "revision": observed_revision})
                ack_ms = int(time.time() * 1000)
                storage_url = upload.get("upload_url")
                required_headers = upload.get("required_headers")
                if not isinstance(storage_url, str) or not isinstance(required_headers, dict):
                    raise RuntimeError("evidence registration omitted the signed storage upload")
                validate_compose_storage_url(storage_url)
                put = urllib.request.Request(storage_url, data=fixture["bytes"],
                                             headers=required_headers, method="PUT")
                try:
                    with synthetic.HTTP_OPENER.open(put, timeout=30) as response:
                        if response.status not in (200, 201, 204):
                            raise RuntimeError(f"object PUT returned HTTP {response.status}")
                except urllib.error.HTTPError as error:
                    raise RuntimeError(f"object PUT returned HTTP {error.code}") from error
                uploaded_at_ms = int(time.time() * 1000)
                status, body, _ = request(
                    f"{api}/v1/sessions/{session_id}/evidence/{object_id}/complete",
                    "POST", credential, {"sha256": fixture["sha256"]},
                )
                receipt = expect(status, (200,), body, "storage checksum confirmation")
                confirmed_at_ms = int(time.time() * 1000)
                if (receipt.get("object_id") != object_id or receipt.get("state") != "verified"
                        or receipt.get("size_bytes") != fixture["size"]
                        or receipt.get("sha256") != fixture["sha256"]):
                    raise RuntimeError("storage receipt did not match uploaded bytes")
                expected_session_revision += 1
                observed_revision = assert_upload_revision(
                    get_session_snapshot(api, session_id, credential), expected_session_revision,
                    len(e2e_objects) + 1, revision_checks[-1]["revision"], "storage verification",
                )
                revision_checks.append({"stage": "storage verification", "revision": observed_revision})
                window = {
                    **registration, "finalized_at_ms": finalized_at_ms,
                    "transfer_started_at_ms": transfer_started_at_ms,
                    "acknowledged_at_ms": ack_ms, "uploaded_at_ms": uploaded_at_ms,
                    "receipt": {"object_id": object_id, "state": "verified",
                                "size_bytes": fixture["size"], "sha256": fixture["sha256"],
                                "confirmed_at_ms": confirmed_at_ms},
                }
                windows.append(window)
                e2e_objects.append({"object_id": object_id, "source_id": source_id,
                                    "fixture": fixture_path.name, "sha256": fixture["sha256"]})
            sources.append({"source_id": source_id, "windows": windows})

        coverage = [
            {"source_id": source["source_id"], "started_at_ms": window["started_at_ms"],
             "ended_at_ms": window["ended_at_ms"], "state": "captured"}
            for source in sources for window in source["windows"]
        ]
        coverage.append({"source_id": "camera:0", "started_at_ms": 2_000,
                         "ended_at_ms": 3_000, "state": "gap"})
        manifest_id = str(uuid.uuid4())
        manifest_request = {
            "manifest_id": manifest_id,
            "expected_object_ids": [window["object_id"] for source in sources for window in source["windows"]],
            "coverage": coverage, "final_event_sequence": 1,
        }
        status, body, _ = request(
            f"{api}/v1/sessions/{session_id}/manifest/complete", "POST", credential, manifest_request
        )
        manifest_receipt = expect(status, (200, 201), body, "manifest completion")
        expected_digest = qualification.manifest_digest(manifest_request)
        if (manifest_receipt.get("manifest_id") != manifest_id
                or manifest_receipt.get("manifest_sha256") != expected_digest):
            raise RuntimeError("manifest receipt does not bind the submitted coverage and objects")
        if manifest_receipt.get("storage_status") != "complete" or manifest_receipt.get("object_count") != 4:
            raise RuntimeError("manifest receipt did not complete for all four verified fixtures")
        expected_session_revision += 1
        observed_revision = assert_upload_revision(
            get_session_snapshot(api, session_id, credential), expected_session_revision,
            5, revision_checks[-1]["revision"], "manifest completion",
        )
        revision_checks.append({"stage": "manifest completion", "revision": observed_revision})

        manifest_revision = observed_revision
        deadline = time.monotonic() + 90
        playback: dict[str, Any] = {}
        snapshot: dict[str, Any] = {}
        while time.monotonic() < deadline:
            status, body, _ = request(f"{api}/v1/sessions/{session_id}/playback", "GET", reviewer_token)
            playback = expect(status, (200,), body, "playback status read")
            snapshot = get_session_snapshot(api, session_id, credential)
            items = playback.get("items", [])
            if len(items) == 4 and all(item.get("media_validation_status") == "valid" for item in items):
                break
            if any(item.get("media_validation_status") in ("invalid", "unavailable") for item in items):
                failed = [
                    {
                        "object_id": item.get("object_id"),
                        "source_id": item.get("source_id"),
                        "content_type": item.get("content_type"),
                        "media_validation_status": item.get("media_validation_status"),
                    }
                    for item in items
                    if item.get("media_validation_status") in ("invalid", "unavailable")
                ]
                raise RuntimeError(
                    "server media validator rejected or could not validate uploaded fixtures: "
                    + json.dumps(failed, sort_keys=True)
                )
            time.sleep(1)
        items = playback.get("items", [])
        if len(items) != 4 or any(item.get("media_validation_status") != "valid" for item in items):
            raise RuntimeError("server media validation did not finish valid for all four fixtures")
        if snapshot.get("media_validation_status") != "complete":
            raise RuntimeError("session media_validation_status did not reach complete")
        expected_session_revision += 5  # Four object validation rows and the aggregate status update.
        observed_revision = assert_session_revision(snapshot, expected_session_revision, "media validation completion")
        revision_checks.append({"stage": "media validation completion", "revision": observed_revision})
        validation_status_by_id = {
            item.get("object_id"): item.get("media_validation_status") for item in items
        }
        for source in sources:
            for window in source["windows"]:
                window["media_validation_status"] = validation_status_by_id.get(window["object_id"])

        coverage_status, coverage_body, _ = request(
            f"{api}/v1/sessions/{session_id}/coverage", "GET", reviewer_token,
        )
        coverage_page = expect(coverage_status, (200,), coverage_body, "review coverage read")
        if not any(item.get("source_id") == "camera:0" and item.get("state") == "gap"
                   and item.get("started_at_ms") == 2_000 and item.get("ended_at_ms") == 3_000
                   for item in coverage_page.get("items", [])):
            raise RuntimeError("review coverage API omitted the durable camera gap")
        review_fixture = {
            "api_url": api,
            "session_id": session_id,
            "reviewer_token": reviewer_token,
            "duration_ms": 4_000,
            "playback_items": items,
            "coverage": coverage_page["items"],
        }
        review_fixture_path = report_dir / "react-review-browser-fixture.json"
        review_fixture_path.write_text(json.dumps(review_fixture, sort_keys=True) + "\n", encoding="utf-8")
        try:
            browser_result = subprocess.run(
                ["node", "/workspace/scripts/react_review_browser_e2e.mjs",
                 str(review_fixture_path), str(report_dir / "react-review-browser-report.json")],
                capture_output=True, text=True, timeout=180,
                env={**os.environ, "PATH": os.environ.get("PATH", "")}, check=False,
            )
        finally:
            review_fixture_path.unlink(missing_ok=True)
        if browser_result.returncode:
            raise RuntimeError("React review browser E2E failed: " + browser_result.stderr[-1200:].strip())
        browser_report = json.loads((report_dir / "react-review-browser-report.json").read_text(encoding="utf-8"))
        if browser_report.get("result") != "pass":
            raise RuntimeError("React review browser E2E did not report success")

        worker_secret = os.environ.get("FMP4_E2E_WORKER_SECRET")
        if not worker_secret or len(worker_secret) < 32:
            raise RuntimeError("synthetic analysis worker secret is missing or too short")
        worker_id = str(uuid.uuid4())
        worker_headers = {"Authorization": f"Bearer {worker_secret}"}
        status, body, _ = request(
            f"{api}/internal/v1/analysis/jobs/claim", "POST",
            body={"worker_id": worker_id}, headers=worker_headers,
        )
        job = expect(status, (200,), body, "claim completed-session analysis job").get("job")
        if not job or job.get("session_id") != session_id or job.get("collection_id") != collection_id:
            raise RuntimeError("completed session did not enqueue exactly scoped analysis work")
        job_id = job["id"]
        audio_objects = {item["object_id"]: item["sha256"] for item in e2e_objects
                         if item["source_id"] == "microphone:0"}
        if len(audio_objects) != 2:
            raise RuntimeError("expected two microphone fixtures")
        task_credential = check_analysis_rotation(
            api, session_id, job_id, worker_id, worker_secret, job["task_credential"], audio_objects,
        )
        complete_body = {"worker_id": worker_id}
        status, body, _ = request(
            f"{api}/internal/v1/analysis/jobs/{job_id}/complete", "POST",
            body=complete_body, headers=worker_headers,
        )
        expect(status, (200,), body, "complete analysis job")
        status, _, _ = request(f"{api}/internal/v1/analysis/sessions/{session_id}/audio", "GET", task_credential)
        if status not in (401, 403):
            raise RuntimeError("completed task still has audio access")
        status, body, _ = request(
            f"{api}/internal/v1/analysis/jobs/{job_id}/complete", "POST",
            body=complete_body, headers=worker_headers,
        )
        expect(status, (200,), body, "retry lost analysis completion response")
        status, body, _ = request(
            f"{api}/internal/v1/analysis/jobs/claim", "POST",
            body={"worker_id": worker_id}, headers=worker_headers,
        )
        if expect(status, (200,), body, "verify no duplicate analysis work").get("job") is not None:
            raise RuntimeError("completed analysis job was returned as duplicate work")

        virtual_client_report = run_virtual_client_against_compose(
            api,
            issuer,
            key_path,
            kid,
            run_id,
            collection_id,
            now_s,
            report_dir,
        )

        finished_wall_ms = int(time.time() * 1000)
        manifest = {
            **manifest_request,
            "manifest_sha256": expected_digest,
            "session_media_validation_status": snapshot["media_validation_status"],
            "receipt": manifest_receipt,
        }
        run = {
            "schema_version": 1, "run_id": run_id,
            "artifact_version": os.environ.get("GITHUB_SHA", "local-source-tree"),
            "environment": "Linux Compose API/S3Mock integration using prebuilt fMP4 fixtures and the Rust virtual client; no live capture",
            "capture_started_at_ms": started_wall_ms,
            "capture_stopped_at_ms": finished_wall_ms,
            "queue_initially_empty": False,
            "available_upload_bits_per_sec": 0,
            "aggregate_media_bits_per_sec": 1,
            "sources": sources, "manifest": manifest,
        }
        # Keep an honest schema report. This short fixture exercise does not
        # qualify a five-minute capture, empty upload queue, or measured headroom.
        qualification_report = qualification.qualify(run)
        qualification_report["limitations"].append(
            "This Compose E2E uses prebuilt format fixtures; the recorded registration intervals do not prove a live client capture timeline."
        )
        (report_dir / "fmp4-e2e-run.json").write_text(json.dumps(run, indent=2, sort_keys=True) + "\n")
        (report_dir / "fmp4-qualification-report.json").write_text(
            json.dumps(qualification_report, indent=2, sort_keys=True) + "\n"
        )
        e2e = {
            "schema_version": 1, "result": "pass", "qualification_claimed": False,
            "environment": "Linux Compose PostgreSQL + S3Mock + OIDC + repository server, including Rust virtual client",
            "checks": {
                "session_admitted": True, "registered_objects": 4,
                "review_browser_playback_verified": True,
                "review_browser_gap_visible": True,
                "review_browser_interval_note_persisted": True,
                "provider_checksum_receipts": 4, "manifest_storage_complete": True,
                "server_fmp4_validation_valid": 4, "session_media_validation_status": "complete",
                "analysis_job_enqueued_once": True, "analysis_task_session_scope": True,
                "analysis_task_audio_only": True, "analysis_task_playback_denied": True,
                "analysis_task_revoked_on_completion": True,
                "analysis_task_annotation_denied": True, "analysis_heartbeat_rotates_credential": True,
                "analysis_completion_retry_idempotent": True,
                "session_revision_after_admission": 1,
                "session_revision_after_manifest": manifest_revision,
                "session_revision_after_validation": snapshot["revision"],
                "admission_and_event_outbox_revisions_contiguous": True,
                "session_revision_checkpoints": revision_checks,
                "rust_virtual_client_completed_compose_session": True,
                "rust_virtual_client_server_environment": virtual_client_report["server_environment"],
                "rust_virtual_client_registered_objects": len(virtual_client_report["segments"]),
                "rust_virtual_client_manifest_status": virtual_client_report["manifest"]["status"],
                "rust_virtual_client_source_confirmations": len(
                    virtual_client_report["first_storage_confirmation_seconds_by_source"]
                ),
            },
            "objects": e2e_objects + [
                {
                    "object_id": segment["object_id"],
                    "source_id": segment["source_id"],
                    "fixture": "Rust virtual source",
                    "sha256": segment["sha256"],
                    "session_id": virtual_client_report["session_id"],
                }
                for segment in virtual_client_report["segments"]
            ],
            "virtual_client": {
                "session_id": virtual_client_report["session_id"],
                "server_environment": virtual_client_report["server_environment"],
                "segments": len(virtual_client_report["segments"]),
                "receipts": len(virtual_client_report["receipts"]),
                "manifest": virtual_client_report["manifest"],
                "failure_scenarios": virtual_client_report["failure_scenarios"],
                "first_storage_confirmation_seconds_by_source": virtual_client_report[
                    "first_storage_confirmation_seconds_by_source"
                ],
            },
            "react_review_browser": browser_report,
            "qualification_report_result": qualification_report["result"],
            "qualification_report_failures": qualification_report["failures"],
            "duration_seconds": round(time.monotonic() - started_mono, 3),
            "limitations": [
                "Uses prebuilt audio/video format fixtures; the Rust virtual client does not launch the desktop app or capture physical camera, microphone, or display devices.",
                "Does not establish the five-minute run duration, empty-queue start, upload headroom, restart recovery, or production qualification gates.",
                "The qualification report is expected to fail its omitted gates and must never be presented as a passing qualification.",
                "The Rust virtual client uses a separate short synthesized session against Compose; it does not capture physical devices or meet the five-minute qualification gate.",
            ],
        }
        (report_dir / "fmp4-linux-e2e.json").write_text(json.dumps(e2e, indent=2, sort_keys=True) + "\n")
        print(json.dumps({"result": "pass", "qualification_report_result": qualification_report["result"],
                          "report_dir": str(report_dir)}, sort_keys=True))
        return 0
    except Exception as error:
        failure = {
            "schema_version": 1, "result": "fail", "qualification_claimed": False,
            "error": f"{type(error).__name__}: {error}",
            "limitations": ["No success is reported unless server storage receipts, manifest, and media validation are independently observed."],
        }
        (report_dir / "fmp4-linux-e2e.json").write_text(json.dumps(failure, indent=2) + "\n")
        print(f"fMP4 Linux E2E failed: {failure['error']}", file=sys.stderr)
        return 1


def run_compose(args: argparse.Namespace) -> int:
    docker = shutil.which("docker")
    if docker is None:
        print("docker is required for the Linux E2E harness", file=sys.stderr)
        return 2
    compose = [docker, "compose", "-f", str(SCRIPTS / "fmp4_linux_e2e_compose.yml")]
    with tempfile.TemporaryDirectory(prefix="fmp4-linux-e2e-") as temp:
        temp_path = Path(temp)
        key_dir, report_dir = temp_path / "keys", temp_path / "reports"
        report_dir.mkdir()
        synthetic.create_keypair(key_dir, "fmp4-linux-e2e")
        env = os.environ.copy()
        env.update({
            "FMP4_E2E_REPO": str(ROOT), "FMP4_E2E_KEY_DIR": str(key_dir),
            "FMP4_E2E_REPORT_DIR": str(report_dir), "FMP4_E2E_API_PORT": str(args.port),
        })
        status = 1
        try:
            up_status = subprocess.run(
                compose + ["up", "-d", "--build", "server"], env=env, timeout=40 * 60
            ).returncode
            if up_status:
                subprocess.run(compose + ["logs", "--no-color"], env=env, check=False, timeout=60)
            else:
                status = subprocess.run(
                    compose + ["--profile", "runner", "run", "--build", "--rm", "runner"],
                    env=env, timeout=25 * 60,
                ).returncode
                subprocess.run(
                    compose + ["logs", "--no-color", "server"],
                    env=env, check=False, timeout=60,
                )
        finally:
            down = subprocess.run(
                compose + ["down", "--volumes", "--remove-orphans"],
                env=env, check=False, timeout=120,
            )
        target = args.output_dir
        target.mkdir(parents=True, exist_ok=True)
        for path in report_dir.iterdir():
            shutil.copy2(path, target / path.name)
        if down.returncode:
            print("warning: compose cleanup returned nonzero", file=sys.stderr)
        return status


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inside-compose", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--output-dir", type=Path, default=Path("artifacts/fmp4-linux-e2e"))
    parser.add_argument("--port", type=int, default=18080)
    args = parser.parse_args()
    if args.inside_compose:
        return inside_compose(args)
    return run_compose(args)


if __name__ == "__main__":
    raise SystemExit(main())
