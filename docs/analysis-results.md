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

The Linux Wayland recorder emits bounded `analysis.audio_level` session events
for activity, quiet, clipping, or unavailable audio windows. They contain RMS,
peak, clipping fraction, timeline bounds, and component provenance, but no raw
samples. Discontinuities reset detector state; the detector does not label speech,
speaker identity, or misconduct. These events remain distinct from persisted
transcripts and automated findings.

## Native runtime contracts

The following runtime boundaries, privacy limits, and availability states are
implementation references. None of these contracts alone qualifies model
accuracy or packaged desktop behavior. Model artifact identity and rights status
remain tracked in [model provenance](model-provenance.md).

### Native Activity runtime


`proctoring-analysis-runtime::activity` contains two privacy-bounded analysis
cores. It does not install operating-system hooks, enumerate processes itself,
or define host policy. A platform adapter must collect permitted signals,
report permission failures, and pass only the documented inputs.

#### Input activity

The accumulator accepts only four signal kinds: key press, pointer move,
pointer click, and scroll. It has no fields for key values, text, pointer
coordinates, window titles, or focused content. It emits fixed windows of
counts, caps each window at 100,000 events, and records overload as a partial
window. A missing timer heartbeat or a permission/hook error is an explicit
unavailable interval, never a quiet interval. Missed windows are coalesced into
one bounded unavailable interval.

Platform integration must call the window timer independently of signal
callbacks. It must use native permission/privacy APIs and stop collection when
the participant or operating system denies access. The core retains no event
history after a window is emitted.

#### Process risk

The evaluator receives executable basenames and an explicit host-supplied
policy version. Policies contain exact, case-insensitive executable matches
with stable rule IDs. Pass the executable basename only. A no-match result
applies to the supplied snapshot and rule set. Output uses the `process:local` source
and snapshot timestamp, includes basenames only for policy matches, and carries
the policy version for review provenance.

The input policy and snapshot are bounded: 128 rules, 2,048 executable-name
entries per policy, and 4,096 processes per snapshot. A clipped snapshot or
match list is `partial`; a failed or permission-denied native enumeration must
be reported as `unavailable` by the adapter.

The participant entitlement may carry `process_risk_policy` together with the
`analysis:process-risk` scope. The server validates and persists this policy
at admission, returns the immutable value with the admission response, and
exposes it only through the admitted session's capability endpoint.
The compact policy JSON is capped at 2,048 bytes so supported OS credential
stores can cache it with the admitted session through later OIDC or API
outages. Windows, macOS, and Linux adapters use that cached value when
available; if it is missing, they attempt a session-credential capability
fetch before capture. A missing policy or unavailable endpoint emits an
explicit unavailable observation and never creates default rules. The policy
selects a 30–3,600 second sampling interval and exact basenames. The process
worker runs away from capture and UI threads and persists only matching names
and rule IDs; unmatched names are discarded.

#### Qualification status

