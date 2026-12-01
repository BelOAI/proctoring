# Model inventory and release recipe

`model-manifest.json` is a metadata-only inventory of model and runtime
artifacts observed in the legacy proctoring registry. Its SHA-256 values were
transcribed from that registry; they do not prove that the original bytes are
available, correct, licensed for this repository, or qualified on a target
platform. No model bytes or training fixtures are stored here. Every model is
currently marked `not-reviewed` and `bundled: false`; the release gate must
continue to reject a model bundle until rights, provenance, and platform
qualification have been established.

## Face Landmarker artifact provenance

The exact upstream artifact referenced by the legacy toolkit is Google's
MediaPipe Face Landmarker bundle at
[`face_landmarker.task` (`float16/1`)](https://storage.googleapis.com/mediapipe-models/face_landmarker/face_landmarker/float16/1/face_landmarker.task?generation=1683136941916318).
Google's [Face Landmarker documentation](https://developers.google.com/edge/mediapipe/solutions/vision/face_landmarker#models)
and [Tasks Vision README](https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/web/vision/README.md)
identify this versioned upstream URL. The official [Cloud Storage object metadata](https://storage.googleapis.com/storage/v1/b/mediapipe-models/o/face_landmarker%2Fface_landmarker%2Ffloat16%2F1%2Fface_landmarker.task?generation=1683136941916318)
currently reports object generation `1683136941916318`, created
`2023-05-03T18:02:21.960Z`, size 3,758,596 bytes, MD5
`sOcnSQehZEQE/vZrKN1thQ==`, and CRC32C `2FSEdQ==`. The model version and
object generation make the source artifact address reproducible. The Google
metadata does not publish a SHA-256 or a model-source/build commit. The
manifest's SHA-256 remains a legacy-registry value; it has not been checked
against bytes in this worktree.

License evidence is incomplete for redistribution. The [MediaPipe repository
license](https://github.com/google-ai-edge/mediapipe/blob/master/LICENSE) is
Apache-2.0 for repository code; it does not by itself establish rights for the
separately hosted model bundle or legacy WebAssembly runtime. Google's current
[model table](https://developers.google.com/edge/mediapipe/solutions/vision/face_landmarker#models)
links to a community-hosted model card that labels the bundle Apache-2.0, but
that is not a first-party license grant for this exact Google Storage object.
The manifest therefore retains a null license identifier, `not-reviewed`
status, and `bundled: false`. The specific missing evidence is an authoritative
license/notice covering this exact `.task` artifact and the legacy runtime,
including redistribution scope. No permission to redistribute is inferred.

Sources: [Google task documentation](https://developers.google.com/edge/mediapipe/solutions/vision/face_landmarker#models),
[Google upstream Tasks Vision README](https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/web/vision/README.md),
[Google Cloud Storage artifact metadata](https://storage.googleapis.com/storage/v1/b/mediapipe-models/o/face_landmarker%2Fface_landmarker%2Ffloat16%2F1%2Fface_landmarker.task?generation=1683136941916318),
[Google MediaPipe repository license](https://github.com/google-ai-edge/mediapipe/blob/master/LICENSE),
and [community-hosted model card linked by Google's model table](https://huggingface.co/litert-community/MediaPipe-FaceLandmarker).

## Reproduce an artifact bundle

Use a private staging directory populated from an approved, immutable source
release. Do not download model bytes from an unpinned upstream URL during a
toolkit release. Stage each manifest artifact at
`<model-id>/<artifact-name>` and retain its license evidence alongside the
model. Then run:

```sh
python3 scripts/models/verify_manifest.py docs/model-manifest.json \
  --artifact-root /private/path/to/approved-model-inputs
python3 scripts/models/package_bundle.py docs/model-manifest.json \
  --artifact-root /private/path/to/approved-model-inputs \
  --output dist/proctoring-models-<version>.tar.gz \
  --source-date-epoch 0
```

The package command first requires an approved manifest, reviewed license and
redistribution status, complete source revision and export recipe, validated
target coverage, and matching hashes for every artifact. It refuses to replace
an existing output. Tar member order, ownership, modes, timestamps, and gzip
timestamp are fixed so identical inputs produce identical output. The bundle
contains the manifest, model/runtime artifacts, `SHA256SUMS`, and a generated
metadata file. It streams large files while hashing and archiving them.

Validate the checked-in metadata without any model files, and exercise failure
paths with synthetic unit fixtures, using:

```sh
python3 scripts/models/verify_manifest.py docs/model-manifest.json
python3 -m unittest discover -s scripts/models -p 'test_*.py'
```

The first command validates manifest structure only. To qualify real source
bytes, always provide `--artifact-root`. A hash mismatch, missing file,
symlink, incomplete provenance, unreviewed license, or unsupported target
blocks release.

## Reproduce model exports

The legacy worktree contains export/evaluation scripts for pyannote overlap,
face detection, OCR data, and MediaPipe gaze. It also contains gated or
third-party artifacts whose rights and source revisions have not been reviewed
for redistribution from this repository. The new inventory therefore records
their legacy pins and references but does not claim that those exports are
reproduced here. In particular, the pyannote checkpoint-to-ONNX export still
needs an approved source revision, locked exporter environment, exact export
flags, calibration/config inputs, parity/evaluation fixtures with approved
rights, and a resulting digest before it can pass the release gate.

For a future approved export, the review record must identify:

1. The immutable source revision and each source artifact digest.
2. The exporter/runtime source revision, dependency lock, build image digest,
   command-line flags, and configuration inputs.
3. The output digest, license texts and identifiers, notices, and permitted
   redistribution scope.
4. Accuracy, latency, memory, and detector-provenance results for every
   supported OS/architecture; unsupported targets remain explicit.
5. The signed approval and exact manifest change that transitions the model
   from `not-reviewed` to `approved`.

Until then, the toolkit release workflow attaches this manifest as a record of
the current boundary and advertises `models: not-published` in its
compatibility metadata. It must not attach a model bundle.
