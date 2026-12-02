# Native gaze analysis

`crates/analysis-runtime/src/gaze.rs` exposes a bounded `GazeBackend` interface,
observation states, and a display-calibration API. Calibration accepts transient
camera-relative features and fits a 2D affine map to normalized display
coordinates. Observations omit coordinates until a backend returns valid
features and a calibration is available.

## MediaPipe status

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
recorded in [`model-provenance.md`](model-provenance.md).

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

## Calibration API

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
