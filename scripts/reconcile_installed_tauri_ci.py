#!/usr/bin/env python3
"""Independently reconcile an installed Linux CI client with PostgreSQL and S3Mock."""

import hashlib
import json
import os
import subprocess
import sys
import uuid
from pathlib import Path
from urllib.parse import quote

COMPOSE = [
    "docker", "compose", "-p", "installed-tauri-e2e",
    "-f", "scripts/fmp4_linux_e2e_compose.yml", "-f", "scripts/installed_tauri_linux_compose.yml",
]


def sql(query):
    rows = subprocess.check_output(
        COMPOSE + ["exec", "-T", "postgres", "psql", "-XAt", "-v", "ON_ERROR_STOP=1",
                   "-U", "proctoring", "-d", "proctoring", "-c", query],
        text=True,
    )
    return [json.loads(row) for row in rows.splitlines()]


def reconcile(session, segments, manifest_sha256):
    session = str(uuid.UUID(session))
    expected = {item["object_id"]: item for item in segments}
    if not expected or len(expected) != len(segments):
        raise SystemExit("installed client reported an empty or duplicate segment inventory")
    manifest = sql(
        "SELECT json_build_object('sha256',sha256,'objects',object_ids) "
        f"FROM session_manifests WHERE session_id = '{session}'"
    )
    if len(manifest) != 1 or manifest[0]["sha256"] != manifest_sha256:
        raise SystemExit("server manifest SHA-256 differs from the installed client receipt")
    if sorted(manifest[0]["objects"]) != sorted(expected):
        raise SystemExit("server manifest object inventory differs from finalized client segments")
    records = sql(
        "SELECT json_build_object('id',object_id,'key',object_key,'state',state,"
        "'size',stored_size_bytes,'sha256',sha256) "
        f"FROM evidence_objects WHERE session_id = '{session}'"
    )
    if len(records) != len(expected) or {row["id"] for row in records} != expected.keys():
        raise SystemExit("PostgreSQL evidence inventory differs from finalized client segments")
    for row in records:
        item = expected[row["id"]]
        if row["state"] != "verified" or row["size"] != item["size_bytes"] or row["sha256"] != item["sha256"]:
            raise SystemExit(f"{row['id']}: PostgreSQL evidence row does not match the receipt")
        url = "http://127.0.0.1:9090/proctoring-e2e/" + quote(row["key"], safe="/")
        media = subprocess.check_output([
            "curl", "--fail", "--silent", "--show-error", "--max-time", "20",
            "--aws-sigv4", "aws:amz:us-east-1:s3", "--user", "e2e-access-key:e2e-only-secret-key", url,
        ])
        if len(media) != row["size"] or hashlib.sha256(media).hexdigest() != row["sha256"]:
            raise SystemExit(f"{row['id']}: independent S3Mock read did not match the receipt")
    return len(records)


def main():
    report = json.loads(Path(os.environ["PROCTORING_E2E_REPORT"]).read_text())
    session = str(uuid.UUID(os.environ["PROCTORING_VIRTUAL_SESSION_ID"]))
    if report["session_id"] != session:
        raise SystemExit("installed client reported the wrong synthetic session")
    manifest_sha256 = report["manifest"]["sha256"]
    verified = reconcile(session, report["segments"], manifest_sha256)
    Path(sys.argv[1]).write_text(json.dumps({
        "source_sha": report["source_sha"],
        "scope": "installed-linux-postgresql-s3mock",
        "manifest_sha256": manifest_sha256,
        "verified_objects": verified,
        "result": "pass",
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
