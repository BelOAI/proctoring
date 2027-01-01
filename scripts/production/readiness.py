"""Read-only inventory of GitHub prerequisites. This can never issue an approval."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import zipfile

from scripts.production import environment_policy as policy, gate
from scripts.release_ci_evidence import api, git, pages

ROOT = policy.ROOT
ERRORS = (KeyError, TypeError, ValueError, IndexError, AttributeError, OSError,
          subprocess.CalledProcessError, zipfile.BadZipFile)


def verified(check, *args):
    try:
        return check(*args) is True
    except ERRORS:
        return False


def controls(domains, mode="qualification", ci=None):
    sha = os.getenv("GITHUB_SHA")
    checks = {"GitHub API credential present": bool(os.getenv("GH_TOKEN", "").strip())}
    if mode != "probe":
        checks["Lab enabled by owner"] = os.getenv("READY") == "true"
    checks["Trusted workflow and checkout"] = verified(
        lambda: policy.workflow_ok(os.environ, mode, git("rev-parse", "HEAD")))
    names = ["qualification-" + d for d in domains] + ["production-approval"]
    try:
        existing = {e["name"] for e in pages(f"{ROOT}/environments", "environments")}
    except ERRORS:
        existing = set()
    for name in names:
        checks[name] = name in existing and verified(
            lambda: policy.environment_ok(name, api(f"{ROOT}/environments/{name}"), api))
    if ci is None:
        ci = {}
    ci["verified"] = verified(policy.push_ci, sha, api, pages, ci)
    checks["Latest main push CI passed on the exact workflow revision"] = ci["verified"]
    # Read the branch last, including on the final check just before signing.
    checks["Current main revision and CI enforced for admins"] = verified(
        lambda: policy.branch_ok(api(f"{ROOT}/branches/main"), sha))
    return checks


def inventory(ci=None):
    checks = controls(gate.DOMAINS, "inventory", ci)
    publications = {}
    # An old successful publication may predate the immutable publication record.
    for workflow in ("release", "server-release"):
        label = f"Latest {workflow} publication record"
        try:
            path = f"{ROOT}/actions/workflows/{workflow}.yml/runs?status=success&per_page=1"
            run = api(path)["workflow_runs"][0]
            record = gate.publication(run["id"])
            checks[label] = bool(record["images"]) and (workflow != "release" or bool(record["repack"]))
            if checks[label]:
                publications[workflow] = (run["created_at"], record)
        except ERRORS:
            checks[label] = False
    records = {}
    if publications:
        records["server"] = max(publications.values(), key=lambda row: row[0])[1]
        if "release" in publications:
            records["desktop"] = publications["release"][1]
    return checks, records


def main():
    parser = argparse.ArgumentParser()
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--require-controls", action="store_true")
    modes.add_argument("--probe", action="store_true", help="Check all environments without enabling labs")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    gate.require(os.environ["GITHUB_REPOSITORY"] == gate.REPO, "Unexpected repository")
    ci = {}
    mode = "probe" if args.probe else "qualification" if args.require_controls else "inventory"
    if mode != "inventory":
        requested = json.loads(os.environ["DOMAINS"])
        gate.require(requested == list(gate.DOMAINS) or
                     (args.require_controls and requested == [d for d in gate.DOMAINS if d != "models"]),
                     "Unexpected lab scope")
        checks = controls(requested, mode, ci)
    else:
        checks, records = inventory(ci)
        if records and os.getenv("GITHUB_OUTPUT"):
            with open(os.environ["GITHUB_OUTPUT"], "a") as out:
                print("records=" + gate.encode(records).decode(), file=out)
    report = dict(repository=gate.REPO, source_sha=os.environ["GITHUB_SHA"],
                  workflow_run=os.environ["GITHUB_RUN_ID"], checks=checks,
                  mode=mode, push_ci=ci, lab_credentials_inspected=False, grants_approval=False)
    if args.output:
        args.output.write_bytes(gate.encode(report))
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
        print("### Production prerequisites\n\n| Control | Status |\n|---|---|", file=out)
        for name, ok in checks.items():
            print(f"| {name} | {'Verified' if ok else 'Missing or unverified'} |", file=out)
        if "run_id" in ci:
            url = f"https://github.com/{gate.REPO}/actions/runs/{ci['run_id']}/attempts/{ci['attempt']}"
            print(f"\n[Main push CI, attempt {ci['attempt']}]({url})", file=out)
        if args.probe:
            print("\nThis probe excludes lab enablement and does not request measurements.", file=out)
        print("\nThese checks grant no approval. A signed approval and candidate-specific lab evidence are required. "
              "Model checks apply only to enabled models. A full publication can also supply the server. "
              "Lab credentials, private endpoints and signing keys are not inspected.", file=out)
    if mode != "inventory" and not all(checks.values()):
        raise SystemExit("Missing protected controls. See the job summary.")


if __name__ == "__main__":
    main()
