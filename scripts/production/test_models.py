"""Synthetic shape tests. These values do not qualify any actual deployment."""
import copy
import hashlib
import json
import unittest

if __package__:
    from .models import validate
else:
    from models import validate


def report():
    # The fixtures use hashes only. No input media, labels or output text leave the lab.
    manifest = json.dumps(["1"*64, "3"*64], separators=(",", ":")).encode()
    shared = dict(hardware_sha256="a"*64, labels_sha256=hashlib.sha256(manifest).hexdigest(),
                  runtime_sha256="c"*64, metric="f1")
    limit = dict(shared, compatibility_approved=True, min_quality=.8, case_count=2,
                 max_peak_rss_mib=100, max_p95_cpu_percent=10, max_p95_latency_ms=20)
    measured = dict(shared, compatible=True, peak_rss_mib=100, p95_cpu_percent=10,
                    p95_latency_ms=20, resource_samples_sha256="8"*64,
                    cases=[dict(case_sha256="1"*64, output_sha256="2"*64, score=.9),
                           dict(case_sha256="3"*64, output_sha256="4"*64, score=.7)])
    model = dict(model_sha256="d"*64, version="1.0", approval_sha256="e"*64)
    return dict(enabled_models={"fixture": "d"*64},
                profiles={"fixture": dict(model, usage_approved=True, targets={"linux": limit})},
                measurements={"fixture": dict(model, targets={"linux": measured})})


class ModelEvidenceTests(unittest.TestCase):
    def test_complete(self):
        validate(report())

    def test_detector_and_target_name_limit(self):
        for size in (100, 101):
            for target in (False, True):
                sample = report()
                if target:
                    groups = [sample[k]["fixture"]["targets"] for k in ("profiles", "measurements")]
                else:
                    groups = list(sample.values())
                for group in groups:
                    group["a" * size] = group.pop("linux" if target else "fixture")
                with self.subTest(size=size, target=target):
                    if size == 100:
                        validate(sample)
                    else:
                        with self.assertRaises(ValueError):
                            validate(sample)

    def test_reject(self):
        sample = report()
        profile = sample["profiles"]["fixture"]
        measured = sample["measurements"]["fixture"]
        limit = profile["targets"]["linux"]
        actual = measured["targets"]["linux"]
        for obj, key, bad in [
            (sample, "enabled_models", {}), (sample, "measurements", {"other": measured}),
            (profile, "usage_approved", False), (profile, "targets", {}), (measured, "version", "2"),
            (measured, "model_sha256", "f"*64), (measured, "approval_sha256", None),
            (limit, "min_quality", None), (limit, "max_p95_latency_ms", None),
            (limit, "compatibility_approved", False), (actual, "peak_rss_mib", 101),
            (actual, "p95_cpu_percent", float("nan")), (actual, "p95_latency_ms", True),
            (actual, "hardware_sha256", "5"*64), (actual, "runtime_sha256", "9"*64),
            (actual, "labels_sha256", None), (actual, "cases", []),
            (actual, "resource_samples_sha256", limit["labels_sha256"]),
            (actual, "resource_samples_sha256", limit["runtime_sha256"]),
            (actual, "cases", [actual["cases"][0]] * 2),
            (actual["cases"][0], "case_sha256", "5"*64),
            (actual["cases"][0], "score", 0), (actual["cases"][0], "score", float("inf")),
            (actual["cases"][0], "output_sha256", "0"*64),
        ]:
            with self.subTest(key=key):
                original = obj[key]
                obj[key] = bad
                with self.assertRaises(ValueError):
                    validate(copy.deepcopy(sample))
                obj[key] = original
