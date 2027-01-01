"""Validate protected qualification evidence and sign a bounded deployment approval.

Only sanitized summaries cross the lab boundary. The private lab retains the
raw measurements. The FRA1 verifier needs only Python, OpenSSL and the trusted
public key, and never contacts GitHub or the lab.
"""
import argparse
from datetime import datetime
import hashlib
import io
import http.client
import importlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import zipfile
from urllib.parse import urlsplit

if __package__:
    from . import staging
    from .publication import COMPONENTS, decode, digest_map, positive_id, require, valid_hex, validate_record
else:
    # FRA1 invokes the trusted file with python -I, outside a package.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import staging
    from publication import COMPONENTS, decode, digest_map, positive_id, require, valid_hex, validate_record

REPO = "BelOAI/proctoring"
WORKFLOW = ".github/workflows/production-qualification.yml"
ACTIONS = f"repos/{REPO}/actions"
SCOPE = "fra1-production-v3"
DOMAINS = ("workstations", "staging", "models", "pilot")
CLIENTS = {"windows-x64", "macos-arm64", "macos-x64", "linux-x64"}
DAY = 86400


def digest(value):
    return hashlib.sha256(value).hexdigest()


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def policy_digest():
    root = Path(__file__).resolve().parents[2]
    paths = [root / WORKFLOW, root / ".github/workflows/production-distribution.yml",
             root / "scripts/release_ci_evidence.py",
             root / "scripts/tests/virtual_source_qualification.py", root / "scripts/scan-image.sh",
             root / "scripts/dependency_report.py", root / "examples/docs/fra1-release"]
    paths.extend(p for p in (root / "scripts/production").glob("*.py")
                 if not p.name.startswith(("test_", "rehearse_")))
    bench = root / "scripts/live-archive-bench"
    paths.extend(p for p in bench.glob("*") if p.suffix in {".py", ".sh", ".yml", ".sql"})
    paths.append(bench / "image/Dockerfile")
    paths.extend(root / "scripts" / name for name in (
        "fmp4_linux_e2e.py", "fmp4_e2e_oidc.py", "synthetic_control_load.py",
        "live_view_linux_e2e.py", "live_view_linux_e2e_compose.yml", "live_view_linux_e2e_livekit.yml"))
    return digest(encode({p.relative_to(root).as_posix(): digest(p.read_bytes()) for p in paths}))


def completed_run(run_id):
    from scripts.release_ci_evidence import api

    require(positive_id(run_id), "Invalid workflow run")
    run = api(f"{ACTIONS}/runs/{run_id}")
    require(run["id"] == run_id and run["repository"]["full_name"] == REPO
            and run["head_repository"]["full_name"] == REPO
            and run["status"] == "completed" and run["conclusion"] == "success"
            and valid_hex(run["head_sha"], 40) and positive_id(run["run_attempt"]),
            "Expected a successful workflow in this repository")
    return run


def artifact(run, items, name, filename):
    from scripts.release_ci_evidence import gh

    matches = [item for item in items if item["name"] == name]
    require(len(matches) == 1 and matches[0]["expired"] is False, "Missing, expired or ambiguous evidence")
    item = matches[0]
    source = item["workflow_run"]
    require(source["id"] == run["id"] and source["head_sha"] == run["head_sha"]
            and source["repository_id"] == source["head_repository_id"] == run["repository"]["id"]
            and positive_id(item["id"]) and 0 < item["size_in_bytes"] < 100_000,
            "Mismatched evidence artifact")
    raw = gh(f"{ACTIONS}/artifacts/{item['id']}/zip")
    require(len(raw) == item["size_in_bytes"] and "sha256:" + digest(raw) == item["digest"],
            "Artifact digest mismatch")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        require(archive.namelist() == [filename] and archive.getinfo(filename).file_size < 100_000,
                "Unexpected evidence archive contents")
        return decode(archive.read(filename))


