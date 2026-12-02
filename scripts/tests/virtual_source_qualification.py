#!/usr/bin/env python3
"""Run the CI-only Rust virtual-source client and validate its evidence.

GitHub Actions supplies the command for the packaged Tauri client built with
the virtual-capture feature. This harness validates the client's observed
SQLite, media, upload, manifest, playback, and failure-injection report; it
does not substitute fixtures for client execution or claim physical-device
qualification.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import json
import math
import os
import re
import shlex
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from pathlib import Path

DIAGNOSTIC_LIMIT = 8_192
SECRET_ENV_NAME = re.compile(
    r"(?:secret|token|password|credential|authorization|access[_-]?key|api[_-]?key)",
    re.IGNORECASE,
)
SECRET_ASSIGNMENT = re.compile(
    r"(?i)(\b(?:authorization|access[_ -]?token|refresh[_ -]?token|access[_ -]?key|api[_ -]?key|client[_ -]?secret|secret[_ -]?key|private[_ -]?key|secret|password)\b\s*[:=]\s*(?:bearer\s+)?)([^\s,;]+)"
)
BEARER_TOKEN = re.compile(r"(?i)(\bbearer\s+)([^\s,;]+)")
KNOWN_TOKEN = re.compile(
    r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}|"
    r"sk-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{20,})\b"
)
JWT = re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
REQUIRED_FAILURE_SCENARIOS = (
    "permission_denial",
    "source_disappearing",
    "sleep_resume",
    "disk_pressure",
    "crash_before_finalize",
    "crash_after_finalize",
    "interrupted_put_multipart",
    "lost_server_response",
    "corrupt_segment",
)


def sanitize_child_output(output: str) -> str:
    """Keep a bounded, redacted excerpt of synthetic CI child diagnostics."""
    sanitized = output
    for name, value in os.environ.items():
        if SECRET_ENV_NAME.search(name) and len(value) >= 4:
            sanitized = sanitized.replace(value, "[REDACTED]")
    sanitized = SECRET_ASSIGNMENT.sub(r"\1[REDACTED]", sanitized)
    sanitized = BEARER_TOKEN.sub(r"\1[REDACTED]", sanitized)
    sanitized = KNOWN_TOKEN.sub("[REDACTED]", sanitized)
    sanitized = JWT.sub("[REDACTED]", sanitized)
    if len(sanitized) > DIAGNOSTIC_LIMIT:
        sanitized = "[earlier output omitted]\n" + sanitized[-DIAGNOSTIC_LIMIT:]
    return sanitized.strip()


def emit_child_diagnostics(completed: subprocess.CompletedProcess[str]) -> None:
    for stream_name, output in (("stdout", completed.stdout), ("stderr", completed.stderr)):
        excerpt = sanitize_child_output(output or "")
        if excerpt:
            print(
                f"virtual-source client {stream_name} (sanitized synthetic CI excerpt):",
                file=sys.stderr,
            )
            print(excerpt, file=sys.stderr)


def validate_failure_scenarios(value: object) -> tuple[list[str], bool]:
    if not isinstance(value, list):
        return ["failure_scenarios must be a list of scenario evidence objects"], False

    errors: list[str] = []
    seen: set[str] = set()
    by_id: dict[str, dict] = {}
    for scenario in value:
        if not isinstance(scenario, dict):
            errors.append("failure_scenarios entries must be JSON objects")
            continue
        scenario_id = scenario.get("scenario")
        if not isinstance(scenario_id, str) or not scenario_id:
            errors.append("failure scenario IDs must be non-empty strings")
            continue
        if scenario_id in seen:
            errors.append(f"duplicate failure scenario ID: {scenario_id}")
            continue
        seen.add(scenario_id)
        by_id[scenario_id] = scenario

    required = set(REQUIRED_FAILURE_SCENARIOS)
    missing = sorted(required - seen)
    unexpected = sorted(seen - required)
    if missing:
        errors.append("missing required failure scenarios: " + ", ".join(missing))
    if unexpected:
        errors.append("unexpected failure scenarios: " + ", ".join(unexpected))
    for scenario_id in REQUIRED_FAILURE_SCENARIOS:
        scenario = by_id.get(scenario_id)
        if scenario is None:
            continue
        if scenario.get("status") != "executed":
            errors.append(f"failure scenario {scenario_id} was not executed")
        evidence = scenario.get("evidence")
        if not isinstance(evidence, str) or not evidence.strip():
            errors.append(f"failure scenario {scenario_id} has no evidence")
    return errors, not errors


def junit_report(path: Path, *, result: str, message: str, elapsed: float) -> None:
    suite = ET.Element("testsuite", {
        "name": "virtual-source-client-qualification",
        "tests": "1",
        "failures": "1" if result != "pass" else "0",
        "errors": "0",
        "time": f"{elapsed:.3f}",
    })
    case = ET.SubElement(suite, "testcase", {
        "classname": "virtual_source_client",
        "name": "virtual_source_capture_receipts_and_manifest",
        "time": f"{elapsed:.3f}",
    })
    if result != "pass":
        failure = ET.SubElement(case, "failure", {"message": message, "type": "QualificationBlocked"})
        failure.text = message
    path.parent.mkdir(parents=True, exist_ok=True)
    ET.ElementTree(suite).write(path, encoding="utf-8", xml_declaration=True)


def write_report(path: Path, report: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def validate_client_report(report: object, requested_duration: int, requested_interval: int,
                           source_sha: str, expect_compose: bool = False) -> list[str]:
    errors: list[str] = []
    if not isinstance(report, dict):
        return ["client report root must be a JSON object"]
    if report.get("schema_version") != 1:
        errors.append("client report schema_version must be 1")
    if report.get("qualification_scope") != "virtualized-ci-only":
        errors.append("qualification_scope must be virtualized-ci-only")
    if report.get("status") != "passed":
        errors.append("client run status is not passed")
    if source_sha and report.get("source_sha") != source_sha:
        errors.append("client report source_sha does not match this CI commit")
    if type(report.get("duration_seconds")) is not int or report["duration_seconds"] < requested_duration:
        errors.append(f"observed capture was shorter than {requested_duration} seconds")
    wall_duration = report.get("wall_clock_duration_seconds")
    if not isinstance(wall_duration, (int, float)) or wall_duration < requested_duration:
        errors.append(f"virtual-source run did not remain active for {requested_duration} wall-clock seconds")
    interval = report.get("segment_interval_seconds")
    if type(interval) is not int or interval <= 0 or interval > requested_interval:
        errors.append("sampling_interval_seconds must be positive and meet the requested cadence")
    sources = report.get("source_records")
    if not isinstance(sources, list) or not sources:
        errors.append("client report must include observed virtual source records")
    elif any(not isinstance(source, dict) or source.get("kind") not in {"display", "camera", "microphone", "system_audio"} for source in sources):
        errors.append("client report includes a missing or non-virtual source record")
    elif any(source.get("status") != "sampled" for source in sources):
        errors.append("one or more virtual sources were not sampled")
    source_confirmation_times = report.get("first_storage_confirmation_seconds_by_source")
    if source_confirmation_times is not None:
        active_source_ids = {
            source.get("source_id")
            for source in sources
            if isinstance(source, dict) and isinstance(source.get("source_id"), str)
        } if isinstance(sources, list) else set()
        if not isinstance(source_confirmation_times, dict):
            errors.append("first_storage_confirmation_seconds_by_source must be an object")
        else:
            timed_source_ids = set(source_confirmation_times)
            if timed_source_ids != active_source_ids:
                errors.append("per-source storage confirmation IDs do not match active sources")
            for source_id in sorted(active_source_ids & timed_source_ids):
                seconds = source_confirmation_times[source_id]
                if (not isinstance(seconds, (int, float)) or isinstance(seconds, bool)
                        or not math.isfinite(seconds) or seconds < 0 or seconds > 60):
                    errors.append(f"source {source_id} was not storage-confirmed within 60 seconds")
    segments = report.get("segments")
    if not isinstance(segments, list):
        errors.append("segment list is missing")
        segments = []
    elif len(segments) < 2:
        errors.append("at least two distinct segments are required before capture stop")
    segment_ids: set[str] = set()
    segment_by_id: dict[str, dict] = {}
    for segment in segments:
        if not isinstance(segment, dict):
            errors.append("segments must be JSON objects")
            continue
        object_id = segment.get("object_id")
        if not isinstance(object_id, str) or not object_id or object_id in segment_ids:
            errors.append("segment object IDs must be non-empty and distinct")
            continue
        segment_ids.add(object_id)
        segment_by_id[object_id] = segment
        if segment.get("ftyp_moov_moof_mdat_verified") is not True:
            errors.append(f"segment {object_id} did not pass fMP4 structure validation")
        if segment.get("decode_verified") is not True:
            errors.append(f"segment {object_id} did not pass media decode validation")
        if segment.get("media_source") != "virtual_source":
            errors.append(f"segment {object_id} was not generated from virtual source samples")
    if len(segment_ids) < 2:
        errors.append("at least two distinct segment object IDs are required")
    receipts = report.get("receipts")
    receipt_ids: set[str] = set()
    if not isinstance(receipts, list):
        errors.append("storage receipts are missing")
    else:
        for receipt in receipts:
            if not isinstance(receipt, dict):
                errors.append("receipts must be JSON objects")
                continue
            object_id = receipt.get("object_id")
            segment = segment_by_id.get(object_id)
            if not segment or receipt.get("status") not in {"verified", "confirmed"}:
                errors.append("receipt is not confirmed for a reported segment")
                continue
            if receipt.get("sha256") != segment.get("sha256") or receipt.get("size_bytes") != segment.get("size_bytes"):
                errors.append(f"receipt checksum/size does not match segment {object_id}")
                continue
            if type(receipt.get("confirmed_at")) is not int:
                errors.append(f"receipt for segment {object_id} has no confirmation time")
                continue
            if object_id in receipt_ids:
                errors.append(f"duplicate receipt for segment {object_id}")
            receipt_ids.add(object_id)
    if len(receipt_ids) < 2:
        errors.append("at least two distinct segment receipts must be confirmed before stop")
    confirmed_before_stop = report.get("confirmed_before_stop")
    if type(confirmed_before_stop) is not int or confirmed_before_stop < 2:
        errors.append("client did not report two storage-confirmed objects before capture stop")
    if receipt_ids != segment_ids:
        errors.append("storage receipt set does not match finalized segments")
    peak_slots = report.get("peak_upload_slots")
    if type(peak_slots) is not int or not 1 <= peak_slots <= 2:
        errors.append("the observed upload concurrency must be between one and two slots")
    if requested_duration >= 300:
        before_stop = report.get("confirmed_object_ids_before_stop")
        if (not isinstance(before_stop, list)
                or not all(isinstance(object_id, str) for object_id in before_stop)
                or len(set(before_stop)) != confirmed_before_stop
                or not set(before_stop) <= receipt_ids):
            errors.append("nightly pre-stop confirmations must identify distinct verified receipts")
        else:
            sampled_sources = [source for source in sources if isinstance(source, dict)] if isinstance(sources, list) else []
            counts = Counter(
                source["kind"] for source in sampled_sources
                if isinstance(source.get("kind"), str)
            )
            if counts != {"display": 4, "camera": 1, "microphone": 1, "system_audio": 1}:
                errors.append("nightly requires four displays, camera, microphone and system audio")
            if not isinstance(source_confirmation_times, dict):
                errors.append("nightly requires first confirmation timing for every source")
            windows_by_source = defaultdict(set)
            for object_id in before_stop:
                segment = segment_by_id[object_id]
                source_id = segment.get("source_id")
                index = segment.get("segment_index")
                if isinstance(source_id, str) and type(index) is int:
                    windows_by_source[source_id].add(index)
            for source in sampled_sources:
                if not isinstance(source.get("source_id"), str):
                    continue
                source_id = source["source_id"]
                windows = windows_by_source[source_id]
                if not any(window + 1 in windows for window in windows):
                    errors.append(f"{source_id}: no two consecutive windows confirmed before stop")
    first_confirmation = report.get("first_storage_confirmation_seconds")
    if (not isinstance(first_confirmation, (int, float)) or isinstance(first_confirmation, bool)
            or not math.isfinite(first_confirmation) or first_confirmation < 0 or first_confirmation > 60):
        errors.append("first storage confirmation was not reported within 60 seconds")
    manifest = report.get("manifest")
    if not isinstance(manifest, dict):
        errors.append("manifest report is missing")
    else:
        object_ids = manifest.get("object_ids")
        if not isinstance(object_ids, list) or set(object_ids) != segment_ids:
            errors.append("manifest object set does not match reported segments")
        if manifest.get("status") not in {"complete", "completed_by_local_api_fixture"} or not manifest.get("sha256"):
            errors.append("manifest is not complete or has no SHA-256")
    playback = report.get("playback")
    if not isinstance(playback, dict) or playback.get("status") != "complete" or type(playback.get("seeks")) is not int or playback["seeks"] < 1:
        errors.append("playback seek validation was not completed")
    coverage = report.get("coverage_events")
    if not isinstance(coverage, list) or not coverage:
        errors.append("coverage events are missing")
    scenario_errors, failure_scenarios_complete = validate_failure_scenarios(
        report.get("failure_scenarios")
    )
    errors.extend(scenario_errors)
    stages = report.get("stage_status")
    required_stages = {"virtual_capture", "journal_sqlite", "source_derived_media", "fmp4_structural_validation_api_fixture", "media_decode", "evidence_upload_api_fixture", "manifest_api_fixture", "playback_seek", "failure_injection"}
    if expect_compose:
        required_stages -= {
            "fmp4_structural_validation_api_fixture", "evidence_upload_api_fixture", "manifest_api_fixture",
        }
        required_stages.add("compose_api_postgres_s3mock")
        if report.get("server_environment") != "compose_postgresql_s3mock":
            errors.append("the installed Linux client did not use the Compose stack")
    if not isinstance(stages, dict):
        errors.append("stage_status map is missing")
    else:
        if stages.get("failure_injection") == "complete" and not failure_scenarios_complete:
            errors.append("failure_injection cannot be complete without all required executed scenarios and evidence")
        missing = sorted(name for name in required_stages if stages.get(name) != "complete")
        if missing:
            errors.append("required stages not complete: " + ", ".join(missing))
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=("pull-request", "nightly"), required=True)
    parser.add_argument("--command", default=os.environ.get("PROCTORING_VIRTUAL_SOURCE_CLIENT_COMMAND", ""))
    parser.add_argument("--report-dir", type=Path)
    parser.add_argument(
        "--validate-report",
        type=Path,
        help="validate an already-produced client report instead of launching a client command",
    )
    parser.add_argument("--expect-compose", action="store_true")
    parser.add_argument("--source-sha", default=os.environ.get("GITHUB_SHA", ""))
    parser.add_argument("--source-scope", default="virtualized-ci-only")
    args = parser.parse_args()

    duration = 30 if args.profile == "pull-request" else 300
    interval = 5 if args.profile == "pull-request" else 30
    if args.validate_report:
        try:
            client_report = json.loads(args.validate_report.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            print(f"virtual-source report validation failed: cannot read client JSON report ({type(exc).__name__})", file=sys.stderr)
            return 1
        errors = validate_client_report(client_report, duration, interval, args.source_sha, args.expect_compose)
        if errors:
            print("virtual-source report validation failed: " + "; ".join(errors), file=sys.stderr)
            return 1
        print(f"virtual-source client report passed ({args.profile}, {duration}s, {interval}s cadence)")
        return 0
    if args.report_dir is None:
        parser.error("--report-dir is required unless --validate-report is provided")
    json_path = args.report_dir / "virtual-source-qualification.json"
    junit_path = args.report_dir / "virtual-source-qualification.junit.xml"
    command = shlex.split(args.command)
    report = {
        "schema_version": 1,
        "profile": args.profile,
        "qualification_scope": args.source_scope,
        "requested_duration_seconds": duration,
        "requested_sampling_interval_seconds": interval,
        "source_sha": args.source_sha,
        "duration_seconds": 0,
        "segment_interval_seconds": interval,
        "result": "fail",
        "source_records": [],
        "segments": [],
        "receipts": [],
        "manifest": {"status": "not_attempted", "object_ids": [], "sha256": ""},
        "playback": {"status": "not_attempted", "seeks": 0, "gaps": 0},
        "stage_status": {},
        "failures": [],
    }
    reason = ""
    elapsed = 0.0
    if not command:
        reason = "desktop virtual-source client command is not configured; no client API or harness is present"
    else:
        # The client owns the real capture and must return its observed report.
        # Any nonzero exit is a hard qualification failure; stdout is never
        # treated as a substitute for a report file.
        try:
            started = time.monotonic()
            completed = subprocess.run(
                command + [
                    "--duration-seconds", str(duration),
                    "--interval-seconds", str(interval),
                    "--source-scope", args.source_scope,
                    "--source-sha", args.source_sha,
                    "--json-report", str(json_path),
                    "--junit-report", str(junit_path),
                ], check=False, text=True, capture_output=True,
            )
            elapsed = time.monotonic() - started
            report["wall_clock_duration_seconds"] = round(elapsed, 3)
            diagnostics_emitted = completed.returncode != 0 or not json_path.is_file()
            if diagnostics_emitted:
                emit_child_diagnostics(completed)
            if not json_path.is_file():
                reason = "desktop virtual-source client did not write the required JSON report"
                if completed.returncode != 0:
                    reason += f" (client exit status {completed.returncode})"
            else:
                try:
                    client_report = json.loads(json_path.read_text(encoding="utf-8"))
                    errors = validate_client_report(client_report, duration, interval, args.source_sha, args.expect_compose)
                except (OSError, json.JSONDecodeError) as exc:
                    errors = [f"cannot read client JSON report: {type(exc).__name__}"]
                    client_report = None
                if isinstance(client_report, dict):
                    report = client_report
                if completed.returncode != 0:
                    errors.insert(0, f"desktop virtual-source client exited with status {completed.returncode}")
                if elapsed < duration:
                    errors.insert(0, f"client wall-clock runtime was shorter than {duration} seconds")
                if errors:
                    reason = "; ".join(errors)
                    if not diagnostics_emitted:
                        emit_child_diagnostics(completed)
                else:
                    report["profile"] = args.profile
                    report["requested_duration_seconds"] = duration
                    report["requested_sampling_interval_seconds"] = interval
                    report["wall_clock_duration_seconds"] = round(elapsed, 3)
                    report["result"] = "pass"
        except OSError as exc:
            reason = f"cannot start desktop virtual-source client: {exc}"

    if reason:
        report["result"] = "fail"
        failures = report.setdefault("failures", [])
        if reason not in failures:
            failures.append(reason)
        write_report(json_path, report)
    junit_report(junit_path, result=report.get("result", "fail"), message=reason or "", elapsed=elapsed)
    if reason:
        print(f"virtual-source qualification blocked: {reason}", file=sys.stderr)
        return 1
    print(f"virtual-source qualification passed ({args.profile}, {duration}s, {interval}s cadence)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
