#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PIN="$ROOT/UPSTREAM.json"
WORK="${MEDIAPIPE_BUILD_ROOT:-${TMPDIR:-/tmp}/proctoring-mediapipe-build}"
SOURCE="$WORK/source"
OUTPUT="${MEDIAPIPE_ARTIFACTS_DIR:-$ROOT/artifacts}"

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "required command not found: $1" >&2
    exit 2
  }
}

need git
need python3

COMMIT="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["commit"])' "$PIN")"
VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["bazel_version"])' "$PIN")"
REPOSITORY="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["repository"])' "$PIN")"

case "$(uname -s):$(uname -m)" in
  Linux:x86_64)
    TARGET="//mediapipe/tasks/c/vision/face_landmarker:libface_landmarker.so"
    LIBRARY="libface_landmarker.so"
    BAZEL_FLAGS=(--define MEDIAPIPE_DISABLE_GPU=1)
    ;;
  Darwin:arm64)
    TARGET="//mediapipe/tasks/c/vision/face_landmarker:libface_landmarker.dylib"
    LIBRARY="libface_landmarker.dylib"
    BAZEL_FLAGS=(--config darwin_arm64 --define MEDIAPIPE_DISABLE_GPU=1)
    ;;
  *)
    echo "unsupported upstream binary target for $(uname -s)/$(uname -m); see README.md" >&2
    exit 2
    ;;
esac

if [[ ! -d "$SOURCE/.git" ]]; then
  mkdir -p "$WORK"
  git init "$SOURCE"
  git -C "$SOURCE" remote add origin "$REPOSITORY"
fi
git -C "$SOURCE" fetch --depth 1 origin "$COMMIT"
git -C "$SOURCE" checkout --detach FETCH_HEAD
ACTUAL="$(git -C "$SOURCE" rev-parse HEAD)"
[[ "$ACTUAL" == "$COMMIT" ]] || { echo "checkout does not match pinned commit" >&2; exit 2; }

BAZEL="${BAZEL:-bazel}"
need "$BAZEL"
ACTUAL_BAZEL="$("$BAZEL" --version | awk '{print $2}')"
[[ "$ACTUAL_BAZEL" == "$VERSION" ]] || {
  echo "expected Bazel $VERSION, got $ACTUAL_BAZEL" >&2
  exit 2
}

cd "$SOURCE"
"$BAZEL" --output_user_root="$WORK/bazel-output" \
  build --repository_cache="$WORK/repository-cache" \
  -c opt --strip=always "${BAZEL_FLAGS[@]}" "$TARGET"

BUILT="$SOURCE/bazel-bin/mediapipe/tasks/c/vision/face_landmarker/$LIBRARY"
[[ -f "$BUILT" ]] || { echo "expected build output missing: $BUILT" >&2; exit 1; }
mkdir -p "$OUTPUT"
install -m 0644 "$BUILT" "$OUTPUT/$LIBRARY"
HASH="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$OUTPUT/$LIBRARY")"
CC_COMMAND="${CC:-cc}"
CXX_COMMAND="${CXX:-c++}"
need "$CC_COMMAND"
need "$CXX_COMMAND"
CC_VERSION="$("$CC_COMMAND" --version | head -n 1)"
CXX_VERSION="$("$CXX_COMMAND" --version | head -n 1)"
python3 - "$OUTPUT/build-info.json" "$ACTUAL" "$ACTUAL_BAZEL" "$TARGET" \
  "$LIBRARY" "$HASH" "$(uname -s)" "$(uname -m)" "$CC_COMMAND" \
  "$CC_VERSION" "$CXX_COMMAND" "$CXX_VERSION" <<'PY'
import json
import sys
from pathlib import Path

(destination, commit, bazel, target, library, digest, os_name, architecture,
 cc_command, cc_version, cxx_command, cxx_version) = sys.argv[1:]
Path(destination).write_text(json.dumps({
    "upstream_commit": commit,
    "bazel_version": bazel,
    "target": target,
    "library": library,
    "sha256": digest,
    "host": {"os": os_name, "architecture": architecture,
             "cc_command": cc_command, "cc_version": cc_version,
             "cxx_command": cxx_command, "cxx_version": cxx_version},
    "qualification": "build recipe output only; SDK, sysroot, linked runtime dependencies, and packaged-client behavior are not qualified",
}, indent=2, sort_keys=True) + "\n")
PY
echo "Built $OUTPUT/$LIBRARY"
