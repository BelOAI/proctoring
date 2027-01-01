#!/usr/bin/env python3
"""Resolve successful GitHub Actions evidence for the exact release commit."""

import json
import os
import subprocess
import sys


def api(path):
    result = subprocess.run(["gh", "api", path], check=True, capture_output=True, text=True)
    return json.loads(result.stdout)


def main():
    repository = os.environ["GITHUB_REPOSITORY"]
    sha = os.environ["GITHUB_SHA"]
    root = f"repos/{repository}"
    comparison = api(f"{root}/compare/{sha}...main")
    if comparison["status"] not in {"ahead", "identical"}:
        raise SystemExit(f"{sha} is not a commit on main")

    def successful_run(workflow, event, required_jobs):
        query = f"branch=main&head_sha={sha}&status=success&event={event}&per_page=100"
        runs = api(f"{root}/actions/workflows/{workflow}/runs?{query}")["workflow_runs"]
        for run in runs:
            jobs = api(f"{root}/actions/runs/{run['id']}/jobs?filter=latest&per_page=100")["jobs"]
            successes = {job["name"] for job in jobs if job["conclusion"] == "success"}
            if required_jobs <= successes:
                return run["html_url"]
        raise SystemExit(
            f"No successful {workflow} ({event}) for main at {sha} "
            f"with required jobs {sorted(required_jobs)}"
        )

    evidence = {
        "source_sha": sha,
        "main_ci": successful_run("ci.yml", "push", {
            "proctoring-ci",
            "Publish checked test images",
            "desktop-smoke / ubuntu-22.04 installed app cold start",
            "desktop-smoke / ubuntu-24.04 installed app cold start",
            "Resume offline transfer after a cold boot",
            "fmp4-linux-e2e / progressive-upload",
            "native-model-fixtures / Synthetic gaze, speech overlap and OCR",
            "updater-qualification / Verify synthetic updates with the desktop Tauri plugin",
            "windows-package-smoke / Test NSIS and portable ZIP as a standard Windows user",
        }),
        "extended_ci": successful_run("ci.yml", "workflow_dispatch", {
            "proctoring-ci",
            "extended-qualification / Virtual-source 5-minute run (Linux x64)",
            "extended-qualification / native-virtual-client / Five-minute virtual capture (Windows x64)",
            "extended-qualification / native-virtual-client / Five-minute virtual capture (macOS ARM64)",
            "desktop-smoke / ubuntu-22.04 installed app cold start",
            "desktop-smoke / ubuntu-24.04 installed app cold start",
            "extended-qualification / Disposable API load and no-model worker check",
            "extended-qualification / live-view-e2e / live-view-linux-e2e",
            "extended-qualification / installed-tauri-e2e / Installed app E2E (ubuntu-22.04, extended)",
        }),
    }
    if os.environ["GITHUB_REF_NAME"] == "v0.1.0":
        evidence["public_npm"] = successful_run(
            "npm-bootstrap.yml", "workflow_dispatch", {"publish"}
        )
        evidence["public_oci"] = successful_run(
            "oci-bootstrap.yml", "workflow_dispatch", {"publish-and-verify"}
        )
    json.dump(evidence, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
