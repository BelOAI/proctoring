"""Atomic, attempt-scoped coordination on a trusted shared directory."""

import json
import time
import uuid


def write(path, value):
    tmp = path.with_name("." + path.name + "-" + uuid.uuid4().hex)
    tmp.write_text(json.dumps(value, indent=2) + "\n")
    tmp.replace(path)


def read(path):
    return json.loads(path.read_text())


def schedule(root, manifest, now):
    stamps = []
    for i, (sessions, viewers) in enumerate(manifest["layout"]):
        path = root / str(i) / "ready.json"
        if not path.exists():
            return None
        ready = read(path)
        if (
            ready["run"] != manifest
            or ready["shard"] != i
            or ready["admitted"] != sessions
            or ready["viewers"] != viewers
        ):
            raise ValueError("wrong attempt, revision, image or membership")
        stamps.append(ready["ready"])
    if not all(now - 1200 <= stamp <= now + 2 for stamp in stamps):
        raise ValueError("stale marker or clock skew")
    return int(now) + (15 if len(stamps) == 1 else 90)


def synchronize(root, manifest, index, local, process, timeout=1200):
    until = time.monotonic() + timeout
    announced = False
    while time.monotonic() < until:
        if process.poll() is not None or any(root.glob("*/failed")):
            raise RuntimeError("a load client stopped before the start")
        if not announced and (local / "ready.json").exists():
            ready = read(local / "ready.json")
            write(root / str(index) / "ready.json", dict(ready, run=manifest))
            announced = True
        if announced:
            epoch = schedule(root, manifest, time.time())
            if epoch and index == 0:
                if (root / "start.json").exists():
                    raise ValueError("start already issued")
                write(root / "start.json", {"epoch": epoch, "run": manifest})
            if epoch and (root / "start.json").exists():
                common = read(root / "start.json")
                if common["run"] != manifest or not 1 < common["epoch"] - time.time() <= 120:
                    raise ValueError("wrong attempt or missed common start")
                write(local / "epoch", common["epoch"])
                return common["epoch"]
        time.sleep(0.5)
    raise TimeoutError("incomplete membership")
