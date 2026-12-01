# Native YuNet face presence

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
