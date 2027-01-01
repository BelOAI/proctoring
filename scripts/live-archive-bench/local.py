"""Run isolated archive comparisons. Large profiles require explicit selection."""

import argparse
import json
import os
import signal
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from barrier import read, synchronize, write
from check_soak import aggregate, inspect, layout
from summarize import summarize

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
REPORTS = ROOT / "target/qualification/live-archive-bench"
RUNNER = "proctoring-qualification/live-smoke:local"
SERVICES = ("server", "analysis-worker")
PROFILES = {"smoke": 1, "pilot": 2, "full": 16}


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def revision():
    return output("git", "rev-parse", "HEAD")


def build(runner_only):
    label = "org.opencontainers.image.revision=" + revision()
    if not runner_only:
        for name in SERVICES:
            subprocess.run(
                [
                    "docker",
                    "build",
                    "--label",
                    label,
                    "-f",
                    f"services/{name}/Dockerfile",
                    "-t",
                    f"proctoring-ci/{name}:candidate",
                    ".",
                ],
                cwd=ROOT,
                check=True,
            )
    subprocess.run(["docker", "build", "--label", label, "-t", RUNNER, str(HERE / "image")], check=True)


def manifest(profile, attempt):
    if os.getenv("GITHUB_ACTIONS") and profile != "smoke":
        raise ValueError("large profiles are local only")
    tags = [f"proctoring-ci/{name}:candidate" for name in SERVICES] + [RUNNER]
    images = json.loads(output("docker", "image", "inspect", *tags))
    harness = revision()
    # The protected workflow keeps trusted test code on main while testing
    # previously published services. Never relabel a service or the runner.
    sha = os.environ.get("BENCH_RELEASE_SHA", harness)
    if sha != harness and profile != "smoke":
        raise ValueError("release images are supported only by the small smoke test")
    for image, source in zip(images, [sha, sha, harness], strict=True):
        if (image["Config"].get("Labels") or {}).get("org.opencontainers.image.revision") != source:
            raise ValueError("rebuild all three benchmark images at HEAD")
    participants = [[4, 1]] if profile == "smoke" else [list(layout(i)) for i in range(PROFILES[profile])]
    return {
        "profile": profile,
        "attempt": attempt,
        "sha": sha,
        "images": [im["Id"] for im in images],
        "layout": participants,
        "batches": 240 if profile == "full" else 3,
    }


def initialize(root, profile):
    data = manifest(profile, uuid.uuid4().hex)
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    write(root / "run.json", data)
    return data


def reconcile(root):
    data = read(root / "run.json")
    rows = []
    for i in range(len(data["layout"])):
        shard = root / str(i)
        report = read(shard / "result.json")
        if (shard / "failed").exists() or report["run"] != data or report["result"]["shard"] != i:
            raise ValueError("failed shard or foreign result")
        rows.append(report["result"])
    start = read(root / "start.json")
    if start["run"] != data or any(r["epoch"] != start["epoch"] for r in rows):
        raise ValueError("mismatched start")
    total = aggregate(rows, data["profile"] == "full", data["sha"], smoke=data["profile"] == "smoke")
    write(root / "total.json", total)
    print(json.dumps(total))


def shard_run(root, index):
    data = read(root / "run.json")
    if data != manifest(data["profile"], data["attempt"]) or not 0 <= index < len(data["layout"]):
        raise ValueError("unexpected image, revision or shard")
    slot = root / str(index)
    slot.mkdir()
    local = Path(tempfile.mkdtemp(prefix="run-", dir=REPORTS))
    print("Local evidence:", local, flush=True)
    env = dict(
        os.environ,
        BENCH_REPORT=str(local),
        BENCH_SHARD=str(index),
        BENCH_ANALYSIS="on",
        BENCH_BATCHES=str(data["batches"]),
        MEDIA_VALIDATION_WORKERS="4",
    )
    command = ["bash", str(HERE / "run.sh"), *map(str, data["layout"][index])]
    process = None
    try:
        process = subprocess.Popen(command, env=env, start_new_session=True)
        start = synchronize(root, data, index, local, process)
        deadline = time.monotonic() + data["batches"] * 30 + 10800
        while process.poll() is None:
            if any(root.glob("*/failed")) or time.monotonic() > deadline:
                raise RuntimeError("peer failed or run timed out")
            time.sleep(1)
        if process.returncode:
            raise RuntimeError("archive driver failed")
        result = inspect(
            local,
            read(local / "load.json"),
            index,
            30 * data["batches"],
            data["sha"],
            expected=data["layout"][index],
        )
        write(local / "result.json", result)
        if result["errors"] or result["epoch"] != start or manifest(data["profile"], data["attempt"]) != data:
            raise ValueError("qualification failed or inputs changed")
        write(slot / "result.json", {"run": data, "result": result})
    except BaseException:
        (slot / "failed").touch()
        if process is not None and process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
            process.wait()
        raise


def matrix():
    manifest("full", uuid.uuid4().hex)
    # Separate Compose projects, sequentially, with identical service limits.
    for workers, mode in [(1, "off"), (2, "off"), (4, "off"), (4, "on")]:
        report = Path(tempfile.mkdtemp(prefix="run-", dir=REPORTS))
        env = dict(
            os.environ,
            BENCH_REPORT=str(report),
            MEDIA_VALIDATION_WORKERS=str(workers),
            BENCH_ANALYSIS=mode,
            BENCH_BATCHES="",
        )
        subprocess.run(["bash", str(HERE / "run.sh"), "5000", "50"], env=env, check=True)
        result = summarize(report)
        write(report / "result.json", result)
        if result["status"] != "pass":
            raise RuntimeError(f"failed matrix lane {workers}/{mode}")


def main():
    if not __debug__:
        raise RuntimeError("qualification requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command")
    commands.add_parser("build").add_argument("--runner-only", action="store_true")
    commands.add_parser("matrix")
    create = commands.add_parser("init")
    create.add_argument("profile", choices=PROFILES)
    create.add_argument("directory", type=Path)
    run = commands.add_parser("run")
    run.add_argument("directory", type=Path)
    run.add_argument("index", type=int)
    commands.add_parser("finish").add_argument("directory", type=Path)
    args = parser.parse_args()
    REPORTS.mkdir(parents=True, exist_ok=True)
    if args.command == "build":
        build(args.runner_only)
    elif args.command == "init":
        initialize(args.directory, args.profile)
    elif args.command == "run":
        shard_run(args.directory, args.index)
    elif args.command == "finish":
        reconcile(args.directory)
    elif args.command == "matrix":
        matrix()
    else:
        root = REPORTS / ("smoke-" + uuid.uuid4().hex)
        initialize(root, "smoke")
        shard_run(root, 0)
        reconcile(root)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    main()
