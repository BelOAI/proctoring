# fMP4 capture evidence harness

[`scripts/fmp4_qualification_report.py`](../../scripts/fmp4_qualification_report.py)
reconciles a sanitized staged-run export against the `fmp4-v1` evidence profile.
It reconciles local exports. It checks each source independently for first
storage confirmation within 60 seconds of capture start, non-overlapping
windows, at least two windows storage-verified before capture stop, window
receipt identity/size/digest, profile labels, and the manifest object set and
receipt fields. It also checks that any interval between adjacent windows has
an explicit `gap` or `unavailable` range for the same source in the manifest.
Media validation status is checked separately from storage
confirmation; a verified storage receipt with pending/invalid media still fails
the harness.

## Prepare and run

Use a dedicated staging session with synthetic or explicitly authorized test
data. Record capture start, capture stop and per-object transfer milestones
from the same clock. Export wall-clock milestones as integer Unix milliseconds.
Keep the registered `started_at_ms` and `ended_at_ms` as session-relative
milliseconds. Record the exact manifest request and immutable receipt and
read the current session validation status after the media worker finishes. Export only the fields listed below; do not include participant names,
tokens, signed URLs, raw events, or media bytes. The harness does not validate
that an operator-exported timestamp is authentic.

```sh
python3 scripts/fmp4_qualification_report.py \
  /path/to/sanitized-fmp4-run.json \
  --report /path/to/new-report.json
```

Exit code `0` means the supplied records satisfy these checks; `1` means a
qualification check failed; `2` means the input could not be read or parsed.
Reports include source timelines and failure details and always set
`qualification_claimed` to `false`.

## Input shape

The root has `schema_version: 1`, `run_id`, `artifact_version`, `environment`,
`capture_started_at_ms`, `capture_stopped_at_ms`, `queue_initially_empty`,
`available_upload_bits_per_sec`, `aggregate_media_bits_per_sec`, a non-empty
`sources` array, and `manifest`. Record the measured upload rate before the
five-minute run. Each source
contains `source_id` and `windows`. Each window contains the matching
`EvidenceRegistration` fields (`object_id`, `source_id`, `segment_index`,
`started_at_ms`, `ended_at_ms`, `size_bytes`, `media_profile`, `sha256`), plus
`finalized_at_ms` (SQLite commit), `transfer_started_at_ms` (before
registration), `acknowledged_at_ms` (registration response), `uploaded_at_ms`
(PUT or last multipart part acknowledged), `media_validation_status` (read
after validation), and `receipt`. The receipt uses `object_id`,
`state: "verified"`, `size_bytes`, `sha256`, and `confirmed_at_ms` (when the
client received durable storage confirmation). The final window may be
confirmed after stop. The manifest contains `manifest_id`, `coverage` (the
exact list of `{source_id, started_at_ms, ended_at_ms, state}` ranges submitted
with the completion request),
`expected_object_ids`, `manifest_sha256`, `session_media_validation_status`,
and `receipt`. The receipt contains `manifest_id`, `object_count`,
`manifest_sha256`, `capture_status`, and `storage_status`.

The manifest object set must exactly equal the staged window object set. This
is appropriate for a controlled run where the export includes every staged
window. If the run includes other object classes, create a run export limited
to the qualified fMP4 sources and document that scope in `environment`.

## Acceptance interpretation

A passing report supports only the supplied run record. Pair it with the
fMP4 structural validation results for the actual bytes, native client/build
and OS versions, server/chart and storage provider versions, run date, and an
independent check of server-side registration/receipt/manifest records. Capture
must remain active while multiple windows are finalized and verified; the
harness uses the explicit capture-stop timestamp to check that ordering. Keep
per-source timelines and storage throughput separate from control-plane API
latency. Run the same procedure across the target OS/device matrix and include
restart, disk-pressure, interrupted-transfer, and recovery scenarios in their
own retained reports.

This harness does not decode media, independently validate fMP4 bytes, prove
coverage outside the intervals between supplied windows, establish timestamp provenance, measure archive
capacity or provider throughput, exercise restart/recovery, or qualify
production readiness. Use the broader gates in [`../qualification.md`](../qualification.md).

Run the local schema and reconciliation tests with:

```sh
python3 -m unittest scripts/test_fmp4_qualification_report.py
```
