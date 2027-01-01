"""Validate protected qualification evidence and sign a bounded deployment approval.

Only sanitized summaries cross the lab boundary. The private lab retains the
raw measurements. The FRA1 verifier needs only Python, OpenSSL and the trusted
public key, and never contacts GitHub or the lab.
"""
import argparse
import hashlib
import http.client
import importlib
import json
import os
from pathlib import Path
import re
import subprocess
import time
from urllib.parse import urlsplit

REPO = "BelOAI/proctoring"
DOMAINS = ("workstations", "staging", "models", "pilot")
CLIENTS = {"windows-x64", "macos-arm64", "macos-x64", "linux-x64"}
COMPONENTS = {"server", "analysis-worker", "platform-entitlements"}
DAY = 86400


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(value):
    return hashlib.sha256(value).hexdigest()


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def valid_hex(value, length=64):
    return (isinstance(value, str) and len(value) == length and value != "0" * length
            and re.fullmatch("[a-f0-9]+", value))


def digest_map(value, keys):
    require(isinstance(value, dict) and set(value) == keys and all(map(valid_hex, value.values())),
            "Missing or invalid artifact hashes")


def publication(run_id):
    # Only read an artifact from a successful publisher. Do not run candidate code.
    from scripts.release_ci_evidence import api, gh, pages, report_json

    require(type(run_id) is int and run_id > 0, "Invalid publisher run")
    root = f"repos/{REPO}/actions"
    run = api(f"{root}/runs/{run_id}")
    paths = {".github/workflows/server-release.yml", ".github/workflows/release.yml"}
    require(run["repository"]["full_name"] == REPO and run["path"] in paths
            and run["conclusion"] == "success" and run["status"] == "completed"
            and ((run["event"] == "workflow_dispatch" and run["head_branch"] == "main")
                 or (run["path"].endswith("/release.yml") and run["event"] == "push"
                     and re.fullmatch(r"v\d+\.\d+\.\d+", run["head_branch"]))),
            "Expected a successful publication")
    attempt = run["run_attempt"]
    name = f"publication-{run_id}-{attempt}"
    item, = [a for a in pages(f"{root}/runs/{run_id}/artifacts", "artifacts")
             if a["name"] == name and not a["expired"]]
    require(item["size_in_bytes"] < 100_000 and item["workflow_run"]["id"] == run_id,
            "Invalid publication record")
    payload = gh(f"{root}/artifacts/{item['id']}/zip")
    record = report_json(payload, "publication.json", item["digest"])
    require(record["run_id"] == run_id and record["run_attempt"] == attempt
            and valid_hex(record["source_sha"], 40), "Mismatched publication")
    if run["path"].endswith("/server-release.yml") or run["event"] == "push":
        require(record["source_sha"] == run["head_sha"], "Unexpected publication source")
    comparison = api(f"repos/{REPO}/compare/{record['source_sha']}...main")
    require(comparison["status"] in {"ahead", "identical"}, "Publisher source is outside main")
    return record


