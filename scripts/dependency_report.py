"""Require complete package inventories and save links to actionable and deferred findings."""
import json
import os
from pathlib import Path
import sys


def read(name):
    return json.loads((directory / f"{name}.json").read_text())


directory = Path(sys.argv[1])
images = {}
for component in ("server", "analysis-worker", "platform-entitlements"):
    scan = read(component)
    findings = [v for result in scan["Results"] for v in result.get("Vulnerabilities", [])]
    images[component] = dict(image_id=scan["Metadata"]["ImageID"], findings=len(findings),
                             high_critical_unfixed=sum(v["Severity"] in ("HIGH", "CRITICAL")
                                                       and not v.get("FixedVersion") for v in findings))
counts = {}
for name in ("requirements", "fixture"):
    expected = set((directory / f"{name}.txt").read_text().lower().replace("_", "-").splitlines())
    dependencies = read(name)["dependencies"]
    actual = {f"{d['name']}=={d['version']}".lower().replace("_", "-") for d in dependencies}
    if not expected or expected != actual or any(d.get("skip_reason") or d["vulns"] for d in dependencies):
        raise SystemExit(f"Partial or vulnerable Python inventory: {name}")
    counts[name] = len(expected)
npm = read("npm")["metadata"]
if not npm["dependencies"]["total"]:
    raise SystemExit("The integration example has no dependency inventory")
report = dict(result="pass", source_sha=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"],
              run_attempt=os.environ["GITHUB_RUN_ATTEMPT"], images=images, python_packages=counts,
              npm=npm, model_policy="fixture validation only")
(directory / "report.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report, indent=2))