def publication(run_id):
    from scripts.release_ci_evidence import api, pages

    run = completed_run(run_id)
    desktop = run["path"] == ".github/workflows/release.yml"
    require((desktop or run["path"] == ".github/workflows/server-release.yml")
            and ((run["event"] == "workflow_dispatch" and run["head_branch"] == "main")
                 or (desktop and run["event"] == "push")), "Unexpected publisher")
    attempt = run["run_attempt"]
    items = pages(f"{ACTIONS}/runs/{run_id}/artifacts", "artifacts")
    record = artifact(run, items, f"publication-{run_id}-{attempt}", "publication.json")
    validate_record(record, desktop=desktop)
    require(record["run_id"] == run_id and record["run_attempt"] == attempt, "Mismatched publication")
    if run["event"] == "push":
        require(run["head_branch"] == "v" + record["version"], "Wrong publication tag")
    if not desktop or run["event"] == "push":
        require(record["source_sha"] == run["head_sha"], "Unexpected publication source")
    comparison = api(f"repos/{REPO}/compare/{record['source_sha']}...main")
    require(comparison["status"] in {"ahead", "identical"}, "Publisher source is outside main")
    return record


def validate_spec(spec):
    required = {"server_run", "desktop_run", "installers", "context", "namespace", "release",
                "values_sha256", "enabled_models"}
    require(isinstance(spec, dict) and isinstance(spec.get("enabled_models"), dict), "Bad candidate")
    require(positive_id(spec.get("server_run")) and positive_id(spec.get("desktop_run")), "Bad run IDs")
    models = spec["enabled_models"]
    if models:
        required.add("model_profile_sha256")
        require(valid_hex(spec.get("model_profile_sha256")), "Pin the approved model profile")
        require(all(isinstance(k, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,99}", k)
                    and valid_hex(v)
                    for k, v in models.items()), "Invalid model pin")
    require(set(spec) == required and valid_hex(spec["values_sha256"]), "Invalid release inputs")
    for k in ("context", "namespace", "release"):
        require(isinstance(spec[k], str) and re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", spec[k]), "Invalid deployment target")
    digest_map(spec["installers"], CLIENTS)


def validate_candidate(candidate):
    require(isinstance(candidate, dict) and {"server", "desktop"} <= candidate.keys(), "Missing publications")
    validate_spec({k: v for k, v in candidate.items() if k not in {"server", "desktop"}})
    for name in ("server", "desktop"):
        record = candidate[name]
        require(isinstance(record, dict), "Missing publication")
        validate_record(record, desktop=(name == "desktop" or bool(record.get("repack"))))
        require(record["run_id"] == candidate[name + "_run"], "Wrong publication run")
    if candidate["server_run"] == candidate["desktop_run"]:
        require(candidate["server"] == candidate["desktop"], "Conflicting records for the same publisher")


def resolve(spec):
    validate_spec(spec)
    server = publication(spec["server_run"])
    desktop = server if spec["server_run"] == spec["desktop_run"] else publication(spec["desktop_run"])
    candidate = dict(spec, server=server, desktop=desktop)
    validate_candidate(candidate)
    return candidate


def domains(candidate):
    return [d for d in DOMAINS if d != "models" or candidate["enabled_models"]]


def lab_domains(candidate):
    return [d for d in domains(candidate) if d != "staging"]


def binding(candidate, domain, request):
    require(domain in domains(candidate) and isinstance(request, str)
            and re.fullmatch(r"[1-9][0-9]{0,18}-[1-9][0-9]{0,18}", request),
            "Wrong qualification request")
    fields = dict(repository=REPO, request=request, domain=domain,
                  candidate_sha256=digest(encode(candidate)))
    if domain == "staging":
        fields.update(profile=staging.PROFILE, source_sha=candidate["server"]["source_sha"])
    return fields


def validate_receipt(candidate, domain, request, receipt, policy, now):
    expected = binding(candidate, domain, request)
    keys = set(expected) | {"requested_at", "policy_sha", "policy_sha256", "status"}
    if domain != "staging":
        keys.add("endpoint_sha256")
    require(isinstance(receipt, dict) and set(receipt) == keys
            and all(receipt[k] == v for k, v in expected.items()) and receipt["status"] == "accepted"
            and receipt["policy_sha256"] == policy and valid_hex(receipt["policy_sha"], 40)
            and (domain == "staging" or valid_hex(receipt["endpoint_sha256"]))
            and positive_id(receipt["requested_at"])
            and receipt["requested_at"] <= now, "Invalid or mismatched request receipt")


def request_origin(candidate, request):
    """Only a complete, successful start attempt can authorize a later collection."""
    from scripts.release_ci_evidence import pages

    binding(candidate, "pilot", request)
    run_id, attempt = map(int, request.split("-"))
    run = completed_run(run_id)
    require(run["path"] == WORKFLOW and run["event"] == "workflow_dispatch"
            and run["head_branch"] == "main" and run["run_attempt"] == attempt
            and run_id != int(os.environ["GITHUB_RUN_ID"]), "Not the original successful start attempt")
    path = f"{ACTIONS}/runs/{run_id}"
    jobs = list(pages(f"{path}/attempts/{attempt}/jobs", "jobs"))
    items = list(pages(f"{path}/artifacts", "artifacts"))
    receipts = {}
    policy = policy_digest()
    for domain in domains(candidate):
        matches = [j for j in jobs if j["name"] == f"start / {domain}"]
        require(len(matches) == 1 and matches[0]["conclusion"] == "success"
                and matches[0]["run_attempt"] == attempt and matches[0]["run_id"] == run_id,
                "Missing successful protected start job")
        job = matches[0]
        receipt = artifact(run, items, f"qualification-{domain}-{request}", f"{domain}.json")
        validate_receipt(candidate, domain, request, receipt, policy, int(time.time()))
        start, end = (datetime.fromisoformat(job[key].replace("Z", "+00:00")).timestamp()
                      for key in ("started_at", "completed_at"))
        require(start <= receipt["requested_at"] <= end and receipt["policy_sha"] == run["head_sha"],
                "Receipt does not belong to the start job")
        receipts[domain] = receipt
    return receipts


def collection():
    return dict(collection_run=int(os.environ["GITHUB_RUN_ID"]),
                collection_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]), policy_sha=os.environ["GITHUB_SHA"])


