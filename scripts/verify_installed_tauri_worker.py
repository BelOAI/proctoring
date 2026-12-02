#!/usr/bin/env python3
"""Require a real queue job and unavailable transcripts for the synthetic session."""

import json
import os
import sys
import time
import uuid
from pathlib import Path

from reconcile_installed_tauri_ci import sql


def main():
    session = str(uuid.UUID(os.environ["PROCTORING_VIRTUAL_SESSION_ID"]))
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        jobs = sql(
            "SELECT json_build_object('state',state,'attempts',attempt_count) "
            f"FROM analysis_jobs WHERE session_id = '{session}'"
        )
        if len(jobs) != 1:
            raise SystemExit("installed session did not enqueue exactly one analysis job")
        if jobs[0]["state"] == "dead_letter":
            raise SystemExit("installed session analysis job reached dead letter")
        if jobs[0]["state"] == "complete":
            break
        time.sleep(3)
    else:
        raise SystemExit("analysis worker did not complete the installed session job")

    transcripts = sql(
        "SELECT json_build_object('source',source_id,'status',status) "
        f"FROM transcript_segments WHERE session_id = '{session}'"
    )
    if not transcripts or any(row["status"] != "unavailable" for row in transcripts):
        raise SystemExit("analysis without an approved model must store unavailable transcripts")
    Path(sys.argv[1]).write_text(json.dumps({
        "source_sha": os.environ["GITHUB_SHA"],
        "queue_job": jobs[0],
        "unavailable_transcript_segments": len(transcripts),
        "result": "pass",
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
