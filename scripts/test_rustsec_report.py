"""Exercise the maintenance summary and the blocking RustSec policy."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import rustsec_report as rustsec


def audit(kind="unmaintained", denied=False):
    warning = dict(package=dict(name="example", version="1.0.0"),
                   advisory=dict(id="RUSTSEC-test"), denied=denied)
    return {"database": {"advisory-count": 1}, "lockfile": {"dependency-count": 1},
            "vulnerabilities": dict(count=0, found=False, list=[]), "warnings": {kind: [warning]}}


class TestRustSec(unittest.TestCase):
    def test_blocking_warnings_and_partial_scans(self):
        for kind, denied in (("unmaintained", True), ("unsound", False), ("yanked", False)):
            self.assertTrue(rustsec.summarize(audit(kind, denied))["failures"])
        report = audit()
        report["vulnerabilities"]["count"] = 1
        with self.assertRaises(ValueError):
            rustsec.summarize(report)
        report["vulnerabilities"].update(found=True, list=[{"advisory": {"id": "RUSTSEC-block"}}])
        self.assertEqual(rustsec.summarize(report)["failures"], ["RUSTSEC-block"])

    def test_preserve_each_lock_and_show_shared_warning_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp)
            summary = output / "summary.md"
            env = dict(GITHUB_STEP_SUMMARY=str(summary), GITHUB_SHA="a"*40,
                       GITHUB_RUN_ID="1", GITHUB_RUN_ATTEMPT="1")
            ok = subprocess.CompletedProcess([], 0, stdout=json.dumps(audit()).encode())
            with patch.dict(os.environ, env), patch.object(rustsec.subprocess, "run", return_value=ok):
                rustsec.main(output)
            report = json.loads((output / "report.json").read_bytes())
            self.assertEqual(report["result"], "pass")
            self.assertEqual(set(report["lockfiles"]), set(rustsec.LOCKS))
            for result in report["lockfiles"].values():
                self.assertEqual(result["maintenance"], ["example 1.0.0 (RUSTSEC-test)"])
            self.assertEqual(summary.read_text().count("RUSTSEC-test"), 1)

    def test_patched_upstream_blocks_even_when_project_locks_pass(self):
        safe = subprocess.CompletedProcess([], 0, stdout=json.dumps(audit()).encode())
        blocked = subprocess.CompletedProcess([], 1, stdout=json.dumps(audit("unsound")).encode())
        env = dict(GITHUB_SHA="b"*40, GITHUB_RUN_ID="1", GITHUB_RUN_ATTEMPT="1")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, env), \
                patch.object(rustsec.subprocess, "run", side_effect=[safe]*len(rustsec.LOCKS)+[blocked]):
            with self.assertRaises(SystemExit):
                rustsec.main(Path(tmp))
            report = json.loads((Path(tmp) / "report.json").read_bytes())
            self.assertEqual(report["result"], "fail")
            self.assertTrue(report["patched_upstreams"]["failures"])
