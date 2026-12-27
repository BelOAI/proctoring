"""Replay two archives against local binaries with disposable Docker PostgreSQL and RustFS."""

import argparse
import hashlib
import json
import os
import platform
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import ExitStack
from pathlib import Path

from storage_meter import meter

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import recovery_e2e as fixture


def run(stack, tmp, args):
    keys, _, issuer, api, container, storage, _, env = fixture.environment(stack, tmp, profile=True)

    def sql(query):
        return subprocess.check_output(
            [
                "docker",
                "exec",
                container,
                "psql",
                "-XAt",
                "-v",
                "ON_ERROR_STOP=1",
                "-U",
                "postgres",
                "-c",
                query,
            ],
            text=True,
        ).strip()

    traffic = []
    if args.meter:
        storage = env["S3_ENDPOINT"] = meter(stack, storage, traffic)
    env["PROCTORING_ANALYSIS_TIMINGS"] = "1"
    sql("CREATE EXTENSION pg_stat_statements")
    fixture.start_server(stack, args.binaries, env, api)
    subprocess.run(["bash", HERE / "fixtures.sh", tmp], check=True)
    media = {}
    for source in ("display", "microphone"):
        kind = "audio/mp4" if source == "microphone" else "video/mp4"
        media[source + ":0"] = (kind, fixture.synthetic.read_media_fixture(tmp / (source + ".mp4"), kind))
    timings = {}

    def timed(phase, url, method, token=None, body=None, **kwargs):
        start = time.perf_counter()
        code, data, _ = fixture.request(url, method, token, body, **kwargs)
        timings.setdefault(phase, []).append(round((time.perf_counter() - start) * 1000, 3))
        if code not in (200, 201, 204):
            raise RuntimeError(f"{phase}: HTTP {code}")
        return data

    def post(phase, path, token, **body):
        return json.loads(timed(phase, api + path, "POST", token, body))

    def sign(policy, ttl=900):
        return fixture.synthetic.jwt_for_session(
            keys["private_key"], "test", issuer, "fixture", policy["id"], policy, int(time.time()) + ttl
        )

    sql("SELECT pg_stat_statements_reset()")
    for _ in range(2):
        now = int(time.time())
        policy = {
            "id": str(uuid.uuid4()),
            "kind": "participant",
            "session_id": None,
            "collection_id": str(uuid.uuid4()),
            "scopes": ["session:create", "session:write", "evidence:write"],
            "capture_policy_version": 1,
            "recording_deadline": now + 10800,
            "upload_deadline": now + 10800 + 7 * 86400,
            "retention_deadline": now + 31 * 86400,
        }
        admitted = post(
            "admission",
            "/v1/sessions/admit",
            sign(dict(policy, recovery_policy={"screen_ocr": args.ocr})),
            entitlement_id=policy["id"],
            idempotency_key=str(uuid.uuid4()),
        )
        credential = admitted["credential"]
        prefix = "/v1/sessions/" + admitted["session_id"]
        events = [
            {
                "sequence": i + 1,
                "kind": "analysis.capacity",
                "occurred_at_ms": ms,
                "payload": {"version": 1, "permittedThrough": level},
            }
            for i, (ms, level) in enumerate([(1000, "paused"), (1500, "screen")])
        ]
        post("events", prefix + "/events", credential, events=events)
        objects, coverage = [], []
        for i in range(args.segments):
            for name, (kind, item) in media.items():
                oid = str(uuid.uuid4())
                interval = {
                    "source_id": name,
                    "started_at_ms": 1000 + i * 30000,
                    "ended_at_ms": 31000 + i * 30000,
                }
                offer = post(
                    "register",
                    prefix + "/evidence",
                    credential,
                    **interval,
                    object_id=oid,
                    segment_index=i,
                    size_bytes=item["size"],
                    content_type=kind,
                    media_profile="fmp4-v1",
                    sha256=item["sha256"],
                    content_md5=item["content_md5"],
                )
                assert offer["upload_url"].startswith(storage + "/")
                timed("put", offer["upload_url"], "PUT", raw=item["bytes"], headers=offer["required_headers"])
                receipt = post(
                    "receipt", prefix + "/evidence/" + oid + "/complete", credential, sha256=item["sha256"]
                )
                assert receipt["state"] == "verified" and receipt["object_id"] == oid
                objects.append(oid)
                coverage.append(dict(interval, state="captured"))
        result = post(
            "manifest",
            prefix + "/manifest/complete",
            credential,
            manifest_id=str(uuid.uuid4()),
            expected_object_ids=objects,
            coverage=coverage,
            final_event_sequence=len(events),
        )
        assert result["object_count"] == len(objects)
    start = time.monotonic()

    def wait(query, expected):
        until = time.monotonic() + 600
        while sql(query) != str(expected):
            if time.monotonic() > until:
                raise RuntimeError("drain timeout")
            time.sleep(0.1)
        return round(time.monotonic() - start, 3)

    validation = wait(
        "SELECT count(*) FROM evidence_objects WHERE media_validation_status='valid'", 4 * args.segments
    )
    assert sql("SELECT count(*) FROM session_manifests") == "2"
    token = sign(dict(policy, kind="reviewer", session_id=admitted["session_id"], scopes=["review:read"]))
    counts = "SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE query LIKE '%evidence_objects%'"
    before = int(sql(counts))
    for i in range(40):
        first = (i * 7) % (args.segments - 9)
        query = f"?start_ms={1000 + first * 30000}&end_ms={301000 + first * 30000}"
        path = api + prefix + "/review/"
        page = json.loads(timed("window", path + "window" + query, "GET", token))
        assert {o["object_id"] for o in page["objects"]} == set(objects[first * 2 : first * 2 + 20])
        playlist = timed("playlist", path + "playlist.m3u8" + query + "&source_id=display%3A0", "GET", token)
        assert playlist.count(b"#EXTINF:") == 10 and token.encode() not in playlist
    reads = int(sql(counts)) - before
    # Queue age includes the intentionally delayed launch, so keep it out of drain time.
    queue_age = [
        float(value)
        for value in sql(
            "SELECT extract(epoch FROM now()-created_at) FROM analysis_jobs ORDER BY created_at"
        ).splitlines()
    ]
    assert len(queue_age) == 2
    sql("UPDATE analysis_jobs SET next_attempt_at=now()")
    start = time.monotonic()
    traffic_at_claim = len(traffic)
    log = stack.enter_context(tempfile.TemporaryFile())  # noqa: SIM115 - owned by the fixture ExitStack

    def launch():
        worker = subprocess.Popen([args.binaries / "proctoring-analysis-worker"], env=env, stderr=log)
        stack.callback(fixture.stop, worker)
        return worker

    worker = launch()
    cpu = 0.0
    confirmed_at_kill = 0
    if args.interrupt:
        until = time.monotonic() + 30
        while int(sql("SELECT count(*) FROM transcript_segments")) < 8:
            if time.monotonic() > until:
                raise TimeoutError("worker never confirmed the first eight windows")
        worker.kill()
        _, code, usage = os.wait4(worker.pid, 0)
        cpu = usage.ru_utime + usage.ru_stime
        worker.returncode = os.waitstatus_to_exitcode(code)
        confirmed_at_kill = int(sql("SELECT count(*) FROM transcript_segments"))
        assert confirmed_at_kill >= 8
        sql("UPDATE analysis_jobs SET lease_expires_at=now()-interval '1 second' WHERE state='leased'")
        worker = launch()
    drain = wait("SELECT count(*) FROM analysis_jobs WHERE state='complete'", 2)
    worker.terminate()
    _, code, usage = os.wait4(worker.pid, 0)
    worker.returncode = os.waitstatus_to_exitcode(code)
    assert sql("SELECT sum(attempt_count) FROM analysis_jobs") == ("3" if args.interrupt else "2")
    assert sql("SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()") == "0"
    assert int(sql("SELECT count(*) FROM analysis_recovery_windows")) == 2 * args.ocr
    log.seek(0)
    jobs = [json.loads(line) for line in log if line.startswith(b'{"analysis_phases":')]
    # The prior worker has no phase instrumentation.
    if jobs:
        assert len(jobs) == 2
    if args.meter:
        assert all(200 <= row["status"] < 300 for row in traffic)
        assert sum(row["method"] == "PUT" for row in traffic) == 4 * args.segments
    results = {}
    for table in ("transcript_segments", "automated_findings"):
        rows = sql(f"""SELECT started_at_ms, ended_at_ms, source_id, status, provenance
                      FROM {table} ORDER BY 1,2,3,4,5""").splitlines()
        expected = "not_detected" if table == "automated_findings" and args.synthetic_overlap else "unavailable"
        assert len(rows) == 2 * args.segments and all(f"|{expected}|" in row for row in rows), rows[:1]
        assert all(
            row.startswith(f"{1000 + i // 2 * 30000}|{31000 + i // 2 * 30000}|microphone:0|")
            for i, row in enumerate(rows)
        )
        assert sql(
            f"SELECT count(DISTINCT (session_id,source_id,started_at_ms,ended_at_ms)) FROM {table}"
        ) == str(2 * args.segments)
        results[table] = {"count": len(rows), "example": rows[0]}
    return {
        "revision": args.revision,
        "platform": platform.platform(),
        "cpu": os.cpu_count(),
        "workers": 1,
        "models": [env["PROCTORING_SPEECH_OVERLAP_MODEL_SHA256"]] if args.synthetic_overlap else [],
        "traffic": traffic,
        "traffic_at_claim": traffic_at_claim,
        "confirmed_at_kill": confirmed_at_kill,
        "worker_gets": sum(req["method"] == "GET" for req in traffic[traffic_at_claim:])
        if args.meter
        else None,
        "job_samples": jobs,
        "queue_age_before_launch_s": queue_age,
        "binaries": {
            p: hashlib.sha256((args.binaries / p).read_bytes()).hexdigest()
            for p in ("proctoring-server", "proctoring-analysis-worker")
        },
        "inputs": {name: item["sha256"] for name, (_, item) in media.items()},
        "ocr": args.ocr,
        "objects": 4 * args.segments,
        "manifests": 2,
        "retries": int(args.interrupt),
        "results": results,
        "samples_ms": timings,
        "validation_tail_upper_s": validation,
        "analysis_upper_s": drain,
        "review_object_queries": reads,
        "worker_cpu_s": round(cpu + usage.ru_stime + usage.ru_utime, 4),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("revision")
    parser.add_argument("report", type=Path)
    parser.add_argument("--segments", type=int, default=20)
    parser.add_argument("--ocr", action="store_true")
    parser.add_argument("--synthetic-overlap", action="store_true")
    parser.add_argument("--meter", action="store_true")
    parser.add_argument("--interrupt", action="store_true")
    args = parser.parse_args()
    if args.synthetic_overlap and not os.getenv("PROCTORING_SPEECH_OVERLAP_MODEL_SHA256"):
        parser.error("set the pinned synthetic overlap graph and runtime first")
    if args.interrupt and args.segments < 30:
        parser.error("--interrupt requires at least 30 segments")
    if not __debug__ or not 10 <= args.segments <= 240 or args.report.exists():
        parser.error("use assertions, 10..240 segments and a new report path")
    with ExitStack() as stack, tempfile.TemporaryDirectory() as directory:
        output = run(stack, Path(directory), args)
        args.report.write_text(json.dumps(output, indent=2) + "\n")
        print({k: v for k, v in output.items() if k not in ("samples_ms", "results", "traffic", "job_samples")})
