import asyncio
from concurrent.futures import ThreadPoolExecutor
import statistics
import threading
from collections import defaultdict
import json
import os
import sys
import time
import uuid
import urllib.parse
import urllib.request
from pathlib import Path

sys.path.insert(0, "/workspace/scripts")
from fmp4_linux_e2e import VIDEO_FIXTURE, AUDIO_FIXTURE, participant_deadlines, validate_compose_storage_url
from live_view_linux_e2e import checked, synthetic
from livekit import rtc

ANALYSIS = os.environ.get("BENCH_ANALYSIS", "none")
API = "http://server:8080" if ANALYSIS == "none" else "http://127.0.0.1:8080"
ISSUER = "http://oidc:8765"
KEY = Path("/keys/synthetic-oidc-private.pem")
KID = json.loads(Path("/keys/synthetic-jwks.json").read_text())["keys"][0]["kid"]
N = int(os.environ.get("BENCH_SESSIONS", "3"))
VIEWERS = int(os.environ.get("BENCH_VIEWERS", str(N)))
RENEW = os.environ.get("BENCH_RENEW") == "1"
COLLECTION = str(uuid.uuid4())
SOURCES = [
    ("display:0", synthetic.read_media_fixture(VIDEO_FIXTURE, "video/mp4"), "video/mp4"),
    ("camera:0", synthetic.read_media_fixture(VIDEO_FIXTURE, "video/mp4"), "video/mp4"),
    ("microphone:0", synthetic.read_media_fixture(AUDIO_FIXTURE, "audio/mp4"), "audio/mp4"),
]

latencies = defaultdict(list)
metrics_lock = threading.Lock()
checkpoints = {"verified_receipts": 0, "accepted_manifests": 0}
validation_records = {}

def checkpoint(kind, identifier):
    with metrics_lock:
        checkpoints[kind] += 1
        with Path("/reports/checkpoints.jsonl").open("a") as output:
            output.write(json.dumps({"kind": kind, "id": identifier}) + "\n")


def call(path, method, token=None, body=None, expected=(200,), phase="API"):
    started = time.perf_counter()
    server_error = False
    try:
        return checked(API + path, method, token, body, expected, phase)
    except RuntimeError as error:
        server_error = " returned HTTP 5" in str(error)
        raise
    finally:
        with metrics_lock:
            elapsed_ms = (time.perf_counter() - started) * 1000
            latencies[phase].append((elapsed_ms, server_error))
            with Path("/reports/requests.jsonl").open("a") as output:
                output.write(json.dumps({"phase": phase, "elapsed_ms": elapsed_ms,
                                         "unexpected_5xx": server_error}) + "\n")

def create_session():
    now = int(time.time())
    subject = f"synthetic:combined:{uuid.uuid4()}"
    base = dict(collection_id=COLLECTION, capture_policy_version=1, **participant_deadlines(now, 10800))
    participant = dict(base, id=subject, kind="participant", host_reference=subject,
                       session_id=None, scopes=["session:create", "session:write", "evidence:write", "live:publish"])
    if ANALYSIS != "none":
        participant["recovery_policy"] = {"screen_ocr": ANALYSIS == "on"}
    token = synthetic.jwt_for_session(KEY, KID, ISSUER, "proctoring-synthetic", subject, participant, now + 10800)
    admission = call("/v1/sessions/admit", "POST", token, {"entitlement_id": subject, "idempotency_key":str(uuid.uuid4())}, (201,), "admission")
    sid, credential = admission["session_id"], admission["credential"]
    reviewer = dict(base, id=f"review:{sid}", kind="reviewer", host_reference=None, session_id=sid, scopes=["live:view", "review:read"])
    token = synthetic.jwt_for_session(KEY, KID, ISSUER, "proctoring-synthetic", f"reviewer:{sid}", reviewer, now + 10800)
    path = f"/v1/sessions/{sid}"
    events = [dict(sequence=1, kind="capture.heartbeat", occurred_at_ms=1, payload={})]
    if ANALYSIS != "none":
        events.extend(dict(sequence=i, kind="analysis.capacity", occurred_at_ms=ms,
                           payload=dict(version=1, permittedThrough=level))
                      for i, (ms, level) in enumerate([(1000, "paused"), (1500, "screen")], 2))
    ack = call(path + "/events", "POST", credential, {"events": events}, phase="recording event")
    assert ack["acknowledged_sequence"] == len(events)
    return sid, credential, token

