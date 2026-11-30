# Native gaze analysis

`crates/analysis-runtime/src/gaze.rs` defines a bounded gaze-analysis seam and
display calibration model. A configured native helper receives one 320×320
BGR24 camera frame and returns normalized camera-relative gaze features plus a
confidence score. The Rust observation contains only the calibrated normalized
screen point, confidence, state, source, time, and provenance. It does not
persist frames, eye landmarks, or helper feature vectors.

The helper and model are external release inputs. The adapter requires a
configured model path, SHA-256, and immutable helper, runtime, and model
versions; it verifies the model digest before inference and rejects model
symlinks. Helper discovery validates the exact protocol, helper/runtime/model
versions, model ID and digest, and frame dimensions against configured pins.
Inference uses one process slot, a five-second deadline, and 4 KiB
stdout/stderr bounds. On timeout it kills the child and joins all pipe workers.
Invalid output becomes `failed`;
missing configuration, timeout, or a busy process slot becomes `unavailable`.
It never treats an unavailable estimate as a gaze point.

The shared runtime exposes a guided calibration collector with nine inset
targets in a 3×3 layout and three high-confidence feature samples per target.
The collector enforces target order, exposes progress for a UI, and consumes
itself when fitting; raw frames and feature vectors are not included in the
returned calibration. It averages the three samples per target, fits two affine
least-squares maps, rejects degenerate target layouts and singular feature
sets, and produces a deterministic calibration identifier. Observations are marked
`uncalibrated` until a valid calibration is supplied; low-confidence estimates
remain explicit and do not produce screen coordinates. Coordinates are
normalized to the calibrated display rectangle, not to an olympiad UI layout.

Configure the branded runtime with:

- `PROCTORING_GAZE_HELPER_PATH` (defaults to `beloai-gaze` on `PATH`)
- `PROCTORING_GAZE_HELPER_VERSION`
- `PROCTORING_GAZE_RUNTIME_VERSION`
- `PROCTORING_GAZE_MODEL_PATH`
- `PROCTORING_GAZE_MODEL_SHA256`
- `PROCTORING_GAZE_MODEL_VERSION`
- `PROCTORING_GAZE_MODEL_ID` (defaults to
  `beloai-proctoring-face-landmarker`, matching `docs/model-manifest.json`)

The version 1 helper contract is `beloai-gaze --describe`, followed by
`beloai-gaze MODEL.task -`. The description returns `protocol_version: 1`,
`detector: gaze_features`, exact `helper_version`, `runtime_version`,
`model_id`, `model_version`, and `model_sha256` fields, plus 320×320 input
dimensions. Every field must match the expected pins. The inference call
consumes exactly 307,200 BGR bytes and returns one
JSON line containing `version`, `feature_x`, `feature_y`, `confidence`, and
`qualified: false`. The helper must be built and
reviewed through the approved native/model pipeline; no model, helper, or
participant fixture is included here.

Windows, macOS, and Linux recorders sample camera frames every five seconds
into a depth-one analysis worker. During calibration, sampling is bounded to
one second and returns to five seconds afterward. Downsampling and gaze helper
inference run away from capture callbacks and UI threads. Each participant can
start a 3×3 target flow only for the matching active recording. The Tauri window
is moved fullscreen to the selected display and restored on cancel, completion,
or recording stop. Calibration is rejected when the capture display cannot be
matched to a desktop monitor or portal geometry. Three confidence-qualified
estimates are required per ordered target, with a settling delay before samples
count.

Raw frames and feature vectors remain in the Rust camera worker and are never
sent over Tauri IPC or persisted. Only fitted coefficients, the calibration ID,
session ID, and selected display ID are stored in the OS credential store.
Restart restores a calibration only for the same session and display. Gaze
coordinates remain absent until a fresh or restored calibration passes
validation; keyring save failure keeps coordinates unavailable. A missing
helper/model and a failed camera analysis are shown as unavailable/failed
calibration states. Calibration flows are now wired for Windows, macOS, and
Linux. Windows and macOS restore session/display-bound calibrations when the
session recording starts; Linux restores the selected portal display's
calibration. Calibration coefficients are deleted after confirmed session
completion or the upload deadline.

On macOS, the Swift capture consumer fans selected-camera samples into a
latest-frame queue only while the Rust engine has enabled gaze sampling. The
Rust recorder polls that queue at the configured cadence, downsamples BGRA
frames through the shared bounded converter, and submits them to the shared
helper adapter on a dedicated worker. Results and explicit skipped/unavailable
states are appended as `analysis.gaze` events. Helper discovery failures retain
their bounded reason in the unavailable observation, which distinguishes
missing configuration from an incompatible pinned helper/model.

Synthetic tests cover guided target ordering, confidence and completeness,
calibration mapping and rejection, coefficient-only serialization validation,
explicit states, feature bounds, helper protocol, and model digest enforcement.
They do not establish gaze accuracy or platform compatibility. No gaze helper
or model has been approved or qualified. macOS Tauri Rust integration compiles
for the host target and its Swift package tests pass. Windows and Linux target
compilation, all packaged clients, device qualification, and target/display
mapping runs remain outstanding. Production gaze analysis remains unavailable
until the helper and model are approved and platform behavior is qualified.
