"""Attach only qualified universal executables from this exact release run."""
import gzip
import json
import os
from pathlib import Path
import shutil
import sys

from repack import TARGETS, VERSION, EXAMPLES, checked, configuration, digest, filename, provision


def attach(root, dist, sha):
    if {p.name for p in root.iterdir()} != {"repack-release-"+target for target in TARGETS}:
        raise ValueError("incomplete repack inventory")
    for target in TARGETS:
        directory = root/("repack-release-"+target)
        report = directory/f"repack-{target}.json"
        result = json.loads(report.read_text())
        name = filename(target)
        raw = checked(directory,name)
        base = gzip.decompress(raw)
        variants = result["variants"]
        if (result["version"] != VERSION or result["source_sha"] != sha or result["file"] != name
                or result["sha256"] != digest(raw) or result["base_executable"] != digest(base)
                or len(variants)!=2 or variants[0]["executable"]==variants[1]["executable"]):
            raise ValueError("mismatched repack report for "+target)
        for label, variant in zip(("alpha","beta"),variants):
            payload = configuration(EXAMPLES/(label+".json"))
            if variant["configuration"] != digest(payload):
                raise ValueError("unexpected test profile")
            patched = provision(base,payload)
            # macOS additionally applies a local ad hoc signature before execution.
            if not target.startswith("macos-") and digest(patched)!=variant["executable"]:
                raise ValueError("unexpected executable drift")
        shutil.copyfile(report,dist/report.name)
        shutil.copyfile(directory/name,dist/name)


if __name__=="__main__":
    attach(Path(sys.argv[1]),Path(sys.argv[2]),os.environ["SOURCE_SHA"])