def upload_batch(path, credential, batch, duration_ms=1000, sources=SOURCES, request=call):
    coverage = []
    for source, fixture, media_type in sources:
        oid = str(uuid.uuid4())
        start = 1000 + batch * duration_ms
        reg = dict(object_id=oid, source_id=source, segment_index=batch, started_at_ms=start, ended_at_ms=start+duration_ms,
                   size_bytes=fixture["size"], content_type=media_type, media_profile="fmp4-v1",
                   sha256=fixture["sha256"], content_md5=fixture["content_md5"])
        upload = request(path + "/evidence", "POST", credential, reg, (201,), "archive registration")
        url = upload["upload_url"]
        if ANALYSIS == "none":
            validate_compose_storage_url(url)
        elif urllib.parse.urlsplit(url)[:2] != ("http", "127.0.0.1:9000"):
            raise RuntimeError("unexpected storage origin")
        put = urllib.request.Request(url, data=fixture["bytes"], headers=upload["required_headers"], method="PUT")
        started = time.perf_counter()
        with synthetic.HTTP_OPENER.open(put, timeout=20) as response:
            assert response.status in (200, 201, 204)
        elapsed = time.perf_counter() - started
        with metrics_lock, Path("/reports/uploads.jsonl").open("a") as log:
            log.write(json.dumps({"source": source, "bytes": fixture["size"], "epoch": time.time(),
                                  "elapsed_seconds": elapsed, "object_id": oid}) + "\n")
        receipt = request(path + f"/evidence/{oid}/complete", "POST", credential, {"sha256": fixture["sha256"]}, phase="archive receipt")
        assert (receipt["object_id"], receipt["state"], receipt["sha256"], receipt["size_bytes"]) == (oid, "verified", fixture["sha256"], fixture["size"])
        checkpoint("verified_receipts", oid)
        coverage.append((oid, dict(source_id=source, started_at_ms=start, ended_at_ms=start+duration_ms, state="captured")))
    return coverage

def complete_manifest(path, credential, items, sequence=None, request=call):
    manifest = dict(manifest_id=str(uuid.uuid4()), expected_object_ids=[oid for oid,_ in items],
                    coverage=[range_ for _,range_ in items], final_event_sequence=sequence or (1 if ANALYSIS == "none" else 3))
    receipt = request(path + "/manifest/complete", "POST", credential, manifest, (201,200), "final manifest")
    assert receipt["manifest_id"] == manifest["manifest_id"]
    assert receipt["storage_status"] == "complete" and receipt["object_count"] == len(items)
    if sequence is None:
        assert len(items) == 6
    checkpoint("accepted_manifests", manifest["manifest_id"])
    return receipt["manifest_id"]


async def run_archive_only(session, start, work):
    sid, credential, reviewer = session
    path = f"/v1/sessions/{sid}"
    await start.wait()
    for batch in range(2):
        async with work:
            items = await asyncio.to_thread(upload_batch, path, credential, batch)
        if batch == 0:
            first_items = items
    async with work:
        await asyncio.to_thread(complete_manifest, path, credential, first_items + items)
    return await validate_media(path, reviewer, sid, 0, False, work)


class LiveTimeout(TimeoutError):
    """Only fixed stage names may enter the exported diagnostics."""


