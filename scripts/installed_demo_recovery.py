#!/usr/bin/env python3
"""Exercise an installed app's upload retry and review on the disposable Linux stack."""

import argparse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
from threading import Thread
import time
from urllib.parse import urlsplit

from admit_installed_tauri_ci import admit
from fmp4_linux_e2e import expect, participant_deadlines, request, synthetic
from reconcile_installed_tauri_ci import reconcile


class StorageFault(BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *_):
        pass  # Request targets include signed URLs.

    def do_PUT(self):
        url = urlsplit(self.path)
        size = self.headers.get("Content-Length", "")
        if not size.isdecimal():
            self.send_error(400, "Missing demo object size")
            return
        size = int(size)
        if (url.scheme, url.netloc) != ("http", "127.0.0.1:9090") or not 1 < size <= 1024 * 1024:
            self.send_error(400, "Unexpected demo object request")
            return
        self.server.puts += 1
        if self.server.puts == 2:
            # Accept some upload bytes and close the connection without a response.
            self.server.dropped_bytes = len(self.rfile.read(min(256, size - 1)))
            return
        if self.server.puts != 1:
            self.send_error(400, "Unexpected additional PUT during the interrupted process")
            return
        connection = HTTPConnection("127.0.0.1", 9090, timeout=5)
        try:
            target = f"{url.path}?{url.query}"
            headers = {name: value for name, value in self.headers.items() if name.lower() != "proxy-connection"}
            connection.request("PUT", target, self.rfile.read(size), headers)
            response = connection.getresponse()
            self.send_response(response.status)
            self.end_headers()
            self.wfile.write(response.read())
        finally:
            connection.close()


def run_process(executable, phase, profile, env):
    result = subprocess.run(
        [executable, "--internal-demo-recovery", phase, profile], env=env,
        check=True, text=True, stdout=subprocess.PIPE, timeout=60,
    )
    return json.loads(result.stdout)


def run_recovery(executable, package, report_dir):
    session, credential, collection = admit()
    env = {name: value for name, value in os.environ.items() if not name.lower().endswith("_proxy")}
    env.update(PROCTORING_VIRTUAL_SESSION_ID=session, PROCTORING_VIRTUAL_SESSION_CREDENTIAL=credential)
    with tempfile.TemporaryDirectory(prefix="proctoring-demo-") as directory:
        profile = Path(directory) / "profile"
        with HTTPServer(("127.0.0.1", 0), StorageFault) as proxy:
            proxy.puts = proxy.dropped_bytes = 0
            worker = Thread(target=proxy.serve_forever)
            worker.start()
            try:
                interrupted = run_process(executable, "interrupt", profile, {
                    **env, "HTTP_PROXY": f"http://127.0.0.1:{proxy.server_port}", "NO_PROXY": "localhost",
                })
            finally:
                proxy.shutdown()
                worker.join()
            if proxy.puts != 2 or not proxy.dropped_bytes:
                raise SystemExit("the fault proxy did not interrupt the second storage PUT")
            dropped_bytes = proxy.dropped_bytes
        resumed = run_process(executable, "resume", profile, env)
    if interrupted["pid"] == resumed["pid"] or {interrupted["session_id"], resumed["session_id"]} != {session}:
        raise SystemExit("different processes did not use the same admitted session")
    evidence = resumed["evidence"]
    if {item["object_id"] for item in evidence["segments"]} != set(interrupted["evidence"].values()):
        raise SystemExit("the recovered process changed the original object inventory")
    verified = reconcile(session, evidence["segments"], evidence["manifest_sha256"])
    version = subprocess.check_output(["dpkg-deb", "--field", package, "Version"], text=True).strip()
    report = {
        "result": "pass", "scope": "installed-linux-virtual-sources",
        "source_sha": os.environ["GITHUB_SHA"], "os": platform.platform(), "package_version": version,
        "session_id": session, "collection_id": collection, "manifest_sha256": evidence["manifest_sha256"],
        "segments": evidence["segments"], "verified_objects": verified,
        "interrupted_object_id": interrupted["evidence"]["interrupted"],
        "bytes_read_before_disconnect": dropped_bytes,
    }
    (report_dir / "installed-demo-recovery.json").write_text(json.dumps(report, indent=2) + "\n")


def run_review(report_dir):
    recovery = json.loads((report_dir / "installed-demo-recovery.json").read_text())
    api = "http://127.0.0.1:8080"
    session = recovery["session_id"]
    subject = f"reviewer:{session}"
    now = int(time.time())
    entitlement = {
        "id": subject, "kind": "reviewer", "host_reference": None,
        "session_id": session, "collection_id": recovery["collection_id"],
        "scopes": ["review:read"], "capture_policy_version": 1, **participant_deadlines(now),
    }
    token = synthetic.jwt_for_session(Path("/keys/synthetic-oidc-private.pem"), "installed-tauri-ci",
                                      "http://oidc:8765", "proctoring-synthetic", subject, entitlement, now + 600)
    expected = {item["object_id"] for item in recovery["segments"]}
    deadline = time.monotonic() + 90
    while True:
        status, body, _ = request(f"{api}/v1/sessions/{session}/playback", "GET", token)
        items = expect(status, (200,), body, "recovered session playback")["items"]
        if {item["object_id"] for item in items} == expected and all(
            item["media_validation_status"] == "valid" for item in items
        ):
            break
        if time.monotonic() >= deadline or any(
            item["media_validation_status"] in {"invalid", "unavailable"} for item in items
        ):
            raise SystemExit("the recovered session has missing or invalid playback objects")
        time.sleep(1)
    status, body, _ = request(f"{api}/v1/sessions/{session}/coverage", "GET", token)
    coverage = expect(status, (200,), body, "recovered session coverage")["items"]
    with tempfile.TemporaryDirectory(prefix="proctoring-review-") as directory:
        fixture = Path(directory) / "fixture.json"
        fixture.write_text(json.dumps({
            "session_id": session, "playback_items": items, "coverage": coverage,
            "duration_ms": max(item["ended_at_ms"] for item in items),
            "playback_object_id": recovery["interrupted_object_id"],
        }))
        output = report_dir / "installed-demo-review.json"
        subprocess.run(["node", "/workspace/scripts/react_review_browser_e2e.mjs", fixture, output],
                       check=True, timeout=180)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report_dir", type=Path)
    parser.add_argument("--executable", type=Path)
    parser.add_argument("--package", type=Path)
    parser.add_argument("--review", action="store_true")
    args = parser.parse_args()
    if args.review:
        run_review(args.report_dir)
    elif args.executable and args.package:
        run_recovery(args.executable, args.package, args.report_dir)
    else:
        parser.error("supply --executable and --package for recovery, or --review")