Synthetic tests cover aggregation, rollover, missing heartbeat, policy
validation, exact matching, output minimization, and bounds. A Windows native
crate provides count-only low-level keyboard/mouse hooks and bounded Toolhelp
process snapshots. Input count windows are connected to Windows recording and
written as durable session events; hook startup or timer failure produces
repeated unavailable intervals. Process observations preserve known policy
matches and mark a capped snapshot `partial`. The Windows recording worker
fetches the session-bound host policy, periodically enumerates bounded process
basenames, applies exact matching, and writes `analysis.process_risk` events;
without a policy it records an unavailable state. The Linux native crate reads
at most 4,096 `/proc/<pid>/comm` values per snapshot, discards PIDs immediately,
deduplicates names, and records only policy matches. Unreadable process entries,
the process-count cap, or possible 15-byte `comm` truncation mark the result
`partial`; no paths or command lines are read. The Linux recorder uses the
same admitted policy and cadence as Windows and persists `analysis.process_risk`
or explicit unavailable events. The Linux native crate also provides
count-only input via the X11 RECORD extension and writes count windows to the
recording journal. It refuses Wayland/XWayland and marks input unavailable
when the X server lacks RECORD. The macOS native package uses a listen-only
Core Graphics event tap after checking existing Input Monitoring permission;
it does not request permission, read event fields, or retain event objects.
It reduces events to count-only five-second windows and emits explicit
unavailable windows when access or tap creation fails. The Tauri Mac recorder
persists those windows as session events. The macOS process adapter uses the
public AppKit `NSWorkspace.runningApplications` API and keeps only executable
basenames. It caps snapshots at 512 applications and marks every successful
observation `partial` because this API omits background and non-GUI processes;
missing executable basenames and the cap are also reflected in the partial
reason. Failed enumeration is `unavailable`. This does not provide full process
inventory parity with Linux or Windows. No PIDs, paths, arguments, titles, or
unmatched names are persisted. Linux, macOS, and Windows hooks and process
snapshots still need packaged hardware/desktop qualification. The host must supply and approve its process policy
before enabling risk checks. Linux native tests and Linux Tauri compilation
have not run on this macOS build host; CI and packaged cadence, denial, outage,
and privacy qualification remain outstanding.

### Native Face Presence runtime


`proctoring-analysis-runtime::face_presence` provides a bounded face-presence
result contract and an in-process OpenCV YuNet adapter. It records only the
detection count, strongest confidence, state, source, timestamp, and model
provenance. It does not retain or emit face crops, bounding boxes, or embeddings,
and does not identify a person or make an adjudication.

The adapter accepts exactly one 320×320 BGR24 frame. Rust verifies the
configured ONNX model's SHA-256 before loading the native shim, and the C ABI
checks the frame length before constructing a borrowed OpenCV `Mat`. The frame
pointer is used synchronously and is not retained. Inference is serialized on a
bounded worker; missing native library/model, or a busy detector, remains an
explicit `unavailable` result. Malformed native results are `failed`; a valid
zero-face result is `not_detected`.

The shim source is `crates/analysis-runtime/native/yunet_shim.cpp`. Build it
against the deployment's OpenCV 4 development package with `objdetect` support:

```sh
c++ -std=c++17 -O2 -fPIC -shared \
  $(pkg-config --cflags opencv4) \
  crates/analysis-runtime/native/yunet_shim.cpp \
  -o libbeloai_yunet.so $(pkg-config --libs opencv4)
```

On macOS use `-dynamiclib -o libbeloai_yunet.dylib`; on Windows build a DLL
against the matching OpenCV SDK/runtime. The resulting shim and its OpenCV
runtime are release artifacts. This repository does not bundle or download
OpenCV or model bytes.

Configure the branded desktop build/runtime environment with:

- `PROCTORING_FACE_NATIVE_LIBRARY_PATH`: path to the platform shim library.
- `PROCTORING_FACE_MODEL_PATH`: externally provisioned YuNet ONNX file.
- `PROCTORING_FACE_MODEL_SHA256`: required SHA-256 digest checked before load.
- `PROCTORING_FACE_MODEL_VERSION`: immutable model release version.
- `PROCTORING_FACE_MODEL_ID`: optional model identity; defaults to
  `opencv-zoo/yunet-2026may`.

The detector uses a 0.60 score threshold, 0.30 NMS threshold, 32 candidate
limit, and 320×320 BGR input. The Windows recorder uses this native backend
when configured. Other capture backends may persist unavailable status until
their existing camera analysis path is wired to this backend. No model weights,
participant fixtures, or legacy helper sources are included. The source tree
alone does not qualify detector accuracy or make face analysis available; the
released shim and model must be provisioned and validated by deployment.

### Native Gaze runtime


