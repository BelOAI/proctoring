"""Verify that rollouts require enforced controls and current distribution bytes."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts.production import gate, published, readiness
from test_production_gate import sample


def check():
    return {"protected": True, "protection": {"required_status_checks": {
        "enforcement_level": "everyone", "checks": [{"context": "proctoring-ci", "app_id": 15368}]}}}


def lab():
    return dict(name="qualification-pilot", can_admins_bypass=False,
                deployment_branch_policy={"custom_branch_policies": True},
                protection_rules=[dict(type="required_reviewers", prevent_self_review=True,
                                       reviewers=[{"type": "Team"}])])


class ControlsTest(unittest.TestCase):
    def test_admin_exemption_or_wrong_check_app(self):
        self.assertTrue(readiness.branch_ok(check()))
        for change in ({"enforcement_level": "non_admins"}, {"checks": []},
                       {"checks": [{"app_id": 1, "context": "proctoring-ci"}]}):
            branch = check()
            branch["protection"]["required_status_checks"].update(change)
            self.assertFalse(readiness.branch_ok(branch))

    def test_reviewer_constraints_and_main_only(self):
        policy = {"total_count": 1, "branch_policies": [{"type": "branch", "name": "main"}]}
        with patch.object(readiness, "api", return_value=policy) as api:
            self.assertTrue(readiness.environment_ok(lab()))
            for change in ({"can_admins_bypass": True}, {"protection_rules": []}, {"deployment_branch_policy": None}):
                self.assertFalse(readiness.environment_ok(lab() | change))
            for change in ({"reviewers": []}, {"prevent_self_review": False}):
                environment = lab()
                environment["protection_rules"][0].update(change)
                self.assertFalse(readiness.environment_ok(environment))
            for change in ({"type": "tag"}, {"name": "*"}):
                api.return_value = dict(policy, branch_policies=[policy["branch_policies"][0] | change])
                self.assertFalse(readiness.environment_ok(lab()))
            api.return_value = [{"name": "main"}, {"name": "release"}]
            self.assertFalse(readiness.environment_ok(
                lab() | {"deployment_branch_policy": {"protected_branches": True}}))

    def test_no_silent_environment_creation(self):
        with patch.dict(os.environ, READY="true"), patch.object(readiness, "api", return_value=check()), \
                patch.object(readiness, "pages", return_value=[]):
            result = readiness.controls(["workstations", "staging", "pilot"])
        self.assertNotIn("qualification-models", result)
        self.assertFalse(result["production-approval"])
        self.assertFalse(result["qualification-pilot"])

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
