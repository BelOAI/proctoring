from __future__ import annotations

import unittest
from virtual_source_qualification import validate_client_report


def valid_report() -> dict:
    stages = {
        "virtual_capture": "complete",
        "journal_sqlite": "complete",
        "source_derived_media": "complete",
        "fmp4_structural_validation_api_fixture": "complete",
        "media_decode": "complete",
        "evidence_upload_api_fixture": "complete",
        "manifest_api_fixture": "complete",
        "playback_seek": "complete",
        "failure_injection": "complete",
    }
    segments = [
        {"object_id": f"obj-{i}", "size_bytes": 100 + i, "sha256": f"sha-{i}",
         "ftyp_moov_moof_mdat_verified": True, "decode_verified": True}
        for i in range(2)
    ]
    return {
        "schema_version": 1,
        "status": "passed",
        "qualification_scope": "virtualized-ci-only",
        "source_sha": "a" * 40,
        "duration_seconds": 300,
        "wall_clock_duration_seconds": 301.0,
        "confirmed_before_stop": 2,
        "first_storage_confirmation_seconds": 3.5,
        "segment_interval_seconds": 30,
        "source_records": [{"source_id": "display:ci", "kind": "display", "status": "sampled"}],
        "receipts": [
            {"object_id": item["object_id"], "sha256": item["sha256"],
             "size_bytes": item["size_bytes"], "confirmed_at": i + 1, "status": "verified"}
            for i, item in enumerate(segments)
        ],
        "manifest": {"status": "complete", "object_ids": ["obj-0", "obj-1"], "sha256": "manifest-sha"},
        "segments": [dict(item, media_source="virtual_source") for item in segments],
        "playback": {"status": "complete", "seeks": 2, "gaps": 1},
        "coverage_events": [{"type": "source_interrupted"}, {"type": "source_recovered"}],
        "injected_failures": ["display interruption"],
        "stage_status": stages,
    }


class VirtualSourceQualificationReportTests(unittest.TestCase):
    def test_accepts_complete_virtual_only_report(self):
        self.assertEqual(validate_client_report(valid_report(), 300, 30, "a" * 40), [])

    def test_rejects_short_run_wrong_sha_and_missing_stage(self):
        report = valid_report()
        report["duration_seconds"] = 299
        report["source_sha"] = "b" * 40
        report["stage_status"]["playback_seek"] = "not_attempted"
        errors = validate_client_report(report, 300, 30, "a" * 40)
        self.assertTrue(any("shorter" in error for error in errors))
        self.assertTrue(any("source_sha" in error for error in errors))
        self.assertTrue(any("playback_seek" in error for error in errors))

    def test_rejects_single_object_and_mismatched_receipt_or_manifest(self):
        report = valid_report()
        report["segments"] = report["segments"][:1]
        report["receipts"][0]["sha256"] = "wrong"
        report["manifest"]["object_ids"] = ["foreign-object"]
        errors = validate_client_report(report, 300, 30, "a" * 40)
        self.assertTrue(any("two distinct" in error for error in errors))
        self.assertTrue(any("checksum/size" in error for error in errors))
        self.assertTrue(any("manifest object set" in error for error in errors))

    def test_rejects_non_virtual_source_and_unvalidated_segment(self):
        report = valid_report()
        report["source_records"][0]["kind"] = "physical"
        report["segments"][0]["decode_verified"] = False
        errors = validate_client_report(report, 300, 30, "a" * 40)
        self.assertTrue(any("non-virtual" in error for error in errors))
        self.assertTrue(any("decode validation" in error for error in errors))


if __name__ == "__main__":
    unittest.main()