`crates/analysis-runtime/src/gaze.rs` exposes a bounded `GazeBackend` interface,
observation states, and a display-calibration API. Calibration accepts transient
camera-relative features and fits a 2D affine map to normalized display
coordinates. Observations omit coordinates until a backend returns valid
features and a calibration is available.

#### MediaPipe status

Upstream MediaPipe does publish a native Tasks Vision C API. Its current
[`face_landmarker.h`](https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/c/vision/face_landmarker/face_landmarker.h)
declares create/detect/close functions, and
[`image.h`](https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/c/vision/core/image.h)
declares RGB/RGBA image creation and ownership functions. The landmarker takes
an `MpFaceLandmarkerOptions` C struct and an opaque task handle; the image API
copies caller pixel bytes. The result type in
[`face_landmarker_result.h`](https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/c/vision/face_landmarker/face_landmarker_result.h)
contains normalized face landmarks, with blendshapes and facial transformation
matrices optional. These declarations are concrete enough to build against
their matching upstream headers, but do not justify hand-declaring the structs
in Rust or guessing a binary ABI.

The C API does not return a gaze vector or calibrated screen point. Its face
landmarks and face-presence/detection scores are not gaze estimates; deriving
gaze needs a separately specified and validated estimator. This repository
pins MediaPipe source commit
`1b9800ed7baddd397b888eaaaf0c841fe0358241` and Bazel `7.7.0`, with an upstream
shared-library build recipe for Linux x86_64 and macOS arm64 in
[`native/mediapipe`](../crates/analysis-runtime/native/mediapipe/). That
recipe has not been run or qualified here. The pinned upstream BUILD file
declares those two shared targets; it does not declare Windows x64 or macOS
Intel outputs. No adapter C ABI, packaged native runtime, Cargo dependency,
Windows backend, or gaze estimator is integrated yet. Therefore locating or
loading the Face Landmarker alone cannot truthfully implement `GazeBackend` or
make gaze available.

The source tree contains neither the native runtime/binding nor a gaze
estimator. `docs/model-manifest.json` is explicitly `inventory-only` and has
an empty unpublished bundle. The manifest identifies the Google Face Landmarker
`float16/1` bundle at the official Google Storage URL, pinned to object
generation `1683136941916318`; Google metadata also reports its size, MD5, and
CRC32C. Google does not publish a SHA-256 or model-source/build commit in that
metadata. The manifest's SHA-256 remains a legacy-registry value and was not
checked against bytes. First-party licensing terms for the `.task` bundle and
legacy WebAssembly runtime remain unavailable, and redistribution remains
unreviewed. No model or runtime bytes were copied. The implementation does
not claim to run MediaPipe inference or invent a gaze output.

Google documents the task as producing 478 3D facial landmarks, 52 blendshape
scores, and optional facial transformation matrices; it does not document
gaze output. The model-source and license evidence, including its limits, is
recorded in [model provenance](model-provenance.md).

`MediaPipeGazeBackend::discover_from_env` currently returns an explicit
unavailable reason. Platform calibration status exposes a typed
`backendAvailability` value, and the participant UI hides calibration while
showing the backend's unavailable reason. The Windows, macOS, and Linux Tauri
calibration-start commands independently reject requests while the backend is
unavailable. If capture code constructs the boundary directly, its
`GazeBackend::estimate` also returns `Unavailable`. Provenance identifies only
the local boundary; runtime and model fields remain empty. Existing capture
integrations can consequently report unavailable observations without treating
missing inference as a gaze estimate.

Enabling native inference requires all of these deliverables:

1. Extend the pinned upstream build to Windows x64 and Linux x64/glibc 2.35+;
   qualify the existing Linux x86_64 and Apple Silicon macOS recipe. Intel
   macOS is outside the supported client matrix.
   Record toolchains, transitive libraries, licenses, runtime hashes, and ABI
   versions in the release manifest.
