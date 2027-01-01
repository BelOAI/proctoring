"""Verify the latest Actions evidence for a candidate before any public write."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import zipfile

# Resolve our own tests directory both from CI and under unittest discovery.
sys.path.insert(0, str(Path(__file__).resolve().parent / "tests"))
from virtual_source_qualification import validate_client_report

PLATFORMS = {"ubuntu-22.04": "X64", "windows-2025": "X64",
             "macos-15": "ARM64", "macos-15-intel": "X64"}
CHECKS = {
    "recovery-qualification": "Recover active uploads, worker and backups",
    "dependency-qualification": "Audit packages, models and candidate images",
}
SERVER_JOBS = {
    "Rehearse FRA1 rollout offline",
    "rust", "platform-entitlements", "chart", "Audit Rust dependencies",
    "fmp4-linux-e2e / candidate-images", "fmp4-linux-e2e / fmp4-linux-e2e",
    "fmp4-linux-e2e / chart-k8s-smoke / Install chart with PostgreSQL and S3Mock",
    "fmp4-linux-e2e / progressive-upload",
    "Upgrade from v0.1.7 and restore receipts with the previous runtime",
} | {f"fmp4-linux-e2e / {key} / {name}" for key, name in CHECKS.items()}
COMMON = SERVER_JOBS | {
    "livekit-compatibility / Verify LiveKit timestamp compatibility",
    "proctoring-ci",
    "desktop-smoke / ubuntu-22.04 installed app cold start",
    "desktop-smoke / ubuntu-24.04 installed app cold start",
    "Resume offline transfer after a cold boot",
    "native-model-fixtures / Synthetic gaze, speech overlap and OCR",
    "updater-qualification / Verify synthetic updates with the desktop Tauri plugin",
    "windows-package-smoke / Test NSIS and portable ZIP as a standard Windows user",
    "Verify installer artifact inventory and checksums",
}
EXTENDED = {
    "extended-qualification / Virtual-source 5-minute run (Linux x64)",
    "extended-qualification / native-virtual-client / Five-minute virtual capture (Windows x64)",
    "extended-qualification / native-virtual-client / Five-minute virtual capture (macOS ARM64)",
    "extended-qualification / Disposable API load and no-model worker check",
    "extended-qualification / live-view-e2e / live-view-linux-e2e",
}


def gh(path):
    return subprocess.check_output(["gh", "api", path])


def api(path):
    return json.loads(gh(path))


def pages(path, key):
    page = 1
    while True:
        sep = "&" if "?" in path else "?"
        rows = api(f"{path}{sep}per_page=100&page={page}")[key]
        yield from rows
        if len(rows) < 100:
            return
        page += 1


def require(value, message):
    if not value:
        raise ValueError(message)


def required_jobs(profile):
    if profile == "server":
        return SERVER_JOBS
    prefix = "extended-qualification / " if profile == "extended" else ""
    extra = EXTENDED if prefix else {"Publish checked test images"}
    return COMMON | extra | {
        f"{prefix}installed-tauri-e2e / Installed app E2E ({runner}, {profile})"
        for runner in PLATFORMS
    }


def check_jobs(jobs, required, attempt):
    passed = {j["name"] for j in jobs
              if j["conclusion"] == "success" and j["run_attempt"] == attempt}
    missing = sorted(required - passed)
    require(not missing, f"Missing, skipped or stale jobs in attempt {attempt}: {missing}")


def report_json(archive, filename, digest):
    require("sha256:" + hashlib.sha256(archive).hexdigest() == digest, "Archive digest mismatch")
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        matches = [f for f in z.infolist() if PurePosixPath(f.filename).name == filename]
        require(len(matches) == 1 and matches[0].file_size < 8_000_000, f"Invalid {filename}")
        return json.loads(z.read(matches[0]))


def check_installed(report, runner, profile, repo, sha, run_id, attempt):
    duration, interval = {"short": (30, 5), "extended": (300, 30)}[profile]
    expected = {"repository": repo, "source_sha": sha, "runner": runner,
                "architecture": PLATFORMS[runner], "profile": profile, "run_id": run_id,
                "run_attempt": attempt, "duration_seconds": duration,
                "segment_interval_seconds": interval, "status": "passed"}
    for key, value in expected.items():
        require(report.get(key) == value, f"{runner}: unexpected {key}")
    errors = validate_client_report(report, duration, interval, sha, runner == "ubuntu-22.04")
    require(not errors, f"Invalid {runner} report: {errors[:3]}")
    require(len({src["source_id"] for src in report["source_records"]}) == 7
            and len(report["segments"]) == len(report["receipts"]) == 7 * (duration // interval)
            and len(report["failure_scenarios"]) == 9, f"Incomplete coverage on {runner}")


def check_run(repo, sha, run, profile):
    run_id, attempt = run["id"], run["run_attempt"]
    root = f"repos/{repo}/actions"
    path = f"{root}/runs/{run_id}"
    jobs = pages(f"{path}/attempts/{attempt}/jobs", "jobs")
    check_jobs(jobs, required_jobs(profile), attempt)
    artifacts = list(pages(f"{path}/artifacts", "artifacts"))
    verified = {}

    def read(name, filename):
        matches = [a for a in artifacts if a["name"] == name and not a["expired"]]
        require(len(matches) == 1, f"Missing or ambiguous {name}")
        item = matches[0]
        require(item["workflow_run"]["head_sha"] == sha and item["workflow_run"]["id"] == run_id
                and item["size_in_bytes"] <= 32_000_000, f"Invalid archive {name}")
        archive = gh(f"{root}/artifacts/{item['id']}/zip")
        report = report_json(archive, filename, item["digest"])
        verified[name] = {"id": item["id"], "digest": item["digest"]}
        return report

    for key in (*CHECKS, "rustsec"):
        r = read(f"{key}-{run_id}-{attempt}", "report.json")
        require(r["source_sha"] == sha and str(r["run_id"]) == str(run_id)
                and str(r["run_attempt"]) == str(attempt) and r["result"] == "pass",
                f"Invalid {key} evidence")
        if key == "rustsec":
            require(len(r["lockfiles"]) == 6 and all(not v["failures"] for v in r["lockfiles"].values())
                    and r["patched_upstreams"]["failures"] == [],
                    "Incomplete RustSec coverage")
        elif key == "recovery-qualification":
            require(r["sessions"] == 2 and r["objects"] == 4 and r["missing_object_rejected"] is True,
                    "Incomplete failover exercise")
        else:
            require(set(r["images"]) == {"server", "analysis-worker", "platform-entitlements"}
                    and all(v > 0 for v in r["python_packages"].values()), "Incomplete dependency audit")
    for variant in ("progressive", "disrupted"):
        r = read(f"progressive-upload-{run_id}-{attempt}", f"{variant}-report.json")
        require(r["artifact_version"] == sha and r["result"] == "pass" and not r["failures"]
                and r["object_count"] == r["playback_decoded"] == 30 and r["remaining_uploads"] == 0,
                "Incomplete upload or playback")
        if variant == "disrupted":
            d = r["disruption"]
            require(d["queued_offline"] == d["recovered_before_stop"] == 6 and d["failed_registrations"] == 3,
                    "Offline transfers were not exercised")
    if profile != "server":
        reboot = read(f"managed-reboot-{run_id}-{attempt}", "report.json")
        require(reboot["source_sha"] == sha and reboot["result"] == "pass"
                and reboot["accounts"] == reboot["verified_objects"] == 2 and reboot["pending_media"] == 0
                and all(reboot[k] is True for k in ("prelogin_start_denied", "cross_account_denied",
                                                     "expired_login_rejected", "login_renewed")),
                "Missing account or cold boot verification")
        updater = read(f"updater-lifecycle-linux-x64-{run_id}-{attempt}", "updater-lifecycle.json")
        require(updater["source_sha"] == sha and updater["scope"] == "disposable-headless-desktop-elf"
                and {row["case"] for row in updater["cases"]} >= {
                    "invalid-feed", "truncated-download", "foreign-key", "substituted-version", "upgrade",
                    "downgrade", "broken-install", "forward-recovery"}, "Missing update or rollback evidence")
        for runner in PLATFORMS:
            name = f"installed-tauri-e2e-{runner}-{profile}-{run_id}-{attempt}"
            check_installed(read(name, "installed-tauri-e2e.json"), runner, profile,
                            repo, sha, run_id, attempt)
    return {"run": run_id, "attempt": attempt, "artifacts": verified}


def resolve(repo, sha, profile):
    event = "workflow_dispatch" if profile == "extended" else "push"
    path = f"repos/{repo}/actions/workflows/ci.yml/runs?branch=main&head_sha={sha}&event={event}"
    # Do not fall back to an older green run after a failure or an incomplete retry.
    for run in pages(path, "workflow_runs"):
        require(run["head_sha"] == sha and run["head_branch"] == "main"
                and run["event"] == event and run["path"] == ".github/workflows/ci.yml"
                and run["repository"]["full_name"] == repo, "Unexpected CI source")
        if profile == "extended":
            jobs = pages(f"repos/{repo}/actions/runs/{run['id']}/jobs?filter=latest", "jobs")
            if not any(j["name"].startswith("extended-qualification / ") for j in jobs):
                continue
        require(run["status"] == "completed" and (run["conclusion"] == "success"
                or (profile == "server" and run["conclusion"] == "failure")),
                f"{profile} run failed or incomplete: {run['html_url']}")
        return run["html_url"], check_run(repo, sha, run, profile)
    raise ValueError(f"No {profile} CI on main for {sha}")


def server_scope(paths, values_diff):
    """Allow only isolated operations changes. Unknown or mixed changes use full CI."""
    safe = {"deploy/chart/templates/pdb.yaml", "deploy/chart/templates/service-monitor.yaml"}
    for path in paths:
        if path in safe or path.startswith("docs/operate/") and path.endswith(".md"):
            continue
        if path == "deploy/chart/values.yaml":
            # Only literal resource limits and requests. No arbitrary YAML or templates.
            if values_diff and all(re.fullmatch(
                r'[+-] +(?:limits|requests): \{ (?:cpu|memory|ephemeral-storage): "?[0-9.]+[a-zA-Z]*"?'
                r'(?:, (?:cpu|memory|ephemeral-storage): "?[0-9.]+[a-zA-Z]*"?)* \}', line
            ) for line in values_diff):
                continue
        return "full"
    return "server" if paths else "full"


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip("\n")


def server_changes(repo, sha):
    url = f"repos/{repo}/actions/workflows/server-release.yml/runs?branch=main&event=workflow_dispatch&status=success"
    previous = next(pages(url, "workflow_runs"), None)
    fallback = {"scope": "full", "reason": "No verified server release baseline"}
    if not previous:
        return fallback
    baseline = previous["head_sha"]
    if not re.fullmatch(r"[a-f0-9]{40}", baseline):
        return fallback
    jobs = pages(f"repos/{repo}/actions/runs/{previous['id']}/jobs?filter=latest", "jobs")
    if not any(j["name"] == "Publish and verify the tested OCI release"
               and j["conclusion"] == "success" for j in jobs):
        return fallback
    if subprocess.call(["git", "merge-base", "--is-ancestor", baseline, sha]):
        return fallback
    paths = git("diff", "--no-renames", "--name-only", "-z", baseline, sha).split("\0")[:-1]
    diff = git("diff", "-U0", baseline, sha, "--", "deploy/chart/values.yaml")
    changes = [line for line in diff.splitlines() if line.startswith(("+", "-"))
               and not line.startswith(("+++ b/", "--- a/"))]
    scope = server_scope(paths, changes)
    return {"baseline": baseline, "scope": scope, "changed": paths,
            "reason": "Isolated operations changes" if scope == "server" else "Client impact possible"}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--server", action="store_true")
    parser.add_argument("--installed", type=Path)
    parser.add_argument("--profile", choices=("short", "extended"))
    args = parser.parse_args()
    repo = os.environ["GITHUB_REPOSITORY"]
    sha = os.environ["GITHUB_SHA"]
    if args.installed:
        run_id = int(os.environ["GITHUB_RUN_ID"])
        attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
        for runner in PLATFORMS:
            name = f"installed-tauri-e2e-{runner}-{args.profile}-{run_id}-{attempt}"
            path, = (args.installed / name).rglob("installed-tauri-e2e.json")
            check_installed(json.loads(path.read_bytes()), runner, args.profile, repo, sha, run_id, attempt)
            print(f"Verified {runner} on {sha} at {run_id}/{attempt}")
        return
    require(repo == "BelOAI/proctoring" and re.fullmatch(r"[a-f0-9]{40}", sha), "Bad candidate")
    comparison = api(f"repos/{repo}/compare/{sha}...main")
    require(comparison["status"] in {"ahead", "identical"}, f"{sha} is not on main")
    route = server_changes(repo, sha) if args.server else {"scope": "full"}
    evidence = {"source_sha": sha, "routing": route, "verified": {}}
    profiles = ["server"] if route["scope"] == "server" else ["short", "extended"]
    for profile in profiles:
        url, evidence["verified"][profile] = resolve(repo, sha, profile)
        evidence["extended_ci" if profile == "extended" else "main_ci"] = url
    json.dump(evidence, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