def resolve(spec):
    required = {"server_run", "desktop_run", "installers", "context", "namespace", "release",
                "values_sha256", "enabled_models"}
    require(isinstance(spec, dict) and isinstance(spec.get("enabled_models"), dict), "Bad candidate")
    models = spec["enabled_models"]
    if models:
        required.add("model_profile_sha256")
        require(valid_hex(spec.get("model_profile_sha256")), "Pin the approved model profile")
        require(all(re.fullmatch(r"[A-Za-z0-9_.-]{1,100}", k) and valid_hex(v)
                    for k, v in models.items()), "Invalid model pin")
    require(set(spec) == required and valid_hex(spec["values_sha256"]), "Invalid release inputs")
    for k in ("context", "namespace", "release"):
        require(re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", spec[k]), "Invalid deployment target")
    digest_map(spec["installers"], CLIENTS)
    server = publication(spec["server_run"])
    desktop = server if spec["server_run"] == spec["desktop_run"] else publication(spec["desktop_run"])
    from .pilot import TARGETS
    require(set(desktop["repack"]) == set.union(*TARGETS.values()), "Missing qualified desktop inputs")
    for item in desktop["repack"].values():
        digest_map(item, {"sha256", "base_executable"})
    require(set(server["images"]) == COMPONENTS and valid_hex(server["chart_sha256"]),
            "Incomplete chart or images")
    for name, image in server["images"].items():
        require(re.fullmatch(rf"ghcr\.io/beloai/proctoring-{name}@sha256:[a-f0-9]{{64}}", image),
                "Unpinned service image")
    return dict(spec, server=server, desktop=desktop)


def domains(candidate):
    return [d for d in DOMAINS if d != "models" or candidate["enabled_models"]]


def binding(candidate, domain, request):
    require(domain in domains(candidate) and re.fullmatch(r"[1-9]\d*-[1-9]\d*", request),
            "Wrong qualification request")
    return dict(repository=REPO, request=request, domain=domain,
                candidate_sha256=digest(encode(candidate)))


def validate_result(candidate, domain, request, result):
    expected = binding(candidate, domain, request)
    require(all(result.get(k) == v for k, v in expected.items()) and result["result"] == "pass",
            "Lab did not confirm this request and artifact set")
    completed = result["completed_at"]
    require(type(completed) is int and 0 <= time.time() - completed < 7*DAY,
            "Expired or future measurements")
    data = result["measurements"]
    validator = importlib.import_module(f"{__package__}.{domain}")
    validator.validate(data)
    if domain in ("pilot", "workstations"):
        require(data["installers"] == candidate["installers"], "Wrong signed packages")
    if domain == "pilot":
        desktop = candidate["desktop"]
        require(data["source_sha"] == desktop["source_sha"], "Wrong desktop revision")
        for platform in data["platforms"].values():
            build = platform["build"]
            require(build["version"] == desktop["version"]
                    and desktop["repack"].get(platform["provisioning"]["target"])
                    == {key: build[key] for key in ("sha256", "base_executable")},
                    "Wrong published desktop input")
    if domain == "models":
        require(data["enabled_models"] == candidate["enabled_models"]
                and digest(encode(data["profiles"])) == candidate["model_profile_sha256"],
                "Model pins or acceptance criteria differ")
    return dict(expected, completed_at=completed, measurements_sha256=digest(encode(data)))


def exchange(candidate, domain, request, start):
    """Use the protected environment's fixed HTTPS endpoint. Never follow redirects."""
    endpoint = urlsplit(os.environ["LAB_URL"])
    require(endpoint.scheme == "https" and endpoint.hostname and not endpoint.username
            and not endpoint.query and not endpoint.fragment, "Invalid lab endpoint")
    token = os.environ["LAB_TOKEN"]
    require(token, "Missing lab credentials")
    expected = binding(candidate, domain, request)
    path = f"{endpoint.path.rstrip('/')}/v1/qualifications/{request}/{domain}"
    headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
    conn = http.client.HTTPSConnection(endpoint.hostname, endpoint.port, timeout=60)
    try:
        body = encode(dict(expected, candidate=candidate)) if start else None
        conn.request("PUT" if start else "GET", path, body, headers)
        response = conn.getresponse()
        require(response.status in ((200, 202) if start else (200,)),
                f"Lab {domain} unavailable or pending ({response.status})")
        raw = response.read(1048577)
        require(len(raw) <= 1048576, "Oversized lab response")
        result = json.loads(raw)
    finally:
        conn.close()
    if start:
        require(all(result.get(k) == v for k, v in expected.items())
                and result.get("status") == "accepted", "Lab did not accept request")
        print(f"{domain} accepted {request}. Qualification is still pending.")
        return
    return validate_result(candidate, domain, request, result)


def approval(candidate, request, results):
    now = int(time.time())
    require(set(results) == set(domains(candidate)), "Missing production evidence")
    for name, summary in results.items():
        require(all(summary.get(k) == v for k, v in binding(candidate, name, request).items())
                and valid_hex(summary.get("measurements_sha256"))
                and type(summary["completed_at"]) is int and 0 <= now-summary["completed_at"] < 7*DAY,
                "Mismatched or expired production evidence")
    expiry = min(now + DAY, min(s["completed_at"] for s in results.values()) + 7*DAY)
    return dict(scope="fra1-production-v1", repository=REPO, request=request,
                issued_at=now, expires_at=expiry, candidate=candidate, evidence=results,
                policy_sha=os.environ["GITHUB_SHA"], approval_run=int(os.environ["GITHUB_RUN_ID"]),
                approval_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]))


def seal(path, record):
    """The key exists only in the protected approval job. No private key file is written."""
    path.write_bytes(encode(record))
    subprocess.run(["openssl", "dgst", "-sha256", "-sign", "/dev/stdin",
                    "-out", str(path)+".sig", str(path)], check=True,
                   input=os.environ["APPROVAL_KEY_PEM"].encode())


