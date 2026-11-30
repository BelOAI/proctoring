# Post-session transcription worker

This worker transcribes audio tracks from a completed, stored session and writes
versioned transcript segments through the toolkit API. It never admits sessions,
creates credentials, downloads models, or writes results with a participant
session credential.

## Authorization and prerequisites

The caller supplies a host-issued JWT through `PROCTORING_ANALYSIS_TOKEN`. It
must authorize each of these operations:

- a `reviewer` entitlement with `review:read` for this session or its
  collection, for playback URLs, coverage, and prior transcripts;
- an `analyzer` (or `analysis`) entitlement with `analysis:write` for the same
  session or collection, for transcript writes; and
- an entitlement with `retention:read` for the same session or collection, so
  pending local transcript data can be purged at the authoritative deadline.

The toolkit server validates issuer, audience, signature, token lifetime,
collection binding, and the required scope on each API request. The worker does not
inspect or mint JWTs. Keep the JWT out of command-line arguments and logs.

Install FFmpeg/ffprobe and an explicitly approved whisper.cpp CLI/model. Set
`PROCTORING_WHISPER_MODEL_PATH` and `PROCTORING_WHISPER_MODEL_ID`; optionally
set `PROCTORING_WHISPER_PATH`, `PROCTORING_FFMPEG_PATH`, and
`PROCTORING_FFPROBE_PATH`. The model is hashed by the runtime and its digest is
stored with each transcript. The worker does not download or bundle model data.

## Run

Build from the repository root:

```sh
cargo build --release -p proctoring-analysis-worker
```

Set these environment variables, then run
`target/release/proctoring-analysis-worker`:

| Variable | Purpose |
| --- | --- |
| `PROCTORING_API_BASE` | HTTPS API origin without the `/v1` suffix; HTTP is allowed for loopback development only |
| `PROCTORING_ANALYSIS_TOKEN` | Host-issued JWT containing all three grants described above; it may be omitted only when rerunning an expired local queue for cleanup |
| `PROCTORING_SESSION_ID` | UUID of one completed session |
| `PROCTORING_ANALYZER_STATE_DIR` | Private directory for the durable per-session retry queue |
| `PROCTORING_TRANSCRIPTION_TMPDIR` | Optional private temp directory; defaults to `<state-dir>/tmp` |
| `PROCTORING_WHISPER_MODEL_PATH` | Existing local Whisper.cpp model file |
| `PROCTORING_WHISPER_MODEL_ID` | Host-approved model identifier |
| `PROCTORING_WHISPER_PATH` | Optional CLI path; defaults to `whisper-cli` on `PATH` |
| `PROCTORING_FFMPEG_PATH` | Optional FFmpeg path; defaults to `ffmpeg` on `PATH` |
| `PROCTORING_FFPROBE_PATH` | Optional ffprobe path; defaults to `ffprobe` on `PATH` |

## Bounds and retry behavior

- Reads only playback objects with server media-validation state `valid`,
  verifies the stored SHA-256, and caps each downloaded object at 256 MiB.
  Invalid or unavailable media yields explicit unavailable transcript windows;
  objects whose validation is still pending are retried on a later run.
- Requests one playback object at a time and downloads it before fetching the
  next signed URL. It refuses URLs with less than 30 seconds of validity left;
  rerun to request a fresh playback URL after that error.
- Processes known audio source IDs only. Captured coverage is intersected per
  source, gaps are skipped, and windows are at most 30 seconds.
- Uses FFprobe and FFmpeg with deadlines, discards their diagnostic output, and
  caps extracted WAV input to the Whisper adapter's one-megabyte limit.
- Retries transient API and signed-media GET failures up to four attempts with
  bounded exponential backoff, jitter, and a capped numeric `Retry-After`.
  Authorization and other non-retryable client errors return immediately;
  transcript/finding writes replay the same deterministic ID and payload.
- Uses the existing bounded Whisper.cpp adapter, including model/runtime
  provenance, one inference process at a time, and explicit partial,
  unavailable, and failed states.
- Saves each exact API payload in a SQLite WAL database with full synchronous
  commits before POST. Secure deletion and WAL truncation remove acknowledged
  transcript bytes. A lost response leaves that payload queued; rerunning
  resends the same transcript ID and identical body. The server's idempotency
  contract returns the original result. A successful server response removes
  the queued payload.
- Caches the immutable retention deadline read from the server and rejects a
  changed deadline. At or after the deadline, it purges and compacts local
  queued transcript text. A cleanup rerun can use the cached deadline without
  a still-valid JWT. Schedule the worker at least once after each session's
  retention deadline to remove abandoned retries.
- Restricts Unix state/temp directories to mode `0700` and the database file to
  `0600`. The database contains transcript text while requests are pending;
  temporary media files are automatically removed when processing exits and
  are never posted to logs or the API.

The tool handles one session per process. Run it only after session completion
and storage validation. It does not perform face, gaze, speech classification,
or misconduct inference, and it does not convert a failed/unavailable result
into a human conclusion.
