#!/usr/bin/env python3
"""Synthetic control-plane load driver for a local/staging proctoring server.

This tool admits synthetic sessions, appends bounded heartbeat events, and
registers evidence metadata. Optional operator-supplied bounded media fixtures
exercise direct object PUT and checksum confirmation. It never contacts LiveKit.
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import heapq
import http.server
import ipaddress
import json
import math
import os
import re
import secrets
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path
from typing import Any
from concurrent.futures import FIRST_COMPLETED, wait


MAX_SESSIONS = 2_000
MAX_WORKERS = 256
MAX_BODY_BYTES = 16_384
MAX_CHANGE_PAGE_BYTES = 1024 * 1024
MAX_REPORT_BYTES = 64 * 1024
MAX_FIXTURE_BYTES = 8 * 1024 * 1024
MAX_FIXTURE_TOTAL_BYTES = 64 * 1024 * 1024
MAX_START_WAIT_SECONDS = 900
DEFAULT_ISSUER = "http://127.0.0.1:8765"
DEFAULT_AUDIENCE = "proctoring-synthetic"
SYNTHETIC_CONTROL_SHA256 = hashlib.sha256(b"x").hexdigest()
SYNTHETIC_CONTROL_MD5 = base64.b64encode(hashlib.md5(b"x").digest()).decode("ascii")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        return None


HTTP_OPENER = urllib.request.build_opener(NoRedirect)


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def seconds_until_start(start_at: int, now: float) -> float:
    if not now < start_at <= now + MAX_START_WAIT_SECONDS:
        raise RuntimeError("scheduled start must be in the next 15 minutes and admission must finish before it")
    return start_at - now


def read_der_length(data: bytes, offset: int) -> tuple[int, int]:
    first = data[offset]
    if first < 0x80:
        return first, offset + 1
    count = first & 0x7F
    if not 1 <= count <= 4:
        raise ValueError("invalid DER length")
    end = offset + 1 + count
    return int.from_bytes(data[offset + 1 : end], "big"), end


def der_element(data: bytes, offset: int, tag: int) -> tuple[bytes, int]:
    if offset >= len(data) or data[offset] != tag:
        raise ValueError("unexpected DER element")
    length, body_start = read_der_length(data, offset + 1)
    end = body_start + length
    if end > len(data):
        raise ValueError("truncated DER element")
    return data[body_start:end], end


def rsa_components(spki: bytes) -> tuple[bytes, bytes]:
    outer, end = der_element(spki, 0, 0x30)
    if end != len(spki):
        raise ValueError("unexpected trailing SPKI bytes")
    # The first SPKI child is AlgorithmIdentifier. Skip the complete element.
    _, cursor = der_element(outer, 0, 0x30)
    bit_string, cursor = der_element(outer, cursor, 0x03)
    if cursor != len(outer) or not bit_string or bit_string[0] != 0:
        raise ValueError("invalid RSA public key bit string")
    rsa_sequence, rsa_end = der_element(bit_string[1:], 0, 0x30)
    if rsa_end != len(bit_string) - 1:
        raise ValueError("invalid RSA public key sequence")
    modulus, cursor = der_element(rsa_sequence, 0, 0x02)
    exponent, cursor = der_element(rsa_sequence, cursor, 0x02)
    if cursor != len(rsa_sequence):
        raise ValueError("unexpected RSA public key fields")
    return modulus.lstrip(b"\0"), exponent.lstrip(b"\0")


def openssl(*args: str, input_bytes: bytes | None = None) -> bytes:
    try:
        result = subprocess.run(
            ["openssl", *args], input=input_bytes, check=True, capture_output=True
        )
    except FileNotFoundError as exc:
        raise RuntimeError("OpenSSL is required for synthetic RS256 tokens") from exc
    except subprocess.CalledProcessError as exc:
        raise RuntimeError(exc.stderr.decode("utf-8", "replace")) from exc
    return result.stdout


def create_keypair(directory: Path, kid: str) -> dict[str, Any]:
    directory.mkdir(parents=True, exist_ok=True)
    private_key = directory / "synthetic-oidc-private.pem"
    if private_key.exists():
        raise RuntimeError(f"refusing to overwrite existing key: {private_key}")
    openssl(
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        str(private_key),
    )
    os.chmod(private_key, 0o600)
    spki = openssl(
        "pkey", "-in", str(private_key), "-pubout", "-outform", "DER"
    )
    modulus, exponent = rsa_components(spki)
    jwks = {
        "keys": [
            {
                "kty": "RSA",
                "use": "sig",
                "alg": "RS256",
                "kid": kid,
                "n": b64url(modulus),
                "e": b64url(exponent),
            }
        ]
    }
    jwks_path = directory / "synthetic-jwks.json"
    jwks_path.write_text(json.dumps(jwks, separators=(",", ":")), encoding="utf-8")
    os.chmod(jwks_path, 0o600)
    return {"private_key": private_key, "jwks": jwks_path, "kid": kid}


class JwksHandler(http.server.BaseHTTPRequestHandler):
    jwks_path: Path

    def do_GET(self) -> None:  # noqa: N802 - stdlib handler API
        if self.path != "/jwks":
            self.send_error(404)
            return
        body = self.jwks_path.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, _format: str, *_args: Any) -> None:
        return


def serve_jwks(args: argparse.Namespace) -> None:
    if args.host not in ("127.0.0.1", "localhost", "::1"):
        raise RuntimeError("synthetic JWKS may only bind to a loopback address")
    JwksHandler.jwks_path = args.key_dir / "synthetic-jwks.json"
    if not JwksHandler.jwks_path.exists():
        raise RuntimeError("JWKS not found; run the prepare command first")
    server = http.server.ThreadingHTTPServer((args.host, args.port), JwksHandler)
    print(f"Serving synthetic JWKS at http://{args.host}:{args.port}/jwks")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


def jwt_for_session(
    key_path: Path,
    kid: str,
    issuer: str,
    audience: str,
    subject: str,
    entitlement: dict[str, Any],
    expires_at: int,
) -> str:
    header = {"alg": "RS256", "typ": "JWT", "kid": kid}
    now = int(time.time())
    claims = {
        "iss": issuer,
        "sub": subject,
        "aud": audience,
        "iat": now,
        "nbf": now - 1,
        "exp": expires_at,
        "ext": {"proctoring": {"schema_version": 1, "entitlements": [entitlement]}},
    }
    signing_input = (
        b64url(json.dumps(header, separators=(",", ":")).encode())
        + "."
        + b64url(json.dumps(claims, separators=(",", ":")).encode())
    )
    signature = openssl(
        "dgst", "-sha256", "-sign", str(key_path), input_bytes=signing_input.encode()
    )
    return signing_input + "." + b64url(signature)


def http_json(
    url: str,
    method: str,
    body: dict[str, Any] | None,
    token: str | None,
    timeout: float,
    *,
    max_response_bytes: int = MAX_BODY_BYTES,
) -> tuple[int, bytes, float]:
    data = None if body is None else json.dumps(body, separators=(",", ":")).encode()
    if data is not None and len(data) > MAX_BODY_BYTES:
        raise ValueError("synthetic request exceeds the server's 16-KiB event bound")
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    started = time.perf_counter()
    try:
        with HTTP_OPENER.open(request, timeout=timeout) as response:
            response_body = response.read(max_response_bytes + 1)
            return response.status, response_body, time.perf_counter() - started
    except urllib.error.HTTPError as error:
        try:
            response_body = error.read(MAX_BODY_BYTES + 1)
        finally:
            error.close()
        return error.code, response_body, time.perf_counter() - started


def read_media_fixture(path: Path, content_type: str) -> dict[str, Any]:
    try:
        size = path.stat().st_size
    except OSError as error:
        raise RuntimeError(f"could not stat media fixture: {error}") from error
    if not 12 <= size <= MAX_FIXTURE_BYTES:
        raise RuntimeError(f"media fixture must be between 12 bytes and {MAX_FIXTURE_BYTES} bytes")
    try:
        with path.open("rb") as source:
            content = source.read(MAX_FIXTURE_BYTES + 1)
    except OSError as error:
        raise RuntimeError(f"could not read media fixture: {error}") from error
    if len(content) != size or len(content) > MAX_FIXTURE_BYTES:
        raise RuntimeError("media fixture changed length or exceeded its bounded read")
    if content_type in ("video/mp4", "audio/mp4") and content[4:8] != b"ftyp":
        raise RuntimeError("MP4 media fixture does not have an ftyp signature")
    return {
        "bytes": content,
        "size": len(content),
        "sha256": hashlib.sha256(content).hexdigest(),
        "content_md5": base64.b64encode(hashlib.md5(content).digest()).decode("ascii"),
        "content_type": content_type,
    }


def validate_storage_url(upload_url: str, allowed_storage_hosts: set[str]) -> urllib.parse.ParseResult:
    parsed = urllib.parse.urlparse(upload_url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username or parsed.password:
        raise RuntimeError("signed media URL has an unsafe URL shape")
    hostname = parsed.hostname.lower()
    local_hosts = {"localhost", "127.0.0.1", "::1"}
    if hostname not in local_hosts:
        if hostname not in allowed_storage_hosts:
            raise RuntimeError("signed media URL host is not explicitly allowlisted")
        if parsed.scheme != "https":
            raise RuntimeError("non-loopback signed media URLs must use HTTPS")
    return parsed


class StorageMetrics:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.transfers: list[dict[str, Any]] = []
        self.confirmed_objects: dict[str, int] = {}
        self.statuses: dict[str, int] = {}
        self.failures: list[str] = []
        self.pretransfer_failures = 0
        self.retries = 0
        self.first_started: float | None = None
        self.last_finished: float | None = None

    def record(
        self, object_id: str, byte_count: int, started: float, elapsed: float, status: int | None
    ) -> None:
        with self.lock:
            self.first_started = started if self.first_started is None else min(self.first_started, started)
            finished = started + elapsed
            self.last_finished = finished if self.last_finished is None else max(self.last_finished, finished)
            self.transfers.append({"object_id": object_id, "bytes": byte_count, "elapsed": elapsed, "status": status})
            status_key = "network_error" if status is None else str(status)
            self.statuses[status_key] = self.statuses.get(status_key, 0) + 1
            if status not in (200, 201, 204) and len(self.failures) < 25:
                detail = "direct object PUT transport failed" if status is None else f"direct object PUT failed with HTTP {status}"
                self.failures.append(detail)

    def confirm(self, object_id: str, size_bytes: int) -> None:
        with self.lock:
            self.confirmed_objects[object_id] = size_bytes

    def record_failure(self, detail: str) -> None:
        with self.lock:
            self.pretransfer_failures += 1
            if len(self.failures) < 25:
                self.failures.append(detail)

    def summary(self) -> dict[str, Any]:
        attempted_payload_bytes = sum(transfer["bytes"] for transfer in self.transfers)
        confirmed_bytes = sum(self.confirmed_objects.values())
        elapsed_samples = [transfer["elapsed"] for transfer in self.transfers]
        transfer_rates = [
            transfer["bytes"] / transfer["elapsed"]
            for transfer in self.transfers
            if transfer["status"] in (200, 201, 204) and transfer["bytes"] > 0 and transfer["elapsed"] > 0
        ]
        wall_seconds = (
            max(0.0, self.last_finished - self.first_started)
            if self.first_started is not None and self.last_finished is not None
            else 0.0
        )
        object_ids = {transfer["object_id"] for transfer in self.transfers}
        successful_attempts = sum(1 for transfer in self.transfers if transfer["status"] in (200, 201, 204))
        put_5xx = sum(
            count
            for status, count in self.statuses.items()
            if status.isdigit() and int(status) >= 500
        )
        return {
            "performed": confirmed_bytes > 0,
            "transfer_attempted": bool(self.transfers),
            "uploads": len(object_ids),
            "put_attempts": len(self.transfers),
            "retries": self.retries,
            "successful_put_attempts": successful_attempts,
            "failed_put_attempts": len(self.transfers) - successful_attempts,
            "put_statuses": dict(sorted(self.statuses.items(), key=lambda item: (not item[0].isdigit(), item[0]))),
            "put_5xx_percent": round(put_5xx / len(self.transfers) * 100, 4) if self.transfers else 0,
            "confirmed_uploads": len(self.confirmed_objects),
            "non_put_failure_count": self.pretransfer_failures,
            "attempted_payload_bytes": attempted_payload_bytes,
            "provider_confirmed_bytes": confirmed_bytes,
            "elapsed_wall_seconds": round(wall_seconds, 3),
            "attempted_payload_bytes_per_second": round(attempted_payload_bytes / wall_seconds, 3) if wall_seconds else None,
            "provider_confirmed_bytes_per_second": round(confirmed_bytes / wall_seconds, 3) if wall_seconds else None,
            "per_transfer_duration_seconds": summarize_values(elapsed_samples),
            "per_transfer_bytes_per_second": summarize_values(transfer_rates),
            "failure_samples": self.failures,
            "note": "Only the optional bounded fixture PUT bytes are measured; this does not qualify full archive throughput.",
        }


def upload_fixture(
    object_id: str,
    upload_url: str,
    required_headers: dict[str, str],
    fixture: dict[str, Any],
    allowed_storage_hosts: set[str],
    timeout: float,
    retries: int,
    metrics: StorageMetrics,
) -> bool:
    validate_storage_url(upload_url, allowed_storage_hosts)
    request = urllib.request.Request(
        upload_url,
        data=fixture["bytes"],
        headers=required_headers,
        method="PUT",
    )
    retryable_statuses = (429, 500, 502, 503, 504)
    for attempt in range(retries + 1):
        started = time.perf_counter()
        status: int | None
        try:
            with HTTP_OPENER.open(request, timeout=timeout) as response:
                response.read(1024)
                status = response.status
        except urllib.error.HTTPError as error:
            status = error.code
            try:
                error.read(1024)
            finally:
                error.close()
        except (TimeoutError, urllib.error.URLError, OSError):
            status = None
        metrics.record(object_id, fixture["size"], started, time.perf_counter() - started, status)
        if status in (200, 201, 204):
            return True
        if attempt == retries or (status is not None and status not in retryable_statuses):
            return False
        with metrics.lock:
            metrics.retries += 1
        time.sleep(min(2.0, 0.1 * (2**attempt)) + secrets.randbelow(100) / 1000)
    return False


class Counters:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.statuses: dict[str, int] = {}
        self.latencies: list[float] = []
        self.network_errors = 0
        self.retries = 0
        self.first_completion: float | None = None
        self.last_completion: float | None = None

    def record(self, status: int | None, latency: float | None, retry: bool = False) -> None:
        with self.lock:
            completed = time.perf_counter()
            if self.first_completion is None:
                self.first_completion = completed
            self.last_completion = completed
            if status is None:
                self.network_errors += 1
            else:
                key = str(status)
                self.statuses[key] = self.statuses.get(key, 0) + 1
            if latency is not None:
                self.latencies.append(latency)
            if retry:
                self.retries += 1


class CadenceMetrics:
    def __init__(self, planned_interval: float) -> None:
        self.lock = threading.Lock()
        self.planned_interval = planned_interval
        self.starts_by_session: dict[int, float] = {}
        self.skews_ms: list[float] = []
        self.intervals_seconds: list[float] = []
        self.deviations_ms: list[float] = []

    def record_start(self, session_index: int, due_at: float, started_at: float) -> None:
        with self.lock:
            skew_ms = max(0.0, started_at - due_at) * 1000
            self.skews_ms.append(skew_ms)
            previous = self.starts_by_session.get(session_index)
            if previous is not None:
                interval = started_at - previous
                self.intervals_seconds.append(interval)
                self.deviations_ms.append(abs(interval - self.planned_interval) * 1000)
            self.starts_by_session[session_index] = started_at


def percentile(samples: list[float], quantile: float) -> float | None:
    if not samples:
        return None
    ordered = sorted(samples)
    return ordered[max(0, math.ceil(quantile * len(ordered)) - 1)]


def request_with_retry(
    url: str,
    method: str,
    body: dict[str, Any] | None,
    token: str,
    timeout: float,
    counters: Counters,
    retries: int,
    *,
    max_response_bytes: int = MAX_BODY_BYTES,
) -> tuple[int | None, bytes]:
    for attempt in range(retries + 1):
        try:
            status, response_body, latency = http_json(
                url, method, body, token, timeout, max_response_bytes=max_response_bytes
            )
        except (TimeoutError, urllib.error.URLError, OSError) as error:
            counters.record(None, None, retry=attempt < retries)
            if attempt == retries:
                return None, str(error).encode()
            time.sleep(min(2.0, 0.1 * (2**attempt)) + secrets.randbelow(100) / 1000)
            continue
        counters.record(status, latency, retry=attempt < retries and status in (429, 500, 502, 503, 504))
        if status not in (429, 500, 502, 503, 504) or attempt == retries:
            return status, response_body
        time.sleep(min(2.0, 0.1 * (2**attempt)) + secrets.randbelow(100) / 1000)
    return None, b"unreachable retry state"


def reconcile_outbox(
    args: argparse.Namespace,
    run_id: str,
    collection_id: str,
    private_key: Path,
    kid: str,
    session_credentials: list[tuple[str, str]],
    acknowledged_sequences: list[int],
    expected_registered_objects: dict[str, set[str]],
    expected_verified_objects: dict[str, set[str]],
    counters: Counters,
) -> dict[str, Any]:
    now = int(time.time())
    projection_subject = f"synthetic-projection:{run_id}"
    projection_entitlement = {
        "id": f"synthetic-projection-{run_id}",
        "kind": "service",
        "host_reference": None,
        "session_id": None,
        "collection_id": collection_id,
        "scopes": ["projection:read"],
        "capture_policy_version": 1,
        "recording_deadline": now + 3600,
        "upload_deadline": now + 3600 + 7 * 86400,
        "retention_deadline": now + 3600 + 8 * 86400,
    }
    token = jwt_for_session(
        private_key,
        kid,
        args.issuer,
        args.audience,
        projection_subject,
        projection_entitlement,
        now + 7200,
    )
    expected_sessions = {session_id for session_id, _ in session_credentials}
    admission_seen: set[str] = set()
    event_sequences: dict[str, int] = {session_id: 0 for session_id in expected_sessions}
    registered_objects: dict[str, set[str]] = {session_id: set() for session_id in expected_sessions}
    verified_objects: dict[str, set[str]] = {session_id: set() for session_id in expected_sessions}
    revisions: dict[str, int] = {}
    cursor = 0
    pages = 0
    failures: list[str] = []
    failure_count = 0

    def add_failure(message: str) -> None:
        nonlocal failure_count
        failure_count += 1
        if len(failures) < 25:
            failures.append(message[:256])

    expected_outbox_rows = (
        len(expected_sessions)
        + sum(acknowledged_sequences)
        + sum(len(objects) for objects in expected_registered_objects.values())
        + sum(len(objects) for objects in expected_verified_objects.values())
    )
    max_pages = math.ceil(expected_outbox_rows / 500) + 2
    endpoint = urllib.parse.urljoin(args.base_url.rstrip("/") + "/", "v1/changes")

    while pages < max_pages:
        query = urllib.parse.urlencode(
            {"collection_id": collection_id, "after": cursor, "limit": 500}
        )
        status, body = request_with_retry(
            f"{endpoint}?{query}",
            "GET",
            None,
            token,
            args.timeout_seconds,
            counters,
            args.retries,
            max_response_bytes=MAX_CHANGE_PAGE_BYTES,
        )
        if status != 200:
            add_failure(f"change feed returned HTTP {status}")
            break
        if len(body) > MAX_CHANGE_PAGE_BYTES:
            add_failure("change feed response exceeded the page byte limit")
            break
        try:
            page = json.loads(body)
            items = page["items"]
            next_cursor = page["next_cursor"]
            if page.get("collection_id") != collection_id or not isinstance(items, list):
                raise ValueError("page has an unexpected collection or item list")
            if not isinstance(next_cursor, int) or next_cursor < cursor:
                raise ValueError("page cursor moved backwards or was invalid")
        except (json.JSONDecodeError, KeyError, TypeError, ValueError) as error:
            add_failure(f"invalid change page: {error}")
            break

        pages += 1
        previous_cursor = cursor
        first_cursor = cursor
        for item in items:
            try:
                item_cursor = item["cursor"]
                session_id = item["session_id"]
                event_type = item["event_type"]
                revision = item["revision"]
                if not isinstance(item_cursor, int) or item_cursor <= previous_cursor:
                    raise ValueError("change cursors are not strictly increasing")
                if item_cursor > next_cursor:
                    raise ValueError("change item cursor is beyond the page cursor")
                previous_cursor = item_cursor
                if session_id not in expected_sessions:
                    raise ValueError("change references a session outside this synthetic run")
                if event_type == "session.admitted":
                    if session_id in admission_seen or revision != 1:
                        raise ValueError("session admission event is duplicated or has the wrong revision")
                    admission_seen.add(session_id)
                    revisions[session_id] = revision
                    continue
                if session_id not in admission_seen:
                    raise ValueError("session change precedes its admission event")
                if revision != revisions[session_id] + 1:
                    raise ValueError("session change revision is not contiguous")
                if event_type == "session.event":
                    expected_sequence = event_sequences[session_id] + 1
                    payload = item.get("payload")
                    if not isinstance(payload, dict):
                        raise ValueError("session event payload is not an object")
                    payload_sequence = payload.get("sequence")
                    if payload_sequence != expected_sequence:
                        raise ValueError("session event sequence is not contiguous")
                    event_sequences[session_id] = expected_sequence
                    revisions[session_id] = revision
                elif event_type in ("evidence.upload_registered", "evidence.verified"):
                    payload = item.get("payload")
                    if not isinstance(payload, dict) or not isinstance(payload.get("object_id"), str):
                        raise ValueError("evidence change has no object identifier")
                    object_id = payload["object_id"]
                    if event_type == "evidence.upload_registered":
                        if object_id in registered_objects[session_id]:
                            raise ValueError("evidence registration is duplicated")
                        registered_objects[session_id].add(object_id)
                    else:
                        if object_id not in registered_objects[session_id]:
                            raise ValueError("verified evidence has no prior registration")
                        if object_id in verified_objects[session_id]:
                            raise ValueError("evidence verification is duplicated")
                        verified_objects[session_id].add(object_id)
                    revisions[session_id] = revision
                else:
                    raise ValueError(f"unexpected event type in run collection: {event_type}")
            except (KeyError, TypeError, ValueError) as error:
                add_failure(f"change item validation failed: {error}")
        cursor = next_cursor
        if not items:
            break
        if next_cursor <= first_cursor:
            add_failure("change feed cursor did not advance")
            break
        if pages >= max_pages:
            add_failure("change feed exceeded the bounded page count")

    for index, (session_id, _credential) in enumerate(session_credentials):
        if session_id not in admission_seen:
            add_failure("an admitted synthetic session is missing from the durable change feed")
            continue
        if event_sequences.get(session_id, 0) != acknowledged_sequences[index]:
            add_failure("durable change-feed event count differs from acknowledged session sequence")
        if registered_objects[session_id] != expected_registered_objects.get(session_id, set()):
            add_failure("durable evidence registrations differ from upload-control acknowledgements")
        if verified_objects[session_id] != expected_verified_objects.get(session_id, set()):
            add_failure("durable evidence receipts differ from confirmed fixture uploads")

    return {
        "pages_read": pages,
        "cursor_reached": cursor,
        "admissions_reconciled": len(admission_seen),
        "events_reconciled": sum(event_sequences.values()),
        "registrations_reconciled": sum(len(value) for value in registered_objects.values()),
        "verified_objects_reconciled": sum(len(value) for value in verified_objects.values()),
        "expected_admissions": len(expected_sessions),
        "expected_events": sum(acknowledged_sequences),
        "passed": failure_count == 0,
        "failure_count": failure_count,
        "failure_samples": failures,
    }


def load(args: argparse.Namespace) -> dict[str, Any]:
    parsed, target_mode = validate_api_target(
        args.base_url,
        args.allow_local_target,
        args.allow_staging_target,
        args.allowed_api_hosts,
    )
    if not 1 <= args.sessions <= MAX_SESSIONS:
        raise RuntimeError(f"--sessions must be between 1 and {MAX_SESSIONS}")
    if not 1 <= args.workers <= MAX_WORKERS:
        raise RuntimeError(f"--workers must be between 1 and {MAX_WORKERS}")
    if args.duration_seconds <= 0 or args.interval_seconds < 1:
        raise RuntimeError("duration must be positive and interval must be >= 1")
    if args.upload_control_interval_seconds < 1:
        raise RuntimeError("upload-control interval must be >= 1")
    if not math.isfinite(args.timeout_seconds) or args.timeout_seconds <= 0:
        raise RuntimeError("--timeout-seconds must be a finite value greater than zero")
    if not 0 <= args.retries <= 10:
        raise RuntimeError("--retries must be between 0 and 10")
    validate_report_destination(args.report)
    if args.start_at_unix is not None:
        seconds_until_start(args.start_at_unix, time.time())
    phase_span = min(float(args.interval_seconds), float(args.duration_seconds))
    initial_phases = [phase_span * index / args.sessions for index in range(args.sessions)]
    planned_events = planned_count(initial_phases, args.duration_seconds, args.interval_seconds)
    upload_phase_span = min(float(args.upload_control_interval_seconds), float(args.duration_seconds))
    upload_initial_phases = [
        (upload_phase_span * index / args.sessions + upload_phase_span / 2) % upload_phase_span
        for index in range(args.sessions)
    ]
    planned_upload_controls = planned_count(
        upload_initial_phases, args.duration_seconds, args.upload_control_interval_seconds
    )

    media_fixture = None
    media_sessions = 0
    allowed_storage_hosts = {host.lower() for host in args.allowed_storage_hosts}
    if args.media_fixture:
        if not args.allow_media_upload:
            raise RuntimeError("--media-fixture requires explicit --allow-media-upload")
        media_fixture = read_media_fixture(args.media_fixture, args.media_content_type)
        media_sessions = args.media_sessions if args.media_sessions is not None else 1
        if not 1 <= media_sessions <= min(args.sessions, MAX_FIXTURE_TOTAL_BYTES // media_fixture["size"]):
            raise RuntimeError("media session count is outside the 64-MiB bounded-fixture limit")
    elif args.media_sessions is not None or args.allow_media_upload or args.allowed_storage_hosts:
        raise RuntimeError("media upload options require --media-fixture")
    if any(
        not host
        or host != host.strip()
        or any(ch.isspace() or ch in "/?#@:\\" for ch in host)
        for host in allowed_storage_hosts
    ):
        raise RuntimeError(
            "--allow-storage-host values must be exact hostnames without scheme, port, or path"
        )
    planned_media_calls = 2 * media_sessions
    if planned_events + planned_upload_controls + planned_media_calls > 1_000_000:
        raise RuntimeError("planned event, upload-control, and fixture calls exceed the one-million-request bound")

    private_key = args.key_dir / "synthetic-oidc-private.pem"
    jwks_path = args.key_dir / "synthetic-jwks.json"
    if not private_key.exists() or not jwks_path.exists():
        raise RuntimeError("synthetic key files missing; run `prepare` first")
    jwks = json.loads(jwks_path.read_text(encoding="utf-8"))
    kid = jwks["keys"][0]["kid"]
    health_url = urllib.parse.urljoin(args.base_url.rstrip("/") + "/", "healthz")
    health_status, _, _ = http_json(health_url, "GET", None, None, args.timeout_seconds)
    if health_status != 200:
        raise RuntimeError(f"API health check returned HTTP {health_status}")

    now = int(time.time())
    run_id = str(uuid.uuid4())
    collection_id = str(uuid.uuid4())
    recording_deadline = now + args.duration_seconds + 3600
    upload_deadline = recording_deadline + 7 * 86400
    retention_deadline = upload_deadline + 30 * 86400
    session_credentials: list[tuple[str, str]] = []
    admission_counters = Counters()
    capabilities_counters = Counters()
    upload_control_counters = Counters()
    storage_confirmation_counters = Counters()
    storage_metrics = StorageMetrics()
    upload_control_failures: list[str] = []
    upload_control_failure_count = 0
    upload_failure_lock = threading.Lock()
    capability_validation_failures: list[str] = []
    capability_validation_failure_count = 0
    capability_failure_lock = threading.Lock()

    # Mint tokens before the admission burst so the latency sample isolates the API.
    admissions = []
    for index in range(args.sessions):
        subject = f"synthetic:{run_id}:{index}"
        entitlement = {
            "id": f"synthetic-{run_id}-{index}",
            "kind": "participant",
            "host_reference": subject,
            "session_id": None,
            "collection_id": collection_id,
            "scopes": ["session:create", "session:write", "evidence:write"],
            "capture_policy_version": 1,
            "recording_deadline": recording_deadline,
            "upload_deadline": upload_deadline,
            "retention_deadline": retention_deadline,
        }
        token = jwt_for_session(
            private_key,
            kid,
            args.issuer,
            args.audience,
            subject,
            entitlement,
            now + 7200,
        )
        admissions.append((entitlement, token))

    def admit_one(index: int) -> tuple[str, str]:
        nonlocal capability_validation_failure_count
        entitlement, token = admissions[index]
        body = {
            "entitlement_id": entitlement["id"],
            "idempotency_key": str(uuid.uuid5(uuid.UUID(run_id), f"admit:{index}")),
        }
        status, response_body = request_with_retry(
            urllib.parse.urljoin(args.base_url.rstrip("/") + "/", "v1/sessions/admit"),
            "POST",
            body,
            token,
            args.timeout_seconds,
            admission_counters,
            args.retries,
        )
        if status not in (200, 201):
            excerpt = response_body[:512].decode("utf-8", "replace")
            raise RuntimeError(f"admission failed (HTTP {status}): {excerpt}")
        admitted = json.loads(response_body)
        session_id, credential = admitted["session_id"], admitted["credential"]
        capabilities_url = urllib.parse.urljoin(
            args.base_url.rstrip("/") + "/",
            f"v1/sessions/{session_id}/capabilities",
        )
        capabilities_status, capabilities_body = request_with_retry(
            capabilities_url,
            "GET",
            {},
            credential,
            args.timeout_seconds,
            capabilities_counters,
            args.retries,
        )
        if capabilities_status != 200:
            excerpt = capabilities_body[:512].decode("utf-8", "replace")
            failure = f"session {session_id}: capabilities returned HTTP {capabilities_status}: {excerpt}"
        else:
            try:
                capabilities = json.loads(capabilities_body)
                actual = {
                    "session_id": capabilities.get("session_id"),
                    "scopes": set(capabilities.get("allowed_operations", [])),
                    "capture_policy_version": capabilities.get("capture_policy_version"),
                    "recording_deadline": capabilities.get("recording_deadline"),
                    "upload_deadline": capabilities.get("upload_deadline"),
                    "retention_deadline": capabilities.get("retention_deadline"),
                }
                expected = {
                    "session_id": session_id,
                    "scopes": set(entitlement["scopes"]),
                    "capture_policy_version": entitlement["capture_policy_version"],
                    "recording_deadline": entitlement["recording_deadline"],
                    "upload_deadline": entitlement["upload_deadline"],
                    "retention_deadline": entitlement["retention_deadline"],
                }
                if actual != expected:
                    failure = f"session {session_id}: capabilities did not match its synthetic entitlement"
                else:
                    failure = ""
            except (json.JSONDecodeError, TypeError) as error:
                failure = f"session {session_id}: invalid capabilities response: {error}"
        if failure:
            with capability_failure_lock:
                capability_validation_failure_count += 1
                if len(capability_validation_failures) < 25:
                    capability_validation_failures.append(failure[:256])
        return session_id, credential

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as executor:
        futures = [executor.submit(admit_one, index) for index in range(args.sessions)]
        for future in concurrent.futures.as_completed(futures):
            session_credentials.append(future.result())

    events_url = args.base_url.rstrip("/") + "/v1/sessions/{session_id}/events"
    event_counters = Counters()
    event_failures: list[str] = []
    event_failure_count = 0
    event_failure_lock = threading.Lock()
    sequence_by_session = [0] * len(session_credentials)
    upload_segment_index = [0] * len(session_credentials)
    expected_registered_objects: dict[str, set[str]] = {
        session_id: set() for session_id, _ in session_credentials
    }
    expected_verified_objects: dict[str, set[str]] = {
        session_id: set() for session_id, _ in session_credentials
    }
    cadence = CadenceMetrics(float(args.interval_seconds))
    upload_cadence = CadenceMetrics(float(args.upload_control_interval_seconds))
    session_locks = [threading.Lock() for _ in session_credentials]
    upload_locks = [threading.Lock() for _ in session_credentials]
    if args.start_at_unix is not None:
        time.sleep(seconds_until_start(args.start_at_unix, time.time()))
    workload_started_unix = time.time()
    run_started = time.perf_counter()
    end_at = run_started + args.duration_seconds
    phases = [phase_span * index / len(session_credentials) for index in range(len(session_credentials))]
    upload_phases = [
        (upload_phase_span * index / len(session_credentials) + upload_phase_span / 2) % upload_phase_span
        for index in range(len(session_credentials))
    ]
    schedule = [(run_started + phase, index, "event") for index, phase in enumerate(phases)]
    schedule.extend(
        (run_started + phase, index, "upload")
        for index, phase in enumerate(upload_phases)
    )
    heapq.heapify(schedule)
    dispatch_count = 0
    upload_control_dispatch_count = 0

    def append_one(index: int, due_at: float) -> None:
        nonlocal event_failure_count
        with session_locks[index]:
            started_at = time.perf_counter()
            cadence.record_start(index, due_at, started_at)
            session_id, credential = session_credentials[index]
            sequence = sequence_by_session[index] + 1
            occurred_at_ms = int(time.time() * 1000)
            body = {
                "events": [
                    {
                        "sequence": sequence,
                        "kind": "capture.heartbeat",
                        "occurred_at_ms": occurred_at_ms,
                        "payload": {
                            "synthetic": True,
                            "run_id": run_id,
                            "cadence_seconds": args.interval_seconds,
                            "sources": ["display:primary", "camera:front", "microphone"],
                            "coverage": "capturing",
                        },
                    }
                ]
            }
            status, response_body = request_with_retry(
                events_url.format(session_id=session_id),
                "POST",
                body,
                credential,
                args.timeout_seconds,
                event_counters,
                args.retries,
            )
            if status == 200:
                try:
                    acknowledgement = json.loads(response_body)
                    if acknowledgement.get("acknowledged_sequence") != sequence:
                        raise ValueError("unexpected acknowledged sequence")
                    sequence_by_session[index] = sequence
                except (json.JSONDecodeError, ValueError) as error:
                    raise RuntimeError(f"invalid event acknowledgement: {error}") from error
            else:
                excerpt = response_body[:128].decode("utf-8", "replace")
                with event_failure_lock:
                    event_failure_count += 1
                    if len(event_failures) < 25:
                        event_failures.append(f"session {session_id}: HTTP {status}: {excerpt}")

    def register_one(index: int, due_at: float) -> None:
        nonlocal upload_control_failure_count
        with upload_locks[index]:
            upload_cadence.record_start(index, due_at, time.perf_counter())
            session_id, credential = session_credentials[index]
            segment_index = upload_segment_index[index]
            upload_segment_index[index] += 1
            fixture_for_segment = (
                media_fixture
                if media_fixture is not None and index < media_sessions and segment_index == 0
                else None
            )
            now_ms = int(time.time() * 1000)
            size_bytes = fixture_for_segment["size"] if fixture_for_segment else 1
            sha256 = fixture_for_segment["sha256"] if fixture_for_segment else SYNTHETIC_CONTROL_SHA256
            content_md5 = fixture_for_segment["content_md5"] if fixture_for_segment else SYNTHETIC_CONTROL_MD5
            content_type = fixture_for_segment["content_type"] if fixture_for_segment else "application/octet-stream"
            object_id = str(uuid.uuid4())
            registration = {
                "object_id": object_id,
                "source_id": "synthetic:display:primary",
                "segment_index": segment_index,
                "started_at_ms": max(1, now_ms - 1000),
                "ended_at_ms": now_ms,
                "size_bytes": size_bytes,
                "content_type": content_type,
                "sha256": sha256,
                "content_md5": content_md5,
            }
            status, response_body = request_with_retry(
                args.base_url.rstrip("/") + f"/v1/sessions/{session_id}/evidence",
                "POST",
                registration,
                credential,
                args.timeout_seconds,
                upload_control_counters,
                args.retries,
            )
            if status not in (200, 201):
                with upload_failure_lock:
                    upload_control_failure_count += 1
                    if len(upload_control_failures) < 25:
                        upload_control_failures.append(
                            f"synthetic evidence registration failed with HTTP {status}"
                        )
                return
            try:
                response = json.loads(response_body)
                upload_url = response.get("upload_url")
                required_headers = response.get("required_headers")
                if (
                    response.get("object_id") != object_id
                    or response.get("state") != "uploading"
                    or not isinstance(upload_url, str)
                ):
                    raise ValueError("server response omitted the expected object, uploading state, or signed URL")
                if not isinstance(required_headers, dict) or not all(
                    isinstance(key, str) and isinstance(value, str)
                    for key, value in required_headers.items()
                ):
                    raise ValueError("server response has invalid required upload headers")
                with upload_failure_lock:
                    expected_registered_objects[session_id].add(object_id)
                if fixture_for_segment is None:
                    return
                if not upload_fixture(
                    object_id,
                    upload_url,
                    required_headers,
                    fixture_for_segment,
                    allowed_storage_hosts,
                    args.timeout_seconds,
                    args.retries,
                    storage_metrics,
                ):
                    return
            except (json.JSONDecodeError, RuntimeError, TypeError, ValueError) as error:
                with upload_failure_lock:
                    upload_control_failure_count += 1
                    if len(upload_control_failures) < 25:
                        upload_control_failures.append(
                            f"evidence registration response validation failed ({type(error).__name__})"
                        )
                if fixture_for_segment is not None:
                    storage_metrics.record_failure(
                        f"fixture upload was not attempted or completed ({type(error).__name__})"
                    )
                return

            complete_url = args.base_url.rstrip("/") + f"/v1/sessions/{session_id}/evidence/{object_id}/complete"
            complete_status, complete_body = request_with_retry(
                complete_url,
                "POST",
                {"sha256": fixture_for_segment["sha256"]},
                credential,
                args.timeout_seconds,
                storage_confirmation_counters,
                args.retries,
            )
            if complete_status != 200:
                storage_metrics.record_failure(f"provider checksum confirmation failed with HTTP {complete_status}")
                return
            try:
                receipt = json.loads(complete_body)
                if (
                    receipt.get("object_id") != object_id
                    or receipt.get("state") != "verified"
                    or receipt.get("size_bytes") != fixture_for_segment["size"]
                    or receipt.get("sha256") != fixture_for_segment["sha256"]
                ):
                    raise ValueError("receipt did not match uploaded fixture")
            except (json.JSONDecodeError, TypeError, ValueError) as error:
                storage_metrics.record_failure(f"provider checksum receipt was invalid ({type(error).__name__})")
                return
            storage_metrics.confirm(object_id, fixture_for_segment["size"])
            with upload_failure_lock:
                expected_verified_objects[session_id].add(object_id)

    pending: set[concurrent.futures.Future[None]] = set()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as executor:
        while schedule:
            due_at, index, action = heapq.heappop(schedule)
            if due_at >= end_at:
                break
            delay = due_at - time.perf_counter()
            if delay > 0:
                time.sleep(delay)
            if action == "event":
                pending.add(executor.submit(append_one, index, due_at))
                dispatch_count += 1
                next_due = due_at + args.interval_seconds
                if next_due < end_at:
                    heapq.heappush(schedule, (next_due, index, action))
            else:
                pending.add(executor.submit(register_one, index, due_at))
                upload_control_dispatch_count += 1
                next_due = due_at + args.upload_control_interval_seconds
                if next_due < end_at:
                    heapq.heappush(schedule, (next_due, index, action))
            if len(pending) >= args.workers * 4:
                done, pending = wait(pending, return_when=FIRST_COMPLETED)
                for future in done:
                    future.result()
        for future in concurrent.futures.as_completed(pending):
            future.result()
    event_duration = time.perf_counter() - run_started
    outbox_counters = Counters()
    outbox_reconciliation = reconcile_outbox(
        args,
        run_id,
        collection_id,
        private_key,
        kid,
        session_credentials,
        sequence_by_session,
        expected_registered_objects,
        expected_verified_objects,
        outbox_counters,
    )
    storage_summary = storage_metrics.summary()

    report = {
        "report_version": 1,
        "synthetic_only": True,
        "qualification_claim": False,
        "run_id": run_id,
        "target": {
            "mode": target_mode,
            "scheme": parsed.scheme,
            "host": parsed.hostname,
            "port": parsed.port,
        },
        "sessions": len(session_credentials),
        "duration_seconds_requested": args.duration_seconds,
        "workload_started_unix": workload_started_unix,
        "workload_dispatch_deadline_unix": workload_started_unix + args.duration_seconds,
        "event_interval_seconds": args.interval_seconds,
        "upload_control_interval_seconds": args.upload_control_interval_seconds,
        "planned_event_count": planned_events,
        "dispatched_event_count": dispatch_count,
        "planned_upload_control_count": planned_upload_controls,
        "dispatched_upload_control_count": upload_control_dispatch_count,
        "acknowledged_event_count": sum(sequence_by_session),
        "heartbeat_cadence": {
            "planned_interval_seconds": args.interval_seconds,
            "phase_stagger": "evenly distributed across the shorter of one interval or the run duration",
            "phase_jitter_seconds": 0,
            "planned_events": planned_events,
            "dispatched_events": dispatch_count,
            "actual_start_skew_ms": summarize_values(cadence.skews_ms),
            "actual_interarrival_seconds": summarize_values(cadence.intervals_seconds),
            "absolute_cadence_deviation_ms": summarize_values(cadence.deviations_ms),
        },
        "upload_control_cadence": {
            "planned_interval_seconds": args.upload_control_interval_seconds,
            "phase_stagger": "evenly distributed with a half-interval phase offset from heartbeats",
            "planned_requests": planned_upload_controls,
            "dispatched_requests": upload_control_dispatch_count,
            "successful_registrations": sum(len(objects) for objects in expected_registered_objects.values()),
            "actual_start_skew_ms": summarize_values(upload_cadence.skews_ms),
            "actual_interarrival_seconds": summarize_values(upload_cadence.intervals_seconds),
            "absolute_cadence_deviation_ms": summarize_values(upload_cadence.deviations_ms),
        },
        "event_failure_count": event_failure_count,
        "event_failure_samples": event_failures,
        "upload_control_failure_count": upload_control_failure_count,
        "upload_control_failure_samples": upload_control_failures,
        "workers": args.workers,
        "media_fixture": {
            "enabled": media_fixture is not None,
            "sessions_requested": media_sessions,
            "bytes_per_fixture": media_fixture["size"] if media_fixture else 0,
            "content_type": media_fixture["content_type"] if media_fixture else None,
            "path_disclosed": False,
        },
        "media_uploaded": storage_summary["confirmed_uploads"] > 0,
        "storage_throughput_measured": storage_summary["provider_confirmed_bytes"] > 0,
        "storage_transfer": storage_summary,
        "storage_confirmation_api": summarize(storage_confirmation_counters),
        "media_validation_measured": False,
        "livekit_exercised": False,
        "live_media_measured": False,
        "admission_control_api": summarize(admission_counters),
        "capabilities_control_api": summarize(capabilities_counters),
        "capabilities_validation": {
            "checked": len(session_credentials),
            "passed": capability_validation_failure_count == 0,
            "failure_count": capability_validation_failure_count,
            "failure_samples": capability_validation_failures,
        },
        "event_control_api": summarize(event_counters, event_duration),
        "upload_control_api": summarize(upload_control_counters),
        "outbox_control_api": summarize(outbox_counters),
        "outbox_reconciliation": outbox_reconciliation,
        "control_api_thresholds": assess_control_api_thresholds(
            {
                "admission": summarize(admission_counters),
                "capabilities": summarize(capabilities_counters),
                "events": summarize(event_counters, event_duration),
                "upload_registration": summarize(upload_control_counters),
                "outbox_feed": summarize(outbox_counters),
            }
        ),
        "control_plane_workload": {
            "acknowledged_events_per_session_hour": round(
                (sum(sequence_by_session) / len(session_credentials))
                / (event_duration / 3600),
                3,
            )
            if session_credentials and event_duration > 0
            else 0,
            "acknowledged_to_planned_event_percent": round(
                sum(sequence_by_session) / planned_events * 100, 3
            )
            if planned_events
            else 0,
            "note": "Heartbeat control-plane rate only; this is not media-upload cadence or storage throughput.",
        },
        "limits": {
            "acceptance_targets": {"api_p95_ms": 250, "api_p99_ms": 1000, "unexpected_5xx_percent": 0.1},
            "automatically_qualified": False,
            "capacity_gate_passed": False,
            "live_view_gate_passed": False,
            "note": "This synthetic control-plane run and optional bounded fixture sample are only inputs to qualification; no storage archive extrapolation or LiveKit/live-view result is claimed.",
        },
    }
    return report


def summarize(counters: Counters, duration: float | None = None) -> dict[str, Any]:
    if duration is None:
        if counters.first_completion is None or counters.last_completion is None:
            duration = 0.0
        else:
            duration = max(0.0, counters.last_completion - counters.first_completion)
    total = sum(counters.statuses.values()) + counters.network_errors
    status_5xx = sum(count for code, count in counters.statuses.items() if code.isdigit() and int(code) >= 500)
    latencies_ms = [sample * 1000 for sample in counters.latencies]
    return {
        "requests": total,
        "statuses": dict(sorted(counters.statuses.items(), key=lambda item: int(item[0]))),
        "network_errors": counters.network_errors,
        "retries": counters.retries,
        "unexpected_5xx_percent": round((status_5xx / total * 100) if total else 0, 4),
        "duration_seconds": round(duration, 3),
        "requests_per_second": round(total / duration, 3) if duration else 0,
        "latency_ms": {
            "count": len(latencies_ms),
            "median": round(statistics.median(latencies_ms), 3) if latencies_ms else None,
            "p95": round(percentile(latencies_ms, 0.95), 3) if latencies_ms else None,
            "p99": round(percentile(latencies_ms, 0.99), 3) if latencies_ms else None,
            "max": round(max(latencies_ms), 3) if latencies_ms else None,
        },
    }


def assess_control_api_thresholds(phases: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """Compare each observed API class with capacity targets without qualifying the run."""
    thresholds = {"p95_ms_max": 250, "p99_ms_max": 1000, "unexpected_5xx_percent_max": 0.1}
    results: dict[str, Any] = {}
    for name, summary in phases.items():
        latency = summary.get("latency_ms", {})
        observed = summary.get("requests", 0) > 0 and latency.get("p95") is not None and latency.get("p99") is not None
        metrics = {
            "observed": observed,
            "p95_within_target": latency.get("p95") <= thresholds["p95_ms_max"] if observed else None,
            "p99_within_target": latency.get("p99") <= thresholds["p99_ms_max"] if observed else None,
            "unexpected_5xx_within_target": summary.get("unexpected_5xx_percent", 0)
            <= thresholds["unexpected_5xx_percent_max"],
        }
        metrics["within_targets"] = observed and all(
            metrics[key] is True
            for key in ("p95_within_target", "p99_within_target", "unexpected_5xx_within_target")
        )
        results[name] = metrics
    return {
        "targets": thresholds,
        "phases": results,
        "all_observed_phases_within_targets": bool(results)
        and all(item["within_targets"] for item in results.values()),
        "qualification_claim": False,
    }


def summarize_values(samples: list[float]) -> dict[str, Any]:
    return {
        "count": len(samples),
        "median": round(statistics.median(samples), 3) if samples else None,
        "p95": round(percentile(samples, 0.95), 3) if samples else None,
        "p99": round(percentile(samples, 0.99), 3) if samples else None,
        "max": round(max(samples), 3) if samples else None,
    }


def validate_report_destination(path: Path | None) -> None:
    if path is None:
        return
    if path.exists() or path.is_symlink():
        raise RuntimeError(f"refusing to overwrite report path: {path}")
    if not path.parent.exists() or not path.parent.is_dir():
        raise RuntimeError(f"report parent directory must already exist: {path.parent}")


def planned_count(phases: list[float], duration: float, interval: int) -> int:
    return sum(
        1 + max(0, math.floor((duration - phase) / interval - 1e-12))
        for phase in phases
        if phase < duration
    )


def write_report(path: Path, rendered: str) -> None:
    payload = (rendered + "\n").encode("utf-8")
    if len(payload) > MAX_REPORT_BYTES:
        raise RuntimeError(f"report exceeds {MAX_REPORT_BYTES}-byte output limit")
    try:
        with path.open("xb") as output:
            output.write(payload)
    except FileExistsError as error:
        raise RuntimeError(f"refusing to overwrite report path: {path}") from error


def canonical_hostname(value: str, description: str) -> str:
    try:
        return ipaddress.ip_address(value).compressed.lower()
    except ValueError:
        pass
    if (
        not value
        or value != value.strip()
        or value.endswith(".")
        or any(ch.isspace() or ch in "/?#@:%\\" for ch in value)
    ):
        raise RuntimeError(f"{description} must be an exact hostname without scheme, port, or path")
    try:
        normalized = value.encode("idna").decode("ascii").lower()
    except UnicodeError as error:
        raise RuntimeError(f"{description} is not a valid hostname") from error
    labels = normalized.split(".")
    if len(normalized) > 253 or any(
        not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", label)
        for label in labels
    ):
        raise RuntimeError(f"{description} is not a valid hostname")
    return normalized


def validate_api_target(
    base_url: str,
    allow_local_target: bool,
    allow_staging_target: bool,
    allowed_api_hosts: list[str],
) -> tuple[urllib.parse.ParseResult, str]:
    if allow_local_target == allow_staging_target:
        raise RuntimeError("select exactly one target mode: --allow-local-target or --allow-staging-target")
    try:
        parsed = urllib.parse.urlparse(base_url)
        _port = parsed.port
        host = parsed.hostname
    except ValueError as error:
        raise RuntimeError("--base-url has an invalid URL authority or port") from error
    if (
        parsed.scheme not in ("http", "https")
        or not parsed.netloc
        or not host
        or parsed.username is not None
        or parsed.password is not None
        or "@" in parsed.netloc
        or parsed.query
        or parsed.fragment
        or "?" in base_url
        or "#" in base_url
        or parsed.path not in ("", "/")
        or any(ch.isspace() for ch in parsed.netloc)
        or "%" in host
    ):
        raise RuntimeError("--base-url must be an absolute http(s) URL without userinfo, query, fragment, or path")
    host = canonical_hostname(host, "API target hostname")
    normalized_allowlist = {
        canonical_hostname(value, "--allow-api-host") for value in allowed_api_hosts
    }
    if allow_local_target:
        if host not in ("localhost", "127.0.0.1", "::1"):
            raise RuntimeError("--allow-local-target requires a loopback API URL")
        if normalized_allowlist:
            raise RuntimeError("--allow-api-host is only valid with --allow-staging-target")
        return parsed, "loopback"
    if parsed.scheme != "https":
        raise RuntimeError("--allow-staging-target requires an HTTPS API URL")
    if not normalized_allowlist or host not in normalized_allowlist:
        raise RuntimeError("staging API hostname must exactly match a supplied --allow-api-host")
    return parsed, "staging_allowlisted"


def positive_int(value: str) -> int:
    try:
        parsed = int(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("expected an integer") from exc
    if parsed < 1:
        raise argparse.ArgumentTypeError("must be positive")
    return parsed


def positive_float(value: str) -> float:
    try:
        parsed = float(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("expected a number") from exc
    if not math.isfinite(parsed) or parsed <= 0:
        raise argparse.ArgumentTypeError("must be a finite positive number")
    return parsed


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(description=__doc__)
    commands = root.add_subparsers(dest="command", required=True)
    prepare = commands.add_parser("prepare", help="create a disposable local RS256 key/JWKS")
    prepare.add_argument("--key-dir", type=Path, required=True)
    prepare.add_argument("--kid", default="proctoring-synthetic-1")

    jwks = commands.add_parser("serve-jwks", help="serve the synthetic JWKS to a local API")
    jwks.add_argument("--key-dir", type=Path, required=True)
    jwks.add_argument("--host", default="127.0.0.1")
    jwks.add_argument("--port", type=positive_int, default=8765)

    runner = commands.add_parser("run", help="run synthetic admission, event, and upload-control cadence")
    runner.add_argument("--key-dir", type=Path, required=True)
    runner.add_argument("--base-url", required=True)
    runner.add_argument("--issuer", default=DEFAULT_ISSUER)
    runner.add_argument("--audience", default=DEFAULT_AUDIENCE)
    runner.add_argument("--sessions", type=positive_int, default=100)
    runner.add_argument("--duration-seconds", type=positive_int, default=300)
    runner.add_argument(
        "--start-at-unix", type=positive_int,
        help="shared Unix timestamp for event and upload-control dispatch after admission",
    )
    runner.add_argument("--interval-seconds", type=positive_int, default=30)
    runner.add_argument("--upload-control-interval-seconds", type=positive_int, default=30)
    runner.add_argument("--workers", type=positive_int, default=64)
    runner.add_argument("--timeout-seconds", type=positive_float, default=10.0)
    runner.add_argument("--retries", type=int, default=3)
    runner.add_argument("--allow-local-target", action="store_true")
    runner.add_argument("--allow-staging-target", action="store_true")
    runner.add_argument(
        "--allow-api-host",
        dest="allowed_api_hosts",
        action="append",
        default=[],
        help="exact HTTPS API hostname allowed with --allow-staging-target",
    )
    runner.add_argument("--media-fixture", type=Path)
    runner.add_argument("--media-content-type", choices=("video/mp4", "audio/mp4"), default="video/mp4")
    runner.add_argument("--media-sessions", type=positive_int)
    runner.add_argument("--allow-media-upload", action="store_true")
    runner.add_argument(
        "--allow-storage-host",
        dest="allowed_storage_hosts",
        action="append",
        default=[],
        help="exact HTTPS storage hostname allowed for optional fixture PUTs; repeat for multiple hosts",
    )
    runner.add_argument("--report", type=Path)
    return root


def main() -> int:
    args = parser().parse_args()
    try:
        if args.command == "prepare":
            result = create_keypair(args.key_dir, args.kid)
            print(f"Created disposable synthetic OIDC key at {result['private_key']}")
            print(f"JWKS file: {result['jwks']}")
            print("Configure local server: OIDC_ISSUER=http://127.0.0.1:8765")
            print("Configure local server: OIDC_JWKS_URL=http://127.0.0.1:8765/jwks")
            print(f"Configure local server: OIDC_AUDIENCE={DEFAULT_AUDIENCE}")
            return 0
        if args.command == "serve-jwks":
            serve_jwks(args)
            return 0
        report = load(args)
        rendered = json.dumps(report, indent=2, sort_keys=True)
        if args.report:
            write_report(args.report, rendered)
        print(rendered)
        return 0
    except (OSError, RuntimeError, ValueError, concurrent.futures.CancelledError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
