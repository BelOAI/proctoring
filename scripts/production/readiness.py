"""Read-only inventory of GitHub prerequisites. This can never issue an approval."""
import argparse
import json
import os
from pathlib import Path
import subprocess

from scripts.production import gate
from scripts.release_ci_evidence import api, pages

ROOT = f"repos/{gate.REPO}"
ERRORS = (KeyError, TypeError, ValueError, IndexError, OSError, subprocess.CalledProcessError)


def branch_ok(branch):
    checks = branch["protection"]["required_status_checks"]
    return (branch["protected"] is True and checks["enforcement_level"] == "everyone"
            and {"context": "proctoring-ci", "app_id": 15368} in checks["checks"])


def environment_ok(env):
    rules = env["protection_rules"]
    reviewed = any(r["type"] == "required_reviewers" and r.get("prevent_self_review") is True
                   and r.get("reviewers") for r in rules)
    if not reviewed or env.get("can_admins_bypass") is not False:
        return False
    policy = env["deployment_branch_policy"]
    if not isinstance(policy, dict):
        return False
    if policy.get("custom_branch_policies") is True:
        rules = api(f"{ROOT}/environments/{env['name']}/deployment-branch-policies")
        return (rules["total_count"] == 1 and len(rules["branch_policies"]) == 1
                and rules["branch_policies"][0].get("type") == "branch"
                and rules["branch_policies"][0]["name"] == "main")
    # For "protected branches only", ensure main is the only protected branch.
    protected = api(f"{ROOT}/branches?protected=true&per_page=2")
    return (policy.get("protected_branches") is True and len(protected) == 1
            and protected[0]["name"] == "main")


def controls(domains):
    checks = {"Lab enabled by owner": os.getenv("READY") == "true"}
    try:
        checks["Main check enforced for admins"] = branch_ok(api(f"{ROOT}/branches/main"))
    except ERRORS:
        checks["Main check enforced for admins"] = False
    names = ["qualification-" + d for d in domains] + ["production-approval"]
    try:
        existing = {e["name"] for e in pages(f"{ROOT}/environments", "environments")}
    except ERRORS:
        existing = set()
    for name in names:
        try:
            checks[name] = name in existing and environment_ok(api(f"{ROOT}/environments/{name}"))
        except ERRORS:
            checks[name] = False
    return checks


def inventory():
    checks = controls(gate.DOMAINS)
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
    parser.add_argument("--require-controls", action="store_true")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    gate.require(os.environ["GITHUB_REPOSITORY"] == gate.REPO, "Unexpected repository")
    if args.require_controls:
        requested = json.loads(os.environ["DOMAINS"])
        gate.require(requested in [list(gate.DOMAINS), [d for d in gate.DOMAINS if d != "models"]],
                     "Unexpected lab scope")
        checks = controls(requested)
    else:
        checks, records = inventory()
        if records and os.getenv("GITHUB_OUTPUT"):
            with open(os.environ["GITHUB_OUTPUT"], "a") as out:
                print("records=" + gate.encode(records).decode(), file=out)
    report = dict(repository=gate.REPO, source_sha=os.environ["GITHUB_SHA"],
                  workflow_run=os.environ["GITHUB_RUN_ID"], checks=checks,
                  grants_approval=False)
    if args.output:
        args.output.write_bytes(gate.encode(report))
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
        print("### Production prerequisites\n\n| Control | Status |\n|---|---|", file=out)
        for name, ok in checks.items():
            print(f"| {name} | {'Verified' if ok else 'Missing or unverified'} |", file=out)
        print("\nInventory only. A signed approval and candidate-specific lab evidence are required. "
              "Model checks apply only to enabled models. A full publication can also supply the server. "
              "Secrets and private endpoints are never read by the inventory.", file=out)
    if args.require_controls and not all(checks.values()):
        raise SystemExit("Missing protected controls. See the job summary.")


if __name__ == "__main__":
    main()
