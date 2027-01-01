"""Exercise two immutable service images with the current, trusted smoke harness."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import time

from scripts.production import gate, staging
from scripts.production.publication import decode, require, valid_hex
from scripts.release_ci_evidence import api, gh, pages, report_json

WORK = Path("target/qualification/live-archive-bench")
DRIVER = "scripts/live-archive-bench/local.py"
COMPONENTS = ("server", "analysis-worker")


def main_images(sha):
    """Manual environment probe uses the latest successful push build for this SHA."""
    url = f"{gate.ACTIONS}/workflows/ci.yml/runs?event=push&branch=main&head_sha={sha}&per_page=1"
    run = api(url)["workflow_runs"][0]
    require(run["conclusion"] == "success" and run["head_sha"] == sha and run["head_branch"] == "main"
            and run["event"] == "push" and run["repository"]["full_name"] == gate.REPO
            and run["path"] == ".github/workflows/ci.yml", "Missing trusted test image build")
    items = pages(f"{gate.ACTIONS}/runs/{run['id']}/artifacts", "artifacts")
    item, = [a for a in items if a["name"] == "proctoring-test-build-" + sha and not a["expired"]]
    require(item["workflow_run"]["head_sha"] == sha and item["workflow_run"]["id"] == run["id"]
            and 0 < item["size_in_bytes"] < 1_000_000, "Invalid test archive")
    archive = gh(f"{gate.ACTIONS}/artifacts/{item['id']}/zip")
    build = report_json(archive, "test-build.json", item["digest"])
    require(build["source_sha"] == sha and build["workflow_run_id"] == run["id"]
            and build["workflow_run_attempt"] == run["run_attempt"], "Stale test images")
    return {k: build["images"][k]["reference"] for k in COMPONENTS}


def run_smoke(sha, images, output, *, probe):
    require(valid_hex(sha, 40), "Missing service revision")
    require(not WORK.exists() and not output.exists(), "Need a clean, disposable checkout")
    for name in COMPONENTS:
        ref = images[name]
        prefix = f"ghcr.io/beloai/proctoring-{name}{'-test' if probe else ''}@sha256:"
        require(ref.startswith(prefix) and valid_hex(ref[len(prefix):]), "Unexpected service image")
    for name in COMPONENTS:
        ref = images[name]
        subprocess.run(["docker", "pull", "--platform", "linux/amd64", ref], check=True)
        revision = subprocess.check_output(["docker", "image", "inspect", ref, "--format",
            '{{index .Config.Labels "org.opencontainers.image.revision"}}'], text=True).strip()
        require(revision == sha, "Published service source mismatch")
        subprocess.run(["docker", "tag", ref, f"proctoring-ci/{name}:candidate"], check=True)
    subprocess.run([sys.executable, DRIVER, "build", "--runner-only"], check=True)
    started = int(time.time())
    subprocess.run([sys.executable, DRIVER], env=dict(os.environ, BENCH_RELEASE_SHA=sha), check=True)
    summary, = WORK.glob("smoke-*/total.json")
    totals = decode(summary.read_bytes())
    report, = WORK.glob("run-*/result.json")
    result = decode(report.read_bytes())
    require(totals["scope"] == "smoke" and totals["shards"] == 1 and result["errors"] == {}
            and all(totals[k] == result[k] == v for k, v in
                    dict(sha=sha, participants=4, viewers=1, seconds=90, objects=36).items()),
            "Unexpected smoke test scope")
    staging.validate(result, source_sha=sha, requested_at=started, completed_at=int(time.time()))
    output.write_bytes(gate.encode(result))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.probe:
        sha = os.environ["GITHUB_SHA"]
        images = main_images(sha)
    else:
        candidate = decode(os.environ["RESOLVED"])
        gate.validate_candidate(candidate)
        sha = candidate["server"]["source_sha"]
        images = candidate["server"]["images"]
    # Never forward a GitHub token to locally running test services.
    os.environ.pop("GH_TOKEN", None)
    run_smoke(sha, images, args.output, probe=args.probe)


if __name__ == "__main__":
    main()
