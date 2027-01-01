"""Record immutable inputs for later lab qualification, without granting approval."""
import hashlib
import json
import os
from pathlib import Path
import sys

if __package__:
    from .pilot import TARGETS
else:
    from pilot import TARGETS


def record(directory, server):
    manifest = json.loads((directory / ("manifest.json" if server else "build-manifest.json")).read_bytes())
    version = manifest["version"]
    chart = directory / f"proctoring-{version}.tgz"
    source = os.environ.get("RELEASE_SOURCE_SHA", os.environ["GITHUB_SHA"])
    if server:
        if manifest["source_sha"] != source or manifest["ghcr_promotion_verified"] is not True:
            raise ValueError("Unexpected server publication")
        images = {k: v["reference"] for k, v in manifest["images"].items()}
        desktop = {}
    else:
        if manifest["source_commit"] != source or manifest["github_actions"]["source_sha"] != source:
            raise ValueError("Unexpected release publication")
        names = {"server": "container", "platform-entitlements": "platform_entitlements",
                 "analysis-worker": "analysis_worker"}
        images = {k: manifest[v + "_image"] + "@" + manifest[v + "_digest"] for k, v in names.items()}
        targets = set.union(*TARGETS.values())
        by_file = {f"repack-{target}-{version}.bin.gz": target for target in targets}
        desktop = {}
        for item in manifest["repack"]["inputs"]:
            target = by_file[item["file"]]
            if target in desktop or item["version"] != version or item["source_sha"] != source:
                raise ValueError("Invalid desktop provisioning input")
            desktop[target] = {key: item[key] for key in ("sha256", "base_executable")}
        if set(desktop) != targets:
            raise ValueError("Missing desktop provisioning inputs")
    return dict(source_sha=source, version=version, images=images, repack=desktop,
                chart_sha256=hashlib.sha256(chart.read_bytes()).hexdigest(),
                run_id=int(os.environ["GITHUB_RUN_ID"]), run_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]))


if __name__ == "__main__":
    print(json.dumps(record(Path(sys.argv[1]), sys.argv[2] == "server"), sort_keys=True))
