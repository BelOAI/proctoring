"""Verify that rollouts require enforced controls and current distribution bytes."""
import json
import os
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from scripts.production import environment_policy as policy, gate, published, readiness
from test_production_gate import sample


SHA = "a" * 40
OTHER = "b" * 40
LAB = "qualification-pilot"
BRANCHES = {"total_count": 1, "branch_policies": [{"type": "branch", "name": "main"}]}
APPS = {"total_count": 0, "custom_deployment_protection_rules": []}


def check():
    checks = dict(enforcement_level="everyone", checks=[dict(context="proctoring-ci", app_id=15368)])
    return dict(name="main", protected=True, commit=dict(sha=SHA),
                protection=dict(enabled=True, required_status_checks=checks))


def lab(name=LAB):
    return dict(name=name, can_admins_bypass=False,
                deployment_branch_policy=dict(custom_branch_policies=True, protected_branches=False),
                protection_rules=[dict(type="branch_policy")])


def workflow(path=gate.WORKFLOW):
    return dict(GITHUB_REPOSITORY=gate.REPO, GITHUB_EVENT_NAME="workflow_dispatch",
                GITHUB_REF="refs/heads/main", GITHUB_REF_PROTECTED="true",
                GITHUB_WORKFLOW_REF=f"{gate.REPO}/{path}@refs/heads/main",
                GITHUB_WORKFLOW_SHA=SHA, GITHUB_SHA=SHA, GITHUB_RUN_ID="123", GH_TOKEN="test-token")


def run():
    repo = dict(full_name=gate.REPO)
    return dict(id=50, run_attempt=2, repository=repo, head_repository=repo, head_sha=SHA,
                head_branch="main", event="push", path=".github/workflows/ci.yml",
                status="completed", conclusion="success")


def job():
    return dict(name="proctoring-ci", head_sha=SHA, head_branch="main", run_id=50,
                run_attempt=2, status="completed", conclusion="success")


