"""Contract examples only. These synthetic measurements cannot approve a deployment."""

import copy
import time
import unittest

from scripts.production import staging, workstations


def profile(displays, minutes):
    objects = (displays + 2 + int(displays == 4)) * minutes * 2
    phase = {"peak_rss_bytes": 300 << 20, "cpu_percent": 8, "duration_ms": 10000}
    return {
        "displays": displays, "width": 1920, "height": 1080, "camera": True, "microphone": True,
        "system_audio": displays == 4, "duration_seconds": minutes * 60, "whole_process_tree": True,
        "cpu_percent": [10] * minutes, "peak_rss_bytes": [512 << 20] * minutes,
        "absolute_drift_ms": [100 if displays == 2 else 150] * (minutes * 2),
        "objects": objects, "verified_receipts": objects, "manifest_objects": objects,
        "checksum_mismatches": 0, "unexplained_gap_ms": 0, "live": phase.copy(), "finalization": phase.copy(),
        "pressure_cycles": [
            dict(pressure_ms=t, pause_ms=t + 500, healthy_ms=t + 3000, lightweight_ms=t + 8000,
                 camera_ms=t + 13000, screen_ms=t + 18000, fresh_output_ms=t + 19000, starts_while_paused=0)
            for t in (30000, 120000)
        ],
    }


def hardware():
    installers = {target: f"{index + 10:064x}" for index, target in enumerate(sorted(workstations.INSTALLERS))}
    platforms = {}
    for index, name in enumerate(workstations.PLATFORMS):
        target = "linux-x64" if name.startswith("linux-") else name
        platforms[name] = {
            "cores": 4, "ram_gib": 8, "physical_devices": True,
            "package_sha256": installers[target], "evidence_sha256": f"{index + 1:064x}",
            "two_displays": profile(2, 240), "four_displays": profile(4, 120),
            **dict.fromkeys(workstations.EXERCISES + workstations.MANAGED, True),
        }
    return {"installers": installers, "platforms": platforms}


def deployment(source_sha="a"*40, start=None):
    if start is None:
        start = int(time.time()) - 150
    phases = {"admission": 4, "recording event": 4, "heartbeat": 12, "archive registration": 36,
              "archive receipt": 36, "final manifest": 4, "publisher renewal": 6, "viewer renewal": 6,
              "release viewer lease": 1, "revoke sharing": 1, "API": 3}
    sample = dict(epoch=start + 120.999, verified=36, pending=0, valid=36, failed=0, jobs_pending=0,
                  jobs_complete=4, dead_letter=0, windows=4, ocr=4, retried=0, manifests=4, deadlocks=0)
    analysis = dict(status="pass", analysis_workers=4, screen_ocr=True, validation_drain_upper_seconds=1.2,
                    analysis_drain_upper_seconds=2.5, peak_sampled_validation_backlog=2,
                    peak_sampled_analysis_backlog=1, last_sample=sample)
    return dict(shard=0, sha=source_sha, epoch=start, seconds=90, participants=4, viewers=1, objects=36,
                decoded=890, max_gap=0.75, max_delay=0.4, bytes=300000, errors={}, analysis=analysis,
                phases={phase: dict(requests=n, unexpected_5xx=0, p95_ms=250, p99_ms=1000)
                        for phase, n in phases.items()})


