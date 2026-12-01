# Analysis result persistence

Transcript segments and automated detector findings are stored independently
from human review annotations. The two collections have separate per-session
sequence cursors, idempotency IDs, status vocabularies, and outbox event types.
Reads require a reviewer entitlement with `review:read`; writes require a
host-issued entitlement of kind `analysis` or `analyzer` with `analysis:write`.
Both are bound to the session's exact collection and, when present, exact
session ID.

## Routes

- `POST /v1/sessions/{session_id}/analysis/transcripts`: persist a transcript
  segment; `transcript_id` is stable across retries.
- `GET /v1/sessions/{session_id}/analysis/transcripts?after_sequence=0&limit=100`:
  cursor-paginated transcript records.
- `POST /v1/sessions/{session_id}/analysis/findings`: persist one detector
  result; `finding_id` is stable across retries.
- `GET /v1/sessions/{session_id}/analysis/findings?after_sequence=0&limit=100`:
  cursor-paginated automated findings.

Pages require a completed session with stored evidence, an unexpired retention
deadline, and a limit from 1 to 500. Each write also requires a completed,
stored session. The source ID and interval must overlap a declared coverage
range and end within the manifest timeline. A `complete` transcript interval
must be fully covered by captured ranges for its source and may not cross a gap
or unavailable range. Other transcript states can represent explicit
non-captured intervals. Transcript text is capped at 48 KiB; finding summary
is capped at 2,000 bytes and structured details at 32 KiB. A repeated ID with
identical actor and complete content returns the original record; conflicting
reuse returns `409`.

Every result carries `source_id`, start/end offsets in the recording timeline,
an explicit state, and provenance. Provenance records the component ID and
version, optional model ID/version/digest, and optional configuration digest.
Model ID, version, and SHA-256 must be supplied together. Transcript states are
`complete`, `partial`, `unavailable`, or `failed`; unavailable and failed
transcripts carry empty text. Finding states are `detected`, `not_detected`,
`unavailable`, or `failed`; only detected records carry a finding type and
severity. These are machine outputs and must never be displayed as a human
adjudication. Human annotations remain in `/annotations`.

## Integration seam

`services/server/src/analysis.rs` exports `AnalysisAuthorizer`,
`AnalysisPrincipal`, `AnalysisGrant`, `AnalysisState`, and `router(state)`.
The module takes an adapter so the host can reuse its configured OIDC/JWKS
validator rather than creating a second verifier. The adapter must validate
the bearer token and map its version 1 `ext.proctoring.entitlements` into
`AnalysisPrincipal`; the module independently checks grant kind, scope, exact
collection ID, optional session ID, token expiry, session completion, storage
completion, retention, source coverage, and time bounds. The parent server can
merge the isolated routes into its existing `/v1` API:

```rust
let analysis_api = analysis::router(analysis::AnalysisState::new(
    state.db.clone(),
    Arc::new(MainAnalysisAuthorizer { oidc: state.oidc.clone() }),
));
let api = api.merge(analysis_api);
```

`MainAnalysisAuthorizer` is a small adapter around the server's existing
`request_claims`/OIDC path. Its `authorize` method returns the validated
subject, token expiry, and entitlements; it does not choose a collection from
request data. Add `mod analysis;` in the binary module declarations.

Migration `0011_analysis_results.sql` creates the result tables and sequence
counters. Writes increment the session revision and append a transactional
outbox event. The server does not run a model runtime; authorized analysis
workers remain responsible for computing persisted transcript/finding records.
Production model availability and transcript/finding quality are not qualified.

## Native technical audio-level events

The Linux Wayland recorder runs a bounded, deterministic detector over each
captured PCM window. It records RMS, peak, clipping fraction, timeline bounds,
component version, and one of `activity`, `quiet`, `clipping`, or `unavailable`
as an `analysis.audio_level` session event. Events are emitted on state change
with a 250 ms transition floor and at most once per ten seconds while a state
persists. The detector consumes no model and never calls a level observation
speech, speaker identity, or misconduct. Capture discontinuities reset detector
state and append unavailable observations; it does not interpolate across
missing audio. Raw samples are not included in the event or sent to the webview.

These technical events do not populate the persisted automated findings or
transcript APIs above. Face presence, gaze, and speech overlap still require
separately versioned native model components. The optional Whisper.cpp adapter
is now used by [`services/analysis-worker`](../services/analysis-worker), a
post-session worker that reads server-validated playback, intersects audio with
captured coverage, and durably queues exact transcript requests. Desktop
capture does not run transcription locally. The worker and model quality still
need deployment and qualification with approved runtime/model artifacts.

