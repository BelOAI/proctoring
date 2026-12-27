"""Offline checks of the bounded Docker qualification gates."""
import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import json
import unittest
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BENCH = ROOT / "scripts/live-archive-bench"
SPEC = importlib.util.spec_from_file_location("drain", BENCH / "drain.py")
drain = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(drain)


SUMMARY = importlib.util.spec_from_file_location("summarize", BENCH / "summarize.py")
summary = importlib.util.module_from_spec(SUMMARY)
SUMMARY.loader.exec_module(summary)


class InterruptedRunTests(unittest.TestCase):
    def test_partial_report_retains_measurements_and_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(summary.summarize(root)["status"], "fail")
            (root / "requests.jsonl").write_text(json.dumps(dict(
                phase="archive receipt", elapsed_ms=300, unexpected_5xx=False)) + "\n")
            (root / "mixed-smoke.json").write_text(json.dumps(
                dict(completed_sessions=[], status="fail", failures=["TimeoutError"]*51)))
            partial = summary.summarize(root)
            self.assertEqual(partial["status"], "fail")
            self.assertEqual(partial["receipts"], 0)
            self.assertEqual(partial["errors"]["TimeoutError"], 51)
            (root / "mixed-smoke.json").unlink()
            (root / "checkpoints.jsonl").write_text('{"kind":"verified_receipts","id":"receipt"}\n')
            (root / "queue.csv").write_text("epoch,valid,pending\n123,0,1\n")
            result = summary.summarize(root)
            self.assertEqual(result["status"], "fail")
            self.assertEqual(result["receipts"], 1)
            self.assertEqual(result["last_sample"]["pending"], "1")
            self.assertEqual(result["phases"]["archive receipt"]["p95_ms"], 300)
            self.assertIn("SLO miss: archive receipt", result["errors"])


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


class SoakTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import sys
        sys.path.insert(0, str(BENCH))
        try:
            import barrier
            import check_soak
            cls.barrier, cls.check = barrier, check_soak
        finally:
            sys.path.pop(0)

    def test_barrier_requires_exact_current_attempt_and_waits_for_last(self):
        data = dict(layout=[[4, 1], [3, 1]], sha="abc", attempt="A", images=["1"])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for i in range(2):
                self.assertIsNone(self.barrier.schedule(root, data, 10000))
                (root/str(i)).mkdir()
                marker = root/str(i)/"ready.json"
                ready = dict(run=data, shard=i, admitted=4-i, viewers=1, ready=9999)
                self.barrier.write(marker, ready)
            self.assertEqual(self.barrier.schedule(root, data, 10000), 10090)
            for change in [dict(run=dict(data, **x)) for x in
                           [dict(attempt="B"), dict(sha="def"), dict(images=["2"])]] + [
                               dict(shard=0), dict(viewers=0), dict(ready=1), dict(ready=10003)]:
                self.barrier.write(marker, dict(ready, **change))
                with self.assertRaises(ValueError):
                    self.barrier.schedule(root, data, 10000)
            (root/"1"/"failed").touch()
            with self.assertRaises(RuntimeError):
                from unittest.mock import Mock
                self.barrier.synchronize(root, data, 0, root, Mock(**{"poll.return_value": None}))

    def test_smoke_is_separate_from_pilot_and_requires_every_object(self):
        row = dict(shard=0, participants=4, viewers=1, seconds=90, epoch=10, sha="abc",
                   objects=36, decoded=100, bytes=100, analysis=dict(status="pass"), errors={})
        self.assertEqual(self.check.aggregate([row], False, "abc", smoke=True)["objects"], 36)
        with self.assertRaises(AssertionError):
            self.check.aggregate([row], False, "abc")
        with self.assertRaises(AssertionError):
            self.check.aggregate([dict(row, objects=35)], False, "abc", smoke=True)

    def test_soak_cannot_combine_different_starts_or_accept_incomplete_sets(self):
        rows = []
        for i in range(16):
            n, v = self.check.layout(i)
            rows.append(dict(shard=i, participants=n, viewers=v, seconds=7200, epoch=10, sha="abc",
                             objects=n*720, decoded=100, bytes=100, analysis=dict(status="pass"), errors={}))
        total = self.check.aggregate(rows, True, "abc")
        self.assertEqual((total["participants"], total["viewers"], total["objects"]), (5000, 50, 3600000))
        for change in [dict(epoch=11), dict(shard=1), dict(seconds=90), dict(sha="x"), dict(objects=0),
                       dict(errors={"5xx": 1}), dict(analysis=dict(status="fail"))]:
            with self.subTest(change=change), self.assertRaises(AssertionError):
                self.check.aggregate([dict(rows[0], **change), *rows[1:]], True, "abc")
        with self.assertRaises(AssertionError):
            self.check.aggregate(rows[:2], True, "abc")
