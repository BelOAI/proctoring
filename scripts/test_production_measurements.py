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


def deployment(start=None):
    if start is None:
        start = (int(time.time()) - 8000) * 1000
    end = start + 7200000
    counts = {"admission": 5000, "recording event": 5000, "heartbeat": 1200000,
              "archive registration": 3600000, "archive receipt": 3600000, "final manifest": 5000,
              "publisher renewal": 50, "viewer renewal": 50, "release viewer lease": 50}
    queues = {"foreground_finished_ms": end}
    for name, n in (("analysis", 5000), ("validation", 3600000)):
        queues[name] = dict(submitted=n, completed=n, pending=0, failed=0, dead_letter=0,
                            observed_empty_ms=end + 300000, drain_ms=300000)
    failover = {}
    for index, name in enumerate(("api_replacement", "database_promotion", "worker_restart"), 1):
        failover[name] = dict(replacement_serving=True, interrupted_ms=start + 30000 * index,
                              recovered_ms=start + 30000 * index + 2000, in_flight=5,
                              lost_acknowledgements=0, duplicate_results=0, missing_events=0)
    failover["api_replacement"]["cursor_resumed"] = True
    failover["database_promotion"]["old_primary_fenced"] = True
    failover["worker_restart"]["recovered_jobs"] = 5
    return {
        "scope": "shared-staging", "real_object_store": True, "shared_livekit": True, "deployments": 1,
        "raw_observations_sha256": "3" * 64, "reconciliation_sha256": "4" * 64,
        "recordings": 5000, "live_viewers": 50, "fragment_seconds": 30,
        "latest_recording_start_ms": start, "latest_first_frame_ms": start,
        "earliest_recording_end_ms": end, "earliest_last_frame_ms": end,
        "live": dict(distinct_recorded_sessions=50, renewed=50, reconnected_with_frames=50,
                     leases_released=50, max_frame_gap_ms=15000),
        "sources": {s: dict(objects=1200000, min_windows_per_session=240, sessions=5000,
                            distinct_objects=1200000, verified_receipts=1200000,
                            matched_provider_checksums=1200000, valid=1200000,
                            target_bps_per_session=128000, uploaded_bytes=576000000000)
                    for s in ("display", "camera", "microphone")},
        "matched_manifests": 5000, "distinct_manifest_objects": 3600000, "missing_or_duplicate_intervals": 0,
        "phases": {phase: dict(requests=n, unexpected_5xx=n // 1000, p95_ms=250, p99_ms=1000)
                   for phase, n in counts.items()},
        "queues": queues, "failover": failover,
    }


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
        self.check_mutations(staging.validate, deployment(start=1800000000000), [
            ("scope", "partitioned-docker"), ("deployments", 16), ("real_object_store", 1),
            ("recordings", 4999), ("live_viewers", 49), ("latest_first_frame_ms", 1800000000001),
            ("live.reconnected_with_frames", 49), ("live.max_frame_gap_ms", 15001),
            ("sources.camera.min_windows_per_session", 239), ("sources.microphone.uploaded_bytes", 1),
            ("sources.display.matched_provider_checksums", 1199999), ("matched_manifests", 4999),
            ("phases.archive receipt.requests", 3599999), ("phases.admission.unexpected_5xx", 6),
            ("phases.heartbeat.p95_ms", 250.001), ("phases.heartbeat.p99_ms", 1000.01),
            ("phases.heartbeat.p95_ms", float("inf")), ("queues.validation.pending", True),
            ("queues.analysis.completed", 4999), ("queues.analysis.drain_ms", 0),
            ("queues.validation.observed_empty_ms", 1800007500001),
            ("failover.database_promotion.old_primary_fenced", False),
            ("failover.database_promotion.interrupted_ms", 1800000031000),
            ("earliest_recording_end_ms", 1800007200001),
            ("failover.api_replacement.missing_events", 1), ("failover.worker_restart.recovered_jobs", 4),
        ])

    def test_authenticated_workload_interval(self):
        start = 1800000000
        systems = hardware()
        workstations.validate(systems, requested_at=start, completed_at=start + 14400)
        with self.assertRaisesRegex(ValueError, "before workstation"):
            workstations.validate(systems, requested_at=start, completed_at=start + 14399)
        # The queue observations fall 999 ms into the final whole second.
        shared = deployment(start=start * 1000 + 999)
        staging.validate(shared, requested_at=start, completed_at=start + 7500)
        for requested, finished in [(start + 1, start + 7500), (start, start + 7499)]:
            with self.assertRaisesRegex(ValueError, "outside the qualification"):
                staging.validate(shared, requested_at=requested, completed_at=finished)
        for validator, fixture in ((staging.validate, shared), (workstations.validate, systems)):
            with self.assertRaises(ValueError):
                validator(fixture, requested_at=start)
            with self.assertRaises(ValueError):
                validator(fixture, completed_at=start + 14400)

    def test_collectors(self):
        samples = [dict(second=i, cpu_seconds=0.4, peak_rss_bytes=i + 1) for i in range(60)]
        self.assertEqual(workstations.sample_minutes(samples), {"cpu_percent": [10.0], "peak_rss_bytes": [60]})
        with self.assertRaises(ValueError):
            workstations.sample_minutes(samples[1:])
        rows = (dict(phase="heartbeat", elapsed_ms=i, unexpected_5xx=i == 100) for i in range(101))
        self.assertEqual(staging.summarize_requests(rows)["heartbeat"],
                         dict(requests=101, p95_ms=95, p99_ms=99, unexpected_5xx=1))
