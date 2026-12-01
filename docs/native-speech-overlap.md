# Native speech-overlap runtime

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
[`model-provenance.md`](model-provenance.md) says its export recipe and exact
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
remain release gates; see [`model-provenance.md`](model-provenance.md).