async def live_step(stage, operation, seconds=15):
    try:
        return await asyncio.wait_for(operation, seconds)
    except TimeoutError:
        raise LiveTimeout(stage) from None


async def run_session(session, barrier, start, archive_done, work, monitor=None):
    sid, credential, reviewer = session
    path = f"/v1/sessions/{sid}"
    live = path + "/live-view"
    viewer_id, publisher_id = str(uuid.uuid4()), str(uuid.uuid4())
    viewer = await asyncio.to_thread(call, live+"/leases", "POST", reviewer, {"lease_id":viewer_id})
    await asyncio.to_thread(call, live+"/consents", "POST", credential, {"source":"screen_share","policy_version":1})
    publisher = await asyncio.to_thread(call, live+"/publisher", "POST", credential, {"lease_id":publisher_id})
    vr, pr = rtc.Room(), rtc.Room()
    decoded = asyncio.Event()
    frames = 0
    observers = []
    publishing = None
    async def watch(room, track):
        nonlocal frames
        stream = rtc.VideoStream(track)
        try:
            async for event in stream:
                if room is not vr:
                    break
                if monitor is not None:
                    monitor.frame()
                frames += 1
                decoded.set()
        finally:
            await stream.aclose()
    def bind_viewer(room):
        @room.on("track_subscribed")
        def subscribed(track, publication, participant):
            if track.kind == rtc.TrackKind.KIND_VIDEO:
                observers.append(asyncio.create_task(watch(room, track)))
    bind_viewer(vr)
    async def publish(source):
        tick = 0
        while True:
            pixels = bytes([tick % 256, 100, 170]) * (160*90)
            source.capture_frame(rtc.VideoFrame(160,90,rtc.VideoBufferType.RGB24,pixels))
            tick += 18
            await asyncio.sleep(0.1)
    try:
        await live_step("viewer connect", vr.connect(viewer["livekit_url"], viewer["token"]))
        await live_step("publisher connect", pr.connect(publisher["livekit_url"], publisher["token"]))
        source = rtc.VideoSource(160,90)
        track = rtc.LocalVideoTrack.create_video_track("fixture-screen",source)
        await pr.local_participant.publish_track(track, rtc.TrackPublishOptions(source=rtc.TrackSource.SOURCE_SCREENSHARE))
        publishing = asyncio.create_task(publish(source))
        await live_step("first decoded frame", decoded.wait())
        await live_step("all viewers ready", barrier.wait(), 30)
        start.set()
        before = frames
        async def archive_live():
            if monitor is not None:
                await archive_done.wait()
                return None
            items = []
            for batch in range(2):
                async with work:
                    items.extend(await asyncio.to_thread(upload_batch, path, credential, batch))
                if batch == 0:
                    await reconnected.wait()
            await archive_done.wait()
            return items

        reconnected = asyncio.Event()
        uploads = asyncio.create_task(archive_live())
        try:
            last = before
            while not uploads.done():
                done, _ = await asyncio.wait([uploads], timeout=15 if RENEW else 1)
                if done:
                    break
                if frames <= last:
                    raise RuntimeError("no decoded frame during live interval")
                last = frames
                if RENEW:
                    renewed = await asyncio.to_thread(call, live+f"/leases/{viewer_id}/renew", "POST", reviewer, phase="viewer renewal")
                    await asyncio.to_thread(call, live+f"/publisher/{publisher_id}/renew", "POST", credential, phase="publisher renewal")
                    if not reconnected.is_set() and (monitor is None or monitor.started()):
                        await vr.disconnect()
                        vr = rtc.Room()
                        decoded.clear()
                        bind_viewer(vr)
                        await live_step("viewer reconnect", vr.connect(renewed["livekit_url"], renewed["token"]))
                        await live_step("frame after reconnect", decoded.wait())
                        if monitor is not None:
                            monitor.reconnected = time.time()
                        reconnected.set()
                else:
                    reconnected.set()
            items = await uploads
        finally:
            uploads.cancel()
            await asyncio.gather(uploads, return_exceptions=True)
        live_frames = frames-before
        await asyncio.to_thread(call, live+"/consents/screen_share", "DELETE", credential, None, (204,), "revoke sharing")
        await asyncio.to_thread(call, live+f"/leases/{viewer_id}", "DELETE", reviewer, None, (204,), "release viewer lease")
    finally:
        if publishing:
            publishing.cancel()
            await asyncio.gather(publishing, return_exceptions=True)
        for task in observers:
            task.cancel()
        await asyncio.gather(*observers,return_exceptions=True)
        await asyncio.gather(pr.disconnect(),vr.disconnect())
    if monitor is not None:
        return monitor.report(sid)
    async with work:
        await asyncio.to_thread(complete_manifest, path, credential, items)
    return await validate_media(path, reviewer, sid, live_frames, RENEW, work)


