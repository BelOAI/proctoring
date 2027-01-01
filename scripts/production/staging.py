"""Offline validation of an approved, single-deployment staging exercise."""

from array import array
from collections import Counter, defaultdict
import math
import re
import statistics


RECORDINGS = 5000
VIEWERS = 50
DURATION_MS = 7200000
WINDOWS = 240
SOURCES = {"display", "camera", "microphone"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def count(value, minimum=0):
    require(type(value) is int and minimum <= value < 2**63, "invalid staging count or timestamp")
    return value


def number(value):
    require(type(value) in (int, float) and 0 <= value < 1e15 and math.isfinite(value),
            "invalid staging measurement")
    return value


def summarize_requests(records):
    """Reduce raw requests.jsonl samples from every load generator together.

    Use the same observations and inclusive percentile estimator as the
    disposable benchmark. Never average generators' reported percentiles.
    """
    elapsed = defaultdict(lambda: array("d"))
    errors = Counter()
    for row in records:
        require(isinstance(row, dict) and type(row.get("phase")) is str and row["phase"]
                and type(row.get("unexpected_5xx")) is bool, "malformed request observation")
        phase = row["phase"]
        elapsed[phase].append(number(row.get("elapsed_ms")))
        errors[phase] += row["unexpected_5xx"]
    phases = {}
    for phase, times in elapsed.items():
        cuts = statistics.quantiles(times, n=100, method="inclusive") if len(times) > 1 else [times[0]] * 99
        phases[phase] = {"requests": len(times), "unexpected_5xx": errors[phase],
                         "p95_ms": cuts[94], "p99_ms": cuts[98]}
    return phases


def check_requests(phases, objects):
    minimum = {"admission": RECORDINGS, "recording event": RECORDINGS, "heartbeat": RECORDINGS * WINDOWS,
               "archive registration": objects, "archive receipt": objects, "final manifest": RECORDINGS,
               "publisher renewal": VIEWERS, "viewer renewal": VIEWERS, "release viewer lease": VIEWERS}
    require(isinstance(phases, dict) and minimum.keys() <= phases.keys(), "missing control phase")
    for phase, row in phases.items():
        require(type(phase) is str and phase and isinstance(row, dict), "malformed control phase")
        requests = count(row.get("requests"), minimum.get(phase, 1))
        failures = count(row.get("unexpected_5xx"))
        p95, p99 = number(row.get("p95_ms")), number(row.get("p99_ms"))
        require(p95 <= 250 and p95 <= p99 <= 1000 and failures * 1000 <= requests,
                "per-phase latency or unexpected 5xx limit exceeded")


def check_queues(queues, objects, end):
    require(isinstance(queues, dict), "missing queue evidence")
    foreground = count(queues.get("foreground_finished_ms"), end)
    for name, expected in (("validation", objects), ("analysis", RECORDINGS)):
        queue = queues.get(name)
        require(isinstance(queue, dict), f"missing {name} queue")
        require(count(queue.get("submitted"), expected) == count(queue.get("completed"))
                and all(count(queue.get(field)) == 0 for field in ("pending", "failed", "dead_letter")),
                f"{name} queue did not reconcile")
        drained = count(queue.get("observed_empty_ms"), foreground)
        if name == "validation":
            require(drained - foreground <= 300000, "validation drain exceeded 300 seconds")
        require(count(queue.get("drain_ms")) == drained - foreground, f"inconsistent {name} drain")


def check_failover(failover, start, end):
    require(isinstance(failover, dict), "missing failover measurements")
    windows = []
    for name in ("api_replacement", "database_promotion", "worker_restart"):
        row = failover.get(name)
        require(isinstance(row, dict) and row.get("replacement_serving") is True,
                "missing or unsuccessful failover")
        interrupted = count(row.get("interrupted_ms"), start)
        recovered = count(row.get("recovered_ms"), interrupted + 1)
        require(recovered <= end, "failover outside the overlapping workload")
        windows.append((interrupted, recovered))
        count(row.get("in_flight"), 1)
        for key in ("lost_acknowledgements", "duplicate_results", "missing_events"):
            require(count(row.get(key)) == 0, "failover lost or duplicated acknowledged work")
    windows.sort()
    require(all(previous[1] <= current[0] for previous, current in zip(windows, windows[1:])),
            "expected separate failover exercises")
    require(failover["database_promotion"].get("old_primary_fenced") is True,
            "old primary still writable")
    require(failover["api_replacement"].get("cursor_resumed") is True, "change cursor not resumed")
    require(count(failover["worker_restart"].get("recovered_jobs"), 1)
            == failover["worker_restart"]["in_flight"], "unfinished worker claims")


def validate(data, *, requested_at=None, completed_at=None):
    """Reject hosted simulations, partitioned runs and incomplete staging evidence."""
    require(isinstance(data, dict) and data.get("scope") == "shared-staging"
            and data.get("real_object_store") is True and data.get("shared_livekit") is True
            and count(data.get("deployments")) == 1, "require one shared staging deployment")
    for field in ("raw_observations_sha256", "reconciliation_sha256"):
        value = data.get(field)
        require(type(value) is str and re.fullmatch("[0-9a-f]{64}", value) and value != "0" * 64,
                "missing evidence digest")
    require(data["raw_observations_sha256"] != data["reconciliation_sha256"], "reused staging digest")
    require(count(data.get("recordings")) == RECORDINGS and count(data.get("live_viewers")) == VIEWERS
            and count(data.get("fragment_seconds")) == 30, "wrong workload")
    start = max(count(data.get(field), 1) for field in ("latest_recording_start_ms", "latest_first_frame_ms"))
    end = min(count(data.get(field), 1) for field in ("earliest_recording_end_ms", "earliest_last_frame_ms"))
    require(end - start >= DURATION_MS, "recordings and live streams did not overlap for two hours")
    live = data.get("live")
    require(isinstance(live, dict) and all(count(live.get(key)) == VIEWERS for key in
            ("distinct_recorded_sessions", "renewed", "reconnected_with_frames", "leases_released"))
            and number(live.get("max_frame_gap_ms")) <= 15000, "incomplete live viewer continuity")
    sources = data.get("sources")
    require(isinstance(sources, dict) and sources.keys() == SOURCES, "missing recording source")
    objects = 0
    for name, source in sources.items():
        require(isinstance(source, dict), "malformed source measurements")
        fragments = count(source.get("objects"), RECORDINGS * WINDOWS)
        minimum = count(source.get("min_windows_per_session"), WINDOWS)
        require(fragments >= minimum * RECORDINGS and count(source.get("sessions")) == RECORDINGS,
                "insufficient source coverage")
        for key in ("distinct_objects", "verified_receipts", "matched_provider_checksums", "valid"):
            require(count(source.get(key)) == fragments, "incomplete source reconciliation")
        # Measure only the common two-hour window against the approved
        # per-source bitrate profile, excluding warmup and retries.
        target = count(source.get("target_bps_per_session"), 1)
        require(count(source.get("uploaded_bytes"), fragments) * 8 >= target * RECORDINGS * 7200,
                "approved sustained source bitrate not reached")
        objects += fragments
    require(count(data.get("matched_manifests")) == RECORDINGS
            and count(data.get("distinct_manifest_objects")) == objects
            and count(data.get("missing_or_duplicate_intervals")) == 0,
            "missing, duplicate or inconsistent manifests")
    check_requests(data.get("phases"), objects)
    # The foreground cannot finish before even the first recording ends,
    # regardless of when the common viewer interval stopped.
    check_queues(data.get("queues"), objects, data["earliest_recording_end_ms"])
    check_failover(data.get("failover"), start, end)
    if requested_at is not None or completed_at is not None:
        # Lab clocks are milliseconds. The authenticated envelope uses whole
        # Unix seconds, so a measurement in the final fraction is still valid.
        first = min(data["latest_recording_start_ms"], data["latest_first_frame_ms"])
        last = max(data["earliest_last_frame_ms"], data["queues"]["analysis"]["observed_empty_ms"],
                   data["queues"]["validation"]["observed_empty_ms"])
        require(count(requested_at, 1) * 1000 <= first and last < (count(completed_at, 1) + 1) * 1000,
                "staging measurements outside the qualification request")
