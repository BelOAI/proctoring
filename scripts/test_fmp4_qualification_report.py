import importlib.util
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("fmp4_qualification_report.py")
SPEC = importlib.util.spec_from_file_location("fmp4_qualification_report", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MODULE)


def fixture():
    capture_start = 1_900_000_000_000
    windows = []
    for i in range(2):
        oid = f"object-{i}"
        windows.append({
            "object_id": oid, "source_id": "camera:0", "segment_index": i,
            "started_at_ms": 1000 + i * 30_000, "ended_at_ms": 31_000 + i * 30_000,
            "finalized_at_ms": capture_start + 31_500 + i * 30_000,
            "transfer_started_at_ms": capture_start + 32_000 + i * 30_000,
            "acknowledged_at_ms": capture_start + 32_100 + i * 30_000,
            "uploaded_at_ms": capture_start + 33_000 + i * 30_000, "size_bytes": 100 + i,
            "sha256": f"sha-{i}", "media_profile": "fmp4-v1",
            "media_validation_status": "valid",
            "receipt": {"object_id": oid, "state": "verified", "size_bytes": 100 + i,
                        "sha256": f"sha-{i}", "confirmed_at_ms": capture_start + 34_000 + i * 30_000},
        })
    return {
        "schema_version": 1, "run_id": "synthetic-example", "artifact_version": "build-abc",
        "environment": "local synthetic", "capture_started_at_ms": capture_start, "capture_stopped_at_ms": capture_start + 300_000,
        "queue_initially_empty": True, "available_upload_bits_per_sec": 16_000_000,
        "aggregate_media_bits_per_sec": 8_000_000,
        "sources": [{"source_id": "camera:0", "windows": windows}],
        "manifest": {"manifest_id": "manifest-1", "expected_object_ids": ["object-0", "object-1"],
                     "coverage": [],
                     "manifest_sha256": "manifest-sha", "session_media_validation_status": "complete", "receipt": {
                         "manifest_id": "manifest-1", "object_count": 2,
                         "manifest_sha256": "manifest-sha", "capture_status": "complete",
                         "storage_status": "complete", "media_validation_status": "pending"}},
    }


class Fmp4QualificationTests(unittest.TestCase):
    def test_reconciles_successful_synthetic_run(self):
        report = MODULE.qualify(fixture())
        self.assertEqual(report["result"], "pass")
        self.assertFalse(report["qualification_claimed"])
        self.assertEqual(report["sources"][0]["first_window_confirmed_ms"], 34_000)
        self.assertEqual(report["sources"][0]["storage_verified_before_stop"], 2)

    def test_storage_confirmation_does_not_substitute_for_media_validation(self):
        run = fixture()
        run["sources"][0]["windows"][0]["media_validation_status"] = "pending"
        report = MODULE.qualify(run)
        self.assertEqual(report["result"], "fail")
        self.assertTrue(any("media validation" in f for f in report["failures"]))

    def test_requires_multiple_verified_windows_before_stop_and_matching_manifest(self):
        run = fixture()
        run["sources"][0]["windows"].pop()
        run["manifest"]["expected_object_ids"] = ["object-0", "object-1"]
        report = MODULE.qualify(run)
        self.assertTrue(any("fewer than two" in f for f in report["failures"]))
        self.assertTrue(any("object set" in f for f in report["failures"]))

    def test_final_short_window_can_confirm_after_recording_stops(self):
        run = fixture()
        window = fixture()["sources"][0]["windows"][0]
        window.update(object_id="tail", segment_index=2, started_at_ms=290_000, ended_at_ms=300_000)
        start = run["capture_started_at_ms"]
        for i, key in enumerate(("finalized_at_ms", "transfer_started_at_ms", "acknowledged_at_ms", "uploaded_at_ms")):
            window[key] = start + 300_100 + 100 * i
        window["receipt"].update(object_id="tail", confirmed_at_ms=start + 300_600)
        run["sources"][0]["windows"].append(window)
        run["manifest"]["coverage"] = [{
            "source_id": "camera:0", "started_at_ms": 61_000,
            "ended_at_ms": 290_000, "state": "unavailable",
        }]
        run["manifest"]["expected_object_ids"].append("tail")
        run["manifest"]["receipt"]["object_count"] = 3
        report = MODULE.qualify(run)
        self.assertEqual(report["result"], "pass")
        self.assertEqual(report["sources"][0]["storage_verified_before_stop"], 2)

    def test_per_source_first_confirmation_limit_is_enforced(self):
        run = fixture()
        run["sources"][0]["windows"][0]["receipt"]["confirmed_at_ms"] = run["capture_started_at_ms"] + 62_000
        report = MODULE.qualify(run)
        self.assertTrue(any("60-second" in f for f in report["failures"]))

    def test_capture_interval_gap_requires_explicit_manifest_coverage(self):
        run = fixture()
        run["sources"][0]["windows"][1]["started_at_ms"] += 500
        report = MODULE.qualify(run)
        self.assertTrue(any("unmarked coverage gap" in f for f in report["failures"]))

        run["manifest"]["coverage"] = [{
            "source_id": "camera:0", "started_at_ms": 31_000,
            "ended_at_ms": 31_500, "state": "gap",
        }]
        report = MODULE.qualify(run)
        self.assertFalse(any("unmarked coverage gap" in f for f in report["failures"]))


if __name__ == "__main__":
    unittest.main()
