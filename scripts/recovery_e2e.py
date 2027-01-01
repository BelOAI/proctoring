#!/usr/bin/env python3
"""Local server and worker integration with Docker PostgreSQL and HTTP fixtures."""
import base64
import hashlib
import json
import os
import secrets
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import ExitStack, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from fmp4_linux_e2e import check_analysis_rotation, ROOT, AUDIO_FIXTURE, VIDEO_FIXTURE, request, synthetic


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # Signed URLs must never enter test logs.

    def do_PUT(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.objects[urlsplit(self.path).path] = data
        self.send_response(200)
        self.end_headers()

    def do_GET(self):
        key = urlsplit(self.path).path
        if self.headers.get("Authorization", "").startswith("Bearer "):
            self.server.leaked = True
        if key not in self.server.objects:
            self.send_error(404)
            return
        data = self.server.objects[key]
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("x-amz-checksum-sha256", base64.b64encode(hashlib.sha256(data).digest()).decode())
        self.send_header("ETag", '"fixture"')
        self.end_headers()
        if self.command == "GET":
            self.wfile.write(data)

    do_HEAD = do_GET


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def transfer_restart(stack, tmp, binaries, api, server, offer, media):
    root, runtime = tmp/"spool", tmp/"runtime"
    root.mkdir(mode=0o700)
    runtime.mkdir(mode=0o750)
    address = str(runtime/"transfer.sock")
    command = [binaries/"proctoring-transferd"]

    def start(base):
        env = dict(STATE_DIRECTORY=str(root), RUNTIME_DIRECTORY=str(runtime),
                   PROCTORING_API_BASE=base+"/v1", PROCTORING_TRANSFER_QUOTA_BYTES=str(len(media)))
        daemon = subprocess.Popen(command, env=env)
        stack.callback(stop, daemon)
        for _ in range(100):
            with socket.socket(socket.AF_UNIX) as sock:
                if not sock.connect_ex(address):
                    break
            assert daemon.poll() is None
            time.sleep(.05)
        else:
            raise RuntimeError("handoff socket unavailable")
        assert subprocess.run(command, env=env, stderr=subprocess.DEVNULL, timeout=3).returncode != 0
        return daemon

    def send(header, data=None):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(5)
            sock.connect(address)
            raw = json.dumps(header).encode()
            sock.sendall(len(raw).to_bytes(4,"big")+raw)
            with sock.makefile("rb") as f:
                status = f.read(1)
                if data is not None:
                    assert status == bytes([0])
                    sock.sendall(data)
                    status = f.read(1)
                if status == bytes([2]):
                    return json.loads(f.read(int.from_bytes(f.read(4),"big")))
                return status

    offer["api_base"] = api+"/v1"
    server.send_signal(signal.SIGSTOP)
    try:
        daemon = start(api)
        assert send(dict(offer, api_base="https://wrong.example/v1")) == bytes([3])
        assert send(offer, bytes(len(media))) == bytes([3])
        assert send(offer, media) == bytes([1])
        assert send(offer) == bytes([1])
        assert send(dict(offer, deadline=offer["deadline"]-1)) == bytes([3])
        assert send(dict(offer, session=str(uuid.uuid4()))) == bytes([3])
        daemon.kill()
        daemon.wait()
    finally:
        server.send_signal(signal.SIGCONT)
    assert subprocess.run(command, env=dict(STATE_DIRECTORY=str(root),RUNTIME_DIRECTORY=str(runtime),
                          PROCTORING_API_BASE="https://wrong.example/v1"),
                          stderr=subprocess.DEVNULL,timeout=5).returncode != 0
    assert len(list(root.glob("*.mp4"))) == 1
    start(api)
    for _ in range(100):
        result = send(offer)
        if isinstance(result, dict):
            break
        assert result == bytes([1])
        time.sleep(.2)
    else:
        raise RuntimeError("no verified receipt after service restart")
    assert send(offer) == result
    with sqlite3.connect(root/"transfers.sqlite3") as db:
        assert db.execute("select count(credential) from transfers").fetchone() == (0,)
    db.close()
    assert not list(root.glob("*.mp4"))
    print("PASS service restart, quota, credential isolation and verified receipt")
    return result


def docker_database(stack, profile=False):
    password = secrets.token_hex(24)
    container = subprocess.check_output([
        "docker", "run", "--rm", "-d", "-p", "127.0.0.1::5432", "--tmpfs",
        "/var/lib/postgresql/data:rw,size=512m", "-e", "POSTGRES_PASSWORD", "postgres:16-alpine",
        *(["-c", "shared_preload_libraries=pg_stat_statements"] if profile else [])
    ], env=dict(os.environ, POSTGRES_PASSWORD=password), text=True).strip()
    stack.callback(subprocess.run, ["docker", "stop", container], stdout=subprocess.DEVNULL)
    address = subprocess.check_output(["docker", "port", container, "5432/tcp"], text=True).strip()
    assert address.startswith("127.0.0.1:")
    for _ in range(60):
        if not subprocess.run(["docker", "exec", container, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]).returncode:
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("PostgreSQL startup timeout")

    return container, f"postgres://postgres:{password}@{address}/postgres?sslmode=disable"


def docker_storage(stack):
    # Use the same pinned S3 implementation as the paired Docker load runs.
    image = "rustfs/rustfs@sha256:2b7ab5b97481d4670de29826b09999ec809ad94e1825cec39642023477742620"
    service = subprocess.check_output([
        "docker", "run", "-d", "--rm", "--memory=768m", "-p", "127.0.0.1::9000",
        "-e", "RUSTFS_ACCESS_KEY=e2e-access-key", "-e", "RUSTFS_SECRET_KEY=e2e-only-secret-key",
        "-e", "RUSTFS_CONSOLE_ENABLE=false", image], text=True).strip()
    stack.callback(subprocess.run, ["docker", "stop", service], stdout=subprocess.DEVNULL)
    address = subprocess.check_output(["docker", "port", service, "9000/tcp"], text=True).strip()
    assert address.startswith("127.0.0.1:")
    endpoint = "http://" + address
    subprocess.run(["docker", "exec", service, "curl", "--silent", "--fail", "--show-error", "--retry", "10",
                    "--retry-connrefused", "--retry-delay", "1", "--aws-sigv4", "aws:amz:us-east-1:s3",
                    "-u", "e2e-access-key:e2e-only-secret-key", "-X", "PUT", "http://127.0.0.1:9000/test"], check=True)
    return endpoint, service


@contextmanager
def unavailable(container):
    subprocess.run(["docker", "pause", container], check=True, stdout=subprocess.DEVNULL)
    try:
        yield
    finally:
        subprocess.run(["docker", "unpause", container], check=True, stdout=subprocess.DEVNULL)


def restore_objects(stack, snapshot, inventory):
    expected = {f"/test/sessions/{session}/{oid}" for session, objects in inventory.items() for oid in objects}
    if not expected or set(snapshot) != expected:
        raise ValueError("Backup is missing expected media or includes unrelated objects")
    endpoint, service = docker_storage(stack)
    for key, (data, mime) in snapshot.items():
        subprocess.run([
            "docker", "exec", "-i", service, "curl", "--silent", "--show-error", "--fail",
            "--aws-sigv4", "aws:amz:us-east-1:s3", "-u", "e2e-access-key:e2e-only-secret-key",
            "-X", "PUT", "-H", "Content-Type: " + mime, "--data-binary", "@-",
            "http://127.0.0.1:9000" + key,
        ], input=data, check=True)
    return endpoint, service


def start_server(stack, binaries, env, api):
    server = subprocess.Popen([binaries/"proctoring-server"], env=env)
    stack.callback(stop, server)
    for _ in range(120):
        try:
            if request(api+"/readyz", "GET")[0] == 200:
                break
        except OSError:
            pass
        if server.poll() is not None:
            raise RuntimeError("server exited")
        time.sleep(0.25)
    else:
        raise RuntimeError("server readiness timeout")

    return server


def environment(stack, tmp, profile=False):
    keys = synthetic.create_keypair(tmp, "test")
    fixture = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    fixture.objects = {"/jwks": keys["jwks"].read_bytes()}
    fixture.leaked = False
    threading.Thread(target=fixture.serve_forever, daemon=True).start()
    stack.callback(fixture.server_close)
    stack.callback(fixture.shutdown)
    issuer = f"http://127.0.0.1:{fixture.server_port}"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    api = f"http://127.0.0.1:{port}"
    container, db_url = docker_database(stack, profile)

    original_store, rustfs = docker_storage(stack) if profile or os.getenv("PROCTORING_TEST_RUSTFS") == "1" else (issuer, None)
    secret = secrets.token_hex(24)
    env = dict(os.environ, PORT=str(port), DATABASE_URL=db_url,
               OIDC_ISSUER=issuer, OIDC_AUDIENCE="fixture", OIDC_JWKS_URL=issuer+"/jwks",
               SESSION_CREDENTIAL_PEPPER=secrets.token_hex(32), ANALYSIS_WORKER_SECRET=secret,
               LIVEKIT_URL="ws://127.0.0.1:7880", LIVEKIT_API_KEY="test", LIVEKIT_API_SECRET=secrets.token_hex(32),
               S3_BUCKET="test", S3_ENDPOINT=original_store, S3_ACCESS_KEY_ID="e2e-access-key", S3_SECRET_ACCESS_KEY="e2e-only-secret-key",
               S3_REGION="us-east-1", RUST_LOG="warn", PROCTORING_ANALYSIS_WORKER_MODE="queue",
               PROCTORING_WORKER_STATE_DIR=str(tmp/"state"), PROCTORING_API_BASE=api,
               REVIEW_BROWSER_ORIGINS="https://review.example.test", PROCTORING_OCR_RULES="41=synthetic", PROCTORING_RECOVERY_OCR_LANGUAGES="eng")
    return keys, fixture, issuer, api, container, original_store, rustfs, env


def run(stack, tmp):
    keys, fixture, issuer, api, container, original_store, rustfs, env = environment(stack, tmp)
    env.update(MACHINE_OIDC_ISSUER=issuer+"/machines", MACHINE_OIDC_AUDIENCE="recorders",
               MACHINE_OIDC_JWKS_URL=issuer+"/jwks")
    secret = env["ANALYSIS_WORKER_SECRET"]

    def sql(statement):
        return subprocess.check_output(["docker", "exec", container, "psql", "-XAt", "-v", "ON_ERROR_STOP=1",
                                        "-U", "postgres", "-c", statement], text=True).strip()

    def check_migrations(through=None):
        expected = []
        for path in sorted((ROOT / "services/server/migrations").glob("*.sql")):
            version = int(path.name.split("_", 1)[0])
            if through is None or version <= through:
                expected.append(f"{version}|t|{hashlib.sha384(path.read_bytes()).hexdigest()}")
        applied = sql("SELECT version,success,encode(checksum,'hex') FROM _sqlx_migrations ORDER BY version")
        if not expected or applied.splitlines() != expected:
            raise RuntimeError("Unexpected SQLx migration history, failed migration or checksum mismatch")

    binaries = Path(os.getenv("CARGO_TARGET_DIR", ROOT/"target"))/"debug"
    prior = Path(os.environ["PROCTORING_PRIOR_BIN_DIR"]) if os.getenv("PROCTORING_PRIOR_BIN_DIR") else None
    if prior:
        assert rustfs and prior.resolve() != binaries.resolve()
        assert (prior/"proctoring-server").is_file() and (prior/"proctoring-analysis-worker").is_file()
    server = start_server(stack, prior or binaries, env, api)
    check_migrations(31 if prior else None)

    def call(path, token, body=None, codes=(200, 201)):
        code, data, _ = request(api+path, "GET" if body is None else "POST", token, body)
        if code not in codes:
            raise RuntimeError(f"{path} returned {code}")
        return json.loads(data) if data and code < 400 else None

    now = int(time.time())
    policy = dict(id="fixture", kind="participant", session_id=None, collection_id=str(uuid.uuid4()),
                  scopes=["session:create", "session:write", "evidence:write"], capture_policy_version=1,
                  recording_deadline=now+3600, upload_deadline=now+3600+7*86400, retention_deadline=now+31*86400)

    def sign(entitlement, ttl=3600):
        return synthetic.jwt_for_session(keys["private_key"], "test", issuer, "fixture",
                                         entitlement["kind"], entitlement, now+ttl)

    admission = dict(entitlement_id="fixture", idempotency_key=str(uuid.uuid4()))
    token = sign(dict(policy, recovery_policy={"screen_ocr": True}))
    admitted = call("/v1/sessions/admit", token, admission)
    session = admitted["session_id"]
    credential = admitted["credential"]
    prefix = "/v1/sessions/"+session
    assert call("/v1/sessions/admit", token, admission)["session_id"] == session
    call("/v1/sessions/admit", sign(policy), admission, (409,))
    reviewer = sign(dict(policy, kind="reviewer", session_id=session, scopes=["review:read"]))
    assert call(prefix+"/capabilities", credential)["recovery_policy"] == {"screen_ocr": True, "face_presence": False}
    if rustfs:
        with unavailable(container):
            assert request(api+"/readyz", "GET", timeout=5)[0] == 503
            assert request(api+"/healthz", "GET", timeout=5)[0] == 200
        resumed = time.monotonic()
        for _ in range(30):
            if request(api+"/readyz", "GET", timeout=5)[0] == 200:
                break
            time.sleep(0.25)
        else:
            raise RuntimeError("API did not recover after PostgreSQL resumed")
        assert call("/v1/sessions/admit", token, admission)["session_id"] == session
        print(f"PASS Docker PostgreSQL outage, readiness and admission replay in {time.monotonic()-resumed:.2f}s")
    events = [dict(sequence=i+1, kind="analysis.capacity", occurred_at_ms=ms,
                   payload=dict(version=1, permittedThrough=level)) for i, (ms, level) in
              enumerate([(1000, "paused"), (1500, "screen")])]
    call(prefix+"/events", credential, {"events": events})
    projection = sign(dict(policy, kind="service", scopes=["projection:read"]))
    operator = sign(dict(policy, kind="operator", session_id=session, scopes=["session:revoke"]))
    feed = "/v1/changes?collection_id=" + policy["collection_id"]
    cursor = call(feed, projection)["next_cursor"]
    assert cursor > 0
    objects, coverage = [], []
    screen = Path(os.environ.get("PROCTORING_TEST_VIDEO", VIDEO_FIXTURE))
    for name, path, kind in [("display:1", screen, "video/mp4"), ("camera:1", VIDEO_FIXTURE, "video/mp4"),
                             ("microphone:1", AUDIO_FIXTURE, "audio/mp4")]:
        media = synthetic.read_media_fixture(path, kind)
        obj = str(uuid.uuid4())
        interval = dict(source_id=name, started_at_ms=1000, ended_at_ms=2000)
        registration = dict(interval, object_id=obj, segment_index=0, size_bytes=media["size"], content_type=kind,
                            media_profile="fmp4-v1", sha256=media["sha256"], content_md5=media["content_md5"])
        if name.startswith("microphone"):
            transfer = "transfer." + base64.urlsafe_b64encode(hashlib.sha256(
                b"proctoring-transfer-v1:" + credential.encode()).digest()).decode().rstrip("=")
            call(prefix+"/capabilities", transfer, codes=(401,403))
            call(prefix+"/events", transfer, {"events":events}, (401,403))
            offer = dict(version=1, session=session, token=transfer,
                         deadline=policy["upload_deadline"], registration=registration)
            receipt = transfer_restart(stack, tmp, binaries, api, server, offer, media["bytes"])
            assert receipt["sha256"] == media["sha256"] and receipt["object_id"] == obj
        else:
            upload = call(prefix+"/evidence", credential, registration)
            assert upload["upload_url"].startswith(original_store+"/")
            if rustfs and not objects:
                with unavailable(rustfs):
                    try:
                        request(upload["upload_url"], "PUT", raw=media["bytes"], headers=upload["required_headers"], timeout=1)
                    except OSError:
                        pass
                    else:
                        raise RuntimeError("RustFS outage was not observed")
                    assert sql("SELECT state FROM evidence_objects") == "uploading"
                resumed = time.monotonic()
                stop(server)
                server = start_server(stack, binaries, env, api)
                check_migrations()
                # An unfinished upload may expire without ever having a receipt.
                sql("""BEGIN;
                    DO $$ BEGIN
                      BEGIN
                        UPDATE evidence_objects SET state='verified';
                        RAISE EXCEPTION 'verified without verified_at';
                      EXCEPTION WHEN check_violation THEN NULL;
                      END;
                      BEGIN
                        UPDATE evidence_objects SET state='deleted';
                        RAISE EXCEPTION 'deleted without retention_deleted_at';
                      EXCEPTION WHEN check_violation THEN NULL;
                      END;
                    END $$;
                    UPDATE evidence_objects SET state='deleted', retention_deleted_at=now();
                    ROLLBACK;""")
                upload = call(prefix+"/evidence", credential, registration)
                assert upload["object_id"] == obj and upload["upload_url"].startswith(original_store+"/")
                print(f"PASS RustFS outage, API and validators restarted in {time.monotonic()-resumed:.2f}s")
            assert request(upload["upload_url"], "PUT", raw=media["bytes"], headers=upload["required_headers"])[0] == 200
            receipt = call(prefix+"/evidence/"+obj+"/complete", credential, {"sha256": media["sha256"]})
        assert receipt["state"] == "verified"
        objects.append(obj)
        coverage.append(dict(interval, state="captured"))
    # Wait for partial review before the manifest. All objects may already
    # be validated when the storage transaction closes the session.
    for _ in range(60):
        if sql("SELECT count(*) FROM evidence_objects WHERE media_validation_status='valid'") == "3":
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("partial validation did not finish")
    review = api+prefix+"/review/"
    query = "?source_id=display%3A1&start_ms=1000&end_ms=1500"
    origin = {"Origin": "https://review.example.test"}
    preflight = {**origin, "Access-Control-Request-Method": "GET", "Access-Control-Request-Headers": "authorization"}
    code, _, headers = request(review+"window"+query,"OPTIONS",headers=preflight)
    assert code == 204 and headers.get("access-control-allow-origin") == origin["Origin"], (code,headers)
    for denied in [{**preflight,"Origin":"https://other.example.test"},
                   {**preflight,"Access-Control-Request-Headers":"x-unrelated"}]:
        assert request(review+"window"+query,"OPTIONS",headers=denied)[0] == 403
    browser = dict(policy, kind="reviewer", session_id=session, scopes=["review:read"])
    for invalid in [reviewer,sign(dict(browser,session_id=None),900),sign(dict(browser,session_id=str(uuid.uuid4())),900)]:
        assert request(review+"window"+query,"GET",invalid,headers=origin)[0] == 403
    scoped = sign(browser, 900)
    code, data, _ = request(review+"window"+query,"GET",scoped,headers=origin)
    assert code == 200, code
    page=json.loads(data)
    assert [entry["object_id"] for entry in page["objects"]] == [objects[0]]
    assert page["playlists"][0]["object_ids"] == [objects[0]]
    code, playlist, _ = request(review+"playlist.m3u8"+query,"GET",scoped,headers=origin)
    assert code == 200 and playlist.startswith(b"#EXTM3U") and playlist.endswith(b"#EXT-X-ENDLIST\n")
    assert scoped.encode() not in playlist
    import re
    init_size=int(re.search(rb'BYTERANGE="(\d+)@0"',playlist)[1])
    size,offset=map(int,re.search(rb'#EXT-X-BYTERANGE:(\d+)@(\d+)',playlist).groups())
    assert init_size == offset and offset + size == screen.stat().st_size
    assert screen.read_bytes()[offset+4:offset+8] in (b'moof', b'sidx')
    assert not call(prefix+"/review/window?start_ms=2000&end_ms=3000", reviewer)["objects"]
    # Isolated interval after the real media. Use a known visible session.
    bounds = prefix+"/review/window?start_ms=2000&end_ms="
    code, body, _ = request(api+bounds+"302001", "GET", scoped)
    assert code == 400 and json.loads(body)["code"] == "invalid_request"
    for first, last in [(1, 500), (501, 501)]:
        sql(f"""INSERT INTO evidence_objects
                (session_id,object_id,source_id,segment_index,started_at_ms,ended_at_ms,size_bytes,
                 content_type,sha256,content_md5,object_key,state,storage_etag,stored_size_bytes,
                 verified_at,media_validation_status,media_profile,initialization_bytes)
                SELECT '{session}',gen_random_uuid(),'display:2',n,2000+n,2001+n,size_bytes,
                 content_type,sha256,content_md5,'bounds/'||n,state,storage_etag,stored_size_bytes,
                 verified_at,media_validation_status,media_profile,initialization_bytes
                FROM evidence_objects CROSS JOIN generate_series({first},{last}) n
                WHERE session_id='{session}' AND source_id='display:1';
                INSERT INTO session_events(session_id,sequence,event_id,event_type,occurred_at,payload)
                SELECT '{session}',1000+n,gen_random_uuid(),'capture.coverage_gap',now(),
                jsonb_build_object('sourceId','camera:2','startedAtMs',2000+n,'endedAtMs',2001+n)
                FROM generate_series({first},{last}) n""")
        if last == 500:
            boundary = call(bounds+"302000", scoped)
            assert len(boundary["objects"]) == 500 and len(boundary["coverage"]) == 1000
            assert [len(p["object_ids"]) for p in boundary["playlists"]] == [16]*31+[4]
            assert [len(p["object_ids"]) for p in call(bounds+"2017",scoped)["playlists"]] == [16]
            assert [len(p["object_ids"]) for p in call(bounds+"2018",scoped)["playlists"]] == [16,1]
        else:
            for source in ["display:2", "camera:2"]:
                code, body, _ = request(api+bounds+"302000&source_id="+source, "GET", scoped)
                assert code == 400 and json.loads(body)["code"] == "review_window_too_dense"
            smaller = call(bounds+"2480", scoped)
            assert len(smaller["objects"]) == 479 and len(smaller["coverage"]) == 958
    sql(f"DELETE FROM evidence_objects WHERE session_id='{session}' AND source_id='display:2'; DELETE FROM session_events WHERE session_id='{session}' AND sequence>1000")
    print("PASS review window 300000/300001 ms, 500/501 objects and gaps, 16/17 playlist entries")
    filters = "?start_ms=1000&end_ms=1500"
    events = call(prefix+"/analysis/events"+filters, scoped)["items"]
    assert len(events)==1 and events[0]["details"]["permitted_through"]=="paused"
    # Recovery has not been staged yet. A seek still retains the preceding
    # analysis pause once, followed by the in-window return to full capacity.
    middle = prefix+"/analysis/events?start_ms=1200&end_ms=1800&limit=1"
    pause = call(middle, scoped)
    assert pause["items"] == events and pause["next_sequence"] == 1
    resumed = call(middle+"&after_sequence=1", scoped)
    assert [item["details"]["permitted_through"] for item in resumed["items"]] == ["screen"]
    assert not call(prefix+"/analysis/events?start_ms=1501&end_ms=1800", scoped)["items"]
    for endpoint in ["analysis/transcripts","analysis/findings","annotations","analysis/events"]:
        call(prefix+"/"+endpoint+"?start_ms=0", reviewer, codes=(400,))
        call(prefix+"/"+endpoint+filters, scoped)
    note = dict(annotation_id=str(uuid.uuid4()), at_ms=1200, text="test note")
    assert request(api+prefix+"/annotations","POST",scoped,note,headers=origin)[0]==403
    writer = sign(dict(browser,scopes=["review:read","review:annotate"]),900)
    assert request(api+prefix+"/annotations","POST",writer,note,headers=origin)[0] == 409
    assert sql("SELECT count(*) FROM analysis_jobs") == "0"
    manifest = dict(manifest_id=str(uuid.uuid4()), expected_object_ids=objects, coverage=coverage, final_event_sequence=2)
    for _ in range(2):
        confirmed = call(prefix+"/manifest/complete", credential, manifest)
        assert confirmed["object_count"] == 3

    assert confirmed["media_validation_status"] == "complete"
    assert sql("SELECT string_agg(event_type,',' ORDER BY revision) FROM outbox WHERE event_type IN "
               "('session.storage_completed','session.media_validation_updated')") == (
                   "session.storage_completed,session.media_validation_updated")
    assert sql("SELECT max(revision)=count(*) AND count(DISTINCT revision)=count(*) FROM outbox") == "t"

    for _ in range(2):
        assert request(api+prefix+"/annotations","POST",writer,note,headers=origin)[0] in (200,201)
    assert len(call(prefix+"/annotations"+filters, scoped)["items"])==1
    assert not call(prefix+"/annotations?start_ms=1201&end_ms=1500", scoped)["items"]
    internal = "/internal/v1/analysis"
    worker_id = {"worker_id": str(uuid.uuid4())}
    for _ in range(60):
        if sql("SELECT media_validation_status FROM sessions") == "complete":
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("validation incomplete")
    assert call(internal+"/jobs/claim", secret, worker_id)["job"] is None
    job = call(internal+"/jobs/claim", secret, dict(worker_id, recovery_v1=True))["job"]
    assert job["profile_version"] == 2
    task = check_analysis_rotation(api, session, job["id"], worker_id["worker_id"], secret,
                                   job["task_credential"], {objects[-1]: hashlib.sha256(AUDIO_FIXTURE.read_bytes()).hexdigest()})
    route = internal+"/sessions/"+session
    call(route+"/recovery", reviewer, codes=(401,403))
    call(prefix+"/playback", task, codes=(403,))
    call(internal+"/sessions/"+str(uuid.uuid4())+"/recovery", task, codes=(403,))
    assert [i["source_id"] for i in call(route+"/audio", task)["items"]] == ["microphone:1"]
    window = call(route+"/recovery", task)
    assert window["media"]["source_id"] == "display:1" and window["end_ms"] == 1500
    job_path = internal+"/jobs/"+job["id"]
    call(job_path+"/complete", secret, worker_id, (404,409))
    call(route+"/recovery/"+str(window["id"]), task, dict(status="ocr", text="private"), (400,))
    assert call(job_path+"/fail", secret, dict(worker_id, error_code="temporary"))["state"] == "retry"
    call(route+"/recovery", task, codes=(403,))
    assert sql("SELECT state,attempt_count FROM analysis_jobs") == "retry|1"
    assert sql("SELECT count(*) FROM analysis_task_credentials") == "0"
    sql("UPDATE analysis_jobs SET next_attempt_at=now()")
    if prior:
        # Use the released worker with the upgraded server on a retried job.
        worker = subprocess.Popen([prior/"proctoring-analysis-worker"], env=env)
    else:
        worker = subprocess.Popen([binaries/"proctoring-analysis-worker"], env=env)
    stack.callback(stop, worker)
    for _ in range(90):
        state, attempts = sql("SELECT state,attempt_count FROM analysis_jobs").split("|")
        if state == "complete":
            break
        if (state == "retry" and attempts != "1") or state == "dead_letter" or worker.poll() is not None:
            raise RuntimeError(f"worker failed with job state {state}")
        time.sleep(0.5)
    else:
        raise RuntimeError("worker timeout")

    def check_retried_job():
        assert sql("SELECT id,state,attempt_count,worker_id IS NULL,lease_expires_at IS NULL "
                   "FROM analysis_jobs") == f"{job['id']}|complete|2|t|t"
        assert sql("SELECT count(*) FROM analysis_task_credentials") == "0"
        assert sql("SELECT id,result IS NOT NULL FROM analysis_recovery_windows") == f"{window['id']}|t"
        assert call(internal+"/jobs/claim", secret, dict(worker_id, recovery_v1=True))["job"] is None
        call(route+"/recovery", task, codes=(403,))

    check_retried_job()
    timeline = prefix+"/analysis/recovery"
    rows = call(timeline+"?start_ms=1000&end_ms=1500", reviewer)["items"]
    assert len(rows) == 1 and rows[0]["origin"] == "server"
    assert rows[0]["result"]["status"] == "ocr"
    if "PROCTORING_TEST_VIDEO" in os.environ:
        assert rows[0]["result"]["rule_ids"] == [41]
    assert not call(timeline+"?start_ms=1500&end_ms=2000", reviewer)["items"]
    assert sql("SELECT count(*) FROM session_events WHERE event_type='analysis.capacity'") == "2"
    assert not fixture.leaked
    assert not list((tmp/"state"/"tmp").iterdir())
    assert "private" not in sql("SELECT result FROM analysis_recovery_windows").lower()
    assert "synthetic" not in sql("SELECT result FROM analysis_recovery_windows").lower()
    # Quiesce the isolated stack. Restore into a different Docker PostgreSQL
    # and storage endpoint, retaining only the original identity trust anchor.
    stop(worker)
    checkpoint = call(feed+f"&after={cursor}", projection)
    assert checkpoint["items"] and checkpoint["next_cursor"] > cursor
    media_snapshot = {}
    for item in call(prefix+"/playback", reviewer)["items"]:
        assert item["url"].startswith(original_store+"/")
        code, raw, _ = request(item["url"], "GET")
        assert code == 200 and hashlib.sha256(raw).hexdigest() == item["sha256"]
        media_snapshot[urlsplit(item["url"]).path] = (raw, item["content_type"])
    stop(server)
    backup = subprocess.check_output(["docker", "exec", container, "pg_dump", "-U", "postgres",
                                      "-Fc", "-d", "postgres"])
    assert len(media_snapshot) == 3
    fixture.objects = {"/jwks": fixture.objects["/jwks"]}
    started = time.monotonic()
    original = container
    container, restored_url = docker_database(stack)
    assert container != original
    assert not sql("SELECT to_regclass('public.sessions')")
    subprocess.run(["docker", "exec", "-i", container, "pg_restore", "--exit-on-error",
                    "--single-transaction", "-U", "postgres", "-d", "postgres"], input=backup, check=True)
    restored = None
    if rustfs:
        storage, _ = restore_objects(stack, media_snapshot, {session: objects})
        assert storage != original_store
    else:
        restored = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        restored.objects = {key: pair[0] for key, pair in media_snapshot.items()}
        restored.leaked = False
        threading.Thread(target=restored.serve_forever, daemon=True).start()
        stack.callback(restored.server_close)
        stack.callback(restored.shutdown)
        storage = f"http://127.0.0.1:{restored.server_port}"
    restored_env = dict(env, DATABASE_URL=restored_url, S3_ENDPOINT=storage)
    # An older runtime must not try to re-apply the old embedded migration list.
    server = start_server(stack, prior or binaries, dict(restored_env, SKIP_MIGRATIONS="true"), api)
    check_migrations()
    assert call(feed+f"&after={cursor}", projection) == checkpoint
    cursor = checkpoint["next_cursor"]
    assert not call(feed+f"&after={cursor}", projection)["items"]
    page = call(prefix+"/playback", reviewer)
    assert {i["object_id"] for i in page["items"]} == set(objects)
    for item in page["items"]:
        assert item["url"].startswith(storage+"/") and item["media_validation_status"] == "valid"
        code, raw, _ = request(item["url"], "GET")
        assert code == 200 and hashlib.sha256(raw).hexdigest() == item["sha256"]
        retry = call(prefix+"/evidence/"+item["object_id"]+"/complete", credential, {"sha256": item["sha256"]})
        assert retry["state"] == "verified" and retry["sha256"] == item["sha256"]
    replay = call(prefix+"/manifest/complete", credential, manifest)
    assert replay["manifest_sha256"] == confirmed["manifest_sha256"]
    assert sql("SELECT count(*) FROM session_manifests") == "1"
    check_retried_job()
    assert call(timeline+"?start_ms=1000&end_ms=1500", reviewer)["items"] == rows
    assert restored is None or not restored.leaked
    print(f"PASS restored Docker database, three objects, receipts, manifest and OCR in {time.monotonic()-started:.2f}s")
    for _ in range(2):
        call(prefix+"/revoke", operator, {"reason": "synthetic recovery"}, (204,))
    revoked = call(feed+f"&after={cursor}", projection)
    assert [e["event_type"] for e in revoked["items"]] == ["session.revoked"]
    print("PASS restored change cursor, terminal page and idempotent API revocation")
    if prior:
        print("PASS migration from 31, prior worker on current server and prior runtime rollback")
    # Prior releases returned a transient conflict for revocation. The
    # current server must close review with a terminal denial on every path.
    for endpoint in [review+"playlist.m3u8"+query, review+"window"+query,
                     api+prefix+"/analysis/events"+filters, api+prefix+"/annotations"+filters]:
        code = request(endpoint, "GET", scoped, headers=origin)[0]
        assert code in ((403, 409) if prior else (403,)), (endpoint, code)
    if rustfs:
        assert sql("SELECT extract(epoch FROM retention_deadline)::bigint FROM sessions") == str(policy["retention_deadline"])
        assert sql("SELECT count(*) FROM evidence_objects WHERE state='verified'") == "3"
        stop(server)
        # Advance only the restored fixture deadlines. Startup runs the real retention worker.
        sql("UPDATE sessions SET recording_deadline=now()-interval '9 days', "
            "upload_deadline=now()-interval '2 days', retention_deadline=now()-interval '1 day'")
        start_server(stack, binaries, restored_env, api)
        for _ in range(60):
            if sql("SELECT count(*) FROM evidence_objects WHERE state='deleted'") == "3":
                break
            time.sleep(0.25)
        else:
            raise RuntimeError("retention worker did not purge restored objects")
        assert sql("SELECT count(*) FROM evidence_objects WHERE retention_deleted_at IS NOT NULL "
                   "AND verified_at IS NOT NULL") == "3"
        assert sql("SELECT count(*) FROM analysis_recovery_windows") == "0"
        assert sql("SELECT count(*) FROM outbox WHERE event_type='session.retention_purged'") == "1"
        purged = call(feed+f"&after={revoked['next_cursor']}", projection)
        assert [e["event_type"] for e in purged["items"]] == ["session.retention_purged"]
        for item in page["items"]:
            assert request(item["url"], "GET")[0] == 404
        print("PASS second Docker RustFS, original retention deadline, revocation and purge on restart")
    # Use a second issuer with the SAME test signing key to catch trust mix-ups.
    def machine_request(kind="machine", audience="recorders", authority=issuer+"/machines", mode="1"):
        grant = dict(policy, kind=kind)
        jwt = synthetic.jwt_for_session(keys["private_key"], "test", authority, audience,
                                        "desk-17", grant, now+3600)
        return request(api+"/v1/sessions/admit", "POST", jwt, admission,
                       headers={"X-Proctoring-Machine": mode})[:2]

    count_before = sql("SELECT count(*) FROM sessions")
    assert machine_request(mode="check") == (204, b"")
    assert sql("SELECT count(*) FROM sessions") == count_before
    assert machine_request("participant")[0] == 403
    assert machine_request(audience="fixture")[0] == 401
    assert machine_request(authority=issuer)[0] == 401
    call("/v1/sessions/admit", sign(dict(policy, kind="machine")), admission, (403,))
    status, data = machine_request()
    assert status == 201, status
    machine = json.loads(data)
    assert machine["session_id"] != session
    assert json.loads(machine_request()[1])["session_id"] == machine["session_id"]
    assert call("/v1/sessions/"+machine["session_id"]+"/capabilities",
                machine["credential"])["session_id"] == machine["session_id"]
    print("PASS isolated machine admission, replay, role, issuer, audience and scoped credential")
    print("PASS partial HLS, byte ranges, scoped browser access, preflight, revocation")
    print("PASS 3 verified objects, 1 scoped recovery, 2 attempts, original gaps retained")
    print("PASS Docker RustFS signed uploads and downloads" if original_store != issuer
          else "PASS no bearer at fixture storage")


if __name__ == "__main__":
    with ExitStack() as stack:
        run(stack, Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp"))))