def validate_result(candidate, domain, request, result, receipt):
    now = int(time.time())
    validate_receipt(candidate, domain, request, receipt, policy_digest(), now)
    expected = binding(candidate, domain, request)
    require(isinstance(result, dict) and set(result) == set(expected) | {"result", "completed_at", "measurements"}
            and all(result[k] == v for k, v in expected.items()) and result["result"] == "pass",
            "Evidence does not confirm this request and artifact set")
    completed = result["completed_at"]
    require(positive_id(completed) and receipt["requested_at"] <= completed and 0 <= now - completed < 7*DAY,
            "Measurements predate the request, expired or are in the future")
    data = result["measurements"]
    require(isinstance(data, dict), "Missing measured results")
    if domain == "staging":
        staging.validate(data, source_sha=expected["source_sha"],
                         requested_at=receipt["requested_at"], completed_at=completed)
    else:
        validator = importlib.import_module(f"{__package__}.{domain}")
        if domain == "workstations":
            validator.validate(data, requested_at=receipt["requested_at"], completed_at=completed)
        else:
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
    summary = dict(expected, completed_at=completed, measurements_sha256=digest(encode(data)),
                   receipt_sha256=digest(encode(receipt)), **collection())
    if domain == "staging":
        summary["smoke"] = data
    return summary


def wait_minutes(value, start):
    require(isinstance(value, str) and re.fullmatch(r"0|[1-9][0-9]{0,2}", value)
            and int(value) <= 270 and (not start or value == "0"), "Invalid collection wait")
    return int(value)