2. Approve and package the exact Face Landmarker task artifact with verified
   source, checksum, model card, and redistribution terms. Define the Rust FFI
   contract for pixel format, dimensions, row stride, timestamp, CPU delegate,
   result ownership, bounded inference time, and unavailable/error outcomes.
3. Specify the gaze estimator that consumes landmarks/transformation matrices,
   including screen mapping, confidence meaning, calibration procedure, and
   failure thresholds. Validate its output against held-out calibrated targets;
   MediaPipe face detection confidence is not gaze confidence.
4. Qualification must measure CPU/memory use, latency, queue drops, and gaze
   accuracy on packaged clients for every OS/architecture and representative
   cameras. Keep capture recording if inference is unavailable or overloaded.

No model download, helper executable, or participant fixture is included here.
Until those deliverables are reviewed and qualified, gaze observations remain
explicitly unavailable.

#### Calibration API

The guided collector defines nine inset targets in a 3×3 layout and requires
three confidence-qualified feature samples at each ordered target. It reports
progress to the caller and consumes itself when fitting. The fit averages
samples per target, creates two affine least-squares maps, rejects degenerate
target layouts and singular feature sets, and returns coefficient-only
calibration state. Synthetic tests exercise the mathematical API; they do not
establish gaze accuracy or validate a detector.

Raw frames and feature vectors are transient inputs to the runtime API and must
not be persisted by callers. A calibration by itself is not evidence of where a
participant looked. Until an approved backend and model are available, screen
coordinates remain unavailable.

### Native OCR runtime


`proctoring-analysis-runtime::ocr` defines a pluggable native OCR boundary and
an optional Tesseract C API backend. The backend dynamically loads the native
shared library, accepts encoded PNG/JPEG/PPM frames, applies encoded-byte,
decode-allocation, dimension, output-text, and word-count bounds, permits only
`eng`, `rus`, and `bel`, and serializes inference through one native API slot.
It returns word text and boxes with the Tesseract library version and an
aggregate SHA-256 derived from the selected external traineddata hashes.

No Tesseract library or language data is bundled or published. A branded
desktop package must provision an approved native Tesseract build and language
data, review redistribution licenses, and pin the artifacts before enabling
OCR. `TESSERACT_LIBRARY` may point to the shared library and `TESSDATA_PREFIX`
may point to the traineddata directory. Missing runtime/model data yields an
explicit `unavailable` capability and result; invalid images or API errors yield
`failed`; clipped results yield `partial`. The C API has no safe per-call
cancellation mechanism. A 15-second response deadline returns `failed`, while the
single API slot remains occupied until the in-flight native call returns; no
additional inference starts during that time.

The Linux Wayland and Windows recorders sample display frames at most once per
source every ten seconds. Linux uses one pending frame; Windows uses one
pending slot per canonical display and one dedicated worker that runs inference
serially. A burst from four displays can therefore queue all four samples. The
Windows bound is four pending samples plus one active sample. Each downsampled
BGRA/RGBA buffer is at most 2.1 megapixels and 16 MiB (at most 8.4 MB / 8.01
MiB at four bytes per pixel), so sample pixel buffers total at most 42 MB / 40.1 MiB,
excluding one active PPM conversion buffer of at most 6.3 MB. Capture does not
wait for inference. An accepted sample is copied on the recording worker
before nonblocking enqueue. Windows frames above 2.1 megapixels are
nearest-neighbor downsampled before copying, so 4K displays remain eligible.
Linux accepts RGB, BGR, RGBA, and BGRA frames up to 2.1 megapixels; Windows
normalizes native `Rgba8`/`Bgra8` capture formats and preserves channel order.
The analysis worker converts samples to PPM and appends `analysis.ocr` events
to the local session journal.
The event's `occurred_at_ms` matches the recording timeline; `capturedAtMs` is
wall-clock capture time, and `timelineOffsetNs` records the monotonic media
position for synchronized playback. If the Tesseract library or selected language data is
missing, sampled frames produce explicit `unavailable` results. Invalid frame
data and runtime errors produce `failed` results. Queue overload produces a
separate `analysis.ocr_overload` event with the per-source dropped count and
latest dropped wall-clock/time-offset pair. OCR events include source, capture
offset, bounding boxes, state, and runtime/model provenance. Linux shutdown
joins at most one outstanding OCR job; Windows drains its bounded queue of up
to four pending jobs plus one active job before finalization. Runtime discovery loads the configured library and hashes up to 256 MiB per selected language file. Local filesystem and journal-lock time are part of shutdown latency.

