"""Recheck the public distribution against immutable publisher records before lab work."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from scripts.production import gate, publication
from scripts.release_ci_evidence import api


def desktop(record, work):
    publication.validate_record(record, desktop=True)
    version = record["version"]
    tag = "v" + version
    root = f"repos/{gate.REPO}"
    release = api(f"{root}/releases/tags/{tag}")
    gate.require(release["tag_name"] == tag and release["draft"] is False
                 and api(f"{root}/commits/{tag}")["sha"] == record["source_sha"],
                 "Release tag no longer matches the verified desktop source")
    # Verify every provisioning input, not the mutable release description.
    for target, expected in record["repack"].items():
        name = f"repack-{target}-{version}.bin.gz"
        asset, = [v for v in release["assets"] if v["name"] == name]
        gate.require(asset["state"] == "uploaded" and asset["digest"] == "sha256:" + expected["sha256"],
                     "Provisioning asset digest changed")
        subprocess.run(["gh", "release", "download", tag, "--repo", gate.REPO,
                        "--pattern", name, "--dir", str(work)], check=True)
        gate.require(publication.file_digest(work / name) == expected["sha256"],
                     "Downloaded provisioning input does not match")
        (work / name).unlink()
        print("Verified", name, expected["sha256"])


def chart(record, work):
    import yaml
    publication.validate_record(record, desktop=bool(record["repack"]))
    version = record["version"]
    subprocess.run(["helm", "pull", "oci://ghcr.io/beloai/charts/proctoring", "--version",
                    version, "--destination", str(work)], check=True)
    package = work / f"proctoring-{version}.tgz"
    gate.require(publication.file_digest(package) == record["chart_sha256"],
                 "Published chart bytes changed")
    subprocess.run(["helm", "lint", str(package)], check=True)
    rendered = subprocess.check_output(["helm", "template", "proctoring", str(package),
                                        "--set", "analysisWorker.enabled=true",
                                        "--set", "platformEntitlements.enabled=true"])
    resources = [row for row in yaml.safe_load_all(rendered) if row]
    # This checks published defaults. FRA1 separately verifies the private values.
    gate.check_render({"server": record, "enabled_models": {}}, resources)
    images = {c["image"] for obj in resources if obj["kind"] in ("Deployment", "StatefulSet")
              for c in obj["spec"]["template"]["spec"]["containers"]}
    gate.require(images == set(record["images"].values()), "Missing published service workload")
    print("Verified", package.name, record["chart_sha256"])


if __name__ == "__main__":
    resolved = json.loads(os.environ["RESOLVED"])
    with tempfile.TemporaryDirectory() as tmp:
        if sys.argv[1] == "desktop":
            desktop(resolved["desktop"], Path(tmp))
        elif sys.argv[1] == "chart":
            chart(resolved["server"], Path(tmp))
        else:
            raise SystemExit("Unknown distribution check")