def exchange(candidate, domain, request, start, receipt=None, wait="0"):
    """Only retry explicit bound pending responses from the same protected endpoint."""
    require(domain in lab_domains(candidate), "Only external lab domains can contact a lab")
    minutes = wait_minutes(wait, start)
    url = os.environ["LAB_URL"].rstrip("/")
    endpoint = urlsplit(url)
    require(endpoint.scheme == "https" and endpoint.hostname and endpoint.username is None
            and endpoint.password is None and not endpoint.query and not endpoint.fragment
            and endpoint.port != 0 and not any(c.isspace() for c in url), "Invalid lab endpoint")
    token = os.environ["LAB_TOKEN"]
    require(token and not any(c.isspace() for c in token), "Invalid lab credentials")
    expected = binding(candidate, domain, request)
    path = f"{endpoint.path}/v1/qualifications/{request}/{domain}"
    headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
    endpoint_hash = digest(url.encode())
    if start:
        require(request == f"{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}",
                "Start must use its own run and attempt")
    else:
        validate_receipt(candidate, domain, request, receipt, policy_digest(), int(time.time()))
        require(receipt["endpoint_sha256"] == endpoint_hash, "Lab endpoint changed since start")
    body = encode(dict(expected, candidate=candidate)) if start else None
    requested_at = int(time.time())
    deadline = time.monotonic() + minutes * 60
    while True:
        timeout = min(60, deadline - time.monotonic()) if minutes else 60
        require(timeout > 0, "Lab still pending at collection deadline")
        conn = http.client.HTTPSConnection(endpoint.hostname, endpoint.port, timeout=timeout)
        try:
            conn.request("PUT" if start else "GET", path, body, headers)
            response = conn.getresponse()
            require(response.status in (200, 202), f"Lab {domain} unavailable ({response.status})")
            require(response.getheader("Content-Type", "").partition(";")[0].strip().lower()
                    == "application/json", "Lab must send JSON")
            raw = response.read(1048577)
            require(len(raw) <= 1048576, "Oversized lab response")
            result = decode(raw)
        finally:
            conn.close()
        require(not minutes or time.monotonic() <= deadline, "Lab response after collection deadline")
        if start:
            require(result == dict(expected, status="accepted"), "Lab did not accept request")
            print(f"{domain} accepted {request}. Qualification is still pending.")
            return dict(result, requested_at=requested_at, endpoint_sha256=endpoint_hash,
                        policy_sha=os.environ["GITHUB_SHA"], policy_sha256=policy_digest())
        if response.status == 200:
            return validate_result(candidate, domain, request, result, receipt)
        require(result == dict(expected, status="pending"), "Unexpected pending response")
        require(minutes, "Lab pending, collect again after completion")
        time.sleep(min(30 if minutes == 1 else 60, max(0, deadline - time.monotonic())))


def hosted(candidate, request, start, receipt, smoke):
    """Only the collection job runs the smoke. Start binds the candidate and policy."""
    expected = binding(candidate, "staging", request)
    current = f"{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}"
    if start:
        require(request == current and receipt is None and smoke is None, "Invalid hosted start")
        return dict(expected, status="accepted", requested_at=int(time.time()),
                    policy_sha=os.environ["GITHUB_SHA"], policy_sha256=policy_digest())
    require(request.split("-")[0] != os.environ["GITHUB_RUN_ID"]
            and smoke is not None and smoke.is_file() and not smoke.is_symlink()
            and 0 < smoke.stat().st_size < 100_000, "Missing or invalid hosted smoke")
    result = dict(expected, result="pass", completed_at=int(time.time()),
                  measurements=decode(smoke.read_bytes()))
    return validate_result(candidate, "staging", request, result, receipt)


