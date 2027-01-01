"""Validate Trivy inventories and summarize coverage without hiding unfixed findings."""
from collections import Counter
import json
import os
from pathlib import Path
import re
import sys


COMPONENTS = ("server", "analysis-worker", "platform-entitlements")


def image_report(component, scan):
    meta = scan["Metadata"]
    os_info = meta["OS"]
    if not os_info["Family"] or not os_info["Name"] or os_info.get("EOSL"):
        raise ValueError(f"{component}: unsupported OS")
    packages = {p["Name"]: p["Version"] for result in scan["Results"]
                if result["Class"] == "os-pkgs" for p in result["Packages"]}
    # A missing package database must never look like a clean runtime.
    needs = [r"glibc(?:-[0-9.]+)?|libc6"]
    if component in ("server", "analysis-worker"):
        needs += [r"(?:ffmpeg-[\d.]+-)?libav" + family + r"\d+"
                  for family in ("codec", "format", "util")]
    if component == "server":
        needs += [r"ffmpeg(?:-[\d.]+)?"]
    if component == "analysis-worker":
        needs += [r"libtesseract\d+|tesseract", r"tesseract(?:-ocr)?-eng"]
    if component not in COMPONENTS or any(
        not any(re.fullmatch(pattern, name) for name in packages) for pattern in needs
    ):
        raise ValueError(f"{component}: required runtime packages missing from scan")
    # A matching SONAME alone doesn't guarantee the same FFmpeg package line.
    # apk can satisfy a transitive dependency with a different minor release.
    families = {m.group() for name in packages if (m := re.match(r"ffmpeg-\d+\.\d+", name))}
    if len(families) > 1:
        raise ValueError(f"{component}: mixed FFmpeg packages {sorted(families)}")
    findings = [v for result in scan["Results"] for v in result.get("Vulnerabilities", [])]
    severe = [v for v in findings if v["Severity"] in ("HIGH", "CRITICAL")]
    return dict(image_id=meta["ImageID"], distribution=os_info, os_packages=len(packages),
                runtime={k: v for k, v in packages.items() if any(re.fullmatch(p, k) for p in needs)},
                findings=len(findings), severity=Counter(v["Severity"] for v in findings),
                high_critical_unfixed=sum(not v.get("FixedVersion") for v in severe),
                high_critical_fixable=sum(bool(v.get("FixedVersion")) for v in severe),
                high_critical_ids=sorted({v["VulnerabilityID"] for v in severe}))


def image_summary(images):
    if set(images) != set(COMPONENTS):
        raise ValueError("Expected all three service inventories")
    ids = sorted({v for image in images.values() for v in image["high_critical_ids"]})
    return dict(distinct=len(ids), ids=ids,
                unfixed=sum(i["high_critical_unfixed"] for i in images.values()),
                fixable=sum(i["high_critical_fixable"] for i in images.values()))


def summarize(directory):
    def read(name):
        return json.loads((directory / f"{name}.json").read_text())

    images = {component: image_report(component, read(component)) for component in COMPONENTS}
    summary = image_summary(images)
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
    report = dict(result="fail" if summary["fixable"] else "pass",
                  source_sha=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"],
                  run_attempt=os.environ["GITHUB_RUN_ATTEMPT"], images=images, high_critical=summary,
                  python_packages=counts, npm=npm, model_policy="fixture validation only")
    (directory / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    if os.getenv("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as output:
            print("### Service runtime inventories\n", file=output)
            print("| Image | OS packages | High | Critical | With fixes |", file=output)
            print("| --- | ---: | ---: | ---: | ---: |", file=output)
            for name, item in images.items():
                print(f"| {name} | {item['os_packages']} | {item['severity']['HIGH']} | "
                      f"{item['severity']['CRITICAL']} | {item['high_critical_fixable']} |", file=output)
            print(f"\n{summary['distinct']} distinct high or critical advisories across the images. "
                  "The artifact includes the unfiltered scans.", file=output)
    if summary["fixable"]:
        raise SystemExit("High or critical findings with fixes available")


if __name__ == "__main__":
    if sys.argv[1] == "--image":
        path = Path(sys.argv[2])
        item = image_report(path.stem, json.loads(path.read_bytes()))
        print(json.dumps(item, sort_keys=True))
        if item["high_critical_fixable"]:
            raise SystemExit("High or critical findings with fixes available")
    else:
        summarize(Path(sys.argv[1]))
