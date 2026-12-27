"""Offline checks of the bounded Docker qualification gates."""
import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import json
import unittest

ROOT = Path(__file__).resolve().parents[1]
BENCH = ROOT / "scripts/live-archive-bench"
SPEC = importlib.util.spec_from_file_location("drain", BENCH / "drain.py")
drain = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(drain)


class AnalysisDrainTests(unittest.TestCase):
    def setUp(self):
        self.done = dict(epoch=20, verified=12, valid=12, pending=0, failed=0,
                         dead_letter=0, jobs_complete=2, jobs_pending=0,
                         windows=2, ocr=2, manifests=2)

    def test_drain_tracks_independent_observations(self):
        first = dict(self.done, epoch=8, pending=5, valid=7, jobs_pending=2, jobs_complete=0)
        second = dict(first, epoch=12, pending=0, valid=12)
        result = drain.reconcile([first, second], 2, True, 10)
        self.assertEqual(result["status"], "pending")
        self.assertEqual(result["validation_drain_upper_seconds"], 2)
        self.assertIsNone(result["analysis_drain_upper_seconds"])
        result = drain.reconcile([first, second, self.done], 2, True, 10)
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["analysis_drain_upper_seconds"], 10)
        self.assertEqual(result["peak_sampled_validation_backlog"], 5)

    def test_terminal_failure_or_loss_never_qualifies(self):
        for field in ("dead_letter", "failed", "jobs_complete", "valid", "verified",
                      "windows", "ocr", "manifests"):
            with self.subTest(field=field):
                sample = dict(self.done, **{field: 1})
                self.assertEqual(drain.reconcile([sample], 2, True, 10)["status"], "fail")

    def test_only_opted_in_recovery_is_accepted(self):
        self.assertEqual(drain.reconcile([self.done], 2, False, 10)["status"], "fail")
        disabled = dict(self.done, windows=0, ocr=0)
        self.assertEqual(drain.reconcile([disabled], 2, False, 10)["status"], "pass")
        self.assertEqual(drain.reconcile([disabled], 2, True, 10)["status"], "fail")

    @unittest.skipUnless(shutil.which("docker"), "Docker unavailable")
    def test_worker_http_is_confined_to_disposable_loopback_namespace(self):
        env = dict(os.environ, FMP4_E2E_REPO=str(ROOT), FMP4_E2E_KEY_DIR="/tmp",
                   FMP4_E2E_REPORT_DIR="/tmp", MEDIA_VALIDATION_WORKERS="4")
        command = ["docker", "compose", "-f", str(ROOT / "scripts/live_view_linux_e2e_compose.yml"),
                   "-f", str(BENCH / "limits.yml"), "-f", str(BENCH / "analysis.yml"),
                   "config", "--format", "json"]
        services = json.loads(subprocess.check_output(command, env=env))["services"]
        self.assertEqual(services["analysis"]["network_mode"], "service:s3")
        self.assertEqual(services["server"]["network_mode"], "service:s3")
        self.assertFalse(services["server"].get("ports"))
        self.assertEqual(services["server"]["environment"]["MEDIA_VALIDATION_WORKERS"], "4")
        self.assertEqual(services["analysis"]["environment"]["PROCTORING_API_BASE"],
                         "http://127.0.0.1:8080")
