"""Validate only the disposable GitHub Actions archive and live-view smoke."""

if __package__:
    from .publication import positive_id, require, valid_hex
else:
    # The offline rollout helper invokes gate.py with python -I.
    from publication import positive_id, require, valid_hex


PROFILE = "github-actions-functional-v1"
SECONDS = 90
RECORDINGS = 4
WINDOWS = SECONDS // 30
OBJECTS = RECORDINGS * WINDOWS * 3
REQUESTS = {
    "admission": RECORDINGS, "recording event": RECORDINGS, "heartbeat": RECORDINGS * WINDOWS,
    "archive registration": OBJECTS, "archive receipt": OBJECTS, "final manifest": RECORDINGS,
    "API": 3, "publisher renewal": 1, "viewer renewal": 1, "revoke sharing": 1,
    "release viewer lease": 1,
}


def count(value, minimum=0):
    require(type(value) is int and minimum <= value < 2**63, "Invalid smoke count")
    return value


def number(value):
    require(type(value) in (int, float) and 0 <= value < 1e15, "Invalid smoke measurement")
    return value


def check_requests(phases):
    require(isinstance(phases, dict) and phases.keys() == REQUESTS.keys(), "Unexpected control phases")
    for phase, row in phases.items():
        require(isinstance(phase, str) and phase and isinstance(row, dict)
                and set(row) == {"requests", "unexpected_5xx", "p95_ms", "p99_ms"},
                "Malformed control phase")
        requests = count(row["requests"], REQUESTS[phase])
        failures = count(row["unexpected_5xx"])
        p95, p99 = number(row["p95_ms"]), number(row["p99_ms"])
        require(p95 <= 250 and p95 <= p99 <= 1000 and failures * 1000 <= requests,
                "Per-phase latency or unexpected 5xx limit exceeded")


def check_analysis(analysis, end, completed_at):
    require(isinstance(analysis, dict) and set(analysis) == {
            "status", "analysis_workers", "screen_ocr", "validation_drain_upper_seconds",
            "analysis_drain_upper_seconds", "peak_sampled_validation_backlog",
            "peak_sampled_analysis_backlog", "last_sample"}
            and analysis["status"] == "pass" and analysis["screen_ocr"] is True
            and count(analysis["analysis_workers"]) == 4, "Incomplete smoke analysis")
    require(number(analysis["validation_drain_upper_seconds"]) <= 300
            and analysis["validation_drain_upper_seconds"] < completed_at + 1 - end
            and number(analysis["analysis_drain_upper_seconds"]) < completed_at + 1 - end
            and count(analysis["peak_sampled_validation_backlog"]) <= OBJECTS
            and count(analysis["peak_sampled_analysis_backlog"]) <= RECORDINGS,
            "Invalid smoke queue observations")
    sample = analysis["last_sample"]
    expected = {"verified": OBJECTS, "valid": OBJECTS, "manifests": RECORDINGS,
                "jobs_complete": RECORDINGS, "windows": RECORDINGS, "ocr": RECORDINGS,
                "failed": 0, "pending": 0, "jobs_pending": 0, "dead_letter": 0, "deadlocks": 0}
    require(isinstance(sample, dict) and set(sample) == expected.keys() | {"epoch", "retried"}
            and count(sample["retried"]) <= RECORDINGS
            and all(count(sample[k]) == value for k, value in expected.items()),
            "Unreconciled smoke receipts, manifests or jobs")
    require(end <= number(sample["epoch"]) < completed_at + 1, "Smoke queues outside collection")


def validate(data, *, source_sha, requested_at, completed_at):
    """Recheck the exact single-shard result emitted by check_soak.inspect."""
    require(isinstance(data, dict) and set(data) == {
            "shard", "sha", "epoch", "seconds", "participants", "viewers", "objects",
            "decoded", "bytes", "max_gap", "max_delay", "errors", "phases", "analysis"}
            and valid_hex(source_sha, 40) and data["sha"] == source_sha and data["errors"] == {},
            "Missing, failed or unrelated functional smoke")
    require(count(data["shard"]) == 0 and count(data["participants"]) == RECORDINGS
            and count(data["viewers"]) == 1 and count(data["seconds"]) == SECONDS
            and count(data["objects"]) == OBJECTS and count(data["bytes"], OBJECTS) <= OBJECTS * 64 * 1024**2,
            "Unexpected smoke workload")
    require(count(data["decoded"]) > 0 and 0 < number(data["max_gap"]) <= 15
            and number(data["max_delay"]) < 30, "Incomplete live or upload observations")
    start = data["epoch"]
    require(positive_id(start) and positive_id(requested_at) and positive_id(completed_at)
            and requested_at <= start <= completed_at - SECONDS,
            "Smoke outside the qualification interval")
    check_requests(data["phases"])
    check_analysis(data["analysis"], start + SECONDS, completed_at)
