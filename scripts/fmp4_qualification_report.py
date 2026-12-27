#!/usr/bin/env python3
"""Reconcile a staged fmp4-v1 capture/export without contacting any service."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path
from typing import Any


def manifest_digest(request):
    """Match the v1 server's sorted object list, coverage order and JSON keys."""
    fields = ("source_id", "started_at_ms", "ended_at_ms", "state")
    canonical = {
        "manifest_id": request["manifest_id"],
        "expected_object_ids": sorted(request["expected_object_ids"]),
        "coverage": sorted(request["coverage"], key=lambda row: tuple(row[k] for k in fields)),
        "final_event_sequence": request["final_event_sequence"],
    }
    encoded = json.dumps(canonical, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(encoded.encode()).hexdigest()


def sha256_string(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value) is not None


def merged(ranges):
    result = []
    for start, end in sorted(ranges):
        if result and start <= result[-1][1]:
            result[-1] = (result[-1][0], max(end, result[-1][1]))
        else:
            result.append((start, end))
    return result


def qualify(run: dict[str, Any]) -> dict[str, Any]:
    if not isinstance(run, dict):
        raise ValueError("input must be a JSON object")
    failures: list[str] = []
    if type(run.get("schema_version")) is not int or run["schema_version"] != 1:
        failures.append("unsupported input schema_version (expected 1)")
    capture_start = run.get("capture_started_at_ms")
    stop = run.get("capture_stopped_at_ms")
    sources = run.get("sources")
    if (type(capture_start) is not int or type(stop) is not int or capture_start <= 0
            or stop <= capture_start or not isinstance(sources, list) or not sources):
        raise ValueError("input requires absolute capture start/stop times and non-empty sources")
    upload_bitrate = run.get("available_upload_bits_per_sec")
    media_bitrate = run.get("aggregate_media_bits_per_sec")
    if stop - capture_start < 300_000:
        failures.append("progressive upload run is shorter than five minutes")
    if run.get("queue_initially_empty") is not True:
        failures.append("progressive upload run did not start with an empty queue")
    if (type(upload_bitrate) is not int or type(media_bitrate) is not int or media_bitrate <= 0
            or upload_bitrate < 2 * media_bitrate):
        failures.append("upload rate is missing or below twice the aggregate media bitrate")


    object_rows: dict[str, tuple[dict[str, Any], dict[str, Any] | None]] = {}
    windows_by_source: dict[str, list[dict[str, Any]]] = {}
    source_reports = []
    for source in sources:
        if not isinstance(source, dict):
            raise ValueError("source must be a JSON object")
        source_id = source.get("source_id")
        windows = source.get("windows", [])
        if not isinstance(source_id, str) or not source_id or not isinstance(windows, list):
            failures.append("source record has invalid source_id or windows")
            continue
        if source_id in windows_by_source:
            failures.append(f"{source_id}: duplicate source")
            continue
        if any(not isinstance(w, dict) or type(w.get("segment_index")) is not int for w in windows):
            raise ValueError(f"{source_id}: every window requires a numeric segment_index")
        windows = sorted(windows, key=lambda w: w["segment_index"])
        windows_by_source[source_id] = windows
        previous_index = -1
        previous_end = 0
        for w in windows:
            oid = w.get("object_id")
            if not isinstance(oid, str) or not oid or oid in object_rows:
                failures.append(f"{source_id}: missing or duplicate object_id")
                continue
            object_rows[oid] = (w, w.get("receipt"))
            if w.get("source_id", source_id) != source_id:
                failures.append(f"{source_id}/{oid}: source_id mismatch")
            start, end = w.get("started_at_ms"), w.get("ended_at_ms")
            index = w["segment_index"]
            if (type(start) is not int or type(end) is not int or not 0 <= start < end
                    or end > stop - capture_start or end - start > 30_000
                    or index <= previous_index or start < previous_end):
                failures.append(f"{source_id}/{oid}: invalid, overlapping or unordered capture interval")
            else:
                previous_index, previous_end = index, end
            times = [w.get(key) for key in ("finalized_at_ms", "transfer_started_at_ms",
                                           "acknowledged_at_ms", "uploaded_at_ms")]
            receipt = w.get("receipt")
            if not isinstance(receipt, dict):
                failures.append(f"{source_id}/{oid}: missing storage receipt")
            else:
                if receipt.get("object_id") != oid or receipt.get("state") != "verified":
                    failures.append(f"{source_id}/{oid}: receipt identity/state mismatch")
                if (type(w.get("size_bytes")) is not int or w["size_bytes"] <= 0
                        or type(receipt.get("size_bytes")) is not int
                        or receipt.get("size_bytes") != w["size_bytes"]
                        or not sha256_string(w.get("sha256")) or receipt.get("sha256") != w["sha256"]):
                    failures.append(f"{source_id}/{oid}: receipt size/digest mismatch")
                times.append(receipt.get("confirmed_at_ms"))
                if (any(type(value) is not int for value in times) or times != sorted(times)
                        or type(end) is not int or times[0] < capture_start + end - 1):
                    failures.append(f"{source_id}/{oid}: invalid finalization/transfer/receipt times")
            profile = w.get("media_profile")
            if profile != "fmp4-v1":
                failures.append(f"{source_id}/{oid}: media_profile is not fmp4-v1")
            if w.get("media_validation_status") != "valid":
                failures.append(f"{source_id}/{oid}: media validation is not valid")

        first = windows[0] if windows else {}
        first_confirmation = first["receipt"].get("confirmed_at_ms") if isinstance(first.get("receipt"), dict) else None
        first_latency = first_confirmation - capture_start if type(first_confirmation) is int else None
        if first_latency is None or not 0 <= first_latency <= 60_000:
            failures.append(f"{source_id}: first storage confirmation is outside the 60-second target")
        qualified_windows = [w for w in windows if isinstance(w.get("receipt"), dict)
                             and w["receipt"].get("state") == "verified"
                             and type(w["receipt"].get("confirmed_at_ms")) is int
                             and w["receipt"]["confirmed_at_ms"] < stop]
        if len(qualified_windows) < 2:
            failures.append(f"{source_id}: fewer than two windows storage-verified before capture stop")
        elif not any(a["segment_index"] + 1 == b["segment_index"]
                     and a.get("ended_at_ms") == b.get("started_at_ms")
                     for a, b in zip(qualified_windows, qualified_windows[1:])):
            failures.append(f"{source_id}: no consecutive confirmed windows before capture stop")

        def duration(start_ms: Any, end_ms: Any) -> int | None:
            return end_ms - start_ms if type(start_ms) is int and type(end_ms) is int else None

        source_reports.append({
            "source_id": source_id,
            "window_count": len(windows),
            "first_window_confirmed_ms": first_latency,
            "storage_verified_before_stop": len(qualified_windows),
            "timeline": [{
                "object_id": w.get("object_id"),
                "segment_index": w.get("segment_index"),
                "started_at_ms": w.get("started_at_ms"),
                "ended_at_ms": w.get("ended_at_ms"),
                "finalization_ms": duration(capture_start + w["ended_at_ms"] if type(w.get("ended_at_ms")) is int else None, w.get("finalized_at_ms")),
                "queue_wait_ms": duration(w.get("finalized_at_ms"), w.get("transfer_started_at_ms")),
                "transfer_ms": duration(w.get("acknowledged_at_ms"), w.get("uploaded_at_ms")),
                "confirmation_ms": duration(w.get("uploaded_at_ms"), w["receipt"].get("confirmed_at_ms") if isinstance(w.get("receipt"), dict) else None),
                "media_validation_status": w.get("media_validation_status"),
            } for w in windows],
        })

    manifest = run.get("manifest")
    if not isinstance(manifest, dict):
        failures.append("missing manifest request/receipt comparison")
    else:
        coverage = manifest.get("coverage")
        if not isinstance(coverage, list):
            failures.append("manifest coverage ranges are missing")
            coverage = []
        normalized_coverage: dict[str, list[tuple[int, int, str]]] = {}
        for row in coverage:
            if (not isinstance(row, dict) or not isinstance(row.get("source_id"), str)
                    or not row.get("source_id") or type(row.get("started_at_ms")) is not int
                    or type(row.get("ended_at_ms")) is not int
                    or row["started_at_ms"] < 0 or row["ended_at_ms"] <= row["started_at_ms"]
                    or row["ended_at_ms"] > stop - capture_start
                    or row.get("state") not in ("captured", "gap", "unavailable")):
                failures.append("manifest contains an invalid coverage range")
                continue
            normalized_coverage.setdefault(row["source_id"], []).append(
                (row["started_at_ms"], row["ended_at_ms"], row["state"])
            )
        for source_id in sorted(windows_by_source.keys() | normalized_coverage.keys()):
            windows = windows_by_source.get(source_id, [])
            spans = merged((w["started_at_ms"], w["ended_at_ms"]) for w in windows
                           if type(w.get("started_at_ms")) is int and type(w.get("ended_at_ms")) is int)
            ranges = sorted(normalized_coverage.get(source_id, []))
            if merged((a, b) for a, b, state in ranges if state == "captured") != spans:
                failures.append(f"{source_id}: captured coverage differs from stored windows")
            if any(a[1] > b[0] for a, b in zip(ranges, ranges[1:])):
                failures.append(f"{source_id}: overlapping manifest coverage")
            covered = merged(spans + [(a, b) for a, b, state in ranges if state != "captured"])
            for previous, following in zip(covered, covered[1:]):
                failures.append(f"{source_id}: unmarked coverage gap from {previous[1]} to {following[0]} ms")
        expected = manifest.get("expected_object_ids")
        receipt = manifest.get("receipt")
        if not isinstance(expected, list) or any(not isinstance(item, str) for item in expected) or len(expected) != len(set(expected)):
            failures.append("manifest expected_object_ids missing or duplicated")
        else:
            observed = set(object_rows)
            if set(expected) != observed:
                failures.append("manifest expected object set differs from staged windows")
        if not isinstance(receipt, dict):
            failures.append("missing manifest receipt")
        else:
            if (not isinstance(manifest.get("manifest_id"), str) or not manifest["manifest_id"]
                    or receipt.get("manifest_id") != manifest["manifest_id"]):
                failures.append("manifest receipt ID mismatch")
            if (not isinstance(expected, list) or type(receipt.get("object_count")) is not int
                    or receipt.get("object_count") != len(expected)):
                failures.append("manifest receipt object_count mismatch")
            if (not sha256_string(manifest.get("manifest_sha256"))
                    or receipt.get("manifest_sha256") != manifest["manifest_sha256"]):
                failures.append("manifest receipt digest mismatch")
            if "final_event_sequence" in manifest:
                seq = manifest["final_event_sequence"]
                if type(seq) is not int or seq < 0:
                    failures.append("invalid final event sequence")
                elif not failures and manifest_digest(manifest) != receipt["manifest_sha256"]:
                    failures.append("receipt digest does not match the canonical manifest request")
            if receipt.get("storage_status") != "complete":
                failures.append("manifest storage_status is not complete")
            if receipt.get("capture_status") != "complete":
                failures.append("manifest capture_status is not complete")
            # The immutable completion receipt may have been issued before validation.
            if manifest.get("session_media_validation_status") != "complete":
                failures.append("current session media_validation_status is not complete")

    return {
        "schema_version": 1,
        "qualification_claimed": False,
        "run_id": run.get("run_id"),
        "artifact_version": run.get("artifact_version"),
        "environment": run.get("environment"),
        "source_count": len(source_reports),
        "object_count": len(object_rows),
        "sources": source_reports,
        "manifest": manifest,
        "failures": failures,
        "result": "pass" if not failures else "fail",
        "limitations": ["Reconciles supplied records only; it does not inspect media bytes, decode fMP4, prove timestamps, or contact storage/API services.",
                        "A storage receipt proves the reported storage confirmation only; media validation is a separate field.",
                        "A passing synthetic run is not production qualification."],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path, help="sanitized staged-run JSON")
    parser.add_argument("--report", type=Path, help="write report here (default: stdout)")
    args = parser.parse_args()
    try:
        run = json.loads(args.input.read_text(encoding="utf-8"))
        report = qualify(run)
    except (OSError, json.JSONDecodeError, ValueError) as exc:
        print(f"fmp4 qualification input error: {exc}", file=sys.stderr)
        return 2
    rendered = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if args.report:
        args.report.write_text(rendered, encoding="utf-8")
    else:
        print(rendered, end="")
    return 0 if report["result"] == "pass" else 1


if __name__ == "__main__":
    raise SystemExit(main())
