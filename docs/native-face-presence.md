# Native face-presence analysis

`proctoring-analysis-runtime::face_presence` provides a Rust-owned, bounded
face-presence result contract and an optional YuNet helper adapter. It records
only the detection count, strongest confidence, state, source, timestamp, and
model provenance. It does not retain or emit face crops, bounding boxes, or
embeddings, and does not identify a person or make an adjudication.

The adapter accepts one 320×320 BGR24 camera frame, checks its exact size,
verifies the configured model file's SHA-256, then passes the bytes to one
external native helper process. It serializes face inference through one global
slot, uses a five-second deadline and 4 KiB stdout/stderr limits, and reports
`unavailable` when the helper is missing, busy, or times out. Malformed helper
output and invalid model results are explicit `failed` states. A frame with no
detections is `not_detected`; it is never conflated with unavailable or failed
analysis.

The helper protocol is `beloai-face --describe`, followed by
`beloai-face MODEL.onnx -`. The first call must return protocol version 1,
detector `face_presence`, model identity, and 320×320 input dimensions. The
second reads exactly 307,200 BGR bytes from stdin and writes one JSON line with
`version`, `count`, `strongest_score`, and `qualified:false`. The adapter
rejects incompatible protocol output and reports model identity/version/digest
with each observation.

Set these variables in the branded desktop build/runtime environment:

- `PROCTORING_FACE_HELPER_PATH`: native helper executable; defaults to
  `beloai-face` on `PATH`.
- `PROCTORING_FACE_MODEL_PATH`: externally provisioned YuNet ONNX file.
- `PROCTORING_FACE_MODEL_SHA256`: required lowercase or uppercase SHA-256
  digest, verified before inference.
- `PROCTORING_FACE_MODEL_VERSION`: required immutable model release version.
- `PROCTORING_FACE_MODEL_ID`: optional model identity; defaults to
  `opencv-zoo/yunet-2026may`.

The upstream checkout documents this model as MIT licensed, but the toolkit
does not bundle its weights or the legacy helper implementation. A replacement
release must build or obtain a helper through its approved artifact pipeline,
carry all applicable notices, and verify the pinned digest. No model bytes,
participant fixtures, or legacy helper sources were copied here.

The Windows Tauri recorder now samples selected-camera frames every five
seconds, downsamples them into a one-item bounded queue, and persists timestamped
observations through the local journal. Missing helper/model configuration,
queue pressure, invalid frames, and helper failures remain explicit
unavailable/failed observations. Other capture backends do not yet feed this
adapter. Synthetic helper and frame-conversion tests validate protocol and
bounds; they do not validate detector accuracy. No packaged helper/model has
been selected, approved, or qualified, so production face analysis remains
unavailable on all platforms until that release gate passes.