Windows writes `analysis.input_activity` session events from bounded
five-second windows. The payload contains only key-down, pointer-move,
pointer-click, scroll, and dropped-event counts, plus the interval state and
native provenance; it contains no key values, text, pointer coordinates, or
focused-window data. A one-second timer advances windows even when no input is
observed. Hook or timer failures produce explicit unavailable coverage instead
of a quiet interval. These records stay in the durable session event feed and
do not populate automated findings. Hook delivery, timer-loss persistence, and
packaged desktop qualification remain outstanding. Process-risk snapshots
still require an explicit host-supplied policy and are not connected to the
participant flow.

Linux X11 recording also writes `analysis.input_activity` count windows from
the X11 RECORD extension. It enables only in an explicit X11 session, filters
synthetic events, reduces each fixed 32-byte core event to a category counter,
and discards the packet immediately. Wayland/XWayland and X servers without
RECORD write explicit unavailable intervals. This path has focused parser
tests but still requires a packaged X11 desktop qualification run.

macOS recording writes the same event type from a listen-only Core Graphics
event tap on a dedicated native thread. It checks existing Input Monitoring
permission without requesting it, inspects no event fields, and immediately
reduces events to aggregate key-down, pointer-move/drag, click, and scroll
counts. Missing permission or tap creation produces explicit unavailable
windows. Swift package tests cover the count-only payload and unavailable
state; packaged permission behavior and physical-device qualification remain
outstanding.

The analysis crate also contains a pluggable native OCR interface and an
optional bounded Tesseract C API backend. Linux Wayland display capture submits
one frame per source every ten seconds to a dedicated one-item worker queue and
persists `analysis.ocr` events in the local journal. Queue saturation is a
separate `analysis.ocr_overload` technical event, not a fabricated result for
another frame. The runtime and traineddata
are not bundled; absent runtimes produce explicit unavailable results. OCR is
stored with a wall-clock `capturedAtMs` and monotonic `timelineOffsetNs`; the
event's `occurred_at_ms` is the recording timeline offset. The local event
payload is `{ timelineOffsetNs, result }`; it is not yet projected into the
server's persisted findings API. OCR is
not wired into macOS or Windows capture yet. Windows, macOS, and Linux now have
bounded camera-to-gaze sampling workers and participant calibration flows that
persist only session/display-bound fitted coefficients in the OS credential
store; raw frames and features stay inside native/Rust workers. These are
unqualified implementation slices: there is no approved model, native packaged
qualification, or qualified gaze accuracy.
Neither path establishes face, speech, or transcription parity. See
[`native-ocr.md`](native-ocr.md) for the OCR sampling and redistribution limits.

## Optional native transcription adapter

`proctoring-analysis-runtime::transcription` exposes a pluggable native
transcription interface and an optional in-process Whisper.cpp backend via
the pinned `whisper-rs` native bindings. It accepts
only mono 16 kHz signed 16-bit PCM RIFF/WAVE windows up to 30 seconds, requires
the WAV duration to match the supplied monotonic timeline interval (within
200 ms), and returns word timestamps offset onto that timeline. The adapter
uses at most one inference at a time, caps input at about 1 MB and retained
transcript output at 64 KiB, and aborts inference after 45 seconds.

The backend is selected explicitly with `PROCTORING_WHISPER_MODEL_PATH`,
`PROCTORING_WHISPER_MODEL_ID`, and the required
`PROCTORING_WHISPER_MODEL_SHA256` pin. The pin must contain exactly 64
hexadecimal characters. Before initializing whisper.cpp, the adapter hashes
the exact in-memory model bytes and rejects the model if that digest does not
match the pin. It records the verified SHA-256 and initializes one CPU context
from those same bytes for reuse across later windows. Model files are capped
at 512 MiB. Missing model
configuration yields an explicit unavailable state; malformed input, timeout,
and inference failure yield an explicit failed state with empty
transcript text. If retained transcript exceeds configured bounds, the adapter
keeps complete, timestamp-validated segments that fit and marks the result
`partial` with a reason. Results include
component/version/model provenance.

The toolkit does not bundle model weights. A release must pin the whisper.cpp
binding source/build and model artifact digest, review each model's license,
and qualify accuracy, latency, and memory use for the target platforms before
enabling the adapter. This implementation is a native worker building block;
desktop recording does not yet feed it audio, and it does not itself persist
results through the server analysis API. The adapter converts the validated
PCM WAV to in-memory float samples and consumes timestamped segments directly
from the whisper.cpp API.
