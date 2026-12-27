"""Host-only GitHub artifact barrier. No GitHub credential enters the test network."""
from datetime import datetime
import json
import os
from pathlib import Path
import subprocess
import sys
import time


def schedule(artifacts, prefix, shards):
    ready = {prefix+str(i) for i in range(shards)}
    times = {a["name"]: datetime.fromisoformat(a["created_at"].replace("Z", "+00:00")).timestamp()
             for a in artifacts if a["name"] in ready and not a["expired"]}
    if times.keys() == ready:
        return int(max(times.values())) + 90


if __name__ == "__main__":
    env = os.environ
    path = f'repos/{env["GITHUB_REPOSITORY"]}/actions/runs/{env["GITHUB_RUN_ID"]}/artifacts?per_page=100'
    prefix = 'ready-' + env["GITHUB_RUN_ATTEMPT"] + '-'
    target = Path(sys.argv[1])
    for attempt in range(80):
        if (target / "failure.json").exists():
            raise RuntimeError("load client stopped before common start")
        try:
            items = json.loads(subprocess.check_output(["gh", "api", path, "--paginate", "--slurp"], timeout=30))
            at = schedule([a for page in items for a in page["artifacts"]], prefix, int(sys.argv[2]))
        except (subprocess.SubprocessError, json.JSONDecodeError):
            at = None
        if at:
            assert 1 < at - time.time() <= 120
            (target / "epoch.tmp").write_text(str(at))
            (target / "epoch.tmp").rename(target / "epoch")
            print(f"All shards ready, common UTC epoch {at}", flush=True)
            break
        time.sleep(15)
    else:
        raise TimeoutError("not all shards became ready")