async def validate_media(path, reviewer, sid, live_frames, reconnected, work, deadline=None):
    if deadline is None:
        validation_records[sid] = (path, reviewer, sid, live_frames, reconnected)
        return {"session_id": sid, "manifest_status": "complete"}
    validation_records[sid] = {"pending": 6, "valid": 0, "invalid": 0, "unavailable": 0}
    while time.monotonic() < deadline:
        async with work:
            page = await asyncio.to_thread(call,path+"/playback","GET",reviewer,phase="validation playback")
        statuses = [item["media_validation_status"] for item in page["items"]]
        validation_records[sid] = {state: statuses.count(state) for state in ("pending", "valid", "invalid", "unavailable")}
        assert not any(status in ("invalid","unavailable") for status in statuses), statuses
        if len(statuses) == 6 and all(status == "valid" for status in statuses):
            return {"session_id":sid, "verified_archive_receipts":6,"valid_media_objects":6,
                    "manifest_status":"complete","frames_decoded_during_archiving":live_frames,
                    "renewed_and_reconnected":reconnected}
        await asyncio.sleep(4 + int(sid[-2:], 16) / 32)
    raise RuntimeError("media validation did not finish within 300 seconds")

async def main():
    asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=32))
    run_started = time.monotonic()
    deadline = run_started + 60
    while time.monotonic() < deadline:
        try:
            call("/readyz","GET")
            break
        except OSError:
            await asyncio.sleep(1)
    else:
        raise RuntimeError("API readiness timed out")
    if not __debug__:
        raise RuntimeError("qualification requires assertions")
    if not 1 <= N <= 5000 or not 1 <= VIEWERS <= min(50, N):
        raise ValueError("expected at most 5,000 recordings and 50 viewers")
    admission_limit = asyncio.Semaphore(20)
    async def admit():
        async with admission_limit:
            return await asyncio.to_thread(create_session)
    admissions = await asyncio.gather(*(admit() for _ in range(N)), return_exceptions=True)
    errors = [str(r) for r in admissions if isinstance(r, BaseException)]
    print(json.dumps({"admitted": N - len(errors), "admission_errors": len(errors)}), flush=True)
    if errors:
        results = admissions
    else:
        barrier = asyncio.Barrier(VIEWERS)
        start = asyncio.Event()
        archive_done = asyncio.Event()
        work = asyncio.Semaphore(16)
        async def archive():
            try:
                await live_step("archive start", start.wait(), 90)
                return await asyncio.gather(
                    *(run_archive_only(session, start, work) for session in admissions[VIEWERS:]),
                    return_exceptions=True)
            finally:
                archive_done.set()
        live, archived = await asyncio.gather(
            asyncio.gather(*(run_session(session, barrier, start, archive_done, work)
                             for session in admissions[:VIEWERS]), return_exceptions=True),
            archive(), return_exceptions=True)
        results = (live if isinstance(live, list) else [live]) + (archived if isinstance(archived, list) else [archived])
    # Never export provider bodies, token-bearing URLs or exception text.
    errors = [f"LiveTimeout: {r}" if isinstance(r, LiveTimeout) else type(r).__name__ + (": " + str(r).split(": ", 1)[0]
              if isinstance(r, RuntimeError) and " returned HTTP " in str(r) else "")
              for r in results if isinstance(r, BaseException)]
    foreground_seconds = time.monotonic() - run_started
    Path("/reports/foreground.json").write_text(json.dumps({"epoch": time.time()}))
    drain_started = time.monotonic()
    drain_deadline = drain_started + 300
    drain_work = asyncio.Semaphore(16)
    records = list(validation_records.values())
    validations = await asyncio.gather(
        *(validate_media(*record, drain_work, drain_deadline) for record in records),
        return_exceptions=True)
    errors.extend(type(result).__name__ for result in validations if isinstance(result, BaseException))
    media_counts = {state: sum(record.get(state, 0) for record in validation_records.values())
                    for state in ("pending", "valid", "invalid", "unavailable")}
    timing = {}
    for phase, samples in latencies.items():
        samples_ms = sorted(item[0] for item in samples)
        errors_5xx = sum(item[1] for item in samples)
        p95 = statistics.quantiles(samples_ms, n=100, method="inclusive")[94] if len(samples_ms) > 1 else samples_ms[0]
        p99 = statistics.quantiles(samples_ms, n=100, method="inclusive")[98] if len(samples_ms) > 1 else samples_ms[0]
        timing[phase] = {"requests": len(samples), "p95_ms": round(p95, 2), "p99_ms": round(p99, 2),
                         "unexpected_5xx": errors_5xx,
                         "meets_thresholds": p95 <= 250 and p99 <= 1000 and errors_5xx / len(samples) <= 0.001}
    errors.extend(f"{phase} exceeded latency/error thresholds" for phase, stats in timing.items()
                  if not stats["meets_thresholds"])
    if len(validations) != N or checkpoints != {"verified_receipts": N*6, "accepted_manifests": N} or media_counts["valid"] != N*6:
        errors.append("incomplete archive reconciliation")
    if RENEW and sum(isinstance(r,dict) and r["renewed_and_reconnected"] for r in validations) != VIEWERS:
        errors.append("incomplete live reconciliation")
    report = {"analysis": ANALYSIS, "fixture_seconds_per_source": 2,
              "bits_per_second_by_source": {name: f["size"] * 8 for name,f,_ in SOURCES},
              "validation_workers": int(os.environ.get("MEDIA_VALIDATION_WORKERS","1")),
              "checkpoints": checkpoints, "media_counts": media_counts,
              "foreground_seconds": round(foreground_seconds, 2),
              "queue_drain_seconds": round(time.monotonic() - drain_started, 2),
              "source_sha": os.environ.get("BENCH_SOURCE_SHA"),
              "source_mix": ["display", "camera", "microphone"],
              "status":"fail" if errors else "pass","environment": ("docker-postgresql-s3mock-livekit" if ANALYSIS == "none"
                   else "docker-postgresql-rustfs-livekit-analysis"),
              "requested_concurrent_sessions":N,"requested_concurrent_views":VIEWERS,"completed_sessions":[r for r in validations if isinstance(r,dict)],"failures":errors, "elapsed_seconds": round(time.monotonic()-run_started, 2), "api_timings": timing}
    Path("/reports/mixed-smoke.json").write_text(json.dumps(report,indent=2)+"\n")
    print(json.dumps({k:v for k,v in report.items() if k not in ("completed_sessions", "failures")},indent=2))
    return bool(errors)

if __name__ == "__main__":
    try:
        result = asyncio.run(main())
    except Exception as error:
        Path("/reports/mixed-smoke.json").write_text(json.dumps({
            "status": "fail", "error_type": type(error).__name__,
            "checkpoints": checkpoints}) + "\n")
        raise
    raise SystemExit(result)
