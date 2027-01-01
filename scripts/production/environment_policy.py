"""Read-only checks for unattended qualification on the protected main branch."""
from scripts.production import gate

ROOT = f"repos/{gate.REPO}"
READINESS = ".github/workflows/production-readiness.yml"
CHECK = "proctoring-ci"


def workflow_ok(env, mode, checkout):
    workflow = gate.WORKFLOW if mode == "qualification" else READINESS
    events = ("workflow_dispatch", "workflow_run", "schedule") if mode == "inventory" else ("workflow_dispatch",)
    if mode == "probe":
        events = ("workflow_dispatch", "workflow_run")
    return (mode in ("qualification", "probe", "inventory")
            and env.get("GITHUB_REPOSITORY") == gate.REPO
            and env.get("GITHUB_EVENT_NAME") in events
            and env.get("GITHUB_REF") == "refs/heads/main"
            and env.get("GITHUB_REF_PROTECTED", "").lower() == "true"
            and env.get("GITHUB_WORKFLOW_REF") == f"{gate.REPO}/{workflow}@refs/heads/main"
            and bool(gate.valid_hex(checkout, 40))
            and env.get("GITHUB_SHA") == env.get("GITHUB_WORKFLOW_SHA") == checkout)


def branch_ok(branch, sha):
    if not (gate.valid_hex(sha, 40) and isinstance(branch, dict) and branch.get("name") == "main"
            and branch.get("protected") is True and branch.get("commit", {}).get("sha") == sha):
        return False
    protection = branch["protection"]
    checks = protection["required_status_checks"]
    required = [item for item in checks["checks"] if item["context"] == CHECK]
    return (protection.get("enabled") is True and checks.get("enforcement_level") == "everyone"
            and len(required) == 1 and required[0].get("app_id") == 15368)


def environment_ok(name, env, api):
    # Only an explicit main branch rule. A wildcard, tag, future protected
    # branch, manual gate or deployment-protection app must not qualify.
    if not (isinstance(env, dict) and env.get("name") == name and env.get("can_admins_bypass") is False):
        return False
    rules = env.get("protection_rules")
    policy = env.get("deployment_branch_policy")
    if not (isinstance(rules, list) and len(rules) == 1 and rules[0]["type"] == "branch_policy"
            and isinstance(policy, dict) and policy.get("custom_branch_policies") is True
            and policy.get("protected_branches") is False):
        return False
    path = f"{ROOT}/environments/{name}"
    branches = api(path + "/deployment-branch-policies")
    selected = branches["branch_policies"]
    if not (type(branches["total_count"]) is int and branches["total_count"] == 1
            and len(selected) == 1 and selected[0].get("type") == "branch"
            and selected[0].get("name") == "main"):
        return False
    apps = api(path + "/deployment_protection_rules")
    return (type(apps["total_count"]) is int and apps["total_count"] == 0
            and apps["custom_deployment_protection_rules"] == [])


def push_ci(sha, api, pages, metadata):
    """Require the latest push attempt. Never fall back to an older green run."""
    if not gate.valid_hex(sha, 40):
        return False
    path = f"{ROOT}/actions/workflows/ci.yml/runs?branch=main&head_sha={sha}&event=push&per_page=1"
    rows = api(path)["workflow_runs"]
    if len(rows) != 1:
        return False
    run = rows[0]
    if not (run["repository"]["full_name"] == run["head_repository"]["full_name"] == gate.REPO
            and run["head_sha"] == sha and run["head_branch"] == "main" and run["event"] == "push"
            and run["path"] == ".github/workflows/ci.yml" and gate.positive_id(run["id"])
            and gate.positive_id(run["run_attempt"])):
        return False
    run_id, attempt = run["id"], run["run_attempt"]
    metadata.update(run_id=run_id, attempt=attempt, status=run["status"], conclusion=run["conclusion"])
    if run["status"] != "completed" or run["conclusion"] != "success":
        return False
    path = f"{ROOT}/actions/runs/{run_id}/attempts/{attempt}/jobs"
    jobs = [j for j in pages(path, "jobs") if j["name"] == CHECK]
    if len(jobs) != 1:
        return False
    job = jobs[0]
    return (job["head_sha"] == sha and job["head_branch"] == "main" and job["run_id"] == run_id
            and job["run_attempt"] == attempt and job["status"] == "completed"
            and job["conclusion"] == "success")
