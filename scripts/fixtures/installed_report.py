"""Bind the validated installed-client report to the actual Actions job."""
import json
import os
from pathlib import Path
import sys


def main(runner, profile):
    path = Path(os.environ["PROCTORING_E2E_REPORT"])
    report = json.loads(path.read_bytes())
    expected = {
        "macos-15-intel": ("macOS", "X64"),
        "macos-15": ("macOS", "ARM64"),
        "windows-2025": ("Windows", "X64"),
        "ubuntu-22.04": ("Linux", "X64"),
    }
    if expected[runner] != (os.environ["RUNNER_OS"], os.environ["RUNNER_ARCH"]):
        raise ValueError("Installed runner does not match requested platform")
    if report["source_sha"] != os.environ["GITHUB_SHA"] or report["status"] != "passed":
        raise ValueError("Invalid installed-app revision or result")
    server = "compose_postgresql_s3mock" if runner == "ubuntu-22.04" else "in_process_api_fixture"
    if report["server_environment"] != server:
        raise ValueError("Unexpected API environment")
    duration, cadence = {"short": (30, 5), "extended": (300, 30)}[profile]
    if (report["duration_seconds"], report["segment_interval_seconds"]) != (duration, cadence):
        raise ValueError("Wrong capture profile")
    sources = {source["source_id"] for source in report["source_records"]}
    if len(sources) != 7 or len(report["failure_scenarios"]) != 9:
        raise ValueError("Incomplete capture or recovery coverage")
    count = duration // cadence
    if len(report["receipts"]) != 7 * count or len(report["segments"]) != 7 * count:
        raise ValueError("Incomplete segment or receipt count")
    for source in sources:
        indices = {s["segment_index"] for s in report["segments"] if s["source_id"] == source}
        if indices != set(range(count)):
            raise ValueError("Missing contiguous capture windows for a source")
    report.update(
        runner=runner, architecture=os.environ["RUNNER_ARCH"], profile=profile,
        repository=os.environ["GITHUB_REPOSITORY"], run_id=int(os.environ["GITHUB_RUN_ID"]),
        run_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]),
    )
    path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main(*sys.argv[1:])
