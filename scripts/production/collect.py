"""Resume a successful protected start without granting approval or reading lab credentials."""
import os
from pathlib import Path
import subprocess

from scripts.production import gate
from scripts.production.publication import require, decode
from scripts.release_ci_evidence import pages


def collection_inputs(event, sha):
    source = event["workflow_run"]
    require(event["action"] == "completed" and event["repository"]["full_name"] == gate.REPO
            and source["head_repository"]["full_name"] == gate.REPO
            and source["head_branch"] == "main" and source["head_sha"] == sha
            and source["event"] == "workflow_dispatch" and source["conclusion"] == "success"
            and source["path"] == gate.WORKFLOW and source["display_title"].startswith("start qualification by @"),
            "Unexpected qualification trigger")
    run = gate.completed_run(source["id"])
    require(run["run_attempt"] == source["run_attempt"] and run["head_sha"] == sha
            and run["path"] == gate.WORKFLOW, "Stale start")
    request = f"{run['id']}-{run['run_attempt']}"
    artifacts = pages(f"{gate.ACTIONS}/runs/{run['id']}/artifacts", "artifacts")
    spec = gate.artifact(run, artifacts, "candidate-" + request, "candidate.json")
    candidate = gate.resolve(spec)
    gate.request_origin(candidate, request)
    return dict(operation="collect", candidate=gate.encode(spec).decode(), request=request, wait_minutes="270")


def main():
    require(os.environ["GITHUB_EVENT_NAME"] == "workflow_run" and os.environ["GITHUB_RUN_ATTEMPT"] == "1"
            and os.environ["GITHUB_REPOSITORY"] == gate.REPO and os.environ["GITHUB_REF"] == "refs/heads/main",
            "Only the first trusted invocation can dispatch")
    inputs = collection_inputs(decode(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes()), os.environ["GITHUB_SHA"])
    subprocess.run(["gh", "api", "--method", "POST", f"{gate.ACTIONS}/workflows/production-qualification.yml/dispatches",
                    "--input", "-"], input=gate.encode(dict(ref="main", inputs=inputs)), check=True)


if __name__ == "__main__":
    main()