class ControlsTest(unittest.TestCase):
    def test_admin_exemption_or_wrong_check_app(self):
        self.assertTrue(policy.branch_ok(check(), SHA))
        for change in ({"enforcement_level": "non_admins"}, {"checks": []},
                       {"checks": [{"app_id": 1, "context": "proctoring-ci"}]}):
            branch = check()
            branch["protection"]["required_status_checks"].update(change)
            self.assertFalse(policy.branch_ok(branch, SHA))
        for change in (dict(name="other"), dict(protected=False), dict(commit=dict(sha=OTHER))):
            self.assertFalse(policy.branch_ok(check() | change, SHA))

    def test_automated_branch_only(self):
        def accepted(env=lab(), branches=BRANCHES, apps=APPS):
            return readiness.verified(policy.environment_ok, LAB, env, Mock(side_effect=[branches, apps]))

        self.assertTrue(accepted())
        for change in (dict(name="other"), dict(can_admins_bypass=True), dict(can_admins_bypass=None),
                       dict(protection_rules=[]), dict(deployment_branch_policy=None),
                       dict(deployment_branch_policy=dict(protected_branches=True))):
            self.assertFalse(accepted(lab() | change))
        for extra in ("required_reviewers", "wait_timer", "custom"):
            env = lab()
            env["protection_rules"].append(dict(type=extra))
            self.assertFalse(accepted(env))
        for change in ({"type": "tag"}, {"name": "*"}, {"name": "release"}):
            self.assertFalse(accepted(branches=dict(BRANCHES, branch_policies=[
                BRANCHES["branch_policies"][0] | change])))
        self.assertFalse(accepted(branches=dict(BRANCHES, total_count=2)))
        self.assertFalse(accepted(apps=dict(APPS, custom_deployment_protection_rules=[{"enabled": True}])))
        self.assertFalse(accepted(apps={"total_count": 0}))
        self.assertFalse(accepted(apps=OSError("GitHub unavailable")))

    def test_trusted_workflow_and_checkout(self):
        self.assertTrue(policy.workflow_ok(workflow(), "qualification", SHA))
        self.assertFalse(policy.workflow_ok(workflow(), "qualification", OTHER))
        for change in (dict(GITHUB_EVENT_NAME="pull_request"), dict(GITHUB_REPOSITORY="other/repo"),
                       dict(GITHUB_REF="refs/tags/main"), dict(GITHUB_REF_PROTECTED="false"),
                       dict(GITHUB_WORKFLOW_SHA=OTHER), dict(GITHUB_SHA=OTHER)):
            self.assertFalse(policy.workflow_ok(workflow() | change, "qualification", SHA))
        probe = workflow(policy.READINESS)
        self.assertTrue(policy.workflow_ok(probe, "probe", SHA))
        self.assertFalse(policy.workflow_ok(probe, "qualification", SHA))
        self.assertFalse(policy.workflow_ok(workflow(), "probe", SHA))
        for event in ("schedule", "workflow_run"):
            trigger = dict(probe, GITHUB_EVENT_NAME=event)
            self.assertTrue(policy.workflow_ok(trigger, "inventory", SHA))
            self.assertEqual(policy.workflow_ok(trigger, "probe", SHA), event == "workflow_run")
            self.assertFalse(policy.workflow_ok(dict(workflow(), GITHUB_EVENT_NAME=event), "qualification", SHA))

    def test_only_latest_matching_main_push_and_attempt(self):
        api = Mock(return_value=dict(workflow_runs=[run()]))
        pages = Mock(return_value=[job()])
        meta = {}
        self.assertTrue(policy.push_ci(SHA, api, pages, meta))
        self.assertIn("head_sha=" + SHA + "&event=push&per_page=1", api.call_args.args[0])
        pages.assert_called_once_with(f"{policy.ROOT}/actions/runs/50/attempts/2/jobs", "jobs")
        self.assertEqual(meta, dict(run_id=50, attempt=2, status="completed", conclusion="success"))
        for change in (dict(head_sha=OTHER), dict(event="workflow_dispatch"), dict(head_branch="other"),
                       dict(head_repository=dict(full_name="other/repo")), dict(path=gate.WORKFLOW),
                       dict(status="in_progress"), dict(conclusion="failure")):
            api.return_value = dict(workflow_runs=[run() | change])
            self.assertFalse(policy.push_ci(SHA, api, pages, {}))
        api.return_value = dict(workflow_runs=[run()])
        for rows in ([], [job(), job()], [dict(job(), name="other")], [dict(job(), run_attempt=1)],
                     [dict(job(), head_sha=OTHER)], [dict(job(), conclusion="skipped")]):
            pages.return_value = rows
            self.assertFalse(policy.push_ci(SHA, api, pages, {}))

    def test_no_silent_environment_creation(self):
        with patch.dict(os.environ, workflow()), patch.object(readiness, "api", return_value=check()), \
                patch.object(readiness, "git", return_value=SHA), patch.object(readiness, "pages", return_value=[]):
            result = readiness.controls(["workstations", "staging", "pilot"])
        self.assertNotIn("qualification-models", result)
        self.assertFalse(result["production-approval"])
        self.assertFalse(result["qualification-pilot"])

    def test_probe_needs_all_environments_but_no_lab_enablement(self):
        names = ["qualification-" + d for d in gate.DOMAINS] + ["production-approval"]

        def pages(path, key):
            self.assertTrue(path.startswith(policy.ROOT))
            return [dict(name=n) for n in names] if key == "environments" else [job()]

        def api(path):
            if path.endswith("/branches/main"):
                return check()
            if path.endswith("/deployment-branch-policies"):
                return BRANCHES
            if path.endswith("/deployment_protection_rules"):
                return APPS
            if "/environments/" in path:
                return lab(path.split("/")[-1])
            return {"workflow_runs": [run()]}

        with tempfile.TemporaryDirectory() as tmp, patch.object(readiness, "git", return_value=SHA), \
                patch.object(readiness, "api", side_effect=api), patch.object(readiness, "pages", side_effect=pages):
            path = Path(tmp) / "result.json"
            env = dict(workflow(policy.READINESS), GITHUB_STEP_SUMMARY=str(Path(tmp) / "summary.md"),
                       DOMAINS=json.dumps(gate.DOMAINS), READY="false")
            with patch.dict(os.environ, env), patch.object(sys, "argv", ["probe", "--probe", "--output", str(path)]):
                readiness.main()
                result = json.loads(path.read_text())
                self.assertTrue(all(result["checks"][name] for name in names))
                self.assertNotIn("Lab enabled by owner", result["checks"])
                self.assertFalse(result["grants_approval"])
                self.assertFalse(result["lab_credentials_inspected"])
                self.assertNotIn("test-token", path.read_text())
                os.environ["DOMAINS"] = json.dumps(["workstations", "staging", "pilot"])
                with self.assertRaisesRegex(ValueError, "lab scope"):
                    readiness.main()
            env.update(workflow())
            with patch.dict(os.environ, env), patch.object(sys, "argv", ["check", "--require-controls"]):
                with self.assertRaisesRegex(SystemExit, "Missing protected controls"):
                    readiness.main()
                os.environ["READY"] = "true"
                readiness.main()
                names.remove("production-approval")
                with self.assertRaisesRegex(SystemExit, "Missing protected controls"):
                    readiness.main()

    def test_inventory_keeps_desktop_and_newer_server_separate(self):
        full = sample()[0]["desktop"]
        server = dict(full, run_id=43, repack={})
        runs = [{"workflow_runs": [dict(id=i, created_at=f"2027-01-0{i-41}T00:00:00Z")]} for i in (42, 43)]
        for record in (full, ValueError("missing publication record")):
            with patch.object(readiness, "controls", return_value={}), \
                    patch.object(readiness, "api", side_effect=runs), \
                    patch.object(gate, "publication", side_effect=[record, server]):
                checks, records = readiness.inventory()
            self.assertEqual(records["server"], server)
            self.assertEqual(checks["Latest release publication record"], record == full)
            self.assertEqual(records.get("desktop"), full if record == full else None)

    def test_repack_asset_replacement_or_moved_tag(self):
        record = sample()[0]["desktop"]
        version = record["version"]
        release = dict(tag_name="v"+version, draft=False, assets=[
            dict(name=f"repack-{target}-{version}.bin.gz", state="uploaded", digest="sha256:"+pin["sha256"])
            for target, pin in record["repack"].items()])
        with tempfile.TemporaryDirectory() as folder, patch.object(published, "api") as api, \
                patch.object(published.subprocess, "run") as run:
            api.side_effect = [release, {"sha": "9"*40}]
            with self.assertRaisesRegex(ValueError, "Release tag"):
                published.desktop(record, Path(folder))
            tag = {"sha": record["source_sha"]}
            api.side_effect = [release, tag]
            original = release["assets"][0]["digest"]
            release["assets"][0]["digest"] = "sha256:"+"f"*64
            with self.assertRaisesRegex(ValueError, "asset digest"):
                published.desktop(record, Path(folder))
            run.assert_not_called()
            api.side_effect = [release, tag]
            release["assets"][0]["digest"] = original
            (Path(folder)/release["assets"][0]["name"]).write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "Downloaded"):
                published.desktop(record, Path(folder))
