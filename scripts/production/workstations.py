"""Physical workstation measurements from a trusted lab. No device access in CI."""

import math
import re
import statistics


PLATFORMS = ("windows-x64", "macos-arm64", "macos-x64", "linux-x11", "linux-wayland")
INSTALLERS = {"windows-x64", "macos-arm64", "macos-x64", "linux-x64"}
EXERCISES = ("sign_in", "permission_denied", "permission_granted", "operator_confirmed_prompts",
             "device_removed", "device_restored", "sleep_resume", "disk_pressure", "upload_recovery",
             "gaps_reconciled", "playback_verified")
MANAGED = ("prelogin_denied", "managed_logout", "managed_reboot", "account_isolation",
           "credential_renewal", "ssh_start_stop_submit")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def number(value, minimum=0, maximum=1e15):
    require(type(value) in (int, float) and minimum <= value <= maximum and math.isfinite(value),
            "missing or out-of-range workstation measurement")
    return value


def count(value, minimum=0):
    require(type(value) is int and value >= minimum, "invalid workstation count")
    return value


def sample_minutes(samples):
    """Reduce one-second process-tree observations into complete minute windows.

    Each row gives the zero-based elapsed second, aggregate CPU time used
    during that second (seconds), and process-tree peak RSS in bytes.
    """
    cpu, rss = [], []
    busy = []
    peak = 0
    for second, row in enumerate(samples):
        require(isinstance(row, dict) and count(row.get("second")) == second, "missing sampler interval")
        busy.append(number(row.get("cpu_seconds"), 0, 4))
        peak = max(peak, count(row.get("peak_rss_bytes"), 1))
        if len(busy) == 60:
            cpu.append(math.fsum(busy) * 100 / (60 * 4))
            rss.append(peak)
            busy.clear()
            peak = 0
    require(cpu and not busy, "incomplete process measurements")
    return {"cpu_percent": cpu, "peak_rss_bytes": rss}


def p95(samples):
    return statistics.quantiles(samples, n=100, method="inclusive")[94]


def check_pressure(events, duration):
    require(isinstance(events, list) and len(events) >= 2, "missing repeated pressure exercise")
    previous = -1
    for event in events:
        require(isinstance(event, dict), "invalid pressure exercise")
        pressure, pause, healthy, lightweight, camera, screen, output = (
            count(event.get(field)) for field in (
                "pressure_ms", "pause_ms", "healthy_ms", "lightweight_ms", "camera_ms",
                "screen_ms", "fresh_output_ms")
        )
        require(previous < pressure <= pause < healthy < lightweight < camera < screen <= output < duration * 1000,
                "missing or unordered suspension and recovery")
        # No new work may be admitted on the pressure sample. In-flight
        # tasks may finish, so require fresh output after full recovery.
        require(pause - pressure <= 500 and count(event.get("starts_while_paused")) == 0,
                "detector did not immediately suspend")
        require(lightweight - healthy >= 5000 and camera - healthy >= 10000 and screen - healthy >= 15000,
                "premature detector recovery")
        previous = output


def check_run(run, displays, minutes):
    require(isinstance(run, dict), "missing physical recording profile")
    require(count(run.get("displays")) == displays and count(run.get("width")) == 1920
            and count(run.get("height")) == 1080 and run.get("camera") is True
            and run.get("microphone") is True and type(run.get("system_audio")) is bool
            and (displays == 2 or run["system_audio"]),
            "wrong source mix")
    duration = count(run.get("duration_seconds"), minutes * 60)
    require(duration % 60 == 0 and run.get("whole_process_tree") is True,
            "measure complete minutes of all client processes")
    for name in ("cpu_percent", "peak_rss_bytes", "absolute_drift_ms"):
        series = run.get(name)
        expected = duration // (30 if name == "absolute_drift_ms" else 60)
        require(isinstance(series, list) and len(series) == expected, f"incomplete {name}")
        if name == "peak_rss_bytes":
            require(max(count(value, 1) for value in series) <= 512 * 1024 ** 2, "RSS exceeded 512 MiB")
        elif name == "cpu_percent":
            require(p95([number(value, 0, 100) for value in series]) <= 10, "CPU p95 exceeded 10%")
        else:
            drift = [number(value) for value in series]
            require(max(drift) <= 100 if displays == 2 else p95(drift) <= 150, "clock drift exceeded limit")
    expected_fragments = duration // 30 * (displays + 2 + int(run["system_audio"]))
    objects = count(run.get("objects"), expected_fragments)
    require(count(run.get("verified_receipts")) == objects == count(run.get("manifest_objects"))
            and count(run.get("checksum_mismatches")) == 0 and count(run.get("unexplained_gap_ms")) == 0,
            "unreconciled recording")
    for phase in ("live", "finalization"):
        metrics = run.get(phase)
        require(isinstance(metrics, dict), f"missing {phase} measurements")
        count(metrics.get("peak_rss_bytes"), 1)
        number(metrics.get("cpu_percent"), 0, 100)
        number(metrics.get("duration_ms"), 1)
    check_pressure(run.get("pressure_cycles"), duration)


def validate(data, *, requested_at=None, completed_at=None):
    """Raise ValueError unless all physical platforms have complete, passing runs."""
    require(isinstance(data, dict) and isinstance(data.get("platforms"), dict)
            and set(data["platforms"]) == set(PLATFORMS), "incomplete physical platform matrix")
    installers = data.get("installers")
    require(isinstance(installers, dict) and set(installers) == INSTALLERS
            and all(type(value) is str and re.fullmatch("[0-9a-f]{64}", value) and value != "0" * 64
                    for value in installers.values()) and len(set(installers.values())) == len(INSTALLERS),
            "missing or reused signed installer")
    digests = set()
    for platform, evidence in data["platforms"].items():
        require(isinstance(evidence, dict) and evidence.get("physical_devices") is True
                and count(evidence.get("cores")) == 4 and count(evidence.get("ram_gib")) == 8,
                f"{platform} requires physical devices on the reference hardware")
        target = "linux-x64" if platform.startswith("linux-") else platform
        require(evidence.get("package_sha256") == installers[target], "wrong workstation package")
        digest = evidence.get("evidence_sha256")
        require(type(digest) is str and re.fullmatch("[0-9a-f]{64}", digest)
                and digest != "0" * 64 and digest not in digests and digest not in installers.values(),
                "missing or reused workstation evidence digest")
        digests.add(digest)
        exercises = EXERCISES + (MANAGED if platform.startswith("linux-") else ())
        require(all(evidence.get(name) is True for name in exercises), f"incomplete exercises on {platform}")
        check_run(evidence.get("two_displays"), 2, 240)
        check_run(evidence.get("four_displays"), 4, 120)
        if requested_at is not None or completed_at is not None:
            # Independent machines may run concurrently. Even then the
            # longest individual recording must fit the authenticated span.
            longest = max(evidence[k]["duration_seconds"] for k in ("two_displays", "four_displays"))
            require(count(completed_at, 1) - count(requested_at, 1) >= longest,
                    "qualification completed before workstation recording could finish")
