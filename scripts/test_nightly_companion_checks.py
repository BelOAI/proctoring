import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path


class NightlyCompanionChecksTests(unittest.TestCase):
    def test_reports_keep_api_and_worker_failures_separate(self):
        script = Path(__file__).parent / "tests" / "nightly_companion_checks.py"
        load_report = {
            "synthetic_only": True,
            "qualification_claim": False,
            "duration_seconds_requested": 300,
            "sessions": 50,
            "event_failure_count": 0,
            "upload_control_failure_count": 0,
            "capabilities_validation": {"passed": True},
            "outbox_reconciliation": {"passed": True},
            "control_api_thresholds": {
                "all_observed_phases_within_targets": False,
                "phases": {"events": {"within_targets": False}},
            },
        }
        worker_report = {
            "result": "pass", "audio_decode": "pass", "model_status": "model_unavailable",
        }
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            load = root / "load.json"
            worker = root / "worker.json"
            for case in ("failure", "pass", "missing"):
                with self.subTest(case=case):
                    load_report["control_api_thresholds"]["all_observed_phases_within_targets"] = case != "failure"
                    load.write_text(json.dumps(load_report), encoding="utf-8")
                    worker.write_text(json.dumps(worker_report), encoding="utf-8")
                    if case == "missing":
                        worker.unlink()
                    result = subprocess.run([
                        sys.executable, str(script), "--load-report", str(load),
                        "--worker-report", str(worker), "--report-dir", str(root),
                    ], capture_output=True, text=True)
                    report = json.loads((root / "nightly-companion-checks.json").read_text())
                    suite = ET.parse(root / "nightly-companion-checks.junit.xml").getroot()
                    self.assertEqual(result.returncode, int(case != "pass"))
                    self.assertEqual(suite.attrib["failures"], str(int(case != "pass")))
                    self.assertEqual(report["synthetic_api_overload"]["status"], "fail" if case == "failure" else "pass")
                    self.assertEqual(report["analysis_worker_self_test"]["status"], "fail" if case == "missing" else "pass")
                    if case == "failure":
                        self.assertIn("events", report["failures"][0])
