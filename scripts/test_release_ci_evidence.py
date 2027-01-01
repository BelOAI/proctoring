import hashlib
import io
from pathlib import Path
import unittest
from unittest.mock import patch
import zipfile

import release_ci_evidence as policy
from test_virtual_source_qualification import valid_report

SHA = "a" * 40
REPO = "BelOAI/proctoring"


def installed():
    report = valid_report()
    sources = [(f"display:{i}", "display") for i in range(4)]
    sources.extend((kind, kind) for kind in ("camera", "microphone", "system_audio"))
    report.update(repository=REPO, profile="extended", runner="windows-2025", architecture="X64",
                  run_id=57, run_attempt=2, segment_interval_seconds=30,
                  source_records=[dict(source_id=s, kind=k, status="sampled") for s, k in sources],
                  first_storage_confirmation_seconds_by_source={s: 31 for s, _ in sources})
    report["segments"] = [
        dict(report["segments"][0], object_id=f"{s}:{i}", source_id=s, segment_index=i)
        for s, _ in sources for i in range(10)]
    ids = [item["object_id"] for item in report["segments"]]
    report["receipts"] = [dict(report["receipts"][0], object_id=i) for i in ids]
    report["manifest"]["object_ids"] = ids
    report.update(confirmed_object_ids_before_stop=ids, confirmed_before_stop=len(ids))
    return report


class EvidenceTest(unittest.TestCase):
    def test_required_desktop_results(self):
        for profile in ("short", "extended"):
            required = policy.required_jobs(profile)
            jobs = [dict(name=name, conclusion="success", run_attempt=2) for name in required]
            policy.check_jobs(jobs, required, 2)
            intel, = [j for j in jobs if f"macos-15-intel, {profile}" in j["name"]]
            for change in ({"conclusion": "skipped"}, {"run_attempt": 1}, {"name": "other"}):
                with self.assertRaisesRegex(ValueError, "macos-15-intel"):
                    policy.check_jobs([j | change if j is intel else j for j in jobs], required, 2)

    def test_installed_source_platform_attempt_and_content(self):
        def check(report):
            policy.check_installed(report, "windows-2025", "extended", REPO, SHA, 57, 2)
        check(installed())
        for key, bad in (("run_id", 56), ("profile", "short"), ("repository", "another/repo"),
                         ("architecture", "ARM64"), ("source_sha", "b"*40), ("run_attempt", 1),
                         ("receipts", []), ("failure_scenarios", [])):
            with self.subTest(key=key), self.assertRaises(ValueError):
                check(installed() | {key: bad})

    def test_artifact_tamper_and_ambiguity(self):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr("nested/report.json", '{"result":"pass"}')
        content = buf.getvalue()
        digest = "sha256:" + hashlib.sha256(content).hexdigest()
        self.assertEqual(policy.report_json(content, "report.json", digest)["result"], "pass")
        with self.assertRaises(ValueError):
            policy.report_json(content+b"changed", "report.json", digest)
        with zipfile.ZipFile(buf, "a") as z:
            z.writestr("report.json", "{}")
        content = buf.getvalue()
        with self.assertRaises(ValueError):
            policy.report_json(content, "report.json", "sha256:" + hashlib.sha256(content).hexdigest())

    def test_scope_is_conservative(self):
        values = "deploy/chart/values.yaml"
        diff = ["-    limits: { cpu: 500m, memory: 512Mi }", '+    limits: { cpu: "2", memory: 1Gi }']
        self.assertEqual(policy.server_scope([values], diff), "server")
        self.assertEqual(policy.server_scope([values], diff+["+auth: disabled"]), "full")
        for path in ("services/server/src/multipart.rs", "crates/contracts/src/lib.rs",
                     "docs/openapi.yaml", ".github/workflows/ci.yml", "desktop/src/App.tsx"):
            self.assertEqual(policy.server_scope([values, path], diff), "full")
        with patch.object(policy, "pages", return_value=iter([])):
            self.assertEqual(policy.server_changes(REPO, SHA)["scope"], "full")
        self.assertFalse(any("Installed app" in j for j in policy.required_jobs("server")))

    def test_pagination_and_no_fallback_to_old_green_run(self):
        with patch.object(policy, "api", side_effect=[{"jobs": list(range(100))}, {"jobs": [100]}]):
            self.assertEqual(len(list(policy.pages("jobs?filter=latest", "jobs"))), 101)
        run = dict(head_sha=SHA, head_branch="main", event="push", path=".github/workflows/ci.yml",
                   repository={"full_name": REPO}, status="completed", conclusion="failure", html_url="url")
        with patch.object(policy, "pages", return_value=iter([run, run | {"conclusion": "success"}])):
            with self.assertRaisesRegex(ValueError, "failed"):
                policy.resolve(REPO, SHA, "short")

    def test_publication_order_and_release_lock(self):
        workflows = Path(__file__).resolve().parents[1] / ".github/workflows"
        release = (workflows / "release.yml").read_text()
        server = (workflows / "server-release.yml").read_text()
        for gate in ("trusted-policy/scripts/release_ci_evidence.py", "Attach desktop installers",
                     "Refuse existing immutable OCI version tags"):
            self.assertLess(release.index(gate), release.index("npm publish"))
        self.assertIn("needs: [test, evidence]", server)
        self.assertIn("--server", server)
        for workflow in (server, release):
            self.assertIn("group: publish-version-", workflow)
