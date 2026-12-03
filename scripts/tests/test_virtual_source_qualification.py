from __future__ import annotations

from io import StringIO
from subprocess import CompletedProcess
import unittest
from unittest.mock import patch
from virtual_source_qualification import (
    REQUIRED_FAILURE_SCENARIOS,
    emit_child_diagnostics,
    sanitize_child_output,
    validate_client_report,
)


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
        "peak_upload_slots": 2,
        "first_storage_confirmation_seconds": 3.5,
        "segment_interval_seconds": 5,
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
        "failure_scenarios": [
            {"scenario": scenario, "status": "executed", "evidence": f"observed {scenario}"}
            for scenario in REQUIRED_FAILURE_SCENARIOS
        ],
        "stage_status": stages,
    }


class VirtualSourceQualificationReportTests(unittest.TestCase):
    def test_accepts_complete_virtual_only_report(self):
        self.assertEqual(validate_client_report(valid_report(), 30, 5, "a" * 40), [])

    def test_nightly_requires_two_verified_successive_windows_per_source(self):
        report = valid_report()
        report["segment_interval_seconds"] = 30
        sources = [(f"display:{i}", "display") for i in range(4)]
        sources += [(kind, kind) for kind in ("camera", "microphone", "system_audio")]
        report["source_records"] = [
            {"source_id": source_id, "kind": kind, "status": "sampled"}
            for source_id, kind in sources
        ]
        report["first_storage_confirmation_seconds_by_source"] = dict.fromkeys(
            (source_id for source_id, _ in sources), 31
        )
        segments = [
            dict(report["segments"][0], object_id=f"{source_id}:{index}", source_id=source_id, segment_index=index)
            for source_id, _ in sources for index in range(2)
        ]
        ids = [segment["object_id"] for segment in segments]
        report["segments"] = segments
        report["receipts"] = [
            dict(report["receipts"][0], object_id=object_id) for object_id in ids
        ]
        report["manifest"]["object_ids"] = ids
        report["confirmed_object_ids_before_stop"] = ids
        report["confirmed_before_stop"] = len(ids)
        self.assertEqual(validate_client_report(report, 300, 30, "a" * 40), [])
        report["confirmed_object_ids_before_stop"] = ids[:-1]
        report["confirmed_before_stop"] -= 1
        self.assertIn("system_audio: no two consecutive windows confirmed before stop",
                      validate_client_report(report, 300, 30, "a" * 40))

    def test_rejects_short_run_wrong_sha_and_missing_stage(self):
        report = valid_report()
        report["duration_seconds"] = 29
        report["source_sha"] = "b" * 40
        report["stage_status"]["playback_seek"] = "not_attempted"
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("shorter" in error for error in errors))
        self.assertTrue(any("source_sha" in error for error in errors))
        self.assertTrue(any("playback_seek" in error for error in errors))

    def test_rejects_single_object_and_mismatched_receipt_or_manifest(self):
        report = valid_report()
        report["segments"] = report["segments"][:1]
        report["receipts"][0]["sha256"] = "wrong"
        report["manifest"]["object_ids"] = ["foreign-object"]
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("two distinct" in error for error in errors))
        self.assertTrue(any("checksum/size" in error for error in errors))
        self.assertTrue(any("manifest object set" in error for error in errors))

    def test_rejects_non_virtual_source_and_unvalidated_segment(self):
        report = valid_report()
        report["source_records"][0]["kind"] = "physical"
        report["segments"][0]["decode_verified"] = False
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("non-virtual" in error for error in errors))
        self.assertTrue(any("decode validation" in error for error in errors))

    def test_rejects_missing_duplicate_and_deferred_failure_scenarios(self):
        for mutate in (
            lambda scenarios: scenarios.pop(),
            lambda scenarios: scenarios.append(dict(scenarios[0])),
            lambda scenarios: scenarios[0].update(status="deferred"),
        ):
            report = valid_report()
            mutate(report["failure_scenarios"])
            errors = validate_client_report(report, 30, 5, "a" * 40)
            self.assertTrue(any("failure scenario" in error or "failure_injection" in error for error in errors))

    def test_requires_failure_scenario_evidence_and_exact_ids(self):
        report = valid_report()
        report["failure_scenarios"][0]["evidence"] = "  "
        report["failure_scenarios"].append(
            {"scenario": "unplanned", "status": "executed", "evidence": "extra"}
        )
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("has no evidence" in error for error in errors))
        self.assertTrue(any("unexpected failure scenarios" in error for error in errors))

    def test_validates_per_source_confirmation_times_when_reported(self):
        report = valid_report()
        report["first_storage_confirmation_seconds_by_source"] = {"display:ci": 61}
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("display:ci" in error and "60 seconds" in error for error in errors))

        report["first_storage_confirmation_seconds_by_source"] = {"other:source": 3.5}
        errors = validate_client_report(report, 30, 5, "a" * 40)
        self.assertTrue(any("do not match active sources" in error for error in errors))

    def test_sanitizes_and_bounds_child_diagnostics(self):
        with patch.dict("os.environ", {"CI_API_TOKEN": "ci-secret-value"}):
            sanitized = sanitize_child_output(
                "Authorization: Bearer abc123 Bearer ci-secret-value"
            )
        self.assertNotIn("abc123", sanitized)
        self.assertNotIn("ci-secret-value", sanitized)
        self.assertIn("[REDACTED]", sanitized)
        bounded = sanitize_child_output("x" * 9_000)
        self.assertIn("earlier output omitted", bounded)
        self.assertLessEqual(len(bounded), 8_240)

    def test_emits_sanitized_child_stdout_and_stderr(self):
        captured = StringIO()
        child = CompletedProcess(args=["client"], returncode=101, stdout="compile detail", stderr="Bearer hidden-value")
        with patch("sys.stderr", captured):
            emit_child_diagnostics(child)
        output = captured.getvalue()
        self.assertIn("client stdout", output)
        self.assertIn("compile detail", output)
        self.assertIn("client stderr", output)
        self.assertNotIn("hidden-value", output)


if __name__ == "__main__":
    unittest.main()
