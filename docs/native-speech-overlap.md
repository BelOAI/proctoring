# Native speech-overlap runtime

`proctoring-analysis-runtime::speech_overlap` defines a bounded adapter for an
externally built native helper. It consumes one mono 16 kHz signed PCM window
from 500 ms through 30 seconds. The helper reports overlap intervals on the
window's timeline and confidence scores. It must not return transcript text,
speaker identities, or audio samples.

The adapter requires a configured model file and SHA-256 pin, model ID and
version, and a helper that reports its runtime/model identity with
`--describe --model MODEL`. It verifies the model digest and helper description
before passing audio to the process. Inference uses one process slot, a
30-second deadline, at most 16 KiB stdout and 4 KiB stderr, no more than 128
intervals, and explicit validation of sample count, timeline alignment,
interval order, and confidence bounds. Model and runtime provenance accompany
every result. Missing helper/model configuration is `unavailable`; malformed
input/output, timeouts, or process failures are `failed`; an empty valid result
is `not_detected`.

Configure the branded desktop/worker environment with:

- `PROCTORING_SPEECH_OVERLAP_HELPER` (optional; defaults to
  `proctoring-speech-overlap` on `PATH`)
- `PROCTORING_SPEECH_OVERLAP_MODEL_PATH`
- `PROCTORING_SPEECH_OVERLAP_MODEL_ID`
- `PROCTORING_SPEECH_OVERLAP_MODEL_VERSION`
- `PROCTORING_SPEECH_OVERLAP_MODEL_SHA256`
- `PROCTORING_SPEECH_OVERLAP_RUNTIME_VERSION`

The post-session `services/analysis-worker` reuses the validated playback and
captured-coverage path, decodes the bounded WAV windows to mono signed PCM, and
persists speech-overlap findings through the authorized findings API. Findings
are written to a private SQLite retry queue before the request and retained
byte-for-byte until the server acknowledges them. Detector absence produces
`unavailable`; invalid media or decoded input produces `failed`. A valid empty
helper result is `not_detected`; detected intervals are stored as automated
findings with model/runtime provenance. These records remain machine output,
not human adjudication. The worker runs as part of the same post-session job as
Whisper transcription, but either detector can be unavailable independently;
missing Whisper still permits speech-overlap analysis, and missing
speech-overlap helper/model does not prevent transcription.

The version 1 helper protocol is intentionally narrow. Discovery returns JSON
with `protocolVersion`, `detector: "speech_overlap"`, pinned `modelId`,
`modelVersion`, `modelSha256`, `sampleRate: 16000`, `channels: 1`,
`maxDurationSeconds: 30`, and `runtimeVersion`. Invocation receives raw
little-endian signed 16-bit samples on stdin and emits one JSON value using
snake_case keys: `protocol_version`, `model_id`, `model_version`,
`model_sha256`, `duration_ms`, and `overlaps`. Each overlap has `start_ms`,
`end_ms`, and `confidence`. Intervals must be ordered, non-overlapping, within
the input window, and have confidence from 0 through 1.

This is a runtime seam, not an approved production detector. The toolkit does
not ship the pyannote checkpoint, converted ONNX, helper, or runtime. Model
source revision, export recipe, license, redistribution rights, detector
quality, platform compatibility, and packaging remain release gates; see
[`model-provenance.md`](model-provenance.md). The desktop does not run this
analysis during capture. Do not interpret audio-level activity as speech or
use this unqualified adapter for contest adjudication.