Image bytes stay in native code and are never passed through Tauri IPC. OCR
output is sampled extracted screen text with word boxes; it is not exhaustive
screen coverage, a detector conclusion, transcription, or misconduct finding.
This interface and its unit tests do not establish model accuracy, language
quality, privacy suitability, or packaged-platform availability. macOS
ScreenCaptureKit now samples each selected display every ten seconds and
downscales before copying into native memory. Native and Rust queues each hold
one sample per display, up to four displays; this avoids one busy display
starving the others. Each sample is at most 2.1 megapixels / 8.4 MB (8.01
MiB). Each four-slot queue retains at most 33.6 MB (32.1 MiB). Including both
queues, one active raw/PPM sample and the peak temporary FFI transfer, macOS
OCR pixel payload is conservatively bounded to about 91 MB (87 MiB), excluding
capture framework source buffers and queue metadata. If native frame metadata
or the FFI queue fails, the client records an `analysis.ocr` failed result for
the associated source when available, or `display:unknown` when the native
queue cannot identify one. Journal serialization, lock, and append failures
are retained in a bounded worker error list and logged during shutdown without
including participant or media data. Windows integration has not been built
or qualified on a Windows host, and neither platform integration establishes
screen-text accuracy or suitability for consequential decisions.

### Native Speech Overlap runtime


`proctoring-analysis-runtime::speech_overlap` uses the ONNX Runtime Rust API
in-process with its dynamic loading feature. It never starts a detector CLI.
Configure `PROCTORING_ONNXRUNTIME_LIBRARY` to an already provisioned native
ONNX Runtime library, and provide the model path, ID, version, and SHA-256 pin
through `PROCTORING_SPEECH_OVERLAP_MODEL_PATH`,
`PROCTORING_SPEECH_OVERLAP_MODEL_ID`,
`PROCTORING_SPEECH_OVERLAP_MODEL_VERSION`, and
`PROCTORING_SPEECH_OVERLAP_MODEL_SHA256`. This repository downloads neither
runtime nor model files.

Discovery verifies the model digest and opens the model with the ONNX Runtime
API. Input is bounded to mono signed 16-bit 16 kHz PCM windows from 500 ms to
30 seconds, with the timeline/sample alignment checked before analysis. The
current pyannote export's tensor contract is not evidenced by repository
artifacts: the inventory records hashes and a model family, while
[model provenance](model-provenance.md) says its export recipe and exact
configuration remain unverified. Therefore the backend deliberately reports
`unavailable` after native session inspection and does not run inference or
derive classifications from guessed tensor names/shapes. Invalid request
bounds report `failed`. No overlap result is fabricated.

The worker wires this backend into its existing post-session audio flow. With
the current unqualified model contract it persists no speech-overlap finding;
transcription remains independent. Model/runtime provenance records the pinned
identity and the discovered graph input/output counts, without treating those
counts as a semantic contract.

Enabling classification requires an approved export record that specifies the
input/output tensor names, element types, ranks, dynamic dimensions, output
semantics, frame timing, thresholds/calibration, and evaluation evidence. Once
that evidence is available, inference can be implemented against the native
session API with strict metadata and output validation. Runtime version
pinning, platform qualification, model rights review, and detector quality
remain release gates; see [model provenance](model-provenance.md).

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
