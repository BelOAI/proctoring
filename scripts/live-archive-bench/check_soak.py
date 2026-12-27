"""Fail closed on missing batches, non-overlapping clocks, lost receipts or stalled viewers."""
from collections import Counter
import csv
import json
from pathlib import Path
import sys
from summarize import load, records, timings


def layout(i):
    return 312 + (i < 8), 3 + (i < 2)


def inspect(root, run, i, seconds, sha, expected=None):
    n, v = expected or layout(i)
    per_session = seconds // 10
    count = n * per_session
    assert run["shard"] == i and run["seconds"] == seconds and run["sha"] == sha
    assert load(root / "server-image.json")["source_sha"] == sha
    start = run["epoch"]
    end = start + seconds
    assert load(root / "ready.json")["ready"] < start
    archive = run["records"]
    assert len(archive) == len({r["session"] for r in archive}) == n
    assert all(r["completed"] >= end and r["max_delay"] < 30 for r in archive)
    live = run["live"]
    assert len(live) == len({r["session"] for r in live}) == v
    assert {r["session"] for r in live} <= {r["session"] for r in archive}
    assert all(r["first"] <= start < r["reconnected"] < end <= r["last"]
               and 0 < r["gap"] <= 15 and r["frames"] > 0 for r in live)
    with (root / "database.csv").open() as f:
        db = list(csv.reader(f))
    assert len(db) == n and sorted(db) == sorted([
        [r["session"], r["manifest"], str(per_session), r["digest"], "t"] for r in archive])
    assert run["counts"] == {"verified_receipts": count, "accepted_manifests": n}
    receipts, manifests = set(), set()
    for row in records(root / "checkpoints.jsonl"):
        ids = {"verified_receipts": receipts, "accepted_manifests": manifests}[row["kind"]]
        assert row["id"] not in ids
        ids.add(row["id"])
    assert len(receipts) == count and manifests == {r["manifest"] for r in archive}
    slots = Counter()
    for row in records(root / "uploads.jsonl"):
        receipts.remove(row["object_id"])
        assert row["bytes"] == run["bytes_per_segment"][row["source"]]
        assert start+29 <= row["epoch"] <= end+60
        slots[row["source"]] += 1
    assert not receipts and slots == {k+":0": count//3 for k in ("display", "camera", "microphone")}
    analysis = load(root / "analysis.json")
    last = analysis["last_sample"]
    assert analysis["status"] == "pass" and not last["deadlocks"]
    assert last["verified"] == last["valid"] == count
    assert last["manifests"] == last["jobs_complete"] == last["ocr"] == n
    assert analysis["validation_drain_upper_seconds"] <= 300
    assert (root / "resources.csv").stat().st_size > 0
    errors = Counter()
    phases = timings(root, errors)
    for phase, minimum in [("admission", n), ("recording event", n), ("heartbeat", count//3),
                           ("archive registration", count), ("archive receipt", count),
                           ("final manifest", n), ("release viewer lease", v),
                           ("publisher renewal", v), ("viewer renewal", v)]:
        assert phases[phase]["requests"] >= minimum
    return dict(shard=i, sha=sha, epoch=start, seconds=seconds, participants=n, viewers=v,
                objects=count, decoded=sum(x["frames"] for x in live),
                max_gap=max(x["gap"] for x in live), max_delay=max(x["max_delay"] for x in archive),
                bytes=sum(run["bytes_per_segment"].values()) * count//3,
                phases=phases, errors=dict(errors), analysis=analysis)


def aggregate(rows, full, sha, smoke=False):
    assert not (full and smoke)
    assert len(rows) == (1 if smoke else 16 if full else 2)
    assert len({r["epoch"] for r in rows}) == 1
    for i, row in enumerate(sorted(rows, key=lambda x: x["shard"])):
        assert row["shard"] == i and row["sha"] == sha
        assert (row["participants"], row["viewers"]) == ((4, 1) if smoke else layout(i))
        assert row["seconds"] == (7200 if full else 90)
        assert row["objects"] == row["participants"] * row["seconds"]//10
        assert not row["errors"] and row["analysis"]["status"] == "pass"
    totals = {k: sum(r[k] for r in rows) for k in ("participants", "viewers", "objects", "decoded", "bytes")}
    return dict(scope="smoke" if smoke else "partitioned-docker" if full else "pilot", sha=sha, epoch=rows[0]["epoch"],
                seconds=rows[0]["seconds"], shards=len(rows), **totals)


if __name__ == "__main__":
    assert __debug__
    mode, root, sha, batches, *index = sys.argv[1:]
    root = Path(root)
    assert batches in ("240", "3")
    if mode == "shard":
        result = inspect(root, load(root / "load.json"), int(index[0]), 30*int(batches), sha)
        (root / "result.json").write_text(json.dumps(result, indent=2))
        print(result)
        assert not result["errors"]
    else:
        result = aggregate([load(p) for p in root.glob("*/result.json")], batches == "240", sha)
        (root / "total.json").write_text(json.dumps(result, indent=2))
        print(result)
