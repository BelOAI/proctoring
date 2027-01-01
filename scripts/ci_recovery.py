"""Exercise a real hot standby and synthetic uploads in a disposable Actions runner."""
from contextlib import ExitStack
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlsplit
import uuid

from websockets.sync.client import connect

from fmp4_qualification_report import manifest_digest
from recovery_e2e import (AUDIO_FIXTURE, VIDEO_FIXTURE, docker_database, environment,
                          request, restore_objects, synthetic, unavailable)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def eventually(predicate, name, limit=45):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(.5)
    raise RuntimeError(f"{name} timed out")


def docker(*args, env=None):
    return subprocess.check_output(["docker", *args], env=env, text=True).strip()


def launch(stack, args, env):
    options = [arg for key in env for arg in ("-e", key)]
    container = docker("run", "-d", *options, *args, env={**os.environ, **env})
    stack.callback(subprocess.run, ["docker", "rm", "-fv", container],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return container


def query(db, statement):
    return docker("exec", db, "psql", "-XAtq", "-v", "ON_ERROR_STOP=1",
                  "-U", "postgres", "-c", statement)


def replicate(stack, db, uri):
    source = docker("inspect", "--format", "{{.NetworkSettings.Networks.bridge.IPAddress}}", db)
    require(bool(source), "Missing replication network")
    docker("exec", db, "sh", "-ec",
           """echo 'host replication postgres all scram-sha-256' >> "$PGDATA/pg_hba.conf" """)
    query(db, "SELECT pg_reload_conf()")
    replica = launch(stack, ["-p", "127.0.0.1::5432", "--tmpfs", "/var/lib/postgresql/data:rw,size=512m",
                             "--entrypoint", "sh", "postgres:16-alpine", "-ec", """
        chown postgres:postgres "$PGDATA"
        chmod 700 "$PGDATA"
        su-exec postgres pg_basebackup -D "$PGDATA" -h "$SOURCE" -U postgres -R -X stream -c fast
        exec su-exec postgres postgres -D "$PGDATA" -c listen_addresses='*'
    """], {"SOURCE": source, "PGPASSWORD": urlsplit(uri).password})
    eventually(lambda: query(db, "SELECT count(*) FROM pg_stat_replication WHERE state='streaming'") == "1",
               "physical replication")
    query(db, "ALTER SYSTEM SET synchronous_standby_names = '*'")
    query(db, "SELECT pg_reload_conf()")
    eventually(lambda: query(db, "SELECT count(*) FROM pg_stat_replication WHERE sync_state='sync'") == "1",
               "synchronous standby")
    require(query(replica, "SELECT pg_is_in_recovery()") == "t", "Expected standby")
    return replica


def ready(api):
    try:
        return request(api + "/readyz", "GET", timeout=3)[0] == 200
    except OSError:
        return False


def api_replica(stack, env):
    allowed = ("DATABASE_URL", "S3_", "OIDC_", "SESSION_CREDENTIAL_PEPPER", "LIVEKIT_",
               "ANALYSIS_WORKER_SECRET", "RUST_LOG")
    settings = {k: v for k, v in env.items() if k.startswith(allowed)}
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    api = f"http://127.0.0.1:{port}"
    container = launch(stack, ["--network", "host", "proctoring-ci/server:candidate"],
                       dict(settings, PORT=str(port)))
    eventually(lambda: ready(api), "API startup")
    return container, api


def worker(stack, api, secret):
    return launch(stack, ["--network", "host", "proctoring-ci/analysis-worker:candidate"],
                  dict(PROCTORING_ANALYSIS_WORKER_MODE="queue", ANALYSIS_WORKER_SECRET=secret,
                       PROCTORING_API_BASE=api, PROCTORING_WORKER_STATE_DIR="/tmp/worker"))


def call(api, path, token, body=None):
    status, raw, _ = request(api + path, "GET" if body is None else "POST", token, body)
    require(status in (200, 201), f"{path.split('?')[0]} returned {status}")
    return json.loads(raw)


def uuid4():
    return str(uuid.uuid4())


def now_ms(start):
    return round((time.monotonic() - start) * 1000)


def run(stack, tmp, report):
    keys, _, issuer, _, db, storage, store, env = environment(stack, tmp, profile=True)
    server, api = api_replica(stack, env)
    replacement, next_api = api_replica(stack, env)
    standby = replicate(stack, db, env["DATABASE_URL"])
    collection = uuid4()
    now = int(time.time())
    policy = dict(id="test", kind="participant", session_id=None, collection_id=collection,
                  scopes=["session:create", "session:write", "evidence:write"], capture_policy_version=1,
                  recording_deadline=now+3600, upload_deadline=now+3600+7*86400, retention_deadline=now+31*86400)

    def sign(grant):
        return synthetic.jwt_for_session(keys["private_key"], "test", issuer, "fixture",
                                         grant["id"], grant, now+3600)

    service = sign(dict(policy, kind="service", scopes=["projection:read"]))
    feed = "/v1/changes?collection_id=" + collection
    changes = []

    def subscribe():
        after = changes[-1]["cursor"] if changes else 0
        return stack.enter_context(connect(api.replace("http:", "ws:") +
                                           f"/v1/changes/ws?collection_id={collection}&after={after}",
                                           additional_headers={"Authorization": "Bearer " + service},
                                           close_timeout=2, proxy=None))

    def drain(stream):
        page = call(api, feed, service)
        while len(changes) < len(page["items"]):
            packet = json.loads(stream.recv(timeout=12))
            changes.extend(packet["items"])
        require(changes == call(api, feed, service)["items"][:len(changes)], "subscription lost or duplicated events")

    sessions = []
    stream = subscribe()
    for enabled in (True, False):
        grant = dict(policy, id=uuid4(), recovery_policy={"screen_ocr": enabled})
        body = dict(entitlement_id=grant["id"], idempotency_key=uuid4())
        admission = call(api, "/v1/sessions/admit", sign(grant), body)
        sid = admission["session_id"]
        reviewer = sign(dict(policy, kind="reviewer", session_id=sid, scopes=["review:read"]))
        prefix = "/v1/sessions/" + sid
        sessions.append((prefix, admission["credential"], reviewer, [], []))
        events = [dict(sequence=i, kind="analysis.capacity", occurred_at_ms=ms,
                       payload=dict(version=1, permittedThrough=level))
                  for i, ms, level in [(1, 1000, "paused"), (2, 1500, "screen")]]
        call(api, prefix + "/events", admission["credential"], {"events": events})
    drain(stream)
    require(changes, "No initial change events")
    report["initial_cursor"] = changes[-1]["cursor"]
    receipts = {}
    for source, path, kind in [("display:1", VIDEO_FIXTURE, "video/mp4"),
                               ("microphone:1", AUDIO_FIXTURE, "audio/mp4")]:
        media = synthetic.read_media_fixture(path, kind)
        active = []
        for prefix, credential, _, objects, coverage in sessions:
            oid = uuid4()
            interval = dict(source_id=source, started_at_ms=1000, ended_at_ms=2000)
            reg = dict(interval, object_id=oid, segment_index=0, size_bytes=media["size"], content_type=kind,
                       media_profile="fmp4-v1", sha256=media["sha256"], content_md5=media["content_md5"])
            url = call(api, prefix+"/evidence", credential, reg)
            require(url["upload_url"].startswith(storage+"/"), "Unexpected upload destination")
            target = urlsplit(url["upload_url"])
            conn = HTTPConnection(target.hostname, target.port, timeout=60)
            stack.callback(conn.close)
            conn.putrequest("PUT", target.path + "?" + target.query)
            for key, value in url["required_headers"].items():
                conn.putheader(key, value)
            if "content-length" not in {k.lower() for k in url["required_headers"]}:
                conn.putheader("Content-Length", media["size"])
            conn.endheaders(media["bytes"][:64])
            active.append((conn, prefix, credential, reg))
            objects.append(oid)
            coverage.append(dict(interval, state="captured"))
        start = time.monotonic()
        if source == "display:1":
            docker("kill", server)
            api = next_api
            eventually(lambda: ready(api), "API replacement")
            report["api_recovery_ms"] = now_ms(start)
        else:
            # Fence the original writer before promotion. Redirect its loopback
            # port so the same live API pool must reconnect without a restart.
            docker("kill", db)
            require(not ready(api), "Database outage did not affect readiness")
            require(query(standby, "SELECT pg_promote(true,30)") == "t", "standby promotion failed")
            db = standby
            destination = docker("port", db, "5432/tcp")
            port = urlsplit(env["DATABASE_URL"]).port
            bridge = subprocess.Popen(["socat", f"TCP4-LISTEN:{port},bind=127.0.0.1,reuseaddr,fork",
                                       "TCP4:" + destination])
            stack.callback(bridge.terminate)
            eventually(lambda: ready(api), "API reconnection")
            report["database_recovery_ms"] = now_ms(start)
        stream.close()
        stream = subscribe()
        for conn, prefix, credential, reg in active:
            conn.send(media["bytes"][64:])
            response = conn.getresponse()
            require(response.status == 200, f"interrupted upload returned {response.status}")
            response.read()
            oid = reg["object_id"]
            replay = call(api, prefix+"/evidence", credential, reg)
            require(replay["object_id"] == oid, "Registration replay changed object")
            endpoint = prefix + "/evidence/" + oid + "/complete"
            receipt = call(api, endpoint, credential, {"sha256": reg["sha256"]})
            require(receipt["state"] == "verified" and
                    all(receipt[k] == reg[k] for k in ("object_id", "sha256", "size_bytes")), "Bad receipt")
            receipts[oid] = receipt
        drain(stream)
        print("PASS active uploads and resumed subscription", source, flush=True)

    manifests = {}
    eventually(lambda: query(db, "SELECT count(*) FROM evidence_objects WHERE media_validation_status='valid'") == "4",
               "media validation")
    for prefix, credential, _, objects, coverage in sessions:
        manifest = dict(manifest_id=uuid4(), expected_object_ids=objects, coverage=coverage, final_event_sequence=2)
        result = call(api, prefix+"/manifest/complete", credential, manifest)
        require(result["manifest_sha256"] == manifest_digest(manifest), "Manifest mismatch")
        manifests[prefix] = manifest
    eventually(lambda: query(db, "SELECT count(*) FROM analysis_jobs") == "2", "job creation")

    # Hold reads from RustFS until the first process is killed. Wait for real
    # lease expiry rather than changing timestamps in the job database.
    secret = env["ANALYSIS_WORKER_SECRET"]
    with unavailable(store):
        first = worker(stack, api, secret)
        eventually(lambda: query(db, "SELECT count(*) FROM analysis_jobs WHERE state='leased'") == "1",
                   "worker lease", 15)
        claimed = query(db, "SELECT id FROM analysis_jobs WHERE state='leased'")
        docker("kill", first)
        start = time.monotonic()
    second = worker(stack, api, secret)
    eventually(lambda: query(db, "SELECT count(*) FROM analysis_jobs WHERE state='complete'") == "2",
               "queue drain after worker death", 180)
    report["worker_recovery_ms"] = now_ms(start)
    docker("stop", second)

    def check_queues():
        require(query(db, "SELECT count(*),count(DISTINCT session_id),sum(attempt_count) FROM analysis_jobs "
                          "WHERE state='complete' AND lease_expires_at IS NULL AND worker_id IS NULL") == "2|2|3",
                "Unexpected number of completed jobs or attempts")
        require(query(db, f"SELECT attempt_count FROM analysis_jobs WHERE id='{claimed}'") == "2",
                "Claimed job not recovered")
        require(query(db, "SELECT count(*) FROM analysis_task_credentials") == "0", "unrevoked task")
        authorized = sessions[0][0].rsplit("/", 1)[1]
        require(query(db, "SELECT session_id,detector,result IS NOT NULL FROM analysis_recovery_windows")
                == f"{authorized}|screen_ocr|t", "Disabled detector ran or authorized result is missing")
        require(query(db, "SELECT count(*),count(DISTINCT session_id),bool_and(status='unavailable' "
                          "AND finding_type IS NULL AND severity IS NULL) FROM automated_findings")
                == "2|2|t", "Missing models produced a detection or duplicate result")
        require(query(db, "SELECT count(*) FROM evidence_objects WHERE media_validation_status!='valid'") == "0",
                "validation backlog")

    check_queues()
    drain(stream)
    stream.close()
    require(len(changes) == int(query(db, "SELECT count(*) FROM outbox")), "change cursor gap")
    report.update(final_cursor=changes[-1]["cursor"], events=len(changes), completed_jobs=2)
    print("PASS worker loss, natural lease expiration and exactly-once results", flush=True)

    def inventory(endpoint):
        snapshot = {}
        for prefix, credential, reviewer, objects, _ in sessions:
            page = call(api, prefix+"/playback", reviewer)
            require({row["object_id"] for row in page["items"]} == set(objects), "Wrong playback inventory")
            for item in page["items"]:
                require(item["url"].startswith(endpoint+"/"), "Wrong restored bucket")
                status, raw, _ = request(item["url"], "GET")
                if status == 404:
                    raise FileNotFoundError(item["object_id"])
                digest = hashlib.sha256(raw).hexdigest()
                oid = item["object_id"]
                require(status == 200 and digest == receipts[oid]["sha256"] == item["sha256"]
                        and len(raw) == receipts[oid]["size_bytes"], "Playback mismatch")
                replay = call(api, prefix+"/evidence/"+oid+"/complete", credential, {"sha256": digest})
                require(replay["state"] == "verified" and replay["object_id"] == oid and replay["sha256"] == digest,
                        "Receipt replay mismatch")
                snapshot[urlsplit(item["url"]).path] = (raw, item["content_type"])
            replay = call(api, prefix+"/manifest/complete", credential, manifests[prefix])
            require(replay["manifest_sha256"] == manifest_digest(manifests[prefix]), "Restored manifest mismatch")
        require(len(snapshot) == 4, "Unexpected archive size")
        return snapshot

    snapshot = inventory(storage)
    docker("stop", replacement)
    backup = subprocess.check_output(["docker", "exec", db, "pg_dump", "-U", "postgres", "-Fc", "-d", "postgres"])
    start = time.monotonic()
    db, uri = docker_database(stack)
    subprocess.run(["docker", "exec", "-i", db, "pg_restore", "--exit-on-error",
                    "--single-transaction", "-U", "postgres", "-d", "postgres"], input=backup, check=True)
    expected = {prefix.rsplit("/", 1)[1]: objects for prefix, _, _, objects, _ in sessions}
    restored, target = restore_objects(stack, snapshot, expected)
    _, api = api_replica(stack, dict(env, DATABASE_URL=uri, S3_ENDPOINT=restored))
    check_queues()
    require(inventory(restored) == snapshot, "Restored object set changed")
    require(call(api, feed, service)["items"] == changes, "Restored projection changed")
    report.update(restore_ms=now_ms(start), sessions=len(sessions), objects=len(snapshot),
                  manifests=[manifest_digest(m) for m in manifests.values()])
    missing = next(iter(snapshot))
    docker("exec", target, "curl", "-fsS", "--aws-sigv4", "aws:amz:us-east-1:s3",
           "-u", "e2e-access-key:e2e-only-secret-key", "-X", "DELETE", "http://127.0.0.1:9000"+missing)
    try:
        inventory(restored)
    except FileNotFoundError as exc:
        require(str(exc) == missing.rsplit("/", 1)[1], "Unexpected missing object")
        report["missing_object_rejected"] = True
    else:
        raise RuntimeError("Incomplete backup accepted")
    print("PASS multi-session restore and missing-object rejection", flush=True)


if __name__ == "__main__":
    require(os.getenv("RUNNER_ENVIRONMENT") == "github-hosted" and os.getenv("GITHUB_ACTIONS") == "true",
            "Only run inside a disposable hosted runner")
    result = dict(source_sha=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"],
                  run_attempt=os.environ["GITHUB_RUN_ATTEMPT"], result="fail",
                  scope="disposable Docker, PostgreSQL streaming replication and RustFS")
    try:
        with ExitStack() as stack:
            run(stack, Path(stack.enter_context(tempfile.TemporaryDirectory())), result)
        result["result"] = "pass"
    finally:
        output = Path(os.environ["RUNNER_TEMP"]) / "recovery"
        output.mkdir(exist_ok=True)
        (output / "report.json").write_text(json.dumps(result, indent=2) + "\n")
