# Analysis capabilities

Analysis results describe signals and their provenance. The assessment platform assigns reviewers and owns the review decision.

| Signal | How the toolkit obtains it |
| --- | --- |
| Input activity | A supported desktop source can report count-only activity windows and explicit gaps. |
| Process risk | The desktop compares running executable basenames against signed host rules and reports matches with the policy version and coverage state. |
| Face presence, gaze, and OCR | Native analysis adapters require an appropriate runtime, an approved model where applicable, and qualification on the target platform. |
| Transcription | The optional worker can process stored, validated audio with an operator-provided whisper.cpp model and record timed results. |
| Speech overlap | The worker runs an approved ONNX export that implements the overlap-probability contract below. |

For release v0.1.4, model files are distributed separately by the operator. The model inventory records legacy hashes as provenance. Treat model-dependent capability as unavailable until you verify the runtime, license, exact artifact digest, and target environment. See the [model inventory](../model-manifest.json) and [analysis worker setup](../operate/set-up-analysis-worker.md).

Results use explicit availability, coverage, time bounds, and provenance. Read them with the API operations documented in the [API reference](api.md). Apply the session's retention deadline to queued results and local worker state.

## Speech-overlap model contract

`overlap-probability-20ms-v1` takes a float32 `waveform` tensor with shape
`[1, 1, samples]`. Input is mono 16 kHz PCM normalized by 32768 and zero-padded
to a multiple of 320 samples. The graph returns a float32
`overlap_probability` tensor with shape `[1, samples / 320]`. Each finite
value in [0, 1] is the probability of overlapping speakers in the corresponding
20 ms interval starting at the first input sample. The worker uses a threshold
of 0.5, joins adjacent positive frames, and clips intervals to the supplied audio
window. An invalid output shape or probability produces a failed observation.

An approved export must document how it produces those probabilities and
include labeled evaluation evidence for the threshold and timing. The legacy
inventory still requires provenance, tensor contract, and quality qualification.

## Native gaze adapter configuration

Set `PROCTORING_GAZE_LIBRARY_PATH` and `PROCTORING_GAZE_LIBRARY_SHA256` to the
approved adapter's absolute path and digest. Set `PROCTORING_GAZE_MODEL_PATH`,
`PROCTORING_GAZE_MODEL_SHA256`, `PROCTORING_GAZE_MODEL_ID`, and
`PROCTORING_GAZE_MODEL_VERSION` for the approved model. Provision both files
read-only. The desktop checks both digests and the adapter interface at first
use. Restart the desktop after changing the configuration.

The native adapter provides refined face landmarks and a separately qualified
confidence score. The existing calibration uses transient eye features to map
estimates to the chosen display. Qualify that mapping on each supported device
and platform before enabling it for real sessions.

## Desktop resource limits

Running every detector is a recommendation. The recorder samples machine
load and the client process tree on a background thread at roughly 500 ms
intervals. A sample at 512 MiB resident memory or 10% of total CPU capacity
pauses optional work. The initial machine pressure thresholds are 90% CPU
usage and less than 512 MiB of available memory. Missing and stale samples
also prevent analysis. These thresholds govern local scheduling. Release
qualification separately measures the four-hour workload and 60-second CPU
windows.

After 5, 10 and 15 seconds of continuous headroom, lightweight, camera and
screen tasks respectively become eligible again. An `analysis.capacity`
event reports the highest eligible stage. This event provides no evidence
that any model ran or that a frame was analyzed. Check the actual detector
results. A native call already in progress can finish after a pause.
