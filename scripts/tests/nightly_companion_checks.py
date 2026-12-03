#!/usr/bin/env python3
"""Reconcile disposable API-load and no-model analysis-worker nightly reports."""

from __future__ import annotations

import argparse
import json
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def load_json(path: Path) -> tuple[object | None, str | None]:
    try:
        return json.loads(path.read_text(encoding="utf-8")), None
    except (OSError, json.JSONDecodeError) as exc:
        return None, f"cannot read {path.name}: {type(exc).__name__}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--load-report", type=Path, required=True)
    parser.add_argument("--worker-report", type=Path, required=True)
    parser.add_argument("--report-dir", type=Path, required=True)
    args = parser.parse_args()

    failures: list[str] = []
    load_report, error = load_json(args.load_report)
    if error:
        failures.append(error)
        load_report = {}
    worker_report, error = load_json(args.worker_report)
    if error:
        failures.append(error)
        worker_report = {}

    if not isinstance(load_report, dict):
        failures.append("synthetic API report root must be an object")
        load_report = {}
    capabilities = load_report.get("capabilities_validation")
    capabilities = capabilities if isinstance(capabilities, dict) else {}
    outbox = load_report.get("outbox_reconciliation")
    outbox = outbox if isinstance(outbox, dict) else {}
    thresholds = load_report.get("control_api_thresholds")
    thresholds = thresholds if isinstance(thresholds, dict) else {}
    if load_report.get("synthetic_only") is not True or load_report.get("qualification_claim") is not False:
        failures.append("API load report must identify synthetic-only non-qualification")
    if type(load_report.get("duration_seconds_requested")) is not int or load_report["duration_seconds_requested"] < 300:
        failures.append("synthetic API overload run must request at least 300 seconds")
    if type(load_report.get("sessions")) is not int or load_report["sessions"] < 50:
        failures.append("synthetic API overload run must include at least 50 sessions")
    if load_report.get("event_failure_count") != 0 or load_report.get("upload_control_failure_count") != 0:
        failures.append("synthetic event or upload-control API failures were reported")
    if capabilities.get("passed") is not True:
        failures.append("synthetic session capability checks did not pass")
    if outbox.get("passed") is not True:
        failures.append("durable outbox reconciliation did not pass")
    if thresholds.get("all_observed_phases_within_targets") is not True:
        failures.append("one or more observed control API phases missed the latency/error targets")

    if not isinstance(worker_report, dict):
        failures.append("analysis-worker self-test report root must be an object")
        worker_report = {}
    if worker_report.get("result") != "pass" or worker_report.get("audio_decode") != "pass":
        failures.append("analysis-worker native audio self-test did not pass")
    if worker_report.get("model_status") != "model_unavailable":
        failures.append("analysis-worker must report model_unavailable with no approved model installed")

    result = {
        "schema_version": 1,
        "qualification_scope": "synthetic-api-and-analysis-worker-self-test",
        "synthetic_api_overload": {
            "status": "pass" if not any("synthetic" in item or "API" in item or "outbox" in item or "control API" in item for item in failures) else "fail",
            "sessions": load_report.get("sessions"),
            "duration_seconds_requested": load_report.get("duration_seconds_requested"),
            "event_failures": load_report.get("event_failure_count"),
            "upload_control_failures": load_report.get("upload_control_failure_count"),
            "qualification_claim": False,
        },
        "analysis_worker_self_test": {
            "status": "pass" if worker_report.get("result") == "pass" and worker_report.get("audio_decode") == "pass" else "fail",
            "model_status": worker_report.get("model_status"),
            "model_bytes_installed": False,
        },
        "failures": failures,
        "result": "pass" if not failures else "fail",
    }
    args.report_dir.mkdir(parents=True, exist_ok=True)
    json_path = args.report_dir / "nightly-companion-checks.json"
    junit_path = args.report_dir / "nightly-companion-checks.junit.xml"
    json_path.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    suite = ET.Element("testsuite", {
        "name": "nightly-companion-checks", "tests": "2",
        "failures": str(min(2, len(failures))), "errors": "0",
    })
    for name, passed, detail in (
        ("synthetic_api_overload", result["synthetic_api_overload"]["status"] == "pass", "API workload thresholds and reconciliation passed"),
        ("analysis_worker_model_unavailable", result["analysis_worker_self_test"]["status"] == "pass", "audio self-test passed and model is explicitly unavailable"),
    ):
        case = ET.SubElement(suite, "testcase", {"classname": "nightly_companion", "name": name})
        if not passed:
            matching = [item for item in failures if name.split("_")[0] in item.lower() or name.split("_")[1] in item.lower()]
            failure = ET.SubElement(case, "failure", {"message": matching[0] if matching else "required check did not pass"})
            failure.text = "\n".join(matching or [detail])
    ET.ElementTree(suite).write(junit_path, encoding="utf-8", xml_declaration=True)
    if failures:
        print("nightly companion checks failed: " + "; ".join(failures), file=sys.stderr)
        return 1
    print("nightly synthetic API and no-model analysis-worker checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