class ProductionMeasurements(unittest.TestCase):
    def check_mutations(self, validator, initial, changes):
        validator(initial)
        for key, value in changes:
            with self.subTest(key=key, value=value):
                data = copy.deepcopy(initial)
                row = data
                *keys, last = key.split(".")
                for part in keys:
                    row = row[int(part) if part.isdecimal() else part]
                row[int(last) if last.isdecimal() else last] = value
                with self.assertRaises(ValueError):
                    validator(data)

    def test_workstations(self):
        self.check_mutations(workstations.validate, hardware(), [
            ("platforms", {}), ("installers.linux-x64", "e" * 64),
            ("platforms.windows-x64.evidence_sha256", hardware()["installers"]["windows-x64"]),
            ("platforms.linux-x11.ssh_start_stop_submit", False),
            ("platforms.linux-wayland.operator_confirmed_prompts", 1),
            ("platforms.macos-x64.physical_devices", False),
            ("platforms.macos-arm64.cores", 8), ("platforms.macos-arm64.ram_gib", 16),
            ("platforms.windows-x64.two_displays.duration_seconds", 14399),
            ("platforms.windows-x64.two_displays.cpu_percent", [10.1] * 240),
            ("platforms.windows-x64.two_displays.cpu_percent.0", float("nan")),
            ("platforms.windows-x64.two_displays.peak_rss_bytes.0", (512 << 20) + 1),
            ("platforms.windows-x64.two_displays.absolute_drift_ms.0", 101),
            ("platforms.windows-x64.four_displays.absolute_drift_ms", [151] * 240),
            ("platforms.windows-x64.four_displays.system_audio", False),
            ("platforms.windows-x64.two_displays.pressure_cycles.0.camera_ms", 42999),
            ("platforms.windows-x64.two_displays.pressure_cycles.1.pause_ms", 120501),
            ("platforms.windows-x64.two_displays.pressure_cycles.1.starts_while_paused", 1),
            ("platforms.windows-x64.two_displays.verified_receipts", 1),
        ])

    def test_staging(self):
        def validate(report):
            staging.validate(report, source_sha="a"*40, requested_at=1800000000, completed_at=1800000120)

        self.check_mutations(validate, deployment(start=1800000000), [
            ("scope", "shared-staging"), ("shard", 1), ("sha", "b"*40), ("epoch", 1799999999),
            ("participants", 5), ("viewers", True), ("seconds", 89), ("objects", 35),
            ("decoded", 0), ("max_gap", 15.01), ("max_delay", 30), ("bytes", 0),
            ("errors", {"SLO miss": 1}), ("phases", {}), ("phases.archive receipt.requests", 35),
            ("phases.admission.unexpected_5xx", 1), ("phases.heartbeat.p95_ms", 250.001),
            ("phases.heartbeat.p99_ms", 1000.01), ("phases.heartbeat.p95_ms", float("inf")),
            ("phases.publisher renewal.requests", 0), ("phases.release viewer lease.requests", 0),
            ("analysis.status", "pending"), ("analysis.screen_ocr", 1),
            ("analysis.last_sample.pending", True), ("analysis.last_sample.jobs_complete", 3),
            ("analysis.last_sample.verified", 35), ("analysis.last_sample.ocr", 3),
            ("analysis.last_sample.deadlocks", 1), ("analysis.last_sample.manifests", 3),
            ("analysis.validation_drain_upper_seconds", 301), ("analysis.last_sample.epoch", 1800000121),
            ("analysis.last_sample.epoch", 1800000089), ("analysis.last_sample.dead_letter", 1),
        ])

    def test_authenticated_workload_interval(self):
        start = 1800000000
        systems = hardware()
        workstations.validate(systems, requested_at=start, completed_at=start + 14400)
        with self.assertRaisesRegex(ValueError, "before workstation"):
            workstations.validate(systems, requested_at=start, completed_at=start + 14399)
        for partial in (dict(requested_at=start), dict(completed_at=start + 14400)):
            with self.assertRaises(ValueError):
                workstations.validate(systems, **partial)
        report = deployment(start=start)
        staging.validate(report, source_sha="a"*40, requested_at=start, completed_at=start + 120)
        for requested, finished in [(start + 1, start + 120), (start, start + 119), (start, start + 89)]:
            with self.assertRaises(ValueError):
                staging.validate(report, source_sha="a"*40, requested_at=requested, completed_at=finished)

    def test_collectors(self):
        samples = [dict(second=i, cpu_seconds=0.4, peak_rss_bytes=i + 1) for i in range(60)]
        self.assertEqual(workstations.sample_minutes(samples), {"cpu_percent": [10.0], "peak_rss_bytes": [60]})
        with self.assertRaises(ValueError):
            workstations.sample_minutes(samples[1:])
