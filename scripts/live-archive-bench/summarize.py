"""Independently reconcile raw Docker load-test evidence and produce a compact JSON report."""
from collections import Counter, defaultdict
import csv
import json
from pathlib import Path
import statistics
import sys


def load(path):
    return json.loads(path.read_text())


def records(path):
    with path.open() as f:
        for line in f:
            yield json.loads(line)


def timings(root, errors):
    times = defaultdict(list)
    failed = Counter()
    for sample in records(root / "requests.jsonl"):
        times[sample["phase"]].append(sample["elapsed_ms"])
        failed[sample["phase"]] += int(sample["unexpected_5xx"])
    phases = {}
    for phase, values in times.items():
        cuts = statistics.quantiles(values, n=100, method="inclusive") if len(values)>1 else values*99
        phases[phase] = dict(requests=len(values), p95_ms=round(cuts[94], 2),
                             p99_ms=round(cuts[98], 2), unexpected_5xx=failed[phase])
        if cuts[94] > 250 or cuts[98] > 1000 or failed[phase] > len(values)*0.001:
            errors["SLO miss: " + phase] += 1
    return phases


def incomplete(root):
    # A hosted runner can reach its deadline while the client is still
    # uploading. Preserve its measured subset, without treating it as a pass.
    errors = Counter({"incomplete qualification evidence": 1})
    counts = Counter()
    if (root / "checkpoints.jsonl").exists():
        counts.update(row["kind"] for row in records(root / "checkpoints.jsonl"))
    last = None
    if (root / "queue.csv").exists():
        with (root / "queue.csv").open() as stream:
            last = next(reversed(list(csv.DictReader(stream))), None)
    phases = timings(root, errors) if (root / "requests.jsonl").exists() else {}
    return dict(status="fail", scope="incomplete-docker-fixture", directory=root.name,
                receipts=counts["verified_receipts"], manifests=counts["accepted_manifests"],
                last_sample=last, phases=phases, errors=dict(errors))


def summarize(root):
    if not (root / "mixed-smoke.json").exists():
        return incomplete(root)
    report = load(root / "mixed-smoke.json")
    if "completed_sessions" not in report or not all(
            (root / name).exists() for name in ("checkpoints.jsonl", "requests.jsonl", "queue.csv")):
        partial = incomplete(root)
        for name, count in Counter(report.get("failures", [])).items():
            partial["errors"][name] = count
        return partial
    errors = Counter(report.get("failures", []))
    n = report["requested_concurrent_sessions"]
    views = report["requested_concurrent_views"]
    mode = report.get("analysis", "none")
    if not report.get("source_sha") or load(root / "server-image.json")["source_sha"] != report["source_sha"]:
        errors["image revision mismatch"] += 1
    ids = defaultdict(set)
    for checkpoint in records(root / "checkpoints.jsonl"):
        seen = ids[checkpoint["kind"]]
        if checkpoint["id"] in seen:
            errors["duplicate checkpoint"] += 1
        seen.add(checkpoint["id"])
    manifests = len(ids["accepted_manifests"])
    receipts = len(ids["verified_receipts"])
    if (manifests, receipts) != (n, n * 6):
        errors["checkpoint loss"] += 1
    sessions = report["completed_sessions"]
    frames = [r["frames_decoded_during_archiving"] for r in sessions if r["renewed_and_reconnected"]]
    if len(frames) != views or not all(x > 0 for x in frames):
        errors["missing live evidence"] += 1
    valid = sum(r["valid_media_objects"] for r in sessions)
    if len({r["session_id"] for r in sessions}) != n or valid != 6*n:
        errors["validation incomplete"] += 1

    phases = timings(root, errors)
    if any(phases.get(phase, {}).get("requests") != expected for phase, expected in
           [("admission", n), ("recording event", n), ("archive registration", 6*n),
            ("archive receipt", 6*n), ("final manifest", n), ("release viewer lease", views)]):
        errors["request reconciliation failed"] += 1
    with (root / "queue.csv").open() as stream:
        samples = list(csv.DictReader(stream))
    peak = max((int(r["pending"]) for r in samples), default=None)
    if not samples or int(samples[-1]["valid"]) != 6*n or int(samples[-1]["failed"]):
        errors["incomplete DB evidence"] += 1

    deadlocks = int(samples[-1]["deadlocks"]) if samples and "deadlocks" in samples[-1] else None
    if deadlocks:
        errors["database deadlocks"] += deadlocks

    uploads = root / "uploads.jsonl"
    throughput = None
    if uploads.exists():
        sent, transferred = set(), 0
        start, end = float("inf"), 0
        sources = Counter()
        for row in records(uploads):
            start = min(start, row["epoch"] - row["elapsed_seconds"])
            end = max(end, row["epoch"])
            sent.add(row["object_id"])
            sources[row["source"]] += 1
            transferred += row["bytes"]
        if sent != ids["verified_receipts"] or sources != dict.fromkeys(
                ("display:0","camera:0","microphone:0"), 2*n):
            errors["storage reconciliation failed"] += 1
        if end > start:
            throughput = round(transferred/(end-start), 2)

    analysis = None
    if mode != "none":
        if not (root / "analysis.json").exists():
            return incomplete(root)
        analysis = load(root / "analysis.json")
        if analysis["status"] != "pass" or analysis["screen_ocr"] != (mode == "on"):
            errors["analysis reconciliation failed"] += 1
    return dict(status="pass" if not errors and report["status"] == "pass" else "fail",
                source_sha=report["source_sha"], scope="docker-fixture", workers=report["validation_workers"],
                resources=load(root / "docker-resources.json"), requested_sessions=n, completed_sessions=len(sessions),
                reconnected_views=len(frames), frames=sum(frames), min_frames=min(frames, default=0),
                receipts=receipts, manifests=manifests, validated=valid, peak_sampled_pending=peak, db_deadlocks=deadlocks,
                foreground_seconds=report["foreground_seconds"], validation_poll_seconds=report["queue_drain_seconds"],
                uploaded_bytes_per_second=throughput, analysis=analysis, phases=phases, errors=dict(errors))


if __name__ == "__main__":
    results = [summarize(Path(name)) for name in sys.argv[1:]]
    print(json.dumps(results, indent=2))
    raise SystemExit(int(not results or any(row["status"] != "pass" for row in results)))
