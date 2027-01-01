"""Keep actionable RustSec failures separate from tracked maintenance advisories."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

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


def upstream_lock(root):
    """Also audit the original registry identities of patched path dependencies."""
    expected = {"livekit", "livekit-data-stream", "pbjson-types"}
    vendor = root / "desktop/native/vendor/realtime"
    upstream = json.loads((vendor / "upstream.json").read_bytes())
    if set(upstream) != expected:
        raise ValueError("Unexpected LiveKit patches")
    for name, pin in upstream.items():
        manifest = tomllib.loads((vendor / name / "Cargo.toml").read_text())["package"]
        if (manifest["name"], manifest["version"]) != (name, pin["version"]):
            raise ValueError("Mismatched patch identity")
    for lock in LOCKS[-2:]:
        packages = tomllib.loads((root / lock).read_text())["package"]
        for name, pin in upstream.items():
            if [p["version"] for p in packages if p["name"] == name and "source" not in p] != [pin["version"]]:
                raise ValueError(f"Patch missing from {lock}")
    return "version = 4\n" + "".join(
        f'\n[[package]]\nname = "{name}"\nversion = "{pin["version"]}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
        f'checksum = "{pin["checksum"]}"\n' for name, pin in sorted(upstream.items()))


def audit(lock, report):
    try:
        run = subprocess.run(["cargo", "audit", "--json", "--file", str(lock)], stdout=subprocess.PIPE)
        report.write_bytes(run.stdout)
        entry = summarize(json.loads(run.stdout))
        if run.returncode and not entry["failures"]:
            entry["failures"].append(f"auditor exit {run.returncode}")
        return entry
    except (OSError, ValueError, KeyError, TypeError) as exc:
        return {"failures": [f"incomplete scan ({type(exc).__name__})"], "maintenance": []}


def main(output):
    output.mkdir(parents=True, exist_ok=True)
    results = {}
    for lock in LOCKS:
        entry = audit(lock, output / (lock.replace("/", "-") + ".json"))
        results[lock] = entry
        print(lock, json.dumps(entry), flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        lock = Path(tmp) / "Cargo.lock"
        lock.write_text(upstream_lock(Path(__file__).resolve().parents[1]))
        patched = audit(lock, output / "patched-upstreams.json")
    print("Patched upstream packages", json.dumps(patched), flush=True)
    entries = [*results.values(), patched]
    failed = any(row["failures"] for row in entries)
    report = dict(source_sha=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"],
                  run_attempt=os.environ["GITHUB_RUN_ATTEMPT"], result="fail" if failed else "pass",
                  lockfiles=results, patched_upstreams=patched)
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if os.getenv("GITHUB_STEP_SUMMARY"):
        maintenance = sorted({warning for row in entries for warning in row["maintenance"]})
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            print("### RustSec audit\n", file=out)
            print(f"{len(results)} lockfiles and patched upstream releases checked. "
                  f"{len(maintenance)} distinct maintenance warnings.\n",
                  file=out)
            for warning in maintenance:
                print(f"- `{warning}`", file=out)
            if failed:
                print("\nBlocking findings or incomplete coverage. See the audit artifact.", file=out)
    if failed:
        raise SystemExit("RustSec detected vulnerabilities, withdrawn or unsound dependencies, or an incomplete scan")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
