"""Validate measured detector results against the separately pinned deployment profiles."""
import hashlib
import json
import math
import re


def require(condition, message):
    if not condition:
        raise ValueError(message)


def record(data, key):
    value = data.get(key)
    require(isinstance(value, dict) and value, f"Missing {key}")
    return value


def identifier(value, limit=128):
    require(isinstance(value, str) and len(value) <= limit and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", value),
            "Invalid identifier")
    return value


def digest(value):
    require(isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value) and value != "0"*64,
            "Invalid evidence digest")
    return value


def positive(value):
    require(type(value) in (int, float) and 0 < value < 1e15, "Missing or invalid positive threshold or measurement")
    return value


def validate_target(profile, actual):
    require(profile.get("compatibility_approved") is True and actual.get("compatible") is True,
            "Unapproved or incompatible target")
    for key in ("hardware_sha256", "labels_sha256", "runtime_sha256"):
        require(digest(profile.get(key)) == actual.get(key), f"Unexpected {key}")
    require(identifier(profile.get("metric")) == actual.get("metric"), "Different quality metric")
    minimum = positive(profile.get("min_quality"))
    require(minimum <= 1, "Quality must be normalized")
    for name in ("peak_rss_mib", "p95_cpu_percent", "p95_latency_ms"):
        limit = positive(profile.get("max_" + name))
        require(positive(actual.get(name)) <= limit, f"Exceeded {name}")
        if name == "p95_cpu_percent":
            require(limit <= 100, "CPU cap exceeds machine capacity")
    samples = digest(actual.get("resource_samples_sha256"))
    require(samples not in (profile["labels_sha256"], profile["hardware_sha256"], profile["runtime_sha256"]),
            "Expected resource samples, received a profile input digest")
    count = profile.get("case_count")
    require(type(count) is int and count > 0, "Missing labelled case count")
    cases = actual.get("cases")
    require(isinstance(cases, list) and len(cases) == count, "Incomplete labelled case coverage")
    labels = set()
    scores = []
    for case in cases:
        require(isinstance(case, dict), "Missing case")
        labels.add(digest(case.get("case_sha256")))
        digest(case.get("output_sha256"))
        score = case.get("score")
        require(type(score) in (int, float) and 0 <= score <= 1, "Invalid quality score")
        scores.append(score)
    require(len(labels) == count, "Duplicate case")
    # A case ID commits to both the input and its approved annotation.
    manifest = json.dumps(sorted(labels), separators=(",", ":")).encode()
    require(hashlib.sha256(manifest).hexdigest() == profile["labels_sha256"],
            "Unexpected labelled cases")
    require(math.fsum(scores) / count >= minimum, "Below quality threshold")


def validate(data):
    require(isinstance(data, dict), "Expected a production model report")
    enabled = record(data, "enabled_models")
    profiles = record(data, "profiles")
    measurements = record(data, "measurements")
    require(enabled.keys() == profiles.keys() == measurements.keys(), "Unexpected detector set")
    for name, sha in enabled.items():
        identifier(name, 100)
        profile = record(profiles, name)
        actual = record(measurements, name)
        require(digest(sha) == profile.get("model_sha256") == actual.get("model_sha256"),
                "Model bytes differ from approved profile")
        require(identifier(profile.get("version")) == actual.get("version"), "Model version mismatch")
        require(profile.get("usage_approved") is True and
                digest(profile.get("approval_sha256")) == actual.get("approval_sha256"),
                "Missing model use approval")
        targets = record(profile, "targets")
        measured = record(actual, "targets")
        require(targets.keys() == measured.keys(), "Deployment target mismatch")
        for target in targets:
            identifier(target, 100)
            validate_target(record(targets, target), record(measured, target))
