# Analysis capabilities

Analysis results describe signals and their provenance. The assessment platform assigns reviewers and owns the review decision.

| Signal | How the toolkit obtains it |
| --- | --- |
| Input activity | A supported desktop source can report count-only activity windows and explicit gaps. |
| Process risk | The desktop compares running executable basenames against signed host rules and reports matches with the policy version and coverage state. |
| Face presence, gaze, and OCR | Native analysis adapters require an appropriate runtime, an approved model where applicable, and qualification on the target platform. |
| Transcription | The optional worker can process stored, validated audio with an operator-provided whisper.cpp model and record timed results. |
| Speech overlap | The worker can inspect a configured ONNX model. Inference requires a qualified export and runtime configuration. |

For release v0.1.4, model files are distributed separately by the operator. The model inventory records legacy hashes as provenance. Treat model-dependent capability as unavailable until you verify the runtime, license, exact artifact digest, and target environment. See the [model inventory](../model-manifest.json) and [analysis worker setup](../operate/set-up-analysis-worker.md).

Results use explicit availability, coverage, time bounds, and provenance. Read them with the API operations documented in the [API reference](api.md). Apply the session's retention deadline to queued results and local worker state.