def verify_hosted_origin(summary):
    """Require fresh evidence from this attempt, even when a workflow is rerun."""
    from scripts.release_ci_evidence import pages

    run_id, attempt = int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"])
    path = f"{ACTIONS}/runs/{run_id}"
    matches = [job for job in pages(f"{path}/attempts/{attempt}/jobs", "jobs")
               if job["name"] == "collect / staging"]
    require(len(matches) == 1 and matches[0]["run_id"] == run_id and matches[0]["run_attempt"] == attempt
            and matches[0]["conclusion"] == "success" and matches[0]["head_sha"] == os.environ["GITHUB_SHA"],
            "Missing successful hosted collection job")
    start, end = (datetime.fromisoformat(matches[0][key].replace("Z", "+00:00")).timestamp()
                  for key in ("started_at", "completed_at"))
    require(start <= summary["smoke"]["epoch"] < summary["completed_at"] <= end,
            "Smoke does not belong to this collection job")
    run = dict(id=run_id, head_sha=os.environ["GITHUB_SHA"], repository=dict(id=int(os.environ["GITHUB_REPOSITORY_ID"])))
    items = pages(f"{path}/artifacts", "artifacts")
    original = artifact(run, items, f"qualification-staging-{run_id}-{attempt}", "staging.json")
    require(encode(original) == encode(summary), "Different hosted artifact in approval")


def validate_approval(record, now):
    """Recheck all invariants before signing and after verifying the signed bytes."""
    require(isinstance(record, dict) and set(record) == {
            "scope", "repository", "request", "issued_at", "expires_at", "candidate", "origin",
            "evidence", "policy_sha", "policy_sha256", "approval_run", "approval_attempt"}
            and record["repository"] == REPO and record["scope"] == SCOPE, "Invalid approval scope")
    issued, expires = record["issued_at"], record["expires_at"]
    require(positive_id(issued) and positive_id(expires) and issued <= now < expires <= issued + DAY
            and positive_id(record["approval_run"]) and positive_id(record["approval_attempt"])
            and valid_hex(record["policy_sha"], 40) and valid_hex(record["policy_sha256"]),
            "Wrong or expired approval")
    candidate, request = record["candidate"], record["request"]
    validate_candidate(candidate)
    results, receipts = record["evidence"], record["origin"]
    require(isinstance(results, dict) and isinstance(receipts, dict)
            and set(results) == set(receipts) == set(domains(candidate)), "Missing production evidence")
    start_shas = set()
    for domain, summary in results.items():
        receipt = receipts[domain]
        validate_receipt(candidate, domain, request, receipt, record["policy_sha256"], issued)
        start_shas.add(receipt["policy_sha"])
        expected = dict(binding(candidate, domain, request), receipt_sha256=digest(encode(receipt)),
                        collection_run=record["approval_run"], collection_attempt=record["approval_attempt"],
                        policy_sha=record["policy_sha"])
        keys = set(expected) | {"measurements_sha256", "completed_at"}
        if domain == "staging":
            keys.add("smoke")
        require(isinstance(summary, dict) and set(summary) == keys
                and all(type(summary[k]) is type(v) and summary[k] == v for k, v in expected.items())
                and valid_hex(summary["measurements_sha256"]) and positive_id(summary["completed_at"])
                and receipt["requested_at"] <= summary["completed_at"] <= issued
                and expires <= summary["completed_at"] + 7 * DAY, "Mismatched or expired evidence")
        if domain == "staging":
            require(digest(encode(summary["smoke"])) == summary["measurements_sha256"],
                    "Hosted smoke digest mismatch")
            staging.validate(summary["smoke"], source_sha=expected["source_sha"],
                             requested_at=receipt["requested_at"], completed_at=summary["completed_at"])
    require(len(start_shas) == 1 and int(request.split("-")[0]) != record["approval_run"],
            "Start and collection must be distinct workflow runs")


