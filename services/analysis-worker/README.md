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

Install the FFmpeg development libraries (libavcodec, libavformat, libavutil,
and libswresample) and provide an explicitly approved whisper.cpp model. The
worker uses dynamically linked libav APIs for in-process media decoding and the
pinned `whisper-rs` bindings to run whisper.cpp in-process; no FFmpeg, ffprobe,
or whisper executable is needed. Set `PROCTORING_WHISPER_MODEL_PATH`,
`PROCTORING_WHISPER_MODEL_ID`, and `PROCTORING_WHISPER_MODEL_SHA256` to the
approved model file, identifier, and its expected 64-character hexadecimal
SHA-256. The runtime verifies the exact bytes against this required pin before
passing them to whisper.cpp, and stores the verified digest with each
transcript. The worker does not download or bundle model data.

## Run

Build from the repository root:

```sh
cargo build --release -p proctoring-analysis-worker
```

The default build enables the optional native ONNX Runtime speech-overlap
adapter. Use `--no-default-features` to omit its `ort` binding and record an
explicit unavailable speech-overlap state instead. Whisper transcription stays
enabled through the in-process `whisper-rs` API in either build.

Set these environment variables, then run
`target/release/proctoring-analysis-worker`:

| Variable | Purpose |
| --- | --- |
| `PROCTORING_API_BASE` | HTTPS API origin without the `/v1` suffix; HTTP is allowed for loopback development only |
| `PROCTORING_ANALYSIS_TOKEN` | Host-issued JWT containing all three grants described above; it may be omitted only when rerunning an expired local queue for cleanup |
| `PROCTORING_SESSION_ID` | UUID of one completed session |
| `PROCTORING_ANALYZER_STATE_DIR` | Private directory for the durable per-session retry queue |
| `PROCTORING_TRANSCRIPTION_TMPDIR` | Private temporary directory for in-process libav extraction; defaults to `<state-dir>/tmp` |
| `PROCTORING_WHISPER_MODEL_PATH` | Existing local Whisper.cpp model file |
| `PROCTORING_WHISPER_MODEL_ID` | Host-approved model identifier |
| `PROCTORING_WHISPER_MODEL_SHA256` | Required expected SHA-256 of the exact model file bytes (64 hexadecimal characters) |
| `PROCTORING_ONNXRUNTIME_LIBRARY` | Existing native ONNX Runtime shared library for speech-overlap model inspection |
| `PROCTORING_SPEECH_OVERLAP_MODEL_PATH` | Existing local ONNX model file; no download is performed |
| `PROCTORING_SPEECH_OVERLAP_MODEL_ID` | Pinned model identifier |
| `PROCTORING_SPEECH_OVERLAP_MODEL_VERSION` | Pinned model version |
| `PROCTORING_SPEECH_OVERLAP_MODEL_SHA256` | Expected model digest |

The speech-overlap adapter loads ONNX Runtime in-process and verifies/opens the
configured model, but currently reports the detector unavailable: the pinned
pyannote export's tensor contract and output semantics are not evidenced in
this repository. It does not attempt inference until that contract is reviewed.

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
- Uses libavformat, libavcodec, and libswresample in-process, and caps each
  extracted WAV input to the Whisper adapter's one-megabyte limit. A persistent
  media-probe or per-window decode failure is retried across
  three worker invocations. After the third failure, a durable local dead-letter
  record prevents repeated extraction and queues explicit failed transcript and
  finding intervals with deterministic IDs and toolchain provenance.
- Retries transient API and signed-media GET failures up to four attempts with
  bounded exponential backoff, jitter, and a capped numeric `Retry-After`.
  Authorization and other non-retryable client errors return immediately and
  do not count as media extraction failures. Queued transcript/finding writes
  retain and replay the same deterministic ID and exact payload after transient
  API failures; terminal extraction state is recorded only after both failed
  result payloads are durable locally.
- Uses the bounded in-process Whisper.cpp adapter, including model/runtime
  provenance, one inference at a time, and explicit partial,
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

## Managed queue mode

The server now inserts one durable analysis job in the same transaction that
accepts a completed manifest. The worker can run as a long-lived process with
`PROCTORING_ANALYSIS_WORKER_MODE=queue`, `PROCTORING_API_BASE`,
`ANALYSIS_WORKER_SECRET` (the shared server/workload secret), and
`PROCTORING_WORKER_STATE_DIR`. Keep this directory on persistent storage: it
contains the SQLite WAL spool for transcript/finding writes awaiting server
acknowledgement. Queue mode claims one session at a time, renews its lease and
task-scoped API credential while processing, then acknowledges success or
submits a bounded error code for retry. It never calls the host to obtain a
token. A server-issued credential is limited to the exact session and
collection and cannot read review annotations, publish live media, or mutate
participant evidence.

Set `ANALYSIS_WORKER_CONCURRENCY=1` for this build. The worker checks its
process heartbeat using `proctoring-analysis-worker healthcheck`; the OCI
image's `proctoring-analysis-worker --self-test` initializes libav and decodes
the bundled synthetic fMP4 audio fixture through the in-process API. It prints
`model_unavailable` when the model is not configured. The model file remains an
external, hash-pinned mount and is not downloaded or bundled.
