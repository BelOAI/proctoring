"""Keep actionable RustSec failures separate from tracked maintenance advisories."""
import json
import os
from pathlib import Path
import subprocess
import sys

LOCKS = (
    "Cargo.lock", "services/platform-entitlements/Cargo.lock",
    "desktop/native/linux/Cargo.lock", "desktop/native/windows/Cargo.lock",
    "desktop/src-tauri/Cargo.lock", "tools/live-view-qualifier/Cargo.lock",
)


def summarize(report):
    if report["database"]["advisory-count"] < 1 or report["lockfile"]["dependency-count"] < 1:
        raise ValueError("empty database or lockfile scan")
    vulnerabilities = report["vulnerabilities"]
    if vulnerabilities["count"] != len(vulnerabilities["list"]) or bool(vulnerabilities["list"]) != vulnerabilities["found"]:
        raise ValueError("incomplete vulnerability data")
    failures = [v["advisory"]["id"] for v in vulnerabilities["list"]]
    maintenance = []
    for kind, warnings in report["warnings"].items():
        for warning in warnings:
            package = warning["package"]
            advisory = (warning.get("advisory") or {}).get("id", kind)
            item = f"{package['name']} {package['version']} ({advisory})"
            if kind in {"unmaintained", "notice"} and not warning.get("denied"):
                maintenance.append(item)
            else:
                failures.append(item)
    return {"failures": failures, "maintenance": maintenance}


def main(output):
    output.mkdir(parents=True, exist_ok=True)
    results = {}
    for lock in LOCKS:
        try:
            run = subprocess.run(["cargo", "audit", "--json", "--file", lock], stdout=subprocess.PIPE)
            (output / (lock.replace("/", "-") + ".json")).write_bytes(run.stdout)
            entry = summarize(json.loads(run.stdout))
            if run.returncode and not entry["failures"]:
                entry["failures"].append(f"auditor exit {run.returncode}")
        except (OSError, ValueError, KeyError, TypeError) as exc:
            entry = {"failures": [f"incomplete scan ({type(exc).__name__})"], "maintenance": []}
        results[lock] = entry
        print(lock, json.dumps(entry), flush=True)
    failed = any(row["failures"] for row in results.values())
    report = dict(source_sha=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"],
                  run_attempt=os.environ["GITHUB_RUN_ATTEMPT"], result="fail" if failed else "pass",
                  lockfiles=results)
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if os.getenv("GITHUB_STEP_SUMMARY"):
        maintenance = sorted({warning for row in results.values() for warning in row["maintenance"]})
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            print("### RustSec audit\n", file=out)
            print(f"{len(results)} lockfiles checked. {len(maintenance)} distinct maintenance warnings.\n",
                  file=out)
            for warning in maintenance:
                print(f"- `{warning}`", file=out)
            if failed:
                print("\nBlocking findings or incomplete coverage. See the audit artifact.", file=out)
    if failed:
        raise SystemExit("RustSec detected vulnerabilities, withdrawn or unsound dependencies, or an incomplete scan")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
