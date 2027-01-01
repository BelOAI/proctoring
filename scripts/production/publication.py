"""Record immutable inputs for later lab qualification, without granting approval."""
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import sys

if __package__:
    from .pilot import TARGETS
else:
    from pilot import TARGETS


COMPONENTS = {"server", "analysis-worker", "platform-entitlements"}
VERSION = r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def decode(raw):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), "Duplicate JSON key")
        return obj

    value = json.loads(raw, object_pairs_hook=unique)
    json.dumps(value, allow_nan=False)  # Also reject overflowing exponents.
    return value


def valid_hex(value, length=64):
    return (isinstance(value, str) and len(value) == length and value != "0" * length
            and re.fullmatch("[a-f0-9]+", value))


def positive_id(value):
    return type(value) is int and 0 < value < 2**63


def digest_map(value, keys):
    require(isinstance(value, dict) and set(value) == keys and all(map(valid_hex, value.values())),
            "Missing or invalid artifact hashes")


def validate_record(data, *, desktop):
    require(isinstance(data, dict) and set(data) == {"source_sha", "version", "images", "repack",
            "chart_sha256", "run_id", "run_attempt"} and positive_id(data["run_id"])
            and positive_id(data["run_attempt"]) and valid_hex(data["source_sha"], 40)
            and isinstance(data["version"], str) and re.fullmatch(VERSION, data["version"])
            and valid_hex(data["chart_sha256"]), "Invalid publisher metadata")
    require(isinstance(data["images"], dict) and set(data["images"]) == COMPONENTS,
            "Incomplete service images")
    for name, image in data["images"].items():
        prefix = f"ghcr.io/beloai/proctoring-{name}@sha256:"
        require(isinstance(image, str) and image.startswith(prefix) and valid_hex(image[len(prefix):]),
                "Unpinned service image")
    expected = set.union(*TARGETS.values()) if desktop else set()
    require(isinstance(data["repack"], dict) and set(data["repack"]) == expected,
            "Incomplete desktop repack inventory")
    for item in data["repack"].values():
        digest_map(item, {"sha256", "base_executable"})


def file_digest(path, opener=open):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size > 0,
            "Missing or empty published file")
    h = hashlib.sha256()
    with opener(path, "rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def record(directory, server):
    manifest = decode((directory / ("manifest.json" if server else "build-manifest.json")).read_bytes())
    version = manifest["version"]
    require(isinstance(version, str) and re.fullmatch(VERSION, version), "Invalid release version")
    chart = directory / f"proctoring-{version}.tgz"
    source = os.environ["GITHUB_SHA"] if server else os.environ["RELEASE_SOURCE_SHA"]
    run = int(os.environ["GITHUB_RUN_ID"])
    run_url = f"https://github.com/BelOAI/proctoring/actions/runs/{run}"
    desktop = {}
    if server:
        require(manifest["source_sha"] == source and manifest["ghcr_promotion_verified"] is True
                and manifest["workflow_run_url"] == run_url, "Unexpected server publication")
        images = {k: v["reference"] for k, v in manifest["images"].items()}
        for key, image in manifest["images"].items():
            require(image["digest"] == images[key].partition("@")[2]
                    and image["platforms"] == ["linux/amd64"], "Inconsistent promoted image")
    else:
        require(manifest["source_commit"] == manifest["github_actions"]["source_sha"] == source
                and manifest["publisher_workflow_source_commit"] == os.environ["GITHUB_SHA"]
                and manifest["release_workflow"] == run_url, "Unexpected release publication")
        names = {"server": "container", "platform-entitlements": "platform_entitlements",
                 "analysis-worker": "analysis_worker"}
        require(all(manifest[name + "_source_commit"] == source for name in names.values()),
                "Unexpected image revision")
        images = {k: manifest[v + "_image"] + "@" + manifest[v + "_digest"] for k, v in names.items()}
        targets = set.union(*TARGETS.values())
        by_file = {f"repack-{target}-{version}.bin.gz": target for target in targets}
        for item in manifest["repack"]["inputs"]:
            target = by_file.get(item["file"])
            require(target and target not in desktop and item["version"] == version
                    and item["source_sha"] == source, "Invalid desktop provisioning input")
            path = directory / item["file"]
            require(item["sha256"] == file_digest(path)
                    and item["base_executable"] == file_digest(path, gzip.open),
                    "Provisioning bytes differ from build report")
            desktop[target] = {key: item[key] for key in ("sha256", "base_executable")}
    result = dict(source_sha=source, version=version, images=images, repack=desktop,
                  chart_sha256=file_digest(chart), run_id=run, run_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]))
    validate_record(result, desktop=not server)
    return result


if __name__ == "__main__":
    require(sys.argv[2] in {"server", "desktop"}, "Unknown publication type")
    print(json.dumps(record(Path(sys.argv[1]), sys.argv[2] == "server"), sort_keys=True))