def verified(path, key):
    # Verify and parse the same bytes, even if the operator replaces the file.
    raw = path.read_bytes()
    subprocess.run(["openssl", "dgst", "-sha256", "-verify", str(key),
                    "-signature", str(path)+".sig"], check=True, input=raw, stdout=subprocess.DEVNULL)
    record = json.loads(raw)
    now = int(time.time())
    require(record["repository"] == REPO and record["scope"] == "fra1-production-v1"
            and record["issued_at"] <= now < record["expires_at"] <= record["issued_at"] + DAY,
            "Wrong or expired approval")
    candidate = record["candidate"]
    approval_fields = set(record["evidence"])
    require(approval_fields == set(domains(candidate)), "Incomplete approval")
    for domain in approval_fields:
        summary = record["evidence"][domain]
        require(all(summary.get(k) == v for k, v in binding(candidate, domain, record["request"]).items())
                and 0 <= now - summary["completed_at"] < 7*DAY, "Stale approval")
    return candidate


def check_render(candidate, objects):
    images = candidate["server"]["images"]
    models = candidate["enabled_models"]
    found_server = False
    migrations = {"proctoring-migrations": "server",
                  "proctoring-platform-entitlements-migrations": "platform-entitlements"}
    for obj in objects:
        if obj["kind"] not in ("Job", "Deployment", "StatefulSet", "DaemonSet"):
            continue
        pod = obj["spec"]["template"]["spec"]
        for container in pod.get("initContainers", []) + pod["containers"]:
            component = container["name"]
            if component == "prepare-state":
                component = "analysis-worker"
            if component == "migrate":
                component = migrations.get(obj["metadata"]["labels"]["app.kubernetes.io/name"])
            require(component in COMPONENTS and container["image"] == images[component],
                    "Rendered image differs from approved service manifest")
            found_server |= container["name"] == "server" and obj["kind"] == "Deployment"
            env = {item["name"]: item.get("value") for item in container.get("env", [])}
            for name in env:
                if name.endswith(("_MODEL_PATH", "_MODEL_SHA256")):
                    prefix = name.rsplit("_", 1)[0]
                    model = prefix.removeprefix("PROCTORING_").removesuffix("_MODEL").lower().replace("_", "-")
                    require(model in models and env.get(prefix + "_PATH")
                            and env.get(prefix + "_SHA256") == models[model], "Model has no approval")
    require(found_server, "Missing server deployment")


def verify_deploy(args):
    candidate = verified(Path(os.environ["APPROVAL_FILE"]), os.environ["APPROVAL_PUBLIC_KEY"])
    for name in ("namespace", "release", "context"):
        require(candidate[name] == getattr(args, name), f"Unapproved {name}")
    require(candidate["server"]["chart_sha256"] == digest(Path(args.chart).read_bytes())
            and candidate["values_sha256"] == digest(Path(args.values).read_bytes()),
            "Unapproved chart or configuration")
    if args.rendered:
        check_render(candidate, json.loads(Path(args.rendered).read_bytes()))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["resolve", "start", "collect", "approve", "verify"])
    parser.add_argument("--domain", choices=DOMAINS)
    parser.add_argument("--request")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--reports", type=Path)
    for key in ("context", "namespace", "release", "chart", "values", "rendered"):
        parser.add_argument("--"+key)
    args = parser.parse_args()
    if args.action == "verify":
        verify_deploy(args)
        return
    require(os.environ["GITHUB_REPOSITORY"] == REPO and os.environ["GITHUB_REF"] == "refs/heads/main"
            and os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch", "Trusted manual runs only")
    if args.action == "resolve":
        candidate = resolve(json.loads(os.environ["CANDIDATE"]))
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print("candidate=" + encode(candidate).decode(), file=out)
            print("domains=" + encode(domains(candidate)).decode(), file=out)
        print("Candidate fingerprint:", digest(encode(candidate)))
        return
    candidate = json.loads(os.environ["RESOLVED"])
    if args.action == "approve":
        results = {d: json.loads((args.reports / f"{d}.json").read_bytes()) for d in domains(candidate)}
        seal(args.output, approval(candidate, args.request, results))
    else:
        report = exchange(candidate, args.domain, args.request, args.action == "start")
        if report:
            args.output.write_bytes(encode(report))


if __name__ == "__main__":
    main()
