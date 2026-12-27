"""Reconcile the dedicated Docker DB against the submitted fixture, never production."""
import csv
import json
import os
from pathlib import Path
import sys


def reconcile(samples, count, recovery, foreground, objects=6, workers=2):
    expected = count if recovery else 0
    row = samples[-1]
    if (row["failed"] or row["dead_letter"] or row["manifests"] != count or
            row["verified"] != count * objects or row["windows"] != expected):
        status = "fail"
    elif row["pending"] or row["jobs_pending"]:
        status = "pending"
    elif (row["valid"] != count * objects or row["jobs_complete"] != count or
          row["ocr"] != expected):
        status = "fail"
    else:
        status = "pass"

    def elapsed(field, total):
        # First successful observation is an upper bound, not a precise drain time.
        return next((round(max(0, item["epoch"] - foreground), 3)
                     for item in samples if item[field] == total), None)

    return {"status": status, "analysis_workers": workers, "screen_ocr": recovery,
            "validation_drain_upper_seconds": elapsed("valid", count * objects),
            "analysis_drain_upper_seconds": elapsed("jobs_complete", count),
            "peak_sampled_validation_backlog": max(i["pending"] for i in samples),
            "peak_sampled_analysis_backlog": max(i["jobs_pending"] for i in samples),
            "last_sample": row}


if __name__ == "__main__":
    root, count, mode = sys.argv[1:]
    root = Path(root)
    with (root / "queue.csv").open() as stream:
        samples = [{k: float(v) if k == "epoch" else int(v) for k, v in r.items()}
                   for r in csv.DictReader(stream)]
    result = reconcile(samples, int(count), mode == "on",
                       json.loads((root / "foreground.json").read_text())["epoch"],
                       int(os.getenv("BENCH_OBJECTS", "6")), int(os.getenv("BENCH_WORKERS", "2")))
    (root / "analysis.json").write_text(json.dumps(result, indent=2) + "\n")
    print(result)
    raise SystemExit({"pass": 0, "fail": 1, "pending": 2}[result["status"]])
