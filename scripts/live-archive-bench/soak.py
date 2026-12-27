"""Wall-clock archive, live playback and renewal on one isolated Docker shard."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import time
from concurrent.futures import ThreadPoolExecutor

import mixed_scale as bench

ROOT = Path("/reports")
BATCHES = int(os.environ["BENCH_BATCHES"])
SHARD = int(os.environ["BENCH_SHARD"])
INTERVAL = 30
DURATION = BATCHES * INTERVAL
SCHEDULE = ROOT / "epoch"
epoch = None


def media():
    sources = []
    for name in ("display", "camera", "microphone"):
        [stream] = json.loads((ROOT / f"{name}.probe.json").read_text())["streams"]
        audio = name == "microphone"
        assert stream["codec_name"] == ("aac" if audio else "h264")
        assert INTERVAL <= float(stream["duration"]) <= INTERVAL + (0.043 if audio else 0)
        mime = "audio/mp4" if audio else "video/mp4"
        sources.append((name + ":0", bench.synthetic.read_media_fixture(ROOT / f"{name}.mp4", mime), mime))
    return sources


class Monitor:
    def __init__(self):
        self.first = self.last = self.reconnected = self.frames = self.gap = 0

    def started(self):
        return epoch is not None and time.time() >= epoch

    def frame(self):
        now = time.time()
        if self.last:
            self.gap = max(self.gap, now - self.last)
        self.first = self.first or now
        self.last = now
        if self.started() and now < epoch + DURATION:
            self.frames += 1

    def report(self, sid):
        assert self.first <= epoch < self.reconnected < epoch + DURATION <= self.last
        assert self.frames > 0 and self.gap <= 15
        return dict(session=sid, **vars(self))


def retry(path, method, token, body, expected=(200,), phase="API"):
    # Only replay idempotent archive operations, preserving all latency/error samples.
    for attempt in range(3):
        try:
            return bench.call(path, method, token, body, expected, phase)
        except (OSError, RuntimeError) as exc:
            if attempt == 2 or (isinstance(exc, RuntimeError) and " returned HTTP 5" not in str(exc)):
                raise
            time.sleep(0.2 * (attempt + 1))


def commit_batch(path, credential, index, sources):
    sequence = 4 + index
    event = dict(sequence=sequence, kind="capture.heartbeat",
                 occurred_at_ms=1000 + (index+1)*30000, payload={})
    ack = retry(path+"/events", "POST", credential, {"events": [event]}, phase="heartbeat")
    assert ack["acknowledged_sequence"] == sequence
    return bench.upload_batch(path, credential, index, 30000, sources, retry)


async def archive(index, session, sources, work, origin, released):
    sid, credential, _ = session
    path = "/v1/sessions/" + sid
    items = []
    # A bounded upload phase offset spreads closed segments over each interval.
    offset = index * INTERVAL / bench.N
    worst = 0
    for batch in range(BATCHES):
        due = origin + INTERVAL * (batch+1) + offset
        await asyncio.sleep(max(0, due - time.monotonic()))
        async with work:
            items.extend(await asyncio.to_thread(commit_batch, path, credential, batch, sources))
        worst = max(worst, time.monotonic() - due)
    if index < bench.VIEWERS:
        await released.wait()
    assert len(items) == 3 * BATCHES
    async with work:
        mid = await asyncio.to_thread(bench.complete_manifest, path, credential, items, 3+BATCHES, retry)
    digest = hashlib.sha256(",".join(sorted(oid for oid, _ in items)).encode()).hexdigest()
    return dict(session=sid, manifest=mid, digest=digest, max_delay=worst, completed=time.time())


async def exercise():
    assert __debug__ and bench.ANALYSIS == "on" and bench.RENEW
    assert BATCHES in (3, 240) and 1 <= bench.VIEWERS <= 4 and 1 <= bench.N <= 313
    sources = media()
    for attempt in range(60):
        try:
            await asyncio.to_thread(bench.checked, bench.API+"/readyz", "GET", None, None, (200,), "ready")
            break
        except (OSError, RuntimeError):
            await asyncio.sleep(1)
    else:
        raise TimeoutError("server readiness")
    asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=24))
    work = asyncio.Semaphore(8)

    async def admit():
        async with work:
            return await asyncio.to_thread(bench.create_session)

    sessions = await asyncio.gather(*(admit() for _ in range(bench.N)))
    assert len(set(s[0] for s in sessions)) == bench.N
    barrier, ready, done = asyncio.Barrier(bench.VIEWERS), asyncio.Event(), asyncio.Event()
    monitors = [Monitor() for _ in range(bench.VIEWERS)]

    released = asyncio.Event()

    async def record():
        global epoch
        await asyncio.wait_for(ready.wait(), 60)
        (ROOT / "ready.tmp").write_text(json.dumps(dict(shard=SHARD, admitted=bench.N,
                                            viewers=bench.VIEWERS, ready=time.time())))
        (ROOT / "ready.tmp").replace(ROOT / "ready.json")
        async with asyncio.timeout(1500):
            while not SCHEDULE.is_file():
                await asyncio.sleep(0.5)
        epoch = int(SCHEDULE.read_text())
        delay = epoch - time.time()
        assert 1 < delay <= 120
        origin = time.monotonic() + delay
        await asyncio.sleep(delay)
        return await asyncio.gather(*(archive(i, session, sources, work, origin, released)
                                      for i, session in enumerate(sessions)))

    async def viewers():
        async def stop():
            while epoch is None:
                await asyncio.sleep(0.25)
            await asyncio.sleep(max(0, epoch + DURATION + 1 - time.time()))
            done.set()

        tasks = [bench.run_session(sessions[i], barrier, ready, done, work, monitor)
                 for i, monitor in enumerate(monitors)]
        _, *live = await asyncio.gather(stop(), *tasks)
        released.set()
        return live

    records, live = await asyncio.gather(record(), viewers())
    end = time.time()
    (ROOT / "foreground.json").write_text(json.dumps(dict(epoch=end)))
    data = dict(shard=SHARD, sha=os.environ["BENCH_SOURCE_SHA"], epoch=epoch, seconds=DURATION,
                live=live, records=records, counts=bench.checkpoints,
                bytes_per_segment={key: f["size"] for key, f, _ in sources})
    (ROOT / "load.json").write_text(json.dumps(data))


if __name__ == "__main__":
    try:
        asyncio.run(exercise())
    except Exception as error:
        import traceback
        # Do not export error bodies, signed links, tokens or frame locals.
        stage = str(error).split(": ", 1)[0] if isinstance(error, RuntimeError) and " returned HTTP " in str(error) else ""
        frames = [f"{Path(frame.filename).name}:{frame.lineno}" for frame in traceback.extract_tb(error.__traceback__)]
        (ROOT / "failure.json").write_text(json.dumps(dict(error=type(error).__name__, stage=stage, frames=frames)))
        raise
