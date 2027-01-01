#!/usr/bin/env python3
"""Offline command doubles for rehearse_fra1. Only a local Helm template can run."""
import json
import os
from pathlib import Path
import sys


def event(name):
    with Path("events").open("a") as log:
        print(name, file=log)


def helm(args):
    release = os.environ["RELEASE_NAME"]
    target = ["--kube-context", os.environ["KUBE_CONTEXT"], "--namespace", os.environ["NAMESPACE"]]
    if args == ["history", release, *target]:
        return event("history")
    template = args[0] == "template"
    chart = Path(args[2 if template else 3])
    options = [*target, "--values", str(chart.with_name("values.yaml"))]
    for image in ("image", "images.analysisWorker", "images.platformEntitlements"):
        options += ["--set", image + ".requireDigest=true"]
    if not chart.is_file() or chart.parent.parent != Path.cwd():
        raise SystemExit("Expected a private copy of the packaged chart")
    if args == ["template", release, str(chart), *options]:
        event("template")
        Path("render-inputs").write_text(json.dumps([str(chart), *options]))
        os.execv(os.environ["REAL_HELM"], ["helm", *args])
    if args == ["upgrade", "--install", release, str(chart), *options, "--no-hooks", "--wait",
                "--timeout", "10m"] and args[3:-4] == json.loads(Path("render-inputs").read_text()):
        return event("upgrade")
    raise SystemExit(f"Unexpected helm arguments {args}")


def kubectl(args):
    if args[:4] != ["--context", os.environ["KUBE_CONTEXT"], "--namespace", os.environ["NAMESPACE"]]:
        raise SystemExit("Unexpected Kubernetes target")
    args = args[4:]
    if args[:3] == ["create", "--dry-run=client", "--filename"] and args[4:] == ["--output", "json"]:
        import yaml
        event("dry-run")
        manifests = [doc for doc in yaml.safe_load_all(Path(args[3]).read_text()) if doc]
        Path("rendered.json").write_text(json.dumps(manifests))
        print(json.dumps({"kind": "List", "items": manifests}))
        return
    if args == ["create", "--filename", "-"]:
        job = json.load(sys.stdin)
        name = job["metadata"]["name"]
        event("create " + name)
        with (Path("jobs") / name).open("x") as target:
            json.dump(job, target)
        return
    if args[:2] == ["get", "job"]:
        event("get " + args[2])
        raise SystemExit(0 if (Path("jobs") / args[2]).is_file() else 1)
    if args == ["rollout", "status", "deployment/" + os.environ["RELEASE_NAME"], "--timeout=2m"]:
        return event("rollout")
    name = args[-1].removeprefix("job/")
    if args == ["wait", "--for=condition=complete", "--timeout=10m", "job/" + name]:
        event("wait " + name)
        if not (Path("jobs") / name).is_file() or os.environ.get("FAIL_JOB") == name:
            raise SystemExit("Migration incomplete")
        return
    if args == ["logs", "job/" + name]:
        event("logs " + name)
        if os.environ.get("REPLACE_APPROVAL_AFTER") == name:
            Path(os.environ["APPROVAL_FILE"]).write_text("{}")
        return
    raise SystemExit(f"Unexpected kubectl arguments {args}")


if __name__ == "__main__":
    command = Path(sys.argv[0]).name
    arguments = sys.argv[1:]
    if command == "helm":
        helm(arguments)
    elif command == "kubectl":
        kubectl(arguments)
    elif command == "curl" and arguments == [
        "--fail", "--silent", "--show-error", "--max-time", "10", "https://proctoring.beloai.by/healthz"
    ]:
        event("health")
    else:
        raise SystemExit(f"Unexpected command {command} {arguments}")