def approval(candidate, request, results, receipts):
    now = int(time.time())
    require(isinstance(results, dict) and set(results) == set(domains(candidate))
            and all(isinstance(s, dict) and positive_id(s.get("completed_at")) for s in results.values()),
            "Missing production evidence")
    expiry = min(now + DAY, min(s["completed_at"] for s in results.values()) + 7*DAY)
    record = dict(scope=SCOPE, repository=REPO, request=request, issued_at=now, expires_at=expiry,
                  candidate=candidate, origin=receipts, evidence=results, policy_sha256=policy_digest(),
                  policy_sha=os.environ["GITHUB_SHA"], approval_run=int(os.environ["GITHUB_RUN_ID"]),
                  approval_attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]))
    validate_approval(record, now)
    return record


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
    record = decode(raw)
    validate_approval(record, int(time.time()))
    return record["candidate"]


def check_render(candidate, objects):
    images = candidate["server"]["images"]
    models = candidate["enabled_models"]
    found_server = False
    migrations = {"proctoring-migrations": "server",
                  "proctoring-platform-entitlements-migrations": "platform-entitlements"}
    for obj in objects:
        require(obj["kind"] not in {"Pod", "CronJob", "ReplicaSet", "ReplicationController"},
                "Unexpected workload in approved chart")
        if obj["kind"] not in ("Job", "Deployment", "StatefulSet", "DaemonSet"):
            continue
        pod = obj["spec"]["template"]["spec"]
        require(not pod.get("ephemeralContainers"), "Unexpected ephemeral containers")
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
            require(len(env) == len(container.get("env", [])), "Ambiguous container environment")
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
        check_render(candidate, decode(Path(args.rendered).read_bytes()))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["resolve", "start", "collect", "approve", "verify"])
    parser.add_argument("--domain", choices=DOMAINS)
    parser.add_argument("--request")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--reports", type=Path)
    parser.add_argument("--smoke", type=Path)
    for key in ("context", "namespace", "release", "chart", "values", "rendered"):
        parser.add_argument("--"+key)
    args = parser.parse_args()
    if args.action == "verify":
        verify_deploy(args)
        return
    require(args.smoke is None or (args.action == "collect" and args.domain == "staging"),
            "Only hosted collection accepts a smoke report")
    require(os.environ["GITHUB_REPOSITORY"] == REPO and os.environ["GITHUB_REF"] == "refs/heads/main"
            and os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch"
            and os.environ["GITHUB_WORKFLOW_REF"] == f"{REPO}/{WORKFLOW}@refs/heads/main",
            "Trusted manual runs only")
    if args.action == "resolve":
        candidate = resolve(decode(os.environ["CANDIDATE"]))
        request = os.environ["REQUEST"]
        receipts = request_origin(candidate, request) if request else {}
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print("origin=" + encode(receipts).decode(), file=out)
            print("candidate=" + encode(candidate).decode(), file=out)
            print("domains=" + encode(domains(candidate)).decode(), file=out)
            print("lab_domains=" + encode(lab_domains(candidate)).decode(), file=out)
        print("Candidate fingerprint:", digest(encode(candidate)))
        return
    candidate = decode(os.environ["RESOLVED"])
    validate_candidate(candidate)
    receipts = decode(os.environ["ORIGIN"])
    if args.action == "approve":
        require({p.name for p in args.reports.iterdir()} == {d + ".json" for d in domains(candidate)},
                "Unexpected or incomplete summaries")
        results = {d: decode((args.reports / f"{d}.json").read_bytes()) for d in domains(candidate)}
        record = approval(candidate, args.request, results, receipts)
        verify_hosted_origin(results["staging"])
        seal(args.output, record)
    elif args.domain == "staging":
        report = hosted(candidate, args.request, args.action == "start", receipts.get("staging"), args.smoke)
        args.output.write_bytes(encode(report))
    else:
        report = exchange(candidate, args.domain, args.request, args.action == "start",
                          receipts.get(args.domain), os.environ.get("WAIT_MINUTES", "0"))
        args.output.write_bytes(encode(report))


if __name__ == "__main__":
    main()
