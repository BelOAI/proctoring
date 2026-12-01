# MediaPipe Tasks Vision C API build input

`UPSTREAM.json` pins the Google AI Edge MediaPipe source to tag `v1.2.3`,
commit `1b9800ed7baddd397b888eaaaf0c841fe0358241`, and Bazel `7.7.0`. The
commit's [Face Landmarker BUILD file](https://github.com/google-ai-edge/mediapipe/blob/1b9800ed7baddd397b888eaaaf0c841fe0358241/mediapipe/tasks/c/vision/face_landmarker/BUILD#L766-L825)
declares the Linux x86_64 and macOS arm64 shared-library targets used here.
`build.sh` fetches only that commit, checks it out detached, and invokes the
official Face Landmarker shared-library target from its own Bazel `BUILD` file.
The resulting library and a hash-bearing `build-info.json` go under
`artifacts/` (ignored by Git). By default, source checkout, Bazel output, and
repository download cache go under `${TMPDIR:-/tmp}/proctoring-mediapipe-build`.
Set `MEDIAPIPE_BUILD_ROOT` to relocate these large build inputs, or
`MEDIAPIPE_ARTIFACTS_DIR` to relocate the output. CI may cache the build root
by pinned commit, Bazel version, OS, and architecture.

The currently declared official shared-library targets cover Linux x86_64
(`libface_landmarker.so`) and macOS arm64 (`libface_landmarker.dylib`). The
upstream Face Landmarker `BUILD` at the pinned commit declares no Windows DLL
target or macOS x86_64 output target. Those platforms are intentionally rejected
by the script until an upstream-supported and qualified build is selected.

The face task header is a C++ header with `extern "C"` functions, but
`MpFaceLandmarkerOptions` contains C++ default member initializers. Rust must
not mirror that struct with a hand-written `repr(C)` definition. Any Rust
binding should call a small C++ adapter that includes the pinned upstream
headers and exposes only an explicitly C-compatible adapter ABI. This folder
does not yet ship such an adapter or expose gaze estimates: the C API returns
face landmarks and optional blendshapes/transformation matrices, not gaze.
The model artifact and a validated gaze estimator remain separate required
inputs.

## Build prerequisites

Install Git, Python 3, Bazel 7.7.0, a C++17 toolchain, and the platform SDK for
the target. Then run:

```sh
crates/analysis-runtime/native/mediapipe/build.sh
```

The first run fetches the pinned MediaPipe checkout and Bazel dependencies.
The upstream `BUILD` declares link dependencies, but this recipe does not audit
or package platform runtime libraries. `build-info.json` records the source,
Bazel, host, and compiler versions; compiler, SDK, and sysroot are still
host-selected, so the output is not a qualified or fully reproducible release
binary. This recipe has not been executed on the current development machine.
